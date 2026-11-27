//! What the screen and the one-shot host share: the interrupt relay behind Ctrl+C and the turn
//! wrappers that race a turn against an interrupt, and, for a host on the runtime, where it hears
//! Ctrl+C and a signal, what it asks of the runtime on each, and how it leaves.

use super::*;

/// The process's Ctrl+C handling: one long-lived listener, not one per turn.
///
/// tokio installs its SIGINT handler on first use and never removes it, so a per-turn listener that
/// is aborted when the turn ends leaves that handler in place with nothing awaiting it. Every later
/// press is then captured and dropped, and a turn whose tool ignores cancellation -- a stuck child,
/// an MCP call that never returns -- became unkillable from its own terminal. A task that never
/// stops awaiting cannot drop one.
///
/// Escalation counts per *turn*, not per process: publishing a turn's token resets the count, so
/// the second press of the fifth turn means what the second press of the first one did, and a
/// press between turns starts a ladder of its own; see [`InterruptRelay::count_press`].
///
/// Nothing here competes with the screen. Its raw mode delivers Ctrl+C as a key the screen
/// answers itself, and the terminal generates no SIGINT, so while the screen is up this listener
/// only ever sees a signal sent from outside; in a one-shot run it is the whole of Ctrl+C.
pub(crate) struct InterruptRelay {
    pub(crate) presses: std::sync::atomic::AtomicUsize,
    /// Whether the ladder being climbed found a turn on its first press. A ladder a turn started
    /// ends with the turn: the next press between turns starts a new one instead of being that
    /// turn's second press.
    pub(crate) ladder_had_turn: std::sync::atomic::AtomicBool,
    /// Woken on every press, for the one caller that waits outside a turn.
    ///
    /// A second `tokio::signal::ctrl_c()` elsewhere in the process would be a second *handler*:
    /// tokio delivers each press to every awaiter, so one keystroke ran the escalation ladder here
    /// and printed an unrelated message there, racing each other's output and the outcome
    /// collection between them. Waiters listen to this instead, so the ladder stays the only
    /// reader of the signal.
    pub(crate) pressed: tokio::sync::Notify,
    /// Set when a hangup or a termination arrives, or the screen finds its terminal gone, ahead of
    /// the turn being stopped, and when a SIGINT is the ladder's last press. The host leaves only
    /// once the stopped background tasks have had their moment, and the screen's host lets no turn
    /// run in between: it refuses what arrives after, and a turn admitted before is canceled as it
    /// opens.
    told_to_leave: std::sync::atomic::AtomicBool,
}
pub(crate) static INTERRUPT_RELAY: std::sync::LazyLock<InterruptRelay> =
    std::sync::LazyLock::new(|| InterruptRelay {
        presses: std::sync::atomic::AtomicUsize::new(0),
        ladder_had_turn: std::sync::atomic::AtomicBool::new(false),
        pressed: tokio::sync::Notify::new(),
        told_to_leave: std::sync::atomic::AtomicBool::new(false),
    });
impl InterruptRelay {
    /// Whether a hangup or a termination has arrived, the screen has found its terminal gone, or a
    /// SIGINT has been the ladder's last press.
    pub(crate) fn is_told_to_leave(&self) -> bool {
        self.told_to_leave.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Mark the process as leaving, as a hangup does, for the screen that finds its terminal gone
    /// with no signal to say so.
    pub(crate) fn tell_to_leave(&self) {
        self.told_to_leave
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Fire the live turn's token, if any, and count the press on the ladder.
    ///
    /// A ladder climbed during a turn ends with the turn. Carrying its count into the wait after
    /// made a Ctrl+C at `/usage` or a stuck `/mcp reconnect` the second press of a turn already
    /// over, stopping every background task with nothing on screen having asked. Presses between
    /// turns still climb a ladder of their own, so a hung wait can be left the same way as a hung
    /// turn: nothing, then the background tasks, then the process.
    pub(crate) fn count_press(&self, cancel: &crate::host::CancelCell) -> usize {
        use std::sync::atomic::Ordering::SeqCst;
        let found_turn = cancel.cancel(meka_base::turn::CancelReason::Client);
        if !found_turn && self.ladder_had_turn.swap(false, SeqCst) {
            self.presses.store(0, SeqCst);
        }
        if found_turn {
            self.ladder_had_turn.store(true, SeqCst);
        }
        self.presses.fetch_add(1, SeqCst) + 1
    }

    fn reset(&self) {
        self.presses.store(0, std::sync::atomic::Ordering::SeqCst);
        self.ladder_had_turn
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }
}
/// Grace given to background tasks on the press that leaves. Long enough for a child to die and its
/// row to be written, short enough that a user who has pressed Ctrl+C three times is not made to
/// wait: `exit` on the spot orphans the process group and leaves the row reading `running`.
pub(crate) const INTERRUPT_DRAIN_GRACE: std::time::Duration = std::time::Duration::from_secs(2);
/// How long a one-shot run that a hangup or a termination told to leave has to go out through its
/// own exit path before it exits where it stands. It covers the turn's unwind (five seconds for the
/// stopped command's tree to die, its output to drain and the reply to be saved), then
/// [`BACKGROUND_EXIT_GRACE`] for the background tasks and [`meka_mcp::SHUTDOWN_BUDGET`] for the
/// MCP servers, which bound their own parts of the way out.
pub(crate) const SIGNALED_EXIT_BOUND: std::time::Duration = std::time::Duration::from_secs(5)
    .saturating_add(BACKGROUND_EXIT_GRACE)
    .saturating_add(meka_mcp::SHUTDOWN_BUDGET);
/// What the nth Ctrl+C means.
///
/// Split from the handler because the handler cannot be tested: it is a `tokio::spawn` around
/// `tokio::signal::ctrl_c()` whose last arm calls `std::process::exit`, so driving it needs real
/// signals and survives none of them. The escalation itself is a decision about a number, and every
/// mutation of it -- deleting the second arm, or moving its boundary -- is a real behavior change:
/// dropping [`Escalation::CancelBackgroundTasks`] makes the second press exit the process, which is
/// the data-loss shape the three-press ladder exists to avoid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Escalation {
    /// The shell's contract: the first SIGINT reaches the foreground job only. Background work
    /// survives, because losing a twenty-minute build to a Ctrl+C aimed at the answer on screen is
    /// unrecoverable and is not what the keystroke meant.
    CancelTurn,
    CancelBackgroundTasks,
    /// Leave -- but let what was already canceled finish unwinding first.
    Leave,
}
pub(crate) fn escalation_for(press: usize) -> Escalation {
    match press {
        1 => Escalation::CancelTurn,
        2 => Escalation::CancelBackgroundTasks,
        _ => Escalation::Leave,
    }
}
/// What to tell the user about the tasks a second Ctrl+C stopped, or `None` when it stopped none.
///
/// `None` rather than an empty string, because the difference is whether anything is said at all:
/// announcing "Stopping 0 background tasks" would be false.
pub(crate) fn background_cancellation_notice(signaled: usize) -> Option<String> {
    (signaled > 0).then(|| {
        format!(
            "Stopping {} background task{}",
            signaled,
            if signaled == 1 { "" } else { "s" }
        )
    })
}
/// Wait to be told to leave with no ladder: a hangup or a termination on Unix, and on Windows what
/// `crate::host::wait_for_console_end` waits for. Never resolves where the listeners cannot be
/// installed, which the log says.
pub(crate) async fn wait_for_hangup_or_termination() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let (Ok(mut hangup), Ok(mut terminate)) = (
            signal(SignalKind::hangup()),
            signal(SignalKind::terminate()),
        ) else {
            tracing::warn!("failed to listen for SIGHUP and SIGTERM");
            return std::future::pending().await;
        };
        tokio::select! {
            _ = hangup.recv() => {}
            _ = terminate.recv() => {}
        }
    }
    #[cfg(windows)]
    {
        let event = crate::host::wait_for_console_end().await;
        tracing::info!("{event} received, leaving");
    }
}

/// Start the process's single SIGINT listener, and with it the listener for a hangup or a
/// termination, which is [`wait_for_hangup_or_termination`]'s. Idempotent; every turn path calls
/// it, and only the first call spawns. `announce` says what a press did where the host shows such
/// things, and `leave` is how the host leaves on the ladder's last press, once the canceled work
/// has had its moment: the one-shot exits on the spot, while the screen has a terminal to give back
/// first and goes through its own exit. `leave_on_signal` is how the host leaves on a hangup or a
/// termination, once the turn and the background tasks have been stopped: the screen as on the last
/// press, the one-shot through its run's own exit path, which waits for the stopped turn to be
/// saved.
///
/// `tasks` names the background tasks a stop reaches, asked at each stop since the session a screen
/// shows can change under the listeners; `store` is where the stop is recorded.
pub(crate) fn install_interrupt_handler(
    cancel: crate::host::CancelCell,
    store: Store,
    tasks: impl Fn() -> meka_tools::background::BackgroundTasks + Send + Sync + 'static,
    announce: impl Fn(&str) + Send + Sync + 'static,
    leave: impl Fn() + Send + Sync + 'static,
    leave_on_signal: impl Fn() + Send + Sync + 'static,
) {
    static INSTALLED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    if INSTALLED.set(()).is_err() {
        return;
    }
    let tasks = Arc::new(tasks);

    // A hangup or a termination has no ladder: the terminal is going or gone, so the turn is
    // stopped, and the background tasks with it, whose process groups would otherwise outlive the
    // exit untracked; then the host leaves through its own exit path, which lets the stopped turn
    // unwind, kills a `!command` still running and gives the terminal back where there is one.
    tokio::spawn({
        let cancel = cancel.clone();
        let tasks = Arc::clone(&tasks);
        let store = store.clone();
        async move {
            wait_for_hangup_or_termination().await;
            INTERRUPT_RELAY
                .told_to_leave
                .store(true, std::sync::atomic::Ordering::SeqCst);
            cancel.cancel(meka_base::turn::CancelReason::ServerShutdown);
            let tasks = tasks();
            // The process is going away under them, which is what `interrupted` says.
            tasks
                .stop_all(
                    &store.background_store(),
                    meka_base::task::TaskStatus::Interrupted,
                )
                .await;
            if tokio::time::timeout(INTERRUPT_DRAIN_GRACE, tasks.wait_all())
                .await
                .is_err()
            {
                tracing::warn!(
                    "background tasks did not unwind within {INTERRUPT_DRAIN_GRACE:?} of the signal"
                );
            }
            leave_on_signal();
        }
    });
    tokio::spawn(async move {
        loop {
            if tokio::signal::ctrl_c().await.is_err() {
                return;
            }
            INTERRUPT_RELAY.pressed.notify_waiters();
            let press = INTERRUPT_RELAY.count_press(&cancel);

            match escalation_for(press) {
                // `count_press` has already fired the turn's token, when there was one.
                Escalation::CancelTurn => {}
                Escalation::CancelBackgroundTasks => {
                    let signaled = tasks()
                        .stop_all(
                            &store.background_store(),
                            meka_base::task::TaskStatus::Canceled,
                        )
                        .await;
                    if let Some(notice) = background_cancellation_notice(signaled) {
                        announce(&notice);
                    }
                }
                Escalation::Leave => {
                    INTERRUPT_RELAY
                        .told_to_leave
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                    announce("Interrupted");
                    if tokio::time::timeout(INTERRUPT_DRAIN_GRACE, tasks().wait_all())
                        .await
                        .is_err()
                    {
                        tracing::warn!(
                            "background tasks did not unwind within {INTERRUPT_DRAIN_GRACE:?}; exiting anyway"
                        );
                    }
                    leave();
                }
            }
        }
    });
}
/// Publish a turn's token where Ctrl+C reaches it, and start the escalation count over: the
/// first press of a new turn cancels that turn, whatever happened during the last one.
///
/// `admission` is the caller's, sampled where the turn was decided on rather than here: a press
/// between the two would otherwise bump an epoch nothing had read yet, and the turn would run as
/// if it had not happened.
fn publish_for_interrupts(
    cancel: &crate::host::CancelCell,
    admission: crate::host::Admission,
    cancellation: meka_agent::TurnCancellation,
) -> crate::host::Published {
    let published = cancel.publish(cancellation, admission);
    reset_interrupt_escalation();
    published
}

/// Start the Ctrl+C escalation count over: the first press of a new turn cancels that turn,
/// whatever happened during the last one. The scheduler driver's turns publish through the resident
/// session's cell rather than [`publish_for_interrupts`], so they reset it here.
pub(crate) fn reset_interrupt_escalation() {
    INTERRUPT_RELAY.reset();
}

/// Run a `/compact` with Ctrl+C wired to a fresh cancellation token.
///
/// A compaction runs no `run_turn`, but it makes provider calls and can block on an approval
/// prompt, so it needs a signal source for the reason [`run_turn_interruptible`] gives: a bare
/// token silently swallows Ctrl+C.
pub(crate) async fn compact_interruptible(
    cancel: &crate::host::CancelCell,
    admission: crate::host::Admission,
    agent: &Agent,
    session_id: &mut Option<uuid::Uuid>,
    messages: &mut meka_base::conversation::Conversation,
    request: meka_tools::session::CompactRequest,
) -> meka_base::error::Result<meka_base::conversation::CompactionRecord> {
    let cancellation = meka_agent::TurnCancellation::new();
    let _published = publish_for_interrupts(cancel, admission, cancellation.clone());
    let outcome = agent
        .compact_session_under(messages, request, &cancellation, uuid::Uuid::new_v4())
        .await;
    *session_id = agent.session_id();
    outcome
}
/// Run one agent turn with Ctrl+C wired to a fresh cancellation token. Hands the token to
/// [`InterruptRelay`] for the turn's duration, so a SIGINT during the turn cancels it and every
/// tool and sub-agent it spawned. Every `run_turn` callsite on the screen / CLI path must go
/// through here; a bare `CancellationToken` with no signal source silently swallows Ctrl+C.
pub(crate) async fn run_turn_interruptible(
    shared: &crate::host::SharedDeps,
    cancel: &crate::host::CancelCell,
    admission: crate::host::Admission,
    agent: &Agent,
    session_id: &mut Option<uuid::Uuid>,
    messages: &mut meka_base::conversation::Conversation,
    input: meka_agent::TurnInput,
) -> meka_base::error::Result<meka_agent::TurnOutcome> {
    // The row is the carrier, as on every server's turn doors: a rename another process made
    // moves the row, and the turn runs on what the row names now rather than on what this
    // process last read.
    if let Some(id) = *session_id
        && let Err(error) = crate::host::apply_recorded_bindings(shared, agent, id).await
    {
        return Err(match error.downcast::<meka_base::error::MekaError>() {
            Ok(error) => error,
            Err(error) => meka_base::error::MekaError::Internal(format!("{error:#}")),
        });
    }
    let cancellation = meka_agent::TurnCancellation::new();
    let _published = publish_for_interrupts(cancel, admission, cancellation.clone());
    // The screen does not surface a stop reason; `--oneshot --format json` reports it.
    let outcome = agent.run_turn(messages, input, cancellation).await;
    // The screen keeps its own copy for its loop; the agent's cell is the authority, and a first
    // turn has just filled it.
    *session_id = agent.session_id();
    outcome
}
/// How long leaving the screen waits for its canceled background tasks to unwind.
///
/// Long enough for the work a canceled task actually has left -- signal its process group, write
/// one row -- and short enough that a task ignoring its token cannot hold the terminal. Whatever
/// overruns it is swept to `interrupted` when the session is next opened.
pub(crate) const BACKGROUND_EXIT_GRACE: std::time::Duration = std::time::Duration::from_secs(5);
/// Move a lock into the slot the agent and its host share, replacing whatever was there.
///
/// The replacement is what `/fork` depends on: the new lock is already held by the time this is
/// called, and the old guard is dropped only once the new one is in place, so the session is never
/// momentarily unheld. Passing `None` releases outright, which is how the screen lets go on the way
/// out.
///
/// A poisoned mutex is recovered from rather than propagated. The slot holds one value and every
/// writer replaces it whole, so a panic cannot have left it half-updated -- and refusing to release
/// a lock because some unrelated thread panicked would be the worse failure.
pub(crate) fn hold_session_lock(
    slot: &meka_store::SessionLockSlot,
    lock: Option<meka_base::fs::FileLock>,
) {
    *meka_base::sync::lock(slot) = lock;
}

// On the runtime: what both hosts hear from outside, and how they leave.

/// What reaches a host from outside.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Interruption {
    /// Ctrl+C.
    Press,
    /// A hangup or a termination, or on Windows the console going.
    Signal,
}

/// Where a host hears Ctrl+C, a hangup and a termination: the process's own signals once it
/// listens, or a test's channel, which is how a host's answer to each is driven in process.
pub(crate) struct Interruptions {
    /// None until the process's signals are listened for.
    heard: Option<tokio::sync::mpsc::UnboundedReceiver<Interruption>>,
}

impl Interruptions {
    /// The process's own, listened for once [`Self::listen`] is called: until then Ctrl+C does to
    /// the host what it does to any process.
    pub(crate) fn of_the_process() -> Self {
        Self { heard: None }
    }

    /// A source a test sends to, which needs no listening.
    #[cfg(test)]
    pub(crate) fn for_test() -> (tokio::sync::mpsc::UnboundedSender<Interruption>, Self) {
        let (sender, heard) = tokio::sync::mpsc::unbounded_channel();
        (sender, Self { heard: Some(heard) })
    }

    /// Listen for the process's signals. One listener each for the rest of the process, which the
    /// host reads to its last step, the runtime's shutdown included: tokio's handler stays
    /// installed once a press is awaited, so a press nothing read would be lost.
    pub(crate) fn listen(&mut self) {
        if self.heard.is_some() {
            return;
        }
        let (sender, heard) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn({
            let sender = sender.clone();
            async move {
                while tokio::signal::ctrl_c().await.is_ok() {
                    if sender.send(Interruption::Press).is_err() {
                        return;
                    }
                }
                tracing::warn!("failed to listen for Ctrl+C");
            }
        });
        tokio::spawn(async move {
            wait_for_hangup_or_termination().await;
            if sender.send(Interruption::Signal).is_err() {
                tracing::debug!("a hangup or a termination arrived after the host had left");
            }
        });
        self.heard = Some(heard);
    }

    /// The next interruption; never, before listening, or once nothing can send one.
    pub(crate) async fn next(&mut self) -> Interruption {
        match &mut self.heard {
            Some(heard) => match heard.recv().await {
                Some(interruption) => interruption,
                None => std::future::pending().await,
            },
            None => std::future::pending().await,
        }
    }
}

/// The ladder of Ctrl+C: what the nth press means, counted per turn. The count starts over at each
/// turn's start, and a ladder a turn started ends with the turn: the next press that finds none
/// starts a new one instead of being its next rung.
#[derive(Default)]
pub(crate) struct Ladder {
    presses: usize,
    had_turn: bool,
    /// The turn the count is on.
    turn: Option<uuid::Uuid>,
}

impl Ladder {
    /// The turn `turn` started: a press from now on counts from its first rung.
    pub(crate) fn started(&mut self, turn: uuid::Uuid) {
        if self.turn != Some(turn) {
            *self = Self {
                turn: Some(turn),
                ..Self::default()
            };
        }
    }

    /// Count a press whose stop found `found` running, or none.
    pub(crate) fn press(&mut self, found: Option<uuid::Uuid>) -> Escalation {
        match found {
            Some(turn) => {
                self.started(turn);
                self.had_turn = true;
            }
            None if std::mem::take(&mut self.had_turn) => self.presses = 0,
            None => {}
        }
        self.presses += 1;
        escalation_for(self.presses)
    }
}

/// What a press or a signal asked of the runtime, and what it answered.
pub(crate) enum Heard {
    /// A hangup or a termination: the turn running, if any, was asked to stop as the server's.
    Signal,
    /// Ctrl+C: the turn its stop found running, if any, and the rung that answer climbed to.
    Press {
        found: Option<uuid::Uuid>,
        rung: Rung,
    },
}

/// The rung a press climbed to.
pub(crate) enum Rung {
    /// The first: the turn found, if any, was asked to stop.
    Turn,
    /// The second: every background task was asked to stop too; how many were, or why they were
    /// not.
    Tasks(meka_base::error::Result<usize>),
    /// Past the ladder: the host leaves.
    Leave,
}

/// What a press or a signal asks of the runtime, the same for every host on it: a signal stops the
/// turn as the server's; a press stops it as the person's and climbs `ladder` on the turn the stop
/// found, which is the session's answer and not what the host last saw, and on the second rung
/// stops every background task. What each host says of it, and how it leaves, is its own.
pub(crate) async fn hear(
    runtime: &crate::runtime::process::Runtime,
    session: &crate::runtime::handle::SessionHandle,
    ladder: &mut Ladder,
    heard: Interruption,
) -> Heard {
    match heard {
        Interruption::Signal => {
            stop(session, meka_base::turn::CancelReason::ServerShutdown).await;
            Heard::Signal
        }
        Interruption::Press => {
            let found = stop(session, meka_base::turn::CancelReason::Client).await;
            let rung = match ladder.press(found) {
                Escalation::CancelTurn => Rung::Turn,
                Escalation::CancelBackgroundTasks => {
                    Rung::Tasks(runtime.stop_every_background_task().await)
                }
                Escalation::Leave => Rung::Leave,
            };
            Heard::Press { found, rung }
        }
    }
}

/// Stop the turn `session` runs, if any: the turn that ran.
pub(crate) async fn stop(
    session: &crate::runtime::handle::SessionHandle,
    reason: meka_base::turn::CancelReason,
) -> Option<uuid::Uuid> {
    stopped(session.stop(None, reason).await)
}

/// The turn a stop's answer found running, if any.
pub(crate) fn stopped(
    answer: meka_base::error::Result<crate::runtime::handle::Stopped>,
) -> Option<uuid::Uuid> {
    match answer {
        Ok(stopped) => stopped.turn,
        Err(error) => {
            tracing::debug!("the stop found no session to ask: {error}");
            None
        }
    }
}

/// What a run asks of the session it opens, `-r` and `-c` aside, read off the configuration before
/// the runtime takes it: what `--permission`, `--profile`, `--project` and the directories this run
/// adds ask of it, and what a new session starts at.
#[derive(Clone)]
pub(crate) struct Opening {
    level: Option<meka_base::permission::Permission>,
    profile: Option<String>,
    project: Option<String>,
    roots: Vec<std::path::PathBuf>,
    readable_roots: Vec<std::path::PathBuf>,
    permission: meka_base::permission::Permission,
    approvals: bool,
}

impl Opening {
    /// What `config` asks of the session a run opens.
    pub(crate) fn new(config: &ResolvedConfig) -> Self {
        let request = &config.request;
        Self {
            level: request.requested_permission,
            profile: request.requested_profile.clone(),
            project: request.requested_project.clone(),
            roots: request.additional_workspace_directories.clone(),
            readable_roots: request.additional_readable_directories.clone(),
            permission: config.permission,
            approvals: config.approvals,
        }
    }

    /// What every opening of a stored session asks, `-r`'s flags aside: this run's roots, its
    /// prompts this run's to answer, and `launch_directory` for a row whose directory is gone.
    pub(crate) fn options(
        &self,
        launch_directory: &std::path::Path,
    ) -> crate::runtime::process::OpenOptions {
        crate::runtime::process::OpenOptions {
            fallback_directory: Some(launch_directory.to_path_buf()),
            roots: Some(self.roots.clone()),
            readable_roots: Some(self.readable_roots.clone()),
            answers: Some(crate::runtime::prompt::ClientAnswers::default()),
            ..crate::runtime::process::OpenOptions::default()
        }
    }

    /// Open the session `resume` names, or the last one `-c` continues, or create one in
    /// `launch_directory` whose row its first turn writes, as a pick does until it is made:
    /// answers its handle, and the id of a session resumed.
    pub(crate) async fn open(
        &self,
        runtime: &crate::runtime::process::Runtime,
        resume: Option<&meka_base::config::SessionResume>,
        launch_directory: std::path::PathBuf,
    ) -> anyhow::Result<(crate::runtime::handle::SessionHandle, Option<uuid::Uuid>)> {
        use meka_base::config::SessionResume;
        let project = self.project.as_deref();
        if project == Some("") {
            anyhow::bail!("`--project` needs a project name; leave it out for a session on none");
        }
        // `-r` names the session and `--project` moves it; with `-c` the project chose it.
        let resumed = match resume {
            Some(SessionResume::Id(prefix)) => Some((runtime.resolve(prefix).await?, true)),
            Some(SessionResume::Last) => runtime
                .catalog()
                .latest(project)
                .await?
                .map(|id| (id, false)),
            Some(SessionResume::Pick) | None => None,
        };
        let session = match resumed {
            Some((id, named)) => runtime.session_with(id, crate::runtime::process::OpenOptions {
                level: self.level,
                profile: self.profile.clone(),
                project: self.project.clone().filter(|_| named),
                ..self.options(&launch_directory)
            }),
            None => {
                runtime
                    .create(crate::runtime::process::NewSession {
                        level: self.permission,
                        approvals: self.approvals,
                        profile: self.profile.clone(),
                        project: self.project.clone(),
                        directory: launch_directory,
                        roots: self.roots.clone(),
                        run_roots: Vec::new(),
                        readable_roots: self.readable_roots.clone(),
                        answers: crate::runtime::prompt::ClientAnswers::default(),
                        write_row: crate::runtime::process::WriteRow::AtFirstTurn,
                        token_id: None,
                    })
                    .await?
            }
        };
        Ok((session, resumed.map(|(id, _)| id)))
    }
}

/// How a host leaves: what the process answers with, and whether the runtime is shut down first.
pub(crate) struct Leaving {
    pub(crate) result: anyhow::Result<()>,
    /// The ladder's last press, or a bound overrun: the process leaves where it stands.
    pub(crate) now: bool,
}

impl Leaving {
    /// An interrupted host that leaves where it stands.
    pub(crate) fn now() -> Self {
        Self {
            result: Err(meka_base::error::MekaError::Interrupted.into()),
            now: true,
        }
    }
}

/// What a host logs as it leaves where it stands, its way out not ended within `bound` of what set
/// the bound (`the signal`, `the last press`): one wording for every host.
pub(crate) fn not_left_within(bound: std::time::Duration, set_by: &str) -> String {
    format!(
        "the run did not leave within {bound} of {set_by}; exiting",
        bound = meka_base::text::format_duration_words(bound)
    )
}

/// Until `deadline`; never, without one.
pub(crate) async fn until(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests;
