//! What every route is handed: the runtime, and what the host keeps of its own; and the writes
//! running on tasks of their own.
//! No session, no turn and no feed is kept here: those are the runtime's.

use std::sync::{Arc, atomic::AtomicUsize};

use tokio_util::sync::CancellationToken;

use crate::{
    host::http::{
        auth::AuthRegistry, config::ResolvedServeConfig, idempotency::IdempotencyCache,
        webhook::WebhookDispatcher,
    },
    runtime::process::Runtime,
};

/// The host's state, cloned into every handler.
#[derive(Clone)]
pub(crate) struct ServeState {
    pub(crate) runtime: Runtime,
    /// The tokens every request is checked against, replaced as `config.toml` is served.
    pub(crate) auth: AuthRegistry,
    /// `[serve]` as the process started on it.
    pub(crate) config: Arc<ResolvedServeConfig>,
    /// The `Idempotency-Key` cache, which spans the process.
    pub(crate) idempotency: IdempotencyCache,
    /// The writes running on tasks of their own, which the drain waits for.
    pub(crate) writes: Writes,
    pub(crate) webhooks: WebhookDispatcher,
    /// Cancelled as the drain begins: every open feed ends on it.
    pub(crate) leaving: CancellationToken,
    /// The clock the runtime runs on, which a time a request gives relative to now is read by.
    pub(crate) clock: meka_base::clock::Clock,
    /// The browser logins begun here, each with the person's side of it.
    pub(crate) logins: super::installation::HttpLogins,
    /// Where a turn waits for a test's signal ahead of its start: `MEKA_MOCK_TURN_HOLD`.
    #[cfg(any(debug_assertions, feature = "mock-provider"))]
    pub(crate) turn_hold: Option<std::path::PathBuf>,
}

/// The writes running on tasks of their own, counted so the shutdown drain can wait for each to
/// end: one whose client hung up has no connection left for the accept loop to wait on.
#[derive(Clone, Default)]
pub(crate) struct Writes(Arc<WriteCount>);

#[derive(Default)]
struct WriteCount {
    running: AtomicUsize,
    /// Woken when the count reaches zero.
    ended: tokio::sync::Notify,
}

/// One write [`Writes`] counts for as long as this lives.
#[must_use = "the write is counted only while this lives"]
pub(crate) struct RunningWrite(Arc<WriteCount>);

impl Writes {
    /// Count a write from now, ahead of whatever decides whether it may run.
    pub(crate) fn begin(&self) -> RunningWrite {
        self.0
            .running
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        RunningWrite(Arc::clone(&self.0))
    }

    /// Resolve once no write is running.
    pub(crate) async fn wait_until_none(&self) {
        loop {
            let ended = self.0.ended.notified();
            tokio::pin!(ended);
            // Registered before the count is read: `notify_waiters` wakes only a waiter already
            // registered, and the last write can end between the read and the wait.
            ended.as_mut().enable();
            if self.0.running.load(std::sync::atomic::Ordering::Acquire) == 0 {
                return;
            }
            ended.await;
        }
    }
}

impl RunningWrite {
    /// Run `write` on a task of its own under the current span, counted until it ends, and answer
    /// with what it returned, or with how its task ended without returning: a panic.
    pub(crate) async fn run<T: Send + 'static>(
        self,
        write: impl std::future::Future<Output = T> + Send + 'static,
    ) -> Result<T, tokio::task::JoinError> {
        tokio::spawn(tracing::Instrument::in_current_span(async move {
            let _running = self;
            write.await
        }))
        .await
    }
}

impl Drop for RunningWrite {
    fn drop(&mut self) {
        if self
            .0
            .running
            .fetch_sub(1, std::sync::atomic::Ordering::AcqRel)
            == 1
        {
            self.0.ended.notify_waiters();
        }
    }
}
