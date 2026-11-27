//! What every route of the new host is handed: the runtime, and what the host keeps of its own.
//! No session, no turn and no feed is kept here: those are the runtime's.

use std::sync::Arc;

use tokio_util::sync::CancellationToken;

use crate::{
    host::http::{
        auth::AuthRegistry, config::ResolvedServeConfig, idempotency::IdempotencyCache,
        state::Writes, webhook::WebhookDispatcher,
    },
    runtime::process::Runtime,
};

/// The new host's state, cloned into every handler.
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
