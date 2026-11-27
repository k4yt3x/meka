//! `meka acp` on the runtime: what an editor is told of a session, drawn from the runtime's events
//! and stored rows ([`updates`]), and the prompts and file calls relayed to it ([`asks`]), over the
//! connection a session's updates leave on, which one latch says is gone for every session.

pub(super) mod asks;
pub(super) mod updates;

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use agent_client_protocol::{
    Client,
    v1::{
        ConnectionTo,
        schema::{ConfigOptionUpdate, SessionId, SessionNotification, SessionUpdate},
    },
};
use meka_base::{permission::SharedPermission, turn::CancelReason};
use uuid::Uuid;

use self::updates::Updates;
use crate::runtime::{
    doors::Levels,
    event::SessionSettings,
    handle::{Pending, SessionHandle, Stopped},
    process::Runtime,
};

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
            .then(|| host_stop(updates, session, Some(turn), CancelReason::Abandoned))
    }
}

/// Stop the turn of `session` named `turn`, or the one running, for `reason`, as the host's own
/// stop: the translator is told first, so a turn that fails after it still answers `cancelled`, and
/// a named turn that has ended marks nothing. The door for each stop the host makes of one session:
/// the editor's `session/cancel`, an approval it answers `cancelled`, a close, and a turn that
/// starts once the connection is gone; the latch's first trip alone goes around it
/// ([`Latch::stop_every_turn`]).
pub(super) fn host_stop(
    updates: &mut Updates,
    session: &SessionHandle,
    turn: Option<Uuid>,
    reason: CancelReason,
) -> Pending<Stopped> {
    updates.host_stopped(turn);
    session.stop(turn, reason)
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
    let permission =
        SharedPermission::new(settings.level, levels.enabled).with_approvals(settings.approvals);
    SessionUpdate::ConfigOptionUpdate(ConfigOptionUpdate::new(super::frontend::config_options(
        &permission,
        &profiles.profiles,
        &settings.profile,
        projects,
        settings.project.as_deref().unwrap_or_default(),
    )))
}

#[cfg(test)]
mod tests;
