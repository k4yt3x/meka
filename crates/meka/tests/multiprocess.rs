// Every turn here runs against the scripted provider, which a release build has only with
// `mock-provider`, and the contention tests need `meka serve`; without both there is nothing to
// run.
#![cfg(all(feature = "serve", any(debug_assertions, feature = "mock-provider")))]
// See the matching allow in `tests/acp.rs` for the rationale: integration tests panic on failure
// by design.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "tests panic on failure by design, and indexing a JSON document is the readable form"
)]

//! What two `meka` processes do to each other.
//!
//! Every other "concurrent" test in this suite is in-process: `tests/serve.rs` drives two requests
//! at one server, `tests/acp.rs` two prompts at one session. Those cannot see the properties that
//! only exist between processes -- who holds a session's file lock, which host claims a scheduled
//! occurrence, whose credential write lands last -- and an audit found several of those properties
//! were not held at all. Six tests elsewhere are *named* for cross-process behavior they
//! structurally cannot observe, and two of them enshrined the defect as intended behavior.
//!
//! So these tests spawn real `meka` binaries against one shared `MEKA_DATA_DIR`. That is slow and
//! it is the point: nothing cheaper can fail when these guarantees break.
//!
//! # Shape
//!
//! [`Cluster`] owns the tempdir, the `config.toml` every process reads, and the database they
//! share. Processes come from [`Cluster::meka`] (a one-shot command) and [`Cluster::serve`] (a
//! long-lived server, waited on until it logs its bind address). Assertions read the database
//! directly through `rusqlite` rather than through Meka, because what is being checked is what the
//! processes *left behind*, and asking Meka would ask one of the processes under test.
//!
//! Turns run through the scripted mock provider (`MEKA_MOCK_PROVIDER=1`), so nothing here reaches
//! the network or needs a credential.

use std::{
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::Duration,
};

#[path = "harness/support.rs"]
mod support;

use support::{Install, drain, wait_until};

/// A set of `meka` processes sharing one config and data directory.
struct Cluster {
    install: Install,
}

impl Cluster {
    /// Build the directories and the `config.toml` every process in the cluster reads, then open
    /// the database once so later inserts have a schema to insert into.
    ///
    /// `extra_config` is appended verbatim, which is how a test adds `[schedule]` or `[background]`
    /// settings without every other test carrying them.
    fn new(extra_config: &str) -> Self {
        let cluster = Self {
            install: Install::new(),
        };
        cluster.install.write_config(&format!(
            r#"
[accounts.mock]
backend = "anthropic-messages"

[profiles.mock]
account = "mock"
model = "claude-sonnet-4-5"

[permissions]
default = "unrestricted"
enabled = ["read", "unrestricted"]
{extra_config}
"#
        ));

        // Opening the store is a side effect of any subcommand that reads it, and this is the
        // cheapest one. Without it the first `rusqlite` connection a test opens would create an
        // empty file with no schema, and every later assertion would fail on a missing table
        // rather than on the behavior under test.
        let opened = cluster
            .meka(&["session", "list"])
            .output()
            .expect("spawn meka session list");
        assert!(
            opened.status.success(),
            "could not open the store: {}",
            String::from_utf8_lossy(&opened.stderr)
        );
        cluster
    }

    fn database(&self) -> PathBuf {
        self.install.database()
    }

    /// A path inside the cluster's tempdir, for gate commands and probe files.
    fn path(&self, name: &str) -> PathBuf {
        self.install.root().join(name)
    }

    /// A `meka` command pointed at this cluster, logging at debug so a failure has its history.
    fn meka(&self, args: &[&str]) -> Command {
        let mut command = self.install.meka(args);
        command.env("RUST_LOG", "meka=debug");
        command
    }

    /// Point the cluster's processes at a scripted set of provider rounds.
    fn script(&self, rounds: serde_json::Value) -> &Self {
        self.install.write_script(&rounds);
        self
    }

    /// Run one `meka` process to completion.
    fn run(&self, args: &[&str]) -> std::process::Output {
        self.meka(args)
            .output()
            .unwrap_or_else(|error| panic!("spawn meka {args:?}: {error}"))
    }

    /// Start one `meka` process and leave it running, for a test that needs to act while a turn is
    /// still going.
    ///
    /// Both pipes are drained by threads rather than left to fill. Nothing here reads them -- these
    /// tests assert against the database -- but a pipe nobody reads holds 64 KiB and then blocks
    /// the writer forever, and the caller is inside a `wait()` with no timeout under a `cargo test`
    /// with no timeout either. A `--oneshot` turn at `meka=debug` writes well under a kilobyte, so
    /// this is distance from a cliff rather than a fix, and the cliff is the kind that hangs a
    /// suite instead of failing it.
    fn start(&self, args: &[&str]) -> Child {
        let mut child = self
            .meka(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap_or_else(|error| panic!("spawn meka {args:?}: {error}"));
        if let Some(stdout) = child.stdout.take() {
            drain(stdout);
        }
        if let Some(stderr) = child.stderr.take() {
            drain(stderr);
        }
        child
    }

    /// Spawn `meka serve` and return once it has logged its bind address.
    ///
    /// Each server gets its own ephemeral port and its own log file. No test here talks to the HTTP
    /// surface; `serve` is used because it is the only host that runs the scheduler for every
    /// session rather than one, which is what makes two of them contend.
    fn serve(&self, name: &str) -> ServeProcess {
        let port = support::ephemeral_port();
        // Written per server rather than shared, because the bind address differs and because a
        // test that fails wants to know which server did what.
        let config = self.install.config_dir().join(format!("{name}.toml"));
        let base = std::fs::read_to_string(self.install.config_dir().join("config.toml"))
            .expect("read base config");
        std::fs::write(
            &config,
            format!(
                "{base}\n[serve]\nbind = \"127.0.0.1:{port}\"\n\n[[serve.tokens]]\ntoken = \
                 \"sk_test_{name}\"\nscopes = [\"sessions:r\", \"sessions:w\"]\n"
            ),
        )
        .expect("write server config");
        // `MEKA_CONFIG_DIR` names a directory, not a file, so each server needs its own -- sharing
        // one would mean sharing a bind address.
        let config_dir = self.path(&format!("meka-{name}"));
        std::fs::create_dir_all(&config_dir).expect("create server config dir");
        std::fs::copy(&config, config_dir.join("config.toml")).expect("install server config");

        let mut child = self
            .meka(&["serve"])
            .env("MEKA_CONFIG_DIR", &config_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn meka serve");

        drain(child.stdout.take().expect("stdout"));
        let stderr = child.stderr.take().expect("stderr");
        let bind = format!("127.0.0.1:{port}");
        let logged = support::Logged::default();
        match support::wait_for_serve_logged(
            &bind,
            &mut child,
            stderr,
            Duration::from_secs(30),
            &logged,
        ) {
            support::Started::Ready(logs) => ServeProcess {
                child,
                logs: Some(logs),
                logged,
                port,
            },
            support::Started::Exited(status, stderr) => panic!(
                "meka serve '{name}' exited with {status} before announcing its address:\n{stderr}"
            ),
            support::Started::TimedOut(logs) => {
                let mut process = ServeProcess {
                    child,
                    logs: Some(logs),
                    logged,
                    port,
                };
                panic!(
                    "meka serve '{}' never announced its address:\n{}",
                    name,
                    process.stop()
                );
            }
        }
    }

    /// Read the database the cluster's processes share.
    fn read<T, F>(&self, read: F) -> T
    where
        F: FnOnce(&rusqlite::Connection) -> rusqlite::Result<T>,
    {
        let connection = rusqlite::Connection::open(self.database()).expect("open the store");
        read(&connection).expect("read the store")
    }

    /// The id of the one session the cluster has, for a test that made exactly one.
    fn only_session(&self) -> String {
        self.read(|connection| {
            connection.query_row("SELECT id FROM sessions", [], |row| row.get::<_, String>(0))
        })
    }

    fn session_count(&self) -> i64 {
        self.read(|connection| {
            connection.query_row("SELECT count(*) FROM sessions", [], |row| row.get(0))
        })
    }

    /// Every message role in the store, oldest first. The shape of a conversation two processes
    /// wrote into is the whole finding: `user, user, assistant, assistant` is what interleaving
    /// looks like, and the Anthropic Messages API rejects it outright, so the session is not merely
    /// muddled but unusable from that point on.
    fn message_roles(&self) -> Vec<String> {
        self.read(|connection| {
            connection
                .prepare("SELECT kind FROM messages ORDER BY id ASC")?
                .query_map([], |row| row.get::<_, String>(0))?
                .collect()
        })
    }

    /// Every background task's status, oldest first.
    fn task_statuses(&self) -> Vec<String> {
        self.read(|connection| {
            connection
                .prepare("SELECT status FROM background_tasks ORDER BY started_at ASC")?
                .query_map([], |row| row.get::<_, String>(0))?
                .collect()
        })
    }

    /// Whether any lock file exists, which is the observable the audit measured directly: during a
    /// first turn the `locks/` directory held nothing at all.
    fn holds_a_session_lock(&self) -> bool {
        std::fs::read_dir(self.install.data_dir().join("locks"))
            .map(|entries| {
                entries.filter_map(Result::ok).any(|entry| {
                    entry
                        .path()
                        .extension()
                        .is_some_and(|extension| extension == "lock")
                        && entry.file_name() != "schema.lock"
                })
            })
            .unwrap_or(false)
    }

    /// Plant schedules directly, since creating one through Meka needs an agent turn to ask
    /// for it and what is under test here is what happens to a schedule that already exists.
    ///
    /// `overdue_by` puts a schedule's occurrence that far in the past, so it is due the moment a
    /// scheduler looks. Pair it with a long `every` and exactly one occurrence exists for the whole
    /// life of the test: whatever advances the row puts the next one out of reach.
    ///
    /// All of them in one transaction, because a host polling every 200 ms can otherwise read a
    /// due list between two inserts. A list holding only some of the planted schedules is one where
    /// the interleaving the test is built around never happens, and the test then passes without
    /// exercising anything -- which is the worst outcome available to a race test.
    fn plant_schedules(&self, schedules: &[PlantedSchedule<'_>]) {
        // `chrono` is not a dev-dependency of the test crate, and SQLite renders the one shape
        // Meka's own writer produces: UTC with an explicit offset.
        let mut connection = rusqlite::Connection::open(self.database()).expect("open the store");
        let transaction = connection.transaction().expect("begin");
        for schedule in schedules {
            let due = std::time::SystemTime::now() - schedule.overdue_by;
            let seconds = i64::try_from(
                due.duration_since(std::time::UNIX_EPOCH)
                    .expect("after the epoch")
                    .as_secs(),
            )
            .expect("fits an i64");
            let due: String = transaction
                .query_row(
                    "SELECT strftime('%Y-%m-%dT%H:%M:%S', ?1, 'unixepoch') || '+00:00'",
                    [seconds],
                    |row| row.get(0),
                )
                .expect("render the timestamp");
            transaction
                .execute(
                    "INSERT INTO schedules (id, session_id, kind, spec, prompt, \
                     gate_kind, gate_spec_json, gate_permission, created_at, next_fire_at) \
                     VALUES (?1, ?2, 'every', ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                    rusqlite::params![
                        format!("{}-schedule", schedule.name),
                        schedule.session_id,
                        schedule.every,
                        schedule.prompt,
                        schedule.gate_command.map(|_| "shell"),
                        schedule.gate_command.map(|command| {
                            serde_json::json!({
                                "shell": { "command": command },
                                "when": "succeeded",
                            })
                            .to_string()
                        }),
                        schedule.gate_command.map(|_| "unrestricted"),
                        due,
                        due,
                    ],
                )
                .expect("plant the schedule");
        }
        transaction.commit().expect("commit");
    }
}

/// The arguments [`Cluster::plant_schedule`] takes, named rather than positional because four of
/// the six are strings and a call site of bare literals says nothing.
struct PlantedSchedule<'a> {
    /// Leads the schedule's id, `<name>-schedule`, so the short id a host's log names it by tells
    /// it apart from the others.
    name: &'a str,
    session_id: &'a str,
    every: &'a str,
    prompt: &'a str,
    /// `None` for an ungated schedule, which fires a turn every occurrence. A gate that exits
    /// non-zero under `succeeded` declines instead, which claims the occurrence without spending a
    /// turn -- the cheapest observable a scheduler test can have.
    gate_command: Option<&'a str>,
    overdue_by: Duration,
}

/// A running `meka serve`, killed when the test drops it.
struct ServeProcess {
    child: Child,
    logs: Option<std::thread::JoinHandle<String>>,
    /// What the server has logged so far, for a test that waits on a line it logs as it acts.
    logged: support::Logged,
    /// Where the server listens, for the tests that talk to it over HTTP.
    port: u16,
}

impl ServeProcess {
    /// Kill the server and return everything it logged. Idempotent, so a test can read the logs
    /// mid-way and `Drop` can still run.
    fn stop(&mut self) -> String {
        let _ = self.child.kill();
        let _ = self.child.wait();
        match self.logs.take() {
            Some(handle) => handle.join().unwrap_or_default(),
            None => String::new(),
        }
    }

    /// `method path` against this server under the token [`Cluster::serve`] wrote for `name`.
    fn request(
        &self,
        name: &str,
        method: reqwest::Method,
        path: &str,
    ) -> reqwest::blocking::RequestBuilder {
        reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .expect("client")
            .request(method, format!("http://127.0.0.1:{}{path}", self.port))
            .header("Authorization", format!("Bearer sk_test_{name}"))
    }
}

impl Drop for ServeProcess {
    fn drop(&mut self) {
        self.stop();
    }
}

/// A minimal script: one round that answers with a line of text and stops.
fn one_reply(text: &str) -> serde_json::Value {
    serde_json::json!([[
        {"type": "text", "text": text},
        {"type": "message_end", "stop_reason": "end_turn"},
    ]])
}

/// The same, but the provider takes its time, so another process can act mid-turn.
fn one_slow_reply(text: &str, thinking_for: Duration) -> serde_json::Value {
    serde_json::json!([[
        {"type": "sleep", "ms": thinking_for.as_millis() as u64},
        {"type": "text", "text": text},
        {"type": "message_end", "stop_reason": "end_turn"},
    ]])
}

/// A gate command that records one run and then declines, spelled for the host's own shell.
///
/// `shell_execute` runs `powershell.exe -Command` on Windows and a POSIX shell elsewhere, and a
/// gate is an ordinary command, so each shell gets its own spelling: PowerShell has no `printf`,
/// and a gate spelled for the other shell records nothing, which [`gate_runs`] reads as a gate
/// that never ran.
fn record_a_run_then_decline(log: &Path) -> String {
    if cfg!(windows) {
        format!(
            "Add-Content -LiteralPath '{}' -Value 'ran'; exit 1",
            log.display()
        )
    } else {
        format!("printf 'ran\\n' >> '{}'; exit 1", log.display())
    }
}

/// A command that runs for a few seconds and then leaves a file behind, spelled for the host's own
/// shell.
///
/// The sibling of [`record_a_run_then_decline`], for the same reason: PowerShell has no `printf`,
/// so the POSIX spelling dies there as its sleep ends and leaves no proof, which a test reads as a
/// completed task's outcome thrown away. `sleep` needs no such treatment; PowerShell aliases it to
/// `Start-Sleep`.
fn sleep_then_leave_proof(seconds: u32, proof: &Path) -> String {
    if cfg!(windows) {
        format!(
            "Start-Sleep -Seconds {}; Set-Content -LiteralPath '{}' -Value 'done'",
            seconds,
            proof.display()
        )
    } else {
        format!("sleep {}; printf done > '{}'", seconds, proof.display())
    }
}

/// How many lines a gate command has appended to its log, which is how many times it ran.
fn gate_runs(log: &Path) -> usize {
    std::fs::read_to_string(log)
        .map(|text| text.lines().filter(|line| !line.is_empty()).count())
        .unwrap_or(0)
}

/// A session is locked from the instant its row exists, not from the end of its first turn.
///
/// The measured hole: for the whole of a first turn `locks/` held nothing, because the interactive
/// host claimed the lock in its post-turn block and `--oneshot` never claimed one at all. A second
/// `meka -c` started in that window attached to the same session and wrote into it, ten times out
/// of ten, with rc=0 and no warning on either side. What came out was `user, user, assistant,
/// assistant`, which the Anthropic Messages API rejects for non-alternating roles -- so the session
/// was left permanently unusable, and nothing said so.
#[test]
fn a_session_is_locked_while_its_first_turn_runs() {
    let cluster = Cluster::new("");
    cluster.script(one_slow_reply("first", Duration::from_secs(5)));

    let mut first = cluster.start(&["--oneshot", "-p", "the first prompt"]);
    wait_until("the session row to exist", Duration::from_secs(20), || {
        cluster.session_count() >= 1
    });
    assert!(
        cluster.holds_a_session_lock(),
        "the lock must exist by the time the row does, not by the time the turn ends"
    );

    // Exactly what the audit ran: a second invocation, mid-turn, continuing the same session.
    let second = cluster.run(&["-c", "--oneshot", "-p", "the second prompt"]);
    let refusal = String::from_utf8_lossy(&second.stderr).to_string();

    let status = first.wait().expect("the first process exits");
    assert!(status.success(), "the first turn must still succeed");

    assert!(
        !second.status.success(),
        "a second process must be refused, not admitted: {refusal}"
    );
    assert!(
        refusal.contains("already attached by another process"),
        "and refused for the right reason: {refusal}"
    );
    assert_eq!(
        cluster.message_roles(),
        vec!["user_blocks".to_string(), "assistant".to_string()],
        "one process's turn, not two interleaved"
    );
}

/// `meka session remove` against a conversation another process is having.
///
/// The measured behavior: rc=0 with no output whatsoever -- the count goes through
/// `tracing::info!`, invisible at the default level -- while the row and its messages cascaded away
/// and the live screen carried on as though nothing had happened, until its next turn ran against
/// the provider and *then* failed on a foreign-key violation. Tokens spent, answer lost, and every
/// later turn failing the same way with no recovery.
#[test]
fn a_second_process_cannot_delete_a_session_in_use() {
    let cluster = Cluster::new("");
    cluster.script(one_slow_reply("thinking", Duration::from_secs(5)));

    let mut first = cluster.start(&["--oneshot", "-p", "a question"]);
    wait_until("the session row to exist", Duration::from_secs(20), || {
        cluster.session_count() >= 1
    });
    let session = cluster.only_session();

    let deleted = cluster.run(&["session", "remove", &session]);
    let refusal = String::from_utf8_lossy(&deleted.stderr).to_string();

    assert!(
        !deleted.status.success(),
        "deleting a session another process is mid-turn on must fail, not exit 0 in silence: {refusal}"
    );
    assert!(
        refusal.contains("already attached by another process"),
        "and say why: {refusal}"
    );
    assert_eq!(
        cluster.session_count(),
        1,
        "the conversation must survive the attempt"
    );

    let status = first.wait().expect("the first process exits");
    assert!(
        status.success(),
        "and finish its turn without a foreign-key violation"
    );
    assert_eq!(cluster.message_roles(), vec![
        "user_blocks".to_string(),
        "assistant".to_string()
    ]);
}

/// The consequence the first-turn hole had that costs work rather than coherence.
///
/// A `--oneshot` run that detaches a command stays alive waiting for it, and must hold the lock the
/// whole time. Without it a second `meka -c --oneshot` opens the same session, sweeps the
/// genuinely-running task to `interrupted`, and tells its own model the work had died; and when the
/// command really finishes, `finish_background_task`'s `AND status = 'running'` guard throws the
/// real outcome away. Both halves would be silent: two rc=0 processes, no warning either side.
#[test]
fn a_second_process_cannot_sweep_a_running_background_task() {
    let cluster = Cluster::new("[background]\nenabled = true\n");
    let proof = cluster.path("finished");
    cluster.script(serde_json::json!([
        [
            {"type": "tool_use_start", "id": "tu_1", "name": "shell_execute"},
            {"type": "tool_use_end", "input": {
                "command": sleep_then_leave_proof(4, &proof),
                "background": true,
            }},
            {"type": "message_end", "stop_reason": "tool_use"},
        ],
        [
            {"type": "text", "text": "started it"},
            {"type": "message_end", "stop_reason": "end_turn"},
        ],
    ]));

    let mut first = cluster.start(&["--oneshot", "-p", "kick off the build"]);
    wait_until("the task to be running", Duration::from_secs(30), || {
        cluster.task_statuses() == vec!["running".to_string()]
    });

    let second = cluster.run(&["-c", "--oneshot", "-p", "anything"]);
    assert!(
        !second.status.success(),
        "the second process must be refused while the first still owns the session"
    );

    let status = first.wait().expect("the first process exits");
    assert!(status.success(), "the first process must finish its wait");
    assert!(
        proof.exists(),
        "the command really did run to completion, which is what makes the row's status a claim \
         about reality"
    );
    assert_eq!(
        cluster.task_statuses(),
        vec!["completed".to_string()],
        "the outcome must be recorded, not discarded because someone else retired the row"
    );
}

/// `meka session fork` must not copy a conversation that is being written.
///
/// `Agent::run_turn` persists the user message eagerly, before the provider answers, so a fork
/// taken mid-turn copies a dangling user row. The copy then reads `user, user, assistant` from its
/// first resumed turn onward -- permanently, since nothing repairs it. This was 10/10 and 30/30
/// deterministic across two independent runs, not a race. `meka session rewind` was never affected
/// because it locks the source first; fork did not, and neither did `export`.
#[test]
fn a_conversation_being_written_cannot_be_forked_out_from_under_itself() {
    let cluster = Cluster::new("");
    cluster.script(one_slow_reply("answer", Duration::from_secs(5)));

    let mut first = cluster.start(&["--oneshot", "-p", "a question"]);
    wait_until("the session row to exist", Duration::from_secs(20), || {
        cluster.session_count() >= 1
    });
    let session = cluster.only_session();

    let forked = cluster.run(&["session", "fork", &session]);
    let refusal = String::from_utf8_lossy(&forked.stderr).to_string();
    assert!(
        !forked.status.success(),
        "forking a session mid-turn copies a half-written conversation: {refusal}"
    );
    assert!(
        refusal.contains("cannot be copied while it is being written"),
        "and the refusal has to say why: {refusal}"
    );

    // The same rule for the other door that copies a conversation.
    let exported = cluster.run(&["session", "export", &session, "-o", "-"]);
    assert!(
        !exported.status.success(),
        "nor may an export snapshot it: {}",
        String::from_utf8_lossy(&exported.stderr)
    );

    assert_eq!(
        cluster.session_count(),
        1,
        "and no copy was left behind by either"
    );
    let status = first.wait().expect("the first process exits");
    assert!(status.success());

    // Once the turn is done the conversation is whole, and both doors open.
    let forked = cluster.run(&["session", "fork", &session]);
    assert!(
        forked.status.success(),
        "a settled conversation forks: {}",
        String::from_utf8_lossy(&forked.stderr)
    );
    assert_eq!(cluster.session_count(), 2);
}

/// A gate command that records one run in `log`, then holds its host until `release` exists and
/// declines, spelled for the host's own shell as [`record_a_run_then_decline`] is.
fn record_a_run_then_hold_until(log: &Path, release: &Path) -> String {
    let record = if cfg!(windows) {
        format!("Add-Content -LiteralPath '{}' -Value 'ran'", log.display())
    } else {
        format!("printf 'ran\\n' >> '{}'", log.display())
    };
    let wait = support::wait_for_file_command(&release.to_string_lossy());
    format!("{record}; {wait}; exit 1")
}

/// Plant a decoy alongside the schedule under test, so the two hosts *must* contend for it.
///
/// Left to their own tickers, two servers rarely collide: the first to tick claims the occurrence
/// and puts the next one an hour out, and the second finds nothing due. Waiting for their phases to
/// align by chance is what makes a race test flaky, so this arranges the collision instead.
///
/// The decoy is more overdue than the real schedule, and `list_due_schedules` orders by fire time,
/// so every host takes it first. Exactly one host can claim it, and its gate records the run in
/// `decoy_log`; that host then sits inside the gate until `release` exists, while still holding
/// the due list it read *before* the claim -- a list in which the real schedule is unclaimed. The
/// other host takes the real schedule meanwhile, and the test makes `release` once it has. When the
/// held host reaches the real schedule it is holding a copy of a row that has moved, which is the
/// exact interleaving two servers hit by chance in production.
///
/// Both rows land in one transaction, so no host can ever see a due list with one of them in it.
fn plant_a_decoy_and_the_schedule(
    cluster: &Cluster,
    session: &str,
    decoy_log: &Path,
    release: &Path,
    schedule: PlantedSchedule<'_>,
) {
    let decoy = record_a_run_then_hold_until(decoy_log, release);
    cluster.plant_schedules(&[
        PlantedSchedule {
            name: "decoy",
            session_id: session,
            every: "1h",
            prompt: "never delivered: the gate declines",
            gate_command: Some(&decoy),
            // More overdue than the schedule under test, so it sorts first in every host's due
            // list.
            overdue_by: Duration::from_secs(600),
        },
        schedule,
    ]);
}

/// Two servers, one overdue occurrence, one gate execution.
///
/// `every = "1h"` is what makes the count exact rather than statistical: the schedule is due once,
/// and whichever host claims it puts the next occurrence an hour out, so a second gate run can only
/// be a second claim of the *same* occurrence. Before the claim was a compare-and-swap both hosts
/// ran it -- 64 microseconds apart in the audit that found this -- and for an ungated schedule that
/// is two agent turns and two lots of spend, hourly, forever.
#[test]
fn two_servers_do_not_both_claim_one_scheduled_occurrence() {
    let cluster = Cluster::new("[schedule]\npoll_interval = \"200ms\"\n");
    cluster.script(one_reply("done"));
    let started = cluster.run(&["--oneshot", "-p", "make a session"]);
    assert!(
        started.status.success(),
        "the first turn failed: {}",
        String::from_utf8_lossy(&started.stderr)
    );
    let session = cluster.only_session();

    let mut first = cluster.serve("one");
    let mut second = cluster.serve("two");

    let log = cluster.path("gate.log");
    let gate = record_a_run_then_decline(&log);
    let decoy_log = cluster.path("decoy.log");
    let release = cluster.path("release");
    plant_a_decoy_and_the_schedule(&cluster, &session, &decoy_log, &release, PlantedSchedule {
        name: "shared",
        session_id: &session,
        every: "1h",
        prompt: "check the thing",
        gate_command: Some(&gate),
        overdue_by: Duration::from_secs(60),
    });

    // One host runs the schedule under test while the other sits in the decoy's gate. Both in the
    // decoy's gate is one occurrence claimed twice, and then neither reaches the schedule under
    // test until released.
    wait_until(
        "the occurrence to be claimed",
        Duration::from_secs(30),
        || gate_runs(&log) >= 1 || gate_runs(&decoy_log) >= 2,
    );
    // The host the decoy holds goes on only now, to the schedule under test, which it either is
    // told is claimed, as its log says, or claims and runs a second time.
    std::fs::write(&release, "").expect("release the decoy's gate");
    let told_no = |server: &ServeProcess| {
        server.logged.text().lines().any(|line| {
            line.contains("schedule shared")
                && line.contains("was claimed for this occurrence by another host")
        })
    };
    wait_until(
        "the host the decoy held to reach the schedule under test",
        Duration::from_secs(30),
        || {
            gate_runs(&log) >= 2
                || gate_runs(&decoy_log) >= 2
                || told_no(&first)
                || told_no(&second)
        },
    );
    let logs = format!(
        "--- server one ---\n{}\n--- server two ---\n{}",
        first.stop(),
        second.stop()
    );

    assert_eq!(
        (gate_runs(&decoy_log), gate_runs(&log)),
        (1, 1),
        "one occurrence must produce one gate execution, not one per host\n{logs}"
    );
}

/// Two processes opening one unmigrated store at the same time.
///
/// The in-process version of this lives in `crates/meka-tools/src/session.rs` and drives two tasks
/// on one runtime, which cannot see what two real processes do to each other's schema lock.
/// Applying the migration twice is the failure: the second pass would try to add columns the first
/// one just added, and `ALTER TABLE ... ADD COLUMN` is not idempotent.
///
/// The store is rewound to the shape a 0.42 release left, stamp included, so both processes find
/// work waiting rather than racing over nothing. The rewind covers what the replay reads by name:
/// the `provider_credentials` view, without which an unversioned store is classified past every
/// step this test races, the `messages` and `blobs` columns the frozen 0.46 conversions name, the
/// recall table under the name the frozen 0.46 step creates it by, and the schedules table under
/// the name the frozen steps read it by.
#[test]
fn two_processes_migrating_one_store_apply_it_once() {
    let cluster = Cluster::new("");
    {
        let connection = rusqlite::Connection::open(cluster.database()).expect("open the store");
        connection
            .execute_batch(
                "ALTER TABLE schedules RENAME TO scheduled_jobs;
                 ALTER TABLE scheduled_jobs DROP COLUMN gate_kind;
                 ALTER TABLE scheduled_jobs DROP COLUMN gate_spec_json;
                 ALTER TABLE scheduled_jobs DROP COLUMN claimed_by;
                 ALTER TABLE scheduled_jobs DROP COLUMN claim_expires_at;
                 ALTER TABLE scheduled_jobs DROP COLUMN attempts;
                 ALTER TABLE scheduled_jobs ADD COLUMN gate_command TEXT;
                 ALTER TABLE scheduled_jobs ADD COLUMN gate_fire TEXT;
                 ALTER TABLE messages RENAME COLUMN kind TO role;
                 ALTER TABLE blobs RENAME COLUMN size_bytes TO size;
                 ALTER TABLE recall_entries RENAME TO prompt_history;
                 CREATE VIEW provider_credentials AS
                     SELECT account AS profile, credentials_json, updated_at
                     FROM account_credentials;
                 PRAGMA user_version = 1;",
            )
            .expect("rewind the store to the 0.42 shape");
    }

    let mut first = cluster
        .meka(&["session", "list"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn the first host");
    let mut second = cluster
        .meka(&["session", "list"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn the second host");
    assert!(
        first.wait().expect("wait").success(),
        "the first host exits cleanly"
    );
    assert!(
        second.wait().expect("wait").success(),
        "the second host exits cleanly"
    );

    let connection = rusqlite::Connection::open(cluster.database()).expect("open the store");
    let version: i64 = connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .expect("read the version");
    // A floor rather than an equality. This test is about two processes racing, not about how long
    // the ledger is, and pinning the exact head would make every appended migration edit a
    // concurrency test for no reason. The columns below are what actually prove the steps ran.
    assert!(version >= 3, "the store reached head, got {version}");

    for (table, column) in [
        ("schedules", "claimed_by"),
        ("schedules", "gate_kind"),
        ("sessions", "profile"),
    ] {
        let occurrences: i64 = connection
            .query_row(
                "SELECT count(*) FROM pragma_table_info(?1) WHERE name = ?2",
                [table, column],
                |row| row.get(0),
            )
            .expect("count the column");
        // Exactly once is the point: a second `ADD COLUMN` would have failed the process outright,
        // but a step that ran twice in one process would show up here.
        assert_eq!(
            occurrences, 1,
            "`{table}.{column}` should exist exactly once"
        );
    }

    let backups = std::fs::read_dir(cluster.install.data_dir())
        .expect("read the data dir")
        .filter_map(|entry| entry.ok())
        .filter(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            // Not `contains(".bak")`: a staging file is `<name>.bak.partial` and is not a backup.
            name.contains(".bak") && !name.ends_with(".partial")
        })
        .count();
    assert_eq!(
        backups, 1,
        "one migration means one backup, not one per process"
    );
}

/// Two profiles on unreachable endpoints, so the connection error names the URL a turn was sent to.
///
/// No credential is needed to reach a socket, but Meka refuses a profile that has none before it
/// gets that far, so one is planted directly. The value is never sent anywhere: both base URLs
/// point at port 9, which discards.
fn cluster_with_two_unreachable_profiles() -> Cluster {
    let cluster = Cluster::new("");
    // Rewritten whole rather than appended: `default_profile` is a top-level key and
    // `Cluster::new` ends its template inside `[permissions]`, so anything appended lands in that
    // table. The store already exists by here, which is all the constructor was needed for.
    std::fs::write(
        cluster.install.config_dir().join("config.toml"),
        r#"
default_profile = "alpha"

[accounts.alpha]
backend = "openai-chat-completions"
base_url = "http://127.0.0.1:9/alpha"

[profiles.alpha]
account = "alpha"
model = "alpha-model"

[accounts.beta]
backend = "openai-chat-completions"
base_url = "http://127.0.0.1:9/beta"

[profiles.beta]
account = "beta"
model = "beta-model"

[permissions]
default = "read"
enabled = ["read", "unrestricted"]
"#,
    )
    .expect("write config.toml");

    let connection = rusqlite::Connection::open(cluster.database()).expect("open the store");
    for profile in ["alpha", "beta"] {
        connection
            .execute(
                "INSERT OR REPLACE INTO account_credentials (account, credentials_json, \
                 updated_at) VALUES (?1, ?2, ?3)",
                rusqlite::params![
                    profile,
                    r#"{"ApiKey":"not-a-real-key"}"#,
                    "2026-01-01T00:00:00Z"
                ],
            )
            .expect("plant a credential");
    }
    cluster
}

/// One `meka` process, then another, with no flag between them.
///
/// A real turn against the real provider stack, with the mock explicitly off: what is being checked
/// is which endpoint the second process *sends to*, and a scripted provider sends nowhere. The
/// connection failure names the URL, which is the observation.
fn turn_reaches(cluster: &Cluster, args: &[&str]) -> String {
    let output = cluster
        .meka(args)
        .env("MEKA_MOCK_PROVIDER", "0")
        .output()
        .unwrap_or_else(|error| panic!("spawn meka {args:?}: {error}"));
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// The regression this whole arrangement exists for, across two real processes.
///
/// In-process coverage cannot see it: the drift was that a *second* invocation resolved the
/// provider from config rather than from the row, and a test that never leaves the process has no
/// second invocation to be wrong.
#[test]
fn a_second_process_resumes_on_the_profile_the_first_one_used() {
    let cluster = cluster_with_two_unreachable_profiles();

    let first = turn_reaches(&cluster, &[
        "--oneshot",
        "--profile",
        "beta",
        "--permission",
        "read",
        "-p",
        "hello",
    ]);
    assert!(
        first.contains("127.0.0.1:9/beta"),
        "the first turn should go to the profile it named, got: {first}"
    );

    // No `--profile`: everything this process knows about the session comes off its row.
    let resumed = turn_reaches(&cluster, &[
        "--oneshot",
        "-c",
        "--permission",
        "read",
        "-p",
        "again",
    ]);
    assert!(
        resumed.contains("127.0.0.1:9/beta"),
        "the resume must stay on `beta` rather than falling back to the default, got: {resumed}"
    );
}

/// A profile deleted from `config.toml` is refused by name rather than silently replaced.
///
/// The failure this guards is the quiet one: falling back to the default would run the conversation
/// on another account and bill it, which is exactly what recording the profile was for.
#[test]
fn a_second_process_refuses_a_profile_that_is_no_longer_configured() {
    let cluster = cluster_with_two_unreachable_profiles();
    turn_reaches(&cluster, &[
        "--oneshot",
        "--profile",
        "beta",
        "--permission",
        "read",
        "-p",
        "hello",
    ]);

    let connection = rusqlite::Connection::open(cluster.database()).expect("open the store");
    connection
        .execute("UPDATE sessions SET profile = 'retired'", [])
        .expect("the profile leaves config.toml");
    drop(connection);

    let refused = turn_reaches(&cluster, &[
        "--oneshot",
        "-c",
        "--permission",
        "read",
        "-p",
        "again",
    ]);
    assert!(
        refused.contains("retired"),
        "the refusal should name the profile, got: {refused}"
    );
    assert!(
        !refused.contains("127.0.0.1:9/"),
        "nothing should have been sent anywhere, got: {refused}"
    );
}

/// A resume must not be blocked by a *default* it does not use.
///
/// `meka profile remove <the default>` drops `default_profile` with two profiles still
/// configured, and every later `meka -c` stopped there -- on a session whose row named a profile
/// that was still perfectly configured, and which `meka session list` printed correctly.
#[test]
fn a_resume_is_not_blocked_by_an_ambiguous_default_it_does_not_use() {
    let cluster = cluster_with_two_unreachable_profiles();
    turn_reaches(&cluster, &[
        "--oneshot",
        "--profile",
        "beta",
        "--permission",
        "read",
        "-p",
        "hello",
    ]);

    // Retire the default, leaving `alpha` and `beta` and no way to pick between them. Stripping
    // the key is the whole of it: `profile remove alpha` would *delete* `alpha` and leave `beta` as
    // the sole profile, unambiguous and coincidentally the very profile the assertion looks for, so
    // the test would pass with the fix reverted.
    std::fs::write(
        cluster.install.config_dir().join("config.toml"),
        std::fs::read_to_string(cluster.install.config_dir().join("config.toml"))
            .expect("read config")
            .replace("default_profile = \"alpha\"\n", ""),
    )
    .expect("drop the default");

    let resumed = turn_reaches(&cluster, &[
        "--oneshot",
        "-c",
        "--permission",
        "read",
        "-p",
        "again",
    ]);
    assert!(
        resumed.contains("127.0.0.1:9/beta"),
        "the resume should run on the profile its row names, got: {resumed}"
    );
}

/// A run that genuinely needs a default still stops at startup, with the guidance intact.
///
/// The counterpart to the test above: deferring the check for a resume must not defer it for a
/// fresh session, which has no row to read and really cannot proceed.
#[test]
fn a_fresh_run_still_stops_when_no_default_can_be_picked() {
    let cluster = cluster_with_two_unreachable_profiles();
    std::fs::write(
        cluster.install.config_dir().join("config.toml"),
        std::fs::read_to_string(cluster.install.config_dir().join("config.toml"))
            .expect("read config")
            .replace("default_profile = \"alpha\"\n", ""),
    )
    .expect("drop the default");

    let refused = turn_reaches(&cluster, &[
        "--oneshot",
        "--permission",
        "read",
        "-p",
        "hello",
    ]);
    assert!(
        refused.contains("multiple profiles configured"),
        "a fresh run needs a default and must say so: {refused}"
    );
    assert!(
        refused.contains("meka profile use"),
        "the message should name the command that sets one: {refused}"
    );
    assert!(
        !refused.contains("127.0.0.1:9/"),
        "nothing should have been sent anywhere: {refused}"
    );
}

/// A session another process holds is that process's to drive. `meka serve` does nothing with it,
/// pass after pass: its waiting item is neither read nor written, so a turn of the holder is
/// offered the item the whole time. Once the lock is let go, a server loads the session and
/// delivers it.
#[test]
fn a_server_leaves_the_inbox_of_a_session_another_process_holds_to_it() {
    let cluster = Cluster::new("[schedule]\npoll_interval = \"200ms\"\n");
    let reply = serde_json::json!([
        {"type": "text", "text": "done"},
        {"type": "message_end", "stop_reason": "end_turn"},
    ]);
    cluster.script(serde_json::json!([reply, reply, reply]));
    let made = cluster.run(&["--oneshot", "-p", "the held session"]);
    assert!(made.status.success(), "{made:?}");
    let held = cluster.only_session();
    let made = cluster.run(&["--oneshot", "-p", "the free session"]);
    assert!(made.status.success(), "{made:?}");
    let free = cluster.read(|connection| {
        connection.query_row("SELECT id FROM sessions WHERE id != ?1", [&held], |row| {
            row.get::<_, String>(0)
        })
    });

    // The stand-in for a screen open on the session: the lock `Store::lock_session` takes.
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(
            cluster
                .install
                .data_dir()
                .join("locks")
                .join(format!("{held}.lock")),
        )
        .expect("open the session's lock file");
    lock.try_lock().expect("nobody holds the session yet");

    let mut alpha = cluster.serve("alpha");
    let plant = |session_id: &str| -> String {
        support::plant_inbox_item(&cluster.database(), session_id, "steer", "check the tests")
    };
    let state = |item_id: &str| -> (u32, Option<String>, Option<String>) {
        cluster.read(|connection| {
            connection.query_row(
                "SELECT attempts, not_before, delivered_at FROM inbox_items WHERE id = ?1",
                [item_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
        })
    };
    let held_item = plant(&held);
    // Each delivery on the free session is a pass that listed the held one beside it, and more
    // passes run while each turn does.
    for _ in 0..2 {
        let free_item = plant(&free);
        wait_until(
            "the free session's item to be delivered",
            Duration::from_secs(30),
            || state(&free_item).2.is_some(),
        );
    }
    let logs = alpha.stop();
    let (attempts, not_before, delivered_at) = state(&held_item);
    assert_eq!(
        (attempts, not_before.as_deref(), delivered_at.as_deref()),
        (0, None, None),
        "the held session's item was touched\n{logs}"
    );
    // A driver that went as far as trying to load the session would say so, and one that then
    // woke itself over the item it left would say so on every pass.
    assert!(
        !logs.contains(&held),
        "the server acted on the held session\n{logs}"
    );

    drop(lock);
    let _beta = cluster.serve("beta");
    wait_until(
        "the item to be delivered once the session is free",
        Duration::from_secs(30),
        || state(&held_item).2.is_some(),
    );
}

/// A schedule on a session another process holds is that process's to check, since its turns are
/// the ones that read the fire: `meka serve` beside it neither queues a second fire for it nor
/// touches the fire it has waiting, while it fires another session's schedule from the same due
/// list.
#[test]
fn a_server_neither_fires_nor_touches_the_schedules_of_a_session_another_process_holds() {
    let cluster = Cluster::new("[schedule]\npoll_interval = \"200ms\"\n");
    let reply = serde_json::json!([
        {"type": "text", "text": "done"},
        {"type": "message_end", "stop_reason": "end_turn"},
    ]);
    cluster.script(serde_json::json!([reply, reply, reply]));
    let made = cluster.run(&["--oneshot", "-p", "the held session"]);
    assert!(made.status.success(), "{made:?}");
    let held = cluster.only_session();
    let made = cluster.run(&["--oneshot", "-p", "the free session"]);
    assert!(made.status.success(), "{made:?}");
    let free = cluster.read(|connection| {
        connection.query_row("SELECT id FROM sessions WHERE id != ?1", [&held], |row| {
            row.get::<_, String>(0)
        })
    });

    // The stand-in for a screen open on the session: the lock `Store::lock_session` takes.
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(
            cluster
                .install
                .data_dir()
                .join("locks")
                .join(format!("{held}.lock")),
        )
        .expect("open the session's lock file");
    lock.try_lock().expect("nobody holds the session yet");

    // The held session's the more overdue, so every sweep is offered it ahead of the free one's.
    cluster.plant_schedules(&[
        PlantedSchedule {
            name: "held",
            session_id: &held,
            every: "1h",
            prompt: "the held session's schedule",
            gate_command: None,
            overdue_by: Duration::from_secs(600),
        },
        PlantedSchedule {
            name: "free",
            session_id: &free,
            every: "1h",
            prompt: "the free session's schedule",
            gate_command: None,
            overdue_by: Duration::from_secs(60),
        },
    ]);
    // The fire the holder queued for an earlier occurrence, waiting for its next pause.
    let waiting = uuid::Uuid::new_v4().to_string();
    let now = chrono::Utc::now().to_rfc3339();
    cluster.read(|connection| {
        connection.execute(
            "INSERT INTO inbox_items (id, session_id, class, source, body, created_at, \
             schedule_id, occurrences, due_at, fired_at) \
             VALUES (?1, ?2, 'steer', '', 'the held session''s schedule', ?3, 'held-schedule', 2, \
             ?3, ?3)",
            rusqlite::params![waiting, held, now],
        )
    });
    let schedule_of = |name: &str| -> (String, u32, Option<String>, Option<String>) {
        cluster.read(|connection| {
            connection.query_row(
                "SELECT next_fire_at, attempts, claimed_by, last_fired_at FROM schedules \
                 WHERE id = ?1",
                [format!("{name}-schedule")],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
        })
    };
    let held_before = schedule_of("held");

    let mut alpha = cluster.serve("alpha");
    wait_until(
        "the free session's fire to be delivered",
        Duration::from_secs(30),
        || {
            cluster.read(|connection| {
                connection.query_row(
                    "SELECT count(*) FROM inbox_items WHERE session_id = ?1 \
                     AND schedule_id IS NOT NULL AND delivered_at IS NOT NULL",
                    [&free],
                    |row| row.get::<_, i64>(0),
                )
            }) > 0
        },
    );
    let logs = alpha.stop();

    assert_eq!(
        schedule_of("held"),
        held_before,
        "the held session's schedule was claimed or spent\n{logs}"
    );
    // An item's id, count and attempts, and when it may run next and when it was appended.
    type Row = (String, u32, u32, Option<String>, Option<String>);
    let items: Vec<Row> = cluster.read(|connection| {
        let mut statement = connection.prepare(
            "SELECT id, occurrences, attempts, not_before, appended_at FROM inbox_items \
                 WHERE session_id = ?1",
        )?;
        let rows = statement.query_map([&held], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })?;
        rows.collect()
    });
    assert_eq!(
        items,
        [(waiting, 2, 0, None, None)],
        "the held session's waiting fire was joined or touched\n{logs}"
    );
    assert!(
        !logs.contains(&held),
        "the server acted on the held session\n{logs}"
    );
    drop(lock);
}

/// `DELETE /v1/sessions/{id}` goes through the same locked door `meka session remove` does: a
/// session another process is mid-turn on is refused with 409 rather than cascaded away under it.
#[test]
fn an_http_delete_cannot_take_a_session_another_process_holds() {
    let cluster = Cluster::new("");
    cluster.script(one_slow_reply("thinking", Duration::from_secs(5)));
    let server = cluster.serve("alpha");

    let mut first = cluster.start(&["--oneshot", "-p", "a question"]);
    wait_until("the session row to exist", Duration::from_secs(20), || {
        cluster.session_count() >= 1
    });
    let session = cluster.only_session();

    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .expect("client");
    let response = client
        .delete(format!(
            "http://127.0.0.1:{}/v1/sessions/{}",
            server.port, session
        ))
        .header("Authorization", "Bearer sk_test_alpha")
        .send()
        .expect("delete");
    assert_eq!(
        response.status(),
        409,
        "a session another process holds must be refused, not deleted"
    );
    let problem: serde_json::Value = response.json().expect("problem body");
    assert_eq!(problem["type"], "https://meka.bot/errors/session-locked");
    assert_eq!(
        cluster.session_count(),
        1,
        "the conversation must survive the attempt"
    );

    let status = first.wait().expect("the first process exits");
    assert!(
        status.success(),
        "and finish its turn without a foreign-key violation"
    );
    drop(server);
}

/// A session another process holds takes what lives on its row alone over HTTP, a title; what the
/// holder's live session would have to follow, a level or a rewind, is refused as that process's,
/// and so is an export, which is made of a session standing still.
#[test]
fn a_held_session_takes_a_title_and_refuses_a_level_a_rewind_and_an_export() {
    let cluster = Cluster::new("");
    cluster.script(one_reply("done"));
    let made = cluster.run(&["--oneshot", "-p", "the held session"]);
    assert!(made.status.success(), "{made:?}");
    let session = cluster.only_session();

    // The stand-in for a screen open on the session: the lock `Store::lock_session` takes.
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(
            cluster
                .install
                .data_dir()
                .join("locks")
                .join(format!("{session}.lock")),
        )
        .expect("open the session's lock file");
    lock.try_lock().expect("nobody holds the session yet");
    let server = cluster.serve("alpha");
    let path = format!("/v1/sessions/{session}");

    let titled = server
        .request("alpha", reqwest::Method::PATCH, &path)
        .json(&serde_json::json!({"title": "Renamed while held"}))
        .send()
        .expect("send");
    assert_eq!(
        titled.status(),
        200,
        "{}",
        titled.text().unwrap_or_default()
    );
    let record: serde_json::Value = titled.json().expect("parse");
    assert_eq!(record["title"], "Renamed while held", "{record}");

    let leveled = server
        .request("alpha", reqwest::Method::PATCH, &path)
        .json(&serde_json::json!({"permission": "read"}))
        .send()
        .expect("send");
    assert_eq!(leveled.status(), 409);
    let problem: serde_json::Value = leveled.json().expect("parse");
    assert_eq!(problem["type"], "https://meka.bot/errors/session-locked");

    let turns: serde_json::Value = server
        .request("alpha", reqwest::Method::GET, &format!("{path}/turns"))
        .send()
        .expect("send")
        .json()
        .expect("parse");
    let turn = turns["turns"][0]["id"]
        .as_str()
        .expect("the session's turn");
    let before = cluster.message_roles();
    let rewound = server
        .request("alpha", reqwest::Method::POST, &format!("{path}/rewind"))
        .json(&serde_json::json!({ "turn_id": turn }))
        .send()
        .expect("send");
    assert_eq!(rewound.status(), 409);
    let problem: serde_json::Value = rewound.json().expect("parse");
    assert_eq!(problem["type"], "https://meka.bot/errors/session-locked");
    assert_eq!(
        cluster.message_roles(),
        before,
        "the conversation is as the holder left it"
    );

    let exported = server
        .request("alpha", reqwest::Method::GET, &format!("{path}/export"))
        .send()
        .expect("send");
    assert_eq!(exported.status(), 409);
    let problem: serde_json::Value = exported.json().expect("parse");
    assert_eq!(problem["type"], "https://meka.bot/errors/session-locked");
    drop(lock);
}

/// A session whose recorded directory has gone is served again after a restart in the directory
/// its row records, not in the server's own, and a turn on it runs.
#[test]
fn a_session_whose_directory_is_gone_is_served_there_after_a_restart() {
    let cluster = Cluster::new("");
    cluster.script(one_reply("still here"));
    let project = cluster.path("project");
    std::fs::create_dir_all(&project).expect("the session's directory");

    let mut alpha = cluster.serve("alpha");
    let created = alpha
        .request("alpha", reqwest::Method::POST, "/v1/sessions")
        .json(&serde_json::json!({ "working_directory": project }))
        .send()
        .expect("send");
    assert_eq!(
        created.status(),
        201,
        "{}",
        created.text().unwrap_or_default()
    );
    let created: serde_json::Value = created.json().expect("parse");
    let session = created["id"].as_str().expect("id").to_string();
    let recorded = created["working_directory"].clone();
    assert!(recorded.is_string(), "{created}");
    alpha.stop();
    std::fs::remove_dir_all(&project).expect("remove the session's directory");

    let beta = cluster.serve("beta");
    let path = format!("/v1/sessions/{session}");
    let record = |server: &ServeProcess| -> serde_json::Value {
        server
            .request("beta", reqwest::Method::GET, &path)
            .send()
            .expect("send")
            .json()
            .expect("parse")
    };
    assert_eq!(
        record(&beta)["working_directory"],
        recorded,
        "the row still names the directory that is gone"
    );
    let turn = beta
        .request("beta", reqwest::Method::POST, &format!("{path}/turns"))
        .json(&serde_json::json!({"message": "are you there?"}))
        .send()
        .expect("send");
    assert_eq!(turn.status(), 200, "{}", turn.text().unwrap_or_default());
    let served = record(&beta);
    assert!(
        served.get("requests_pending").is_some(),
        "the session is open on this server: {served}"
    );
    assert_eq!(
        served["working_directory"], recorded,
        "it was opened in the directory its row records: {served}"
    );
}
