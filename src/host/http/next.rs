//! `meka serve` on the runtime, built beside the host that serves today and chosen by
//! `MEKA_SERVE_ON_RUNTIME` until step 4.2f makes it the host: one [`Runtime`] for the process,
//! the routes of the live side translating requests into its commands and its events into what a
//! client is sent ([`frames`]), and the way out. The routes step 4.2e moves answer 501 here.

pub(crate) mod feed;
pub(crate) mod frames;
pub(crate) mod inbox;
pub(crate) mod messages;
pub(crate) mod responses;
pub(crate) mod sessions;
pub(crate) mod state;
pub(crate) mod turn;
pub(crate) mod webhooks;

use std::sync::Arc;

use axum::{
    Router,
    http::{Method, StatusCode, Uri},
    middleware,
    routing::{delete, get, post},
};
use meka_base::{config::ResolvedConfig, error::MekaError, turn::CancelReason};
use tower_http::{limit::RequestBodyLimitLayer, trace::TraceLayer};

use crate::{
    host::http::{
        ServeSection, announce_webhooks,
        auth::AuthRegistry,
        config::ResolvedServeConfig,
        cors_layer,
        errors::{ErrorKind, ProblemDetail, api_wording},
        handlers::sessions::default_working_directory,
        idempotency::IdempotencyCache,
        inject_problem_instance, rewrite_payload_too_large, rewrite_plain_bad_request,
        run_writes_to_completion, served_section,
        state::Writes,
        wait_for_stdin_to_close,
        webhook::WebhookDispatcher,
    },
    runtime::process::{Opened, Runtime, RuntimeSettings, RuntimeSetup, Serves},
};

/// What `meka serve` keeps of its startup for the runtime it opens: `[serve]` as it serves it,
/// the tokens it checks, and what the command line asked of the process.
pub(crate) struct Serving {
    config: Arc<ResolvedServeConfig>,
    auth: AuthRegistry,
    exit_on_stdin_close: bool,
    #[cfg(any(debug_assertions, feature = "mock-provider"))]
    turn_hold: Option<std::path::PathBuf>,
}

/// The runtime `meka serve` opens, from `config`, and what it serves with it: refused, before
/// anything is opened, for a `[serve]` it cannot start on.
pub(crate) fn setup(mut config: ResolvedConfig) -> anyhow::Result<(RuntimeSetup, Serving)> {
    let serve = served_section(&mut config)?;
    let auth = AuthRegistry::new(serve.tokens.clone());
    let default_directory = match default_working_directory() {
        Ok(directory) => Some(directory),
        Err(error) => {
            tracing::warn!(
                "a session that records no working directory cannot be opened: the server's own \
                 cannot be named: {error}"
            );
            None
        }
    };
    let settings = RuntimeSettings {
        // Zero is never: today's `[serve] idle_timeout = 0` turns the release off.
        idle_release: (!serve.idle_timeout.is_zero()).then_some(serve.idle_timeout),
        delete_when_idle: serve.delete_on_idle,
        max_concurrent_turns: serve.max_concurrent_turns,
        inbox_retry_ceiling: serve.inbox_retry_ceiling,
        reattach_grace: serve.stream_reattach_grace,
        shutdown_grace: serve.shutdown_drain_timeout,
        replay_events: serve.stream_replay_events,
        default_directory,
    };
    let serving = Serving {
        auth: auth.clone(),
        exit_on_stdin_close: config.request.serve_exit_on_stdin_close,
        #[cfg(any(debug_assertions, feature = "mock-provider"))]
        turn_hold: config.mock_turn_hold.clone(),
        config: Arc::new(serve),
    };
    let setup = RuntimeSetup {
        config,
        clock: meka_base::clock::Clock::system(),
        serves: Serves::Unheld,
        settings,
        // Each serving of `config.toml` replaces the tokens with the file's.
        serving: Some(Box::new(ServeSection { auth })),
        item_error_text: Some(frames::item_error_text(
            serving.config.relay_provider_errors,
        )),
        item_reason_text: Some(Arc::new(|error: &MekaError| api_wording(error))),
        one_shot: false,
        // A server added over the API joins the running client, which has to exist for that.
        mcp_without_servers: true,
        #[cfg(test)]
        providers: None,
        #[cfg(test)]
        tools: Vec::new(),
    };
    Ok((setup, serving))
}

/// Serve the HTTP API on `opened`'s runtime until a termination signal, or the end of standard
/// input when asked, then drain and shut the runtime down: refused as already reported when the
/// drain overran its timeout or the shutdown gave up on a session, for `main` to exit 1 by.
pub(crate) async fn run(opened: Opened, serving: Serving) -> anyhow::Result<()> {
    let Opened {
        runtime, warnings, ..
    } = opened;
    for warning in warnings {
        tracing::warn!("{warning}");
    }
    let served = serve(&runtime, serving).await;
    let report = runtime.shutdown().await;
    if !report.released.is_empty() {
        tracing::info!(
            "released {count} session(s) on shutdown",
            count = report.released.len()
        );
    }
    let given_up = report
        .released
        .iter()
        .filter(|session| session.abandoned)
        .count()
        + report.aborted.len();
    if given_up > 0 {
        tracing::warn!("{given_up} session(s) did not end within the shutdown's grace");
    }
    match served {
        Ok(Drained::InTime) if given_up == 0 => Ok(()),
        // Non-zero, so a supervisor tells a forced exit from a clean drain.
        Ok(Drained::InTime | Drained::Overran) => Err(meka_base::error::AlreadyReported.into()),
        Err(error) => Err(error),
    }
}

/// How the drain ended.
enum Drained {
    InTime,
    Overran,
}

/// Listen, serve until told to stop, and drain: the feeds end, nothing more is started, every
/// turn is stopped as a server shutdown, and the requests in flight and the writes are waited for
/// up to the drain timeout.
async fn serve(runtime: &Runtime, serving: Serving) -> anyhow::Result<Drained> {
    runtime.sweep_expired().await?;
    let Serving {
        config,
        auth,
        exit_on_stdin_close,
        #[cfg(any(debug_assertions, feature = "mock-provider"))]
        turn_hold,
    } = serving;
    announce_webhooks(&config);
    let idempotency = IdempotencyCache::standard();
    let state = state::ServeState {
        runtime: runtime.clone(),
        auth,
        webhooks: WebhookDispatcher::new(config.webhooks.clone()),
        idempotency: idempotency.clone(),
        writes: Writes::default(),
        leaving: tokio_util::sync::CancellationToken::new(),
        #[cfg(any(debug_assertions, feature = "mock-provider"))]
        turn_hold,
        config,
    };
    // Subscribed ahead of the listener, so no request can make what it misses.
    let _deliveries = webhooks::spawn(&state);
    let pruner = idempotency.spawn_pruner();
    let served = listen(&state, exit_on_stdin_close).await;
    pruner.abort();
    served
}

/// [`serve`] from the listener on.
async fn listen(state: &state::ServeState, exit_on_stdin_close: bool) -> anyhow::Result<Drained> {
    let bind = state.config.bind.clone();
    let listener = tokio::net::TcpListener::bind(&bind)
        .await
        .map_err(|error| anyhow::anyhow!("failed to bind {bind}: {error}"))?;
    let local = listener.local_addr()?;
    tracing::info!("listening on {local}");
    let (drain, drained) = tokio::sync::oneshot::channel::<()>();
    let mut accepting = tokio::spawn(
        axum::serve(listener, router(state.clone()))
            .with_graceful_shutdown(async move {
                if drained.await.is_err() {
                    tracing::trace!("the drain signal was dropped before it fired");
                }
            })
            .into_future(),
    );
    tokio::select! {
        () = crate::host::wait_for_shutdown_signal() => {}
        () = wait_for_stdin_to_close(), if exit_on_stdin_close => {
            tracing::info!("standard input closed, draining");
        }
    }
    state.leaving.cancel();
    if drain.send(()).is_err() {
        tracing::trace!("the accept loop had already stopped");
    }
    state.runtime.begin_leaving();
    // Sent before the clock starts and awaited under it: a session that reads no command while its
    // turn waits on the engine's admission holds the drain no longer than the timeout.
    let stopping = state.runtime.stop_every_turn(CancelReason::ServerShutdown);
    let timeout = state.config.shutdown_drain_timeout;
    let drained = tokio::time::timeout(timeout, async {
        match stopping.await {
            Ok(stopped) => tracing::info!("stopped {stopped} turn(s) for the shutdown"),
            Err(error) => tracing::warn!("failed to stop the turns for the shutdown: {error}"),
        }
        let joined = (&mut accepting).await;
        // After the accept loop, which no longer waits for a write whose client hung up: once it
        // has returned no connection is left to start another.
        state.writes.wait_until_none().await;
        joined
    })
    .await;
    match drained {
        Ok(joined) => {
            joined
                .map_err(|error| anyhow::anyhow!("server task panicked: {error}"))?
                .map_err(|error| anyhow::anyhow!("server error: {error}"))?;
            Ok(Drained::InTime)
        }
        Err(_elapsed) => {
            accepting.abort();
            tracing::warn!(
                "drain exceeded {seconds}s, forcing exit",
                seconds = timeout.as_secs()
            );
            Ok(Drained::Overran)
        }
    }
}

/// The new host's routes, under the layers today's router has, in its order: the writes that
/// outlive their client inside authentication, the body limit, the rewrites to problem details,
/// CORS and the trace outside. Every route not moved yet answers 501.
fn router(state: state::ServeState) -> Router {
    let max_body_bytes = state.config.max_body_bytes;
    let authenticated = Router::new()
        .route("/v1/sessions", post(sessions::create))
        .route("/v1/sessions/{id}", get(sessions::record))
        .route("/v1/sessions/{id}/history", get(messages::history))
        .route(
            "/v1/sessions/{id}/inbox",
            post(inbox::enqueue).get(inbox::list),
        )
        .route("/v1/sessions/{id}/inbox/{item_id}", delete(inbox::withdraw))
        .route("/v1/sessions/{id}/cancel", post(turn::cancel))
        .route("/v1/sessions/{id}/feed", get(feed::session_feed))
        .route("/v1/feed", get(feed::server_feed))
        .route(
            "/v1/sessions/{id}/responses/{request_id}",
            post(responses::respond),
        )
        .route("/v1/sessions/{id}/turns", post(turn::submit))
        .layer(middleware::from_fn_with_state(
            state.writes.clone(),
            run_writes_to_completion,
        ))
        .layer(middleware::from_fn_with_state(
            state.auth.clone(),
            crate::host::http::auth::bearer_auth,
        ));
    let router = authenticated
        .fallback(not_moved)
        .method_not_allowed_fallback(not_moved)
        .layer(axum::extract::DefaultBodyLimit::disable())
        .layer(RequestBodyLimitLayer::new(max_body_bytes))
        .layer(middleware::from_fn_with_state(
            max_body_bytes,
            rewrite_payload_too_large,
        ))
        .layer(middleware::from_fn(rewrite_plain_bad_request))
        .layer(middleware::from_fn(inject_problem_instance));
    let router = match cors_layer(state.config.cors_allowed_origins.as_ref()) {
        Some(cors) => router.layer(cors),
        None => router,
    };
    router.layer(TraceLayer::new_for_http()).with_state(state)
}

/// What a route the new host does not serve yet answers.
async fn not_moved(method: Method, uri: Uri) -> ProblemDetail {
    tracing::info!(
        "`{method} {path}` answered 501: step 4.2e moves it",
        path = uri.path()
    );
    ProblemDetail::new(
        ErrorKind::Internal,
        StatusCode::NOT_IMPLEMENTED,
        format!(
            "`{method} {path}` is not served on the runtime yet: step 4.2e moves it",
            path = uri.path()
        ),
    )
}

#[cfg(test)]
mod tests;
