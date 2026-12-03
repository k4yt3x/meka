//! What arrives for a session while its turn runs, through one port: the interrupt that cuts a
//! request in flight, and what a round's boundary takes. A runtime that owns the session builds the
//! engine with arrivals that ask the session, which knows what was left for it; a test's agent has
//! `StoreArrivals`, which reads the store itself.

use async_trait::async_trait;
#[cfg(any(test, feature = "testing"))]
use meka_base::conversation::InboxClass;
use meka_base::{inbox::InboxItem, task::BackgroundTask};
#[cfg(any(test, feature = "testing"))]
use meka_store::Store;
use uuid::Uuid;

#[cfg(any(test, feature = "testing"))]
use crate::INTERRUPT_POLL_INTERVAL;

/// What a running turn learns has arrived for its session.
#[async_trait]
pub trait Arrivals: Send + Sync {
    /// Until an interrupt other than `carried` waits for `session`: what a request in flight is
    /// cut for. `carried` is what the turn already holds, an item whose stamp waits on a prompt
    /// save that failed, which is still waiting and is not news. Never, once nothing more can be
    /// told.
    async fn interrupt(&self, session: Uuid, carried: &[Uuid]);

    /// What a round's boundary takes: the steers and interrupts waiting for `session` now, oldest
    /// first, but `carried`; and, when `outcomes`, the background outcomes ready, as their rows
    /// stand. Reading an outcome writes nothing: it is ready until the save of a message that
    /// carries its report delivers it, so the turn that reads it holds it in its ledger, and is
    /// handed it again by a read made before that save. Nothing when it cannot be read: what waits
    /// is taken at the next boundary.
    async fn take(&self, session: Uuid, carried: &[Uuid], outcomes: bool) -> Arrived;
}

/// What a round's boundary took.
#[derive(Debug, Clone, Default)]
pub struct Arrived {
    /// Steers and interrupts, a schedule's fires among them, oldest first.
    pub items: Vec<InboxItem>,
    /// The outcomes ready, which the turn holds until the message that carries them is saved.
    pub outcomes: Vec<BackgroundTask>,
}

/// Arrivals read from the store by the turn itself.
#[cfg(any(test, feature = "testing"))]
pub(crate) struct StoreArrivals {
    store: Store,
}

#[cfg(any(test, feature = "testing"))]
impl StoreArrivals {
    pub(crate) fn new(store: Store) -> Self {
        Self { store }
    }
}

#[cfg(any(test, feature = "testing"))]
#[async_trait]
impl Arrivals for StoreArrivals {
    /// Polled rather than signaled, because the store is the one place every producer writes, a
    /// parent's `agent_steer` on a running worker included: no registry of live turns is needed to
    /// reach one, and an item is durable before anyone could be told of it. A read that fails ends
    /// the watch for this round rather than warning once a second; the next round starts a fresh
    /// one.
    async fn interrupt(&self, session: Uuid, carried: &[Uuid]) {
        let inbox = self.store.inbox_store();
        loop {
            match inbox
                .has_pending(session, InboxClass::Interrupt, inbox.clock().now(), carried)
                .await
            {
                Ok(true) => return,
                Ok(false) => {}
                Err(error) => {
                    tracing::warn!("failed to read the inbox for an interrupt: {error}");
                    return std::future::pending().await;
                }
            }
            tokio::time::sleep(INTERRUPT_POLL_INTERVAL).await;
        }
    }

    async fn take(&self, session: Uuid, carried: &[Uuid], outcomes: bool) -> Arrived {
        let items = match self
            .store
            .inbox_store()
            .take_pending(
                session,
                &[InboxClass::Steer, InboxClass::Interrupt],
                self.store.clock().now(),
            )
            .await
        {
            Ok(mut items) => {
                items.retain(|item| !carried.contains(&item.id));
                items
            }
            Err(error) => {
                tracing::warn!("failed to read the inbox at a round boundary: {error}");
                Vec::new()
            }
        };
        let outcomes = if outcomes {
            self.store
                .background_store()
                .list_undelivered_background_tasks(session)
                .await
                .unwrap_or_else(|error| {
                    tracing::warn!("failed to load background task outcomes: {error}");
                    Vec::new()
                })
        } else {
            Vec::new()
        };
        Arrived { items, outcomes }
    }
}
