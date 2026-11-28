//! `meka acp`: the Agent Client Protocol on stdio, served on one [`Runtime`] for the process. The
//! editor's requests are sent to it as commands ([`requests`]), each session the editor has open is
//! read by a task of its own ([`sessions`]), what an editor is told of a session is drawn from the
//! runtime's events and stored rows ([`updates`]), and the prompts and file calls are relayed to it
//! ([`asks`]), over the connection a session's updates leave on, which one latch says is gone for
//! every session.
//!
//! The advertised capability surface, the delegation rules and the wire shapes are documented in
//! `docs/book/src/usage/acp.md`.
//!
//! **`shell_execute` is never delegated to the client's `terminal/*`**, whatever it advertises
//! and whatever the permission level. Meka owns the process so its Landlock / bwrap / sandbox-exec
//! / Low-Integrity jail, env scrub, cwd resolution and process-group kill keep applying; the
//! client's terminal offers no equivalent, so routing through it would run a command unsandboxed at
//! a level Meka treats as sandboxed.

// A test panics on failure by design, so the workspace's `[workspace.lints.clippy]` panic lints
// are relaxed for test builds alone.
#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::unreachable,
        clippy::indexing_slicing,
        clippy::match_wildcard_for_single_variants,
        clippy::significant_drop_tightening,
        clippy::redundant_clone,
        clippy::unused_async
    )
)]

mod approval;
mod asks;
mod cards;
mod client;
mod elicitation;
mod errors;
mod messages;
mod options;
mod params;
mod prompt;
mod requests;
mod sessions;
mod updates;

use std::{
    path::PathBuf,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

use agent_client_protocol::{
    Client,
    v1::{
        ConnectionTo,
        schema::{SessionId, SessionNotification, SessionUpdate},
    },
};
use futures::io::AsyncRead;
use meka_base::{config::ResolvedConfig, turn::CancelReason};
use meka_runtime::{
    handle::{Pending, SessionHandle, Stopped},
    process::{Opened, Runtime, RuntimeSettings, RuntimeSetup, Serves},
};
use tokio_util::{
    compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt},
    sync::CancellationToken,
};
use uuid::Uuid;

use self::updates::{HostStop, Updates};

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
pub struct Serving {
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
/// its [`GRACE`].
pub fn setup(config: ResolvedConfig) -> (RuntimeSetup, Serving) {
    let serving = Serving {
        vision: config.vision,
        relay_provider_errors: meka_host::relay_provider_errors(config.serve.as_ref()),
        client_filesystem: config.acp.client_filesystem,
        run_roots: config.request.additional_workspace_directories.clone(),
        readable_roots: config.request.additional_readable_directories.clone(),
    };
    let setup = RuntimeSetup::new(
        config,
        meka_base::clock::Clock::system(),
        Serves::Held,
        RuntimeSettings {
            idle_release: Some(IDLE_RELEASE),
            delete_when_idle: false,
            max_concurrent_turns: None,
            inbox_retry_ceiling: INBOX_RETRY_CEILING,
            reattach_grace: GRACE,
            shutdown_grace: GRACE,
            replay_events: 0,
            default_directory: None,
        },
    );
    (setup, serving)
}

/// Serve the editor on stdio from `opened`'s runtime until it disconnects or a termination signal
/// arrives, and shut the runtime down: the whole way to the process's exit. A prompt in flight as
/// the process leaves is answered `cancelled` to an editor still connected.
pub async fn run(opened: Opened, serving: Serving) -> anyhow::Result<()> {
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
        EofSignalingRead {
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
                () = meka_host::wait_for_shutdown_signal() => {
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
struct Latch(Arc<AtomicBool>);

impl Latch {
    /// Mark the connection gone. True for the call that found it up: that caller asks the runtime
    /// to stop every turn ([`Self::stop_every_turn`]).
    pub(crate) fn trip(&self) -> bool {
        !self.0.swap(true, Ordering::SeqCst)
    }

    /// Whether the connection is gone.
    pub(crate) fn is_tripped(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    /// What the first trip asks of the runtime: every turn stopped as abandoned, since nobody is
    /// left to show it to, rather than left to spend on a reply nobody reads. It goes around
    /// [`host_stop`] on purpose: it stops every session's turn at once, and the translators of
    /// sessions whose turn it stops are told nothing, which is no loss, since no editor is left
    /// to answer.
    pub(crate) fn stop_every_turn(runtime: &Runtime) -> Pending<usize> {
        runtime.stop_every_turn(CancelReason::Abandoned)
    }

    /// What a turn seen starting once the connection is gone asks of its session: its stop, as
    /// abandoned, through [`host_stop`]. None while the connection is up.
    pub(crate) fn stop_if_tripped(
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
fn host_stop(
    updates: &mut Updates,
    session: &SessionHandle,
    turn: Option<Uuid>,
    reason: CancelReason,
) -> (HostStop, Pending<Stopped>) {
    marked_stop(updates, session, turn, reason, HostStop::new())
}

/// [`host_stop`], under the mark `stop`, which says whether the editor's cancel made it.
fn marked_stop(
    updates: &mut Updates,
    session: &SessionHandle,
    turn: Option<Uuid>,
    reason: CancelReason,
    stop: HostStop,
) -> (HostStop, Pending<Stopped>) {
    updates.host_stopped(turn, stop);
    (stop, session.stop(turn, reason))
}

/// How a send went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sent {
    /// It went out.
    Out,
    /// The connection was already known to be gone.
    Lost,
    /// This send found the connection gone: its caller asks the runtime to stop every turn.
    Tripped,
}

/// The connection one session's updates and requests go out on, with the process's latch.
#[derive(Clone)]
struct Wire {
    pub(crate) connection: ConnectionTo<Client>,
    pub(crate) session_id: SessionId,
    pub(crate) latch: Latch,
}

impl Wire {
    /// Send `update` for this session, tripping the latch when the connection refuses it.
    pub(crate) fn send(&self, update: SessionUpdate) -> Sent {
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
    pub(crate) fn lost(&self) -> Sent {
        if self.latch.trip() {
            Sent::Tripped
        } else {
            Sent::Lost
        }
    }
}

/// `futures::io::AsyncRead` wrapper over the ACP stdin transport that fires `eof` (a
/// `CancellationToken`) when the underlying reader reports end-of-stream. The
/// `agent-client-protocol` connection future does not resolve on idle stdin EOF by itself (its
/// outgoing actor stays alive while we hold `ConnectionTo` handles), so we observe EOF here and let
/// [`serve_on_stdio`] use it to shut down. Without this, a `meka acp` whose client
/// disconnected lingers forever holding its session `flock`, and reopening that session later fails
/// with `SessionLocked`.
struct EofSignalingRead<R> {
    pub(crate) inner: R,
    pub(crate) eof: CancellationToken,
}
impl<R: AsyncRead + Unpin> AsyncRead for EofSignalingRead<R> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut [u8],
    ) -> Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        let result = Pin::new(&mut this.inner).poll_read(cx, buffer);
        // A zero-length read into a non-empty buffer is end-of-stream: the client closed stdio (or
        // the parent died, closing the pipe). Fire the shutdown token; `cancel()` is idempotent so
        // repeated EOF reads are harmless.
        if matches!(result, Poll::Ready(Ok(0))) && !buffer.is_empty() {
            this.eof.cancel();
        }
        result
    }
}

#[cfg(test)]
mod tests;
