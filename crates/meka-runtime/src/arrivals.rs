//! What arrives for a session while its turn runs, as the runtime tells it: the turn asks its
//! session and does not read the store (`target.md` 4.6, point 4).
//!
//! The session's side of the engine's [`meka_agent::Arrivals`] has two halves. An interrupt is a
//! cell the session's task alone writes, the interrupts it knows wait: a request in flight is cut
//! the moment the cell holds one the turn does not carry, with no round trip and no read. A
//! round's boundary is a question on the sink's channel, behind everything the engine said before
//! asking, which the session's task answers with the rows; so are the claim a turn's opening makes
//! and the put-back of what a turn claimed, which the session's task makes and tells, so every
//! change of an outcome's row is told once, in the order made. What another process left is found
//! by one task of the process, which reads once for every session whose turn is in flight and tells
//! each what it found; it reads nothing while no turn is in flight.

use async_trait::async_trait;
use meka_agent::Arrived;
use meka_base::task::BackgroundTask;
use meka_store::Store;
use tokio::sync::{mpsc, oneshot, watch};
use uuid::Uuid;

use super::{
    handle::SessionHandle,
    process::{Tree, WeakRuntime},
    sink::Report,
};

/// The session's side of what its turn learns has arrived.
pub(crate) struct SessionArrivals {
    /// The interrupts the session knows wait, which only its task writes.
    waiting: watch::Receiver<Vec<Uuid>>,
    /// The session's channel, where a boundary's take, a turn's opening claim and a put-back are
    /// asked.
    reports: mpsc::Sender<Report>,
    /// Where a put-back the session cannot be asked is written.
    store: Store,
}

impl SessionArrivals {
    pub(crate) fn new(
        waiting: watch::Receiver<Vec<Uuid>>,
        reports: mpsc::Sender<Report>,
        store: Store,
    ) -> Self {
        Self {
            waiting,
            reports,
            store,
        }
    }

    /// The outcomes ready for a turn's opening to carry, claimed by the session into the turn's
    /// ledger and told before it answers. Nothing when the session cannot be asked or does not
    /// answer, as a take that cannot be asked takes nothing.
    pub(crate) async fn claim(&self) -> Vec<BackgroundTask> {
        let (answer, answered) = oneshot::channel();
        if self.reports.send(Report::Claim(answer)).await.is_err() {
            return Vec::new();
        }
        answered.await.unwrap_or_default()
    }
}

/// A put-back, as the session is asked it: the outcomes, and where its answer goes once they are
/// put back and told.
#[derive(Debug)]
pub(crate) struct PutBack {
    pub(crate) outcomes: Vec<BackgroundTask>,
    pub(crate) answer: oneshot::Sender<()>,
}

/// A boundary's take, as the session is asked it: what the turn carries, whether it takes
/// outcomes, and where the answer goes.
#[derive(Debug)]
pub(crate) struct Take {
    pub(crate) carried: Vec<Uuid>,
    pub(crate) outcomes: bool,
    pub(crate) answer: oneshot::Sender<Arrived>,
}

#[async_trait]
impl meka_agent::Arrivals for SessionArrivals {
    async fn interrupt(&self, _session: Uuid, carried: &[Uuid]) {
        let mut waiting = self.waiting.clone();
        // A session that is gone tells nothing more: the request runs to its own end.
        if waiting
            .wait_for(|ids| ids.iter().any(|id| !carried.contains(id)))
            .await
            .is_err()
        {
            std::future::pending::<()>().await;
        }
    }

    async fn take(&self, _session: Uuid, carried: &[Uuid], outcomes: bool) -> Arrived {
        let (answer, answered) = oneshot::channel();
        let take = Take {
            carried: carried.to_vec(),
            outcomes,
            answer,
        };
        if self
            .reports
            .send(Report::Take(Box::new(take)))
            .await
            .is_err()
        {
            return Arrived::default();
        }
        answered.await.unwrap_or_default()
    }

    /// Asked of the session, which puts them back and tells each row. One the session cannot be
    /// asked, or that it drops unanswered as it goes, is written here and told to nobody.
    async fn put_back(&self, outcomes: &[BackgroundTask]) {
        let (answer, answered) = oneshot::channel();
        let put = PutBack {
            outcomes: outcomes.to_vec(),
            answer,
        };
        if self
            .reports
            .send(Report::PutBack(Box::new(put)))
            .await
            .is_ok()
            && answered.await.is_ok()
        {
            return;
        }
        let ids: Vec<String> = outcomes.iter().map(|task| task.id.clone()).collect();
        if let Err(error) = self
            .store
            .background_store()
            .release_background_tasks(&ids)
            .await
        {
            tracing::warn!("failed to put background outcomes back: {error}");
        }
    }
}

/// The process's reads for what another process left: while a turn is in flight here, once every
/// [`meka_agent::INTERRUPT_POLL_INTERVAL`], the interrupts waiting for every session whose turn is
/// in flight, in one read, each told to its session, which goes on. Waits on `in_flight`, the
/// count of turns in flight, and on nothing else: no timer and no read while it is zero.
pub(crate) async fn read_for_turns_in_flight(
    runtime: WeakRuntime,
    store: Store,
    mut in_flight: watch::Receiver<usize>,
) {
    loop {
        if in_flight.wait_for(|count| *count > 0).await.is_err() {
            return;
        }
        tokio::select! {
            () = tokio::time::sleep(meka_agent::INTERRUPT_POLL_INTERVAL) => {}
            ended = in_flight.wait_for(|count| *count == 0) => {
                if ended.is_err() {
                    return;
                }
                continue;
            }
        }
        let Some(runtime) = runtime.upgrade() else {
            return;
        };
        // A sub-agent's turn is in flight too, wherever its parent runs it.
        let busy: Vec<(Uuid, SessionHandle)> = runtime
            .serving(Tree::WithChildren)
            .into_iter()
            .filter(|handle| handle.live().turn.is_some())
            .filter_map(|handle| handle.id().map(|id| (id, handle)))
            .collect();
        drop(runtime);
        if busy.is_empty() {
            continue;
        }
        let ids: Vec<Uuid> = busy.iter().map(|(id, _)| *id).collect();
        let found = match store
            .inbox_store()
            .pending_interrupts(&ids, store.clock().now())
            .await
        {
            Ok(found) => found,
            Err(error) => {
                tracing::warn!("failed to read the inbox for interrupts: {error}");
                continue;
            }
        };
        for (id, handle) in &busy {
            let items: Vec<Uuid> = found
                .iter()
                .filter(|(session, _)| session == id)
                .map(|(_, item)| *item)
                .collect();
            if !items.is_empty() {
                handle.interrupts_waiting(items);
            }
        }
    }
}

#[cfg(test)]
mod tests;
