//! `meka acp` on the runtime, until step 4.5e makes it the host while `MEKA_ACP_ON_RUNTIME`
//! chooses it: one [`Runtime`] for the process, the editor's requests sent to it as commands
//! ([`requests`]), each session the editor has open read by a task of its own ([`sessions`]), what
//! an editor is told of a session drawn from the runtime's events and stored rows ([`updates`]),
//! and the prompts and file calls relayed to it ([`asks`]), over the connection a session's updates
//! leave on, which one latch says is gone for every session.

pub(super) mod asks;
pub(super) mod requests;
pub(super) mod sessions;
pub(super) mod updates;

use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use agent_client_protocol::{
    Client,
    v1::{
        ConnectionTo,
        schema::{
            ConfigOptionUpdate, SessionConfigOption, SessionId, SessionModeState,
            SessionNotification, SessionUpdate,
        },
    },
};
use meka_base::{config::ResolvedConfig, permission::SharedPermission, turn::CancelReason};
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};
use uuid::Uuid;

use self::updates::{HostStop, Updates};
use crate::runtime::{
    doors::Levels,
    event::SessionSettings,
    handle::{Pending, SessionHandle, Stopped},
    process::{Opened, Runtime, RuntimeSettings, RuntimeSetup, Serves},
};

/// How long a session the editor leaves alone stays resident: a day is long past the point where
/// an editor still means to use it, and its next request opens it again.
const IDLE_RELEASE: Duration = Duration::from_secs(24 * 60 * 60);
/// How long the way out waits for a turn to reach its end, and a held turn runs on with nobody
/// attached: long enough for a turn to record what it said, short enough that an editor closing
/// its pipe is not kept waiting.
const GRACE: Duration = Duration::from_secs(2);
/// How long an inbox item is tried again for after a turn on it failed, from its enqueue.
const INBOX_RETRY_CEILING: Duration = Duration::from_secs(60 * 60);

/// What the host reads of the configuration before the runtime takes it.
pub(crate) struct Serving {
    /// The process default profile's `vision`, which `initialize` advertises.
    vision: bool,
    /// Whether an upstream's own words reach the editor.
    relay_provider_errors: bool,
    /// `[acp].client_filesystem`: whether the file tools may use the editor's buffers.
    client_filesystem: bool,
    /// `--additional-workspace-directory`: what every session of this run reaches beside the roots
    /// the editor names, which no row records.
    run_roots: Vec<PathBuf>,
    /// `--additional-readable-directory`.
    readable_roots: Vec<PathBuf>,
}

/// What `meka acp` opens its runtime with, and what it serves by: it opens turns for the sessions
/// the editor holds, lets one go a day after its last activity, and gives a turn at the way out
/// the grace today's host gave it.
pub(crate) fn setup(config: ResolvedConfig) -> (RuntimeSetup, Serving) {
    let serving = Serving {
        vision: config.vision,
        relay_provider_errors: crate::host::relay_provider_errors(config.serve.as_ref()),
        client_filesystem: config.acp.client_filesystem,
        run_roots: config.request.additional_workspace_directories.clone(),
        readable_roots: config.request.additional_readable_directories.clone(),
    };
    let setup = RuntimeSetup {
        config,
        clock: meka_base::clock::Clock::system(),
        serves: Serves::Held,
        settings: RuntimeSettings {
            idle_release: Some(IDLE_RELEASE),
            delete_when_idle: false,
            max_concurrent_turns: None,
            inbox_retry_ceiling: INBOX_RETRY_CEILING,
            reattach_grace: GRACE,
            shutdown_grace: GRACE,
            replay_events: 0,
            default_directory: None,
        },
        serving: None,
        item_error_text: None,
        item_reason_text: None,
        one_shot: false,
        mcp_without_servers: false,
        #[cfg(test)]
        providers: None,
        #[cfg(test)]
        tools: Vec::new(),
    };
    (setup, serving)
}

/// Serve the editor on stdio from `opened`'s runtime until it disconnects or a termination signal
/// arrives, and shut the runtime down: the whole way to the process's exit. A prompt in flight as
/// the process leaves is answered `cancelled` to an editor still connected.
pub(crate) async fn run(opened: Opened, serving: Serving) -> anyhow::Result<()> {
    let Opened {
        runtime, warnings, ..
    } = opened;
    for warning in &warnings {
        tracing::warn!("{warning}");
    }
    let leaving = sessions::Leaving::new(runtime.clone());
    let served = serve_on_stdio(runtime, serving, &leaving).await;
    leaving.leave().await;
    served
}

/// [`run`] up to the runtime's shutdown, which [`run`] awaits on every way out.
async fn serve_on_stdio(
    runtime: Runtime,
    serving: Serving,
    leaving: &Arc<sessions::Leaving>,
) -> anyhow::Result<()> {
    // A host that creates sessions on the operator's behalf needs a profile to create them on,
    // and is refused up front rather than at the first `session/new`.
    runtime.installation().profiles().default_profile.clone()?;
    // The long-lived hosts sweep at once: neither resumes one particular session at startup.
    runtime.sweep_expired().await?;
    let host = sessions::Host::new(runtime, serving);
    // The connection does not resolve on idle EOF by itself, so the incoming side says when it
    // ends.
    let stdin_eof = tokio_util::sync::CancellationToken::new();
    let transport = agent_client_protocol::ByteStreams::new(
        tokio::io::stdout().compat_write(),
        super::session::EofSignalingRead {
            inner: tokio::io::stdin().compat(),
            eof: stdin_eof.clone(),
        },
    );
    requests::serve(Arc::clone(&host), transport, {
        let leaving = Arc::clone(leaving);
        async move |_connection: ConnectionTo<Client>| {
            tokio::select! {
                () = stdin_eof.cancelled() => {
                    tracing::info!("ACP client disconnected (stdin EOF); shutting down");
                }
                () = crate::host::wait_for_shutdown_signal() => {
                    tracing::info!("shutting down the ACP server");
                }
            }
            // Inside the connection, so what the shutdown stops is answered to an editor still
            // there.
            leaving.leave().await;
            host.readers_ended().await;
            Ok(())
        }
    })
    .await
    .map_err(|error| anyhow::anyhow!("ACP server error: {error}"))
}

/// Whether the editor's connection is gone. One for the process: one closed pipe is every
/// session's, so the signal carries no false positive.
#[derive(Debug, Clone, Default)]
pub(super) struct Latch(Arc<AtomicBool>);

impl Latch {
    /// Mark the connection gone. True for the call that found it up: that caller asks the runtime
    /// to stop every turn ([`Self::stop_every_turn`]).
    pub(super) fn trip(&self) -> bool {
        !self.0.swap(true, Ordering::SeqCst)
    }

    /// Whether the connection is gone.
    pub(super) fn is_tripped(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    /// What the first trip asks of the runtime: every turn stopped as abandoned, since nobody is
    /// left to show it to, rather than left to spend on a reply nobody reads. It goes around
    /// [`host_stop`] on purpose: it stops every session's turn at once, and the translators of
    /// sessions whose turn it stops are told nothing, which is no loss, since no editor is left
    /// to answer.
    pub(super) fn stop_every_turn(runtime: &Runtime) -> Pending<usize> {
        runtime.stop_every_turn(CancelReason::Abandoned)
    }

    /// What a turn seen starting once the connection is gone asks of its session: its stop, as
    /// abandoned, through [`host_stop`]. None while the connection is up.
    pub(super) fn stop_if_tripped(
        &self,
        updates: &mut Updates,
        session: &SessionHandle,
        turn: Uuid,
    ) -> Option<Pending<Stopped>> {
        self.is_tripped()
            // Never taken back: a turn that starts once the connection is gone is always stopped.
            .then(|| host_stop(updates, session, Some(turn), CancelReason::Abandoned).1)
    }
}

/// Stop the turn of `session` named `turn`, or the one running, for `reason`, as the host's own
/// stop: the translator is told first, under the stop's own mark, answered beside the stop, so a
/// turn that fails after it still answers `cancelled`, a stop that found nothing takes back its own
/// mark alone, and a named turn that has ended marks nothing. The door for each stop the host makes
/// of one session: the editor's `session/cancel`, an approval it answers `cancelled`, a close, and
/// a turn that starts once the connection is gone; the latch's first trip alone goes around it
/// ([`Latch::stop_every_turn`]).
pub(super) fn host_stop(
    updates: &mut Updates,
    session: &SessionHandle,
    turn: Option<Uuid>,
    reason: CancelReason,
) -> (HostStop, Pending<Stopped>) {
    let stop = HostStop::new();
    updates.host_stopped(turn, stop);
    (stop, session.stop(turn, reason))
}

/// How a send went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Sent {
    /// It went out.
    Out,
    /// The connection was already known to be gone.
    Lost,
    /// This send found the connection gone: its caller asks the runtime to stop every turn.
    Tripped,
}

/// The connection one session's updates and requests go out on, with the process's latch.
#[derive(Clone)]
pub(super) struct Wire {
    pub(super) connection: ConnectionTo<Client>,
    pub(super) session_id: SessionId,
    pub(super) latch: Latch,
}

impl Wire {
    /// Send `update` for this session, tripping the latch when the connection refuses it.
    pub(super) fn send(&self, update: SessionUpdate) -> Sent {
        match self
            .connection
            .send_notification(SessionNotification::new(self.session_id.clone(), update))
        {
            Ok(()) => Sent::Out,
            Err(error) => {
                tracing::debug!("failed to send session/update: {error}");
                self.lost()
            }
        }
    }

    /// The connection was found gone: [`Sent::Tripped`] for the first to find it.
    pub(super) fn lost(&self) -> Sent {
        if self.latch.trip() {
            Sent::Tripped
        } else {
            Sent::Lost
        }
    }
}

/// The `config_option_update` a session with `settings` is told, among the levels `levels`
/// enables, the profiles `profiles` configures and the projects `projects` names, each read as it
/// is built: what the reader makes of [`updates::Said::Options`].
pub(super) fn options_update(
    settings: &SessionSettings,
    levels: &Levels,
    profiles: &meka_base::config::ProfileCatalog,
    projects: &[String],
) -> SessionUpdate {
    SessionUpdate::ConfigOptionUpdate(ConfigOptionUpdate::new(options(
        settings, levels, profiles, projects,
    )))
}

/// The `configOptions` a session with `settings` offers, as [`options_update`] tells them.
pub(super) fn options(
    settings: &SessionSettings,
    levels: &Levels,
    profiles: &meka_base::config::ProfileCatalog,
    projects: &[String],
) -> Vec<SessionConfigOption> {
    super::frontend::config_options(
        &permission_of(settings, levels),
        &profiles.profiles,
        &settings.profile,
        projects,
        settings.project.as_deref().unwrap_or_default(),
    )
}

/// The modes a session with `settings` is offered, among the levels `levels` enables.
pub(super) fn modes(settings: &SessionSettings, levels: &Levels) -> SessionModeState {
    super::frontend::build_mode_state(&permission_of(settings, levels))
}

/// A session's level and switch as the old host's pickers read them.
fn permission_of(settings: &SessionSettings, levels: &Levels) -> SharedPermission {
    SharedPermission::new(settings.level, levels.enabled).with_approvals(settings.approvals)
}

#[cfg(test)]
mod tests;
