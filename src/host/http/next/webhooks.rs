//! The webhooks on the runtime: one subscriber of the process stream that misses nothing, whose
//! deliveries today's sender sends, and which sees every turn's end once whoever else reads it, so
//! a root session's failed turn is logged there. A task's end is announced once across every
//! process on the store, by whichever wins its claim.

use meka_base::{
    task::BackgroundTask,
    turn::{TurnSource, TurnStatus},
};

use super::{
    frames::{Delivery, Webhooks, log_turn_failure},
    state::ServeState,
};
use crate::{
    host::http::webhook::{ANNOUNCE_RETRY_DELAYS, WebhookDispatcher},
    runtime::{
        event::{Published, ReadFrom, TurnEvent},
        process::Runtime,
        stream::{ProcessEvent, ProcessSubscription, Sharing},
        tree::Tasks,
    },
};

/// Subscribe to what the process does from now on and deliver it, on a task of its own that ends
/// with the process stream.
pub(crate) fn spawn(state: &ServeState) -> tokio::task::JoinHandle<()> {
    let subscription = state.runtime.subscribe_missing_nothing(ReadFrom::Now);
    tokio::spawn(deliver(
        state.runtime.clone(),
        state.webhooks.clone(),
        subscription,
        Webhooks::new(state.config.relay_provider_errors),
    ))
}

/// Read `subscription` promptly, as a subscriber that misses nothing must, log each root session's
/// failed turn, and send what each event delivers. The tasks ended and announced by nobody are read
/// at the start and each time a session becomes resident here, which is when a task left by an
/// earlier process can first be told.
async fn deliver(
    runtime: Runtime,
    sender: WebhookDispatcher,
    mut subscription: ProcessSubscription,
    mut webhooks: Webhooks,
) {
    sweep(&runtime, &sender, &mut webhooks).await;
    while let Some(published) = subscription.next().await {
        // A compaction's failure is logged by the route that answers it, and a sub-agent's is its
        // parent's tool result.
        if let ProcessEvent::Turn {
            whose: Sharing::Root,
            event: TurnEvent::Ended(closing),
            ..
        } = &*published.event
            && closing.ending.status == TurnStatus::Failed
            && closing.source != TurnSource::Compaction
        {
            log_turn_failure(closing);
        }
        for delivery in webhooks.deliveries(&published) {
            send(&runtime.tasks(), &sender, delivery);
        }
        if matches!(&*published.event, ProcessEvent::Resident { .. }) {
            sweep(&runtime, &sender, &mut webhooks).await;
        }
    }
}

/// Offer every ended task nobody has announced for delivery.
async fn sweep(runtime: &Runtime, sender: &WebhookDispatcher, webhooks: &mut Webhooks) {
    let tasks = runtime.tasks();
    let unannounced: Vec<BackgroundTask> = match tasks.unannounced().await {
        Ok(unannounced) => unannounced,
        Err(error) => {
            tracing::warn!("failed to read the background tasks nobody announced: {error}");
            return;
        }
    };
    for task in unannounced {
        for delivery in webhooks.deliveries(&Published::to_one(ProcessEvent::Task(task))) {
            send(&tasks, sender, delivery);
        }
    }
}

/// Send `delivery`; one that claims a task's announcement is sent once the claim is won, on a task
/// of its own, so a store busy with another process's write delays no other delivery.
fn send(tasks: &Tasks, sender: &WebhookDispatcher, delivery: Delivery) {
    let Some(task) = delivery.claims.clone() else {
        sender.send(delivery.event, delivery.data);
        return;
    };
    let tasks = tasks.clone();
    let sender = sender.clone();
    tokio::spawn(async move {
        for delay in ANNOUNCE_RETRY_DELAYS {
            tokio::time::sleep(delay).await;
            match tasks.claim_announcement(vec![task.clone()]).await {
                Ok(won) => {
                    if won.contains(&task) {
                        sender.send(delivery.event, delivery.data);
                    }
                    return;
                }
                Err(error) => {
                    tracing::warn!("failed to claim the announcement of task {task}: {error}");
                }
            }
        }
        tracing::warn!("failed to announce task {task}; its `task.finished` webhook is not sent");
    });
}
