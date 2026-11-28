//! What the screen and the one-shot host share: where each hears Ctrl+C and a signal, what it asks
//! of the runtime on each, and how it leaves.

use meka_base::config::ResolvedConfig;

/// Grace given to background tasks on the press that leaves. Long enough for a child to die and its
/// row to be written, short enough that a user who has pressed Ctrl+C three times is not made to
/// wait: `exit` on the spot orphans the process group and leaves the row reading `running`.
pub(crate) const INTERRUPT_DRAIN_GRACE: std::time::Duration = std::time::Duration::from_secs(2);
/// How long a one-shot run that a hangup or a termination told to leave has to go out through its
/// own exit path before it exits where it stands. It covers the turn's unwind (five seconds for the
/// stopped command's tree to die, its output to drain and the reply to be saved), then
/// [`BACKGROUND_EXIT_GRACE`] for the background tasks and
/// [`crate::runtime::process::SHUTDOWN_BUDGET`] for the MCP servers, which bound their own parts of
/// the way out.
pub(crate) const SIGNALED_EXIT_BOUND: std::time::Duration = std::time::Duration::from_secs(5)
    .saturating_add(BACKGROUND_EXIT_GRACE)
    .saturating_add(crate::runtime::process::SHUTDOWN_BUDGET);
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

/// How long leaving the screen waits for its canceled background tasks to unwind.
///
/// Long enough for the work a canceled task actually has left -- signal its process group, write
/// one row -- and short enough that a task ignoring its token cannot hold the terminal. Whatever
/// overruns it is swept to `interrupted` when the session is next opened.
pub(crate) const BACKGROUND_EXIT_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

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
