//! `meka serve`: one [`Runtime`] for the process, the routes translating requests into its
//! commands and its events into what a client is sent ([`frames`]), and the way out.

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

pub(crate) mod auth;
pub(crate) mod config;
pub(crate) mod conversation;
pub(crate) mod errors;
pub(crate) mod feed;
pub(crate) mod frames;
pub(crate) mod idempotency;
pub(crate) mod inbox;
pub(crate) mod info;
pub(crate) mod installation;
pub(crate) mod messages;
pub(crate) mod openapi;
pub(crate) mod responses;
pub(crate) mod schedules;
pub(crate) mod scope;
pub(crate) mod sessions;
pub(crate) mod sse;
pub(crate) mod state;
pub(crate) mod stores;
pub(crate) mod turn;
pub(crate) mod webhook;

use std::sync::Arc;

use axum::{
    Router, middleware,
    response::IntoResponse,
    routing::{delete, get, patch, post},
};
use meka_base::{config::ResolvedConfig, error::MekaError};
use meka_runtime::process::{Opened, Runtime, RuntimeSettings, RuntimeSetup, Serves};
use tower_http::{cors::CorsLayer, limit::RequestBodyLimitLayer, trace::TraceLayer};

use crate::{
    auth::AuthRegistry,
    config::{CorsOrigins, ResolvedServeConfig},
    errors::{ErrorKind, ProblemDetail, api_wording},
    idempotency::IdempotencyCache,
    sessions::default_working_directory,
    state::Writes,
    webhook::WebhookDispatcher,
};

/// What `meka serve` keeps of its startup for the runtime it opens: `[serve]` as it serves it,
/// the tokens it checks, and what the command line asked of the process.
pub struct Serving {
    config: Arc<ResolvedServeConfig>,
    auth: AuthRegistry,
    exit_on_stdin_close: bool,
    clock: meka_base::clock::Clock,
    #[cfg(any(debug_assertions, feature = "mock-provider"))]
    turn_hold: Option<std::path::PathBuf>,
}

/// The runtime `meka serve` opens, from `config`, and what it serves with it: refused, before
/// anything is opened, for a `[serve]` it cannot start on.
pub fn setup(mut config: ResolvedConfig) -> anyhow::Result<(RuntimeSetup, Serving)> {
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
        // Zero is never: `[serve] idle_timeout = 0` turns the release off.
        idle_release: (!serve.idle_timeout.is_zero()).then_some(serve.idle_timeout),
        delete_when_idle: serve.delete_on_idle,
        max_concurrent_turns: serve.max_concurrent_turns,
        inbox_retry_ceiling: serve.inbox_retry_ceiling,
        reattach_grace: serve.stream_reattach_grace,
        shutdown_grace: serve.shutdown_drain_timeout,
        replay_events: serve.stream_replay_events,
        default_directory,
    };
    let clock = meka_base::clock::Clock::system();
    let serving = Serving {
        auth: auth.clone(),
        exit_on_stdin_close: config.request.serve_exit_on_stdin_close,
        clock: clock.clone(),
        #[cfg(any(debug_assertions, feature = "mock-provider"))]
        turn_hold: config.mock_turn_hold.clone(),
        config: Arc::new(serve),
    };
    let setup = RuntimeSetup {
        // Each serving of `config.toml` replaces the tokens with the file's.
        serving: Some(Box::new(ServeSection { auth })),
        item_error_text: Some(frames::item_error_text(
            serving.config.relay_provider_errors,
        )),
        item_reason_text: Some(Arc::new(|error: &MekaError| api_wording(error))),
        // A server added over the API joins the running client, which has to exist for that.
        mcp_without_servers: true,
        ..RuntimeSetup::new(config, clock, Serves::Unheld, settings)
    };
    Ok((setup, serving))
}

/// Serve the HTTP API on `opened`'s runtime until a termination signal, or the end of standard
/// input when asked, then drain and shut the runtime down: refused as already reported when the
/// drain overran its timeout or the shutdown gave up on a session, for `main` to exit 1 by.
pub async fn run(opened: Opened, serving: Serving) -> anyhow::Result<()> {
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
        clock,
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
        clock,
        logins: installation::HttpLogins::default(),
        #[cfg(any(debug_assertions, feature = "mock-provider"))]
        turn_hold,
        config,
    };
    // Subscribed ahead of the listener, so no request can make what it misses.
    let _deliveries = webhook::spawn(&state);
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
        () = meka_host::wait_for_shutdown_signal() => {}
        () = wait_for_stdin_to_close(), if exit_on_stdin_close => {
            tracing::info!("standard input closed, draining");
        }
    }
    state.leaving.cancel();
    if drain.send(()).is_err() {
        tracing::trace!("the accept loop had already stopped");
    }
    // Sent before the clock starts and awaited under it: a session that reads no command while its
    // turn waits on the engine's admission holds the drain no longer than the timeout.
    let stopping = state.runtime.stop_for_leaving();
    let timeout = state.config.shutdown_drain_timeout;
    let drained = tokio::time::timeout(timeout, async {
        match stopping.await {
            Ok(stopped) => tracing::info!("stopped {stopped} turn(s) for the shutdown"),
            Err(error) => tracing::warn!("failed to stop the turns for the shutdown: {error}"),
        }
        let joined = (&mut accepting).await;
        // After the accept loop, which does not wait for a write whose client hung up: once it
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

/// The routes, under their layers in this order: the writes that outlive their client inside
/// authentication, the body limit, the rewrites to problem details, CORS and the trace outside.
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
        .route("/v1/sessions", get(sessions::list))
        .route("/v1/sessions/{id}", patch(sessions::patch))
        .route("/v1/sessions/{id}", delete(sessions::delete))
        .route("/v1/sessions/{id}/fork", post(sessions::fork))
        .route("/v1/sessions/{id}/tools", get(sessions::tools))
        .route("/v1/sessions/import", post(conversation::import))
        .route("/v1/sessions/{id}/compact", post(conversation::compact))
        .route("/v1/sessions/{id}/context", get(conversation::context))
        .route("/v1/sessions/{id}/rewind", post(conversation::rewind))
        .route("/v1/sessions/{id}/export", get(conversation::export))
        .route("/v1/sessions/{id}/turns", get(conversation::turns))
        .route("/v1/sessions/{id}/turns/{turn_id}", get(conversation::turn))
        .route(
            "/v1/sessions/{id}/context/messages",
            get(messages::context_messages),
        )
        .route("/v1/sessions/{id}/blobs/{hash}", get(messages::blob))
        .route("/v1/tasks", get(schedules::list_tasks))
        .route("/v1/tasks/{task_id}", delete(schedules::cancel_task))
        .route(
            "/v1/schedules",
            get(schedules::list).post(schedules::create),
        )
        .route("/v1/schedules/{schedule_id}", delete(schedules::cancel))
        .route("/v1/info", get(info::info))
        .route("/v1/skills", get(info::skills))
        .route(
            "/v1/skills/{name}",
            get(stores::get_skill)
                .put(stores::put_skill)
                .delete(stores::delete_skill),
        )
        .route("/v1/memories", get(stores::list_memories))
        .route(
            "/v1/memories/{name}",
            get(stores::get_memory)
                .put(stores::put_memory)
                .delete(stores::delete_memory),
        )
        .route(
            "/v1/instructions",
            get(stores::instructions).put(stores::put_instructions),
        )
        .route("/v1/config", get(installation::config))
        .route("/v1/config/reload", post(installation::reload_config))
        .route(
            "/v1/accounts",
            get(installation::accounts).post(installation::create_account),
        )
        .route(
            "/v1/accounts/{name}",
            get(installation::get_account)
                .patch(installation::rename_account)
                .delete(installation::delete_account),
        )
        .route(
            "/v1/accounts/{name}/login",
            post(installation::login_account),
        )
        .route(
            "/v1/accounts/{name}/login/{login_id}",
            get(installation::account_login_status).post(installation::complete_account_login),
        )
        .route(
            "/v1/profiles",
            get(installation::profiles).post(installation::create_profile),
        )
        .route(
            "/v1/profiles/{name}",
            get(installation::get_profile)
                .patch(installation::patch_profile)
                .delete(installation::delete_profile),
        )
        .route(
            "/v1/projects",
            get(stores::projects).post(stores::create_project),
        )
        .route(
            "/v1/projects/{name}",
            patch(stores::rename_project).delete(stores::delete_project),
        )
        .route(
            "/v1/mcp",
            get(info::mcp).post(installation::create_mcp_server),
        )
        .route(
            "/v1/mcp/{name}",
            get(installation::get_mcp_server)
                .patch(installation::patch_mcp_server)
                .delete(installation::delete_mcp_server),
        )
        .route("/v1/mcp/{name}/login", post(installation::login_mcp_server))
        .route(
            "/v1/mcp/{name}/login/{login_id}",
            get(installation::mcp_login_status).post(installation::complete_mcp_login),
        )
        .route(
            "/v1/mcp/{name}/logout",
            post(installation::logout_mcp_server),
        )
        .route("/v1/mcp/{name}/tools", get(info::mcp_tools))
        .route("/v1/mcp/{name}/reconnect", post(info::mcp_reconnect))
        .layer(middleware::from_fn_with_state(
            state.writes.clone(),
            run_writes_to_completion,
        ))
        .layer(middleware::from_fn_with_state(
            state.auth.clone(),
            crate::auth::bearer_auth,
        ));
    let router = authenticated
        .merge(info::public(state.config.docs))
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

/// `[serve]` as `meka serve` runs it, or why it cannot start on it: the one check its startup asks
/// and serving the file asks again, so a reload never accepts a file the next start refuses.
pub(crate) fn resolve_serve(
    raw: Option<meka_base::config::ServeConfig>,
) -> std::result::Result<ResolvedServeConfig, String> {
    let serve = ResolvedServeConfig::resolve(raw)
        .map_err(|error| format!("invalid `[serve]` config: {error}"))?;
    if serve.tokens.is_empty() {
        return Err(
            "`[serve]` has no tokens; add a `[[serve.tokens]]` entry with `scopes`".to_string(),
        );
    }
    Ok(serve)
}

/// `meka serve`'s own part of serving `config.toml`: its `[serve]` section, held to what its
/// startup holds it to, and the tokens it names.
pub(crate) struct ServeSection {
    pub(crate) auth: AuthRegistry,
}

impl meka_runtime::assembly::HostServing for ServeSection {
    fn check(
        &self,
        resolved: &ResolvedConfig,
    ) -> std::result::Result<(), meka_runtime::assembly::Unservable> {
        resolve_serve(resolved.serve.clone())
            .map(drop)
            .map_err(|refusal| {
                tracing::warn!("config.toml's `[serve]` cannot be started on: {refusal}");
                meka_runtime::assembly::Unservable::Startup(meka_base::error::MekaError::Config(
                    "the `[serve]` settings cannot be started on; the server log says why"
                        .to_string(),
                ))
            })
    }

    fn serve(&self, file: &meka_base::config::ConfigFile) {
        match resolve_serve(file.serve.clone()) {
            Ok(serve) => self.auth.replace(serve.tokens),
            Err(error) => tracing::warn!(
                "failed to apply `[serve]` tokens from config.toml; the last ones stay in force: \
                 {error}"
            ),
        }
    }
}

/// Resolve when standard input reaches end of file, for a server whose parent holds it open for as
/// long as the server should run. What arrives before that is discarded: the pipe carries a
/// lifetime, not a protocol. A read that fails resolves too, since a server that can no longer see
/// its parent go would outlive it.
pub(crate) async fn wait_for_stdin_to_close() {
    use tokio::io::AsyncReadExt;
    let mut stdin = tokio::io::stdin();
    let mut discarded = [0_u8; 256];
    loop {
        match stdin.read(&mut discarded).await {
            Ok(0) => return,
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => {
                tracing::warn!("failed to read standard input: {error}");
                return;
            }
        }
    }
}

/// `[serve]` as this run serves it, `--bind` over the file's address, with what the operator is
/// warned of in it at startup; or why it cannot be started on.
pub(crate) fn served_section(config: &mut ResolvedConfig) -> anyhow::Result<ResolvedServeConfig> {
    let mut serve = resolve_serve(config.serve.take()).map_err(|error| anyhow::anyhow!(error))?;
    if let Some(bind_override) = config.request.serve_bind_override.take() {
        serve.bind = bind_override;
    }
    for advisory in serve.advisories() {
        tracing::warn!("{advisory}");
    }
    for token in &serve.tokens {
        if matches!(token.source, crate::config::TokenSource::Inline) {
            tracing::warn!(
                description = token.description.as_deref().unwrap_or("(no description)"),
                "{entry} holds an inline plaintext token; use `${{ENV_VAR}}` or `token_file` \
                 instead",
                entry = token.name(),
            );
        }
    }
    Ok(serve)
}

/// Name the webhook endpoints `serve` configures, at startup.
pub(crate) fn announce_webhooks(serve: &ResolvedServeConfig) {
    if !serve.webhooks.is_empty() {
        // Named at startup because an outbound request is the one thing Meka does that leaves the
        // machine unprompted, and an operator inheriting a config should not have to read it to
        // find out that it does.
        let configured = serve.webhooks.len();
        let endpoints = serve
            .webhooks
            .iter()
            .map(|hook| format!("{} ({})", hook.url, hook.events.join(", ")))
            .collect::<Vec<_>>()
            .join("; ");
        tracing::info!("{configured} webhook endpoint(s) configured: {endpoints}");
    }
}

/// The routes whose method writes that run on their request's own future, each because its
/// connection is part of what it does.
const HELD_ON_THE_CONNECTION: &[(&str, &str)] = &[
    // A held turn reads its client's hang-up as the end of the client's presence, and runs its
    // turn on a task it spawns itself.
    ("POST", "/v1/sessions/{id}/turns"),
];

/// Whether a request to the route `path` runs on a task of its own: every method that is not safe
/// (RFC 9110, section 9.2.1), on every route [`HELD_ON_THE_CONNECTION`] does not name.
fn outlives_its_client(method: &axum::http::Method, path: &str) -> bool {
    !method.is_safe()
        && !HELD_ON_THE_CONNECTION
            .iter()
            .any(|&(held_method, held_path)| method.as_str() == held_method && path == held_path)
}

/// Run a write on a task of its own and answer when it ends, so a client that hangs up drops the
/// wait and never the write: hyper drops the handler of a connection whose client went away at
/// whatever await it had reached, which would leave a write of several steps half done.
pub(crate) async fn run_writes_to_completion(
    axum::extract::State(writes): axum::extract::State<state::Writes>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let outlives = request
        .extensions()
        .get::<axum::extract::MatchedPath>()
        .is_some_and(|path| outlives_its_client(request.method(), path.as_str()));
    if !outlives {
        return next.run(request).await;
    }
    match writes.begin().run(next.run(request)).await {
        Ok(response) => response,
        Err(error) => {
            ProblemDetail::internal_sanitized("a write ended abnormally", error).into_response()
        }
    }
}

/// The CORS policy `[serve].cors_allowed_origins` asks for, or none when the key is unset, so a
/// deployment that never opted in answers exactly as one with no CORS at all, `OPTIONS` included.
///
/// Credentials stay off: the API authenticates with a bearer header the page sets itself and
/// never with a cookie. That is why `Authorization` is listed by name, since no wildcard grant
/// covers it, and why `*` is a safe origin here. `Content-Disposition` is not exposed because no
/// response carries one.
pub(crate) fn cors_layer(origins: Option<&CorsOrigins>) -> Option<CorsLayer> {
    use axum::http::{HeaderName, HeaderValue, Method, header};
    use tower_http::cors::AllowOrigin;

    let allow_origin = match origins? {
        CorsOrigins::Any => AllowOrigin::any(),
        CorsOrigins::Exact(list) => AllowOrigin::list(list.iter().filter_map(|origin| {
            match HeaderValue::from_str(origin) {
                Ok(value) => Some(value),
                Err(error) => {
                    // Unreachable for an origin the config validated, whose ASCII serialization
                    // is printable ASCII by construction; logged rather than dropped in silence.
                    tracing::warn!("failed to grant CORS origin '{origin}': {error}");
                    None
                }
            }
        })),
    };
    Some(
        CorsLayer::new()
            .allow_origin(allow_origin)
            .allow_methods([
                Method::GET,
                Method::HEAD,
                Method::POST,
                Method::PUT,
                Method::PATCH,
                Method::DELETE,
            ])
            .allow_headers([
                header::AUTHORIZATION,
                header::CONTENT_TYPE,
                header::IF_MATCH,
                HeaderName::from_static("idempotency-key"),
                HeaderName::from_static("last-event-id"),
            ])
            .expose_headers([header::ETAG, header::RETRY_AFTER, header::WWW_AUTHENTICATE]),
    )
}

/// Convert tower-http's plain-text 413 response to a Problem Detail. Runs as a middleware so the
/// rewrite happens once for every layered route, handlers themselves never produce 413, so any
/// 413 the middleware observes came from the body-limit layer.
pub(crate) async fn rewrite_payload_too_large(
    axum::extract::State(max_body_bytes): axum::extract::State<usize>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let path = request.uri().path().to_string();
    let response = next.run(request).await;
    if response.status() != axum::http::StatusCode::PAYLOAD_TOO_LARGE {
        return response;
    }
    // Don't double-wrap if a handler somehow returned 413 with the spec content-type already.
    let already_problem = response
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("application/problem+json"));
    if already_problem {
        return response;
    }
    ProblemDetail::new(
        ErrorKind::PayloadTooLarge,
        axum::http::StatusCode::PAYLOAD_TOO_LARGE,
        format!("request body exceeds the configured limit of {max_body_bytes} bytes",),
    )
    .instance(path)
    .with("max_body_bytes", serde_json::Value::from(max_body_bytes))
    .into_response()
}

/// Convert axum's plain-text extractor rejections into Problem Details.
///
/// A malformed path segment or query parameter is rejected by the `Path` / `Query` extractor before
/// any handler runs, and axum answers `400 text/plain`. Every other error on this surface is RFC
/// 9457, so a client that parses `application/problem+json` would have one response shape it could
/// not read, for the most ordinary mistake there is. Handled as middleware for the same reason as
/// the 413 rewrite: the alternative is a custom rejection type threaded through every handler
/// signature.
pub(crate) async fn rewrite_plain_bad_request(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let path = request.uri().path().to_string();
    let response = next.run(request).await;
    if response.status() != axum::http::StatusCode::BAD_REQUEST {
        return response;
    }
    let is_plain = response
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_none_or(|value| value.starts_with("text/plain"));
    if !is_plain {
        return response;
    }

    // The rejection text names which parameter failed and why, which is exactly what the caller
    // needs; it is generated by axum from the route definition, not from anything the caller sent.
    let (_, body) = response.into_parts();
    let detail = match axum::body::to_bytes(body, 4096).await {
        Ok(bytes) => String::from_utf8_lossy(&bytes).trim().to_string(),
        Err(_) => String::new(),
    };
    let detail = if detail.is_empty() {
        "invalid path or query parameter".to_string()
    } else {
        detail
    };
    ProblemDetail::new(
        ErrorKind::InvalidBody,
        axum::http::StatusCode::BAD_REQUEST,
        detail,
    )
    .instance(path)
    .into_response()
}

/// Inject RFC 9457's `instance` member into every Problem Detail response body that doesn't
/// already have one. Handled as middleware rather than per-handler to avoid threading a
/// `RequestPath` extractor through every error site.
pub(crate) async fn inject_problem_instance(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let path = request.uri().path().to_string();
    let response = next.run(request).await;
    let is_problem = response
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("application/problem+json"));
    if !is_problem {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    // Strip the stale Content-Length so hyper recomputes it for the rewritten body, which is longer
    // than the original by the injected `instance` field.
    parts.headers.remove(axum::http::header::CONTENT_LENGTH);
    // Problem Details are sub-KB in practice; the cap is a safety net. On failure the status and
    // headers go out with an empty body, since the original stream is already consumed.
    const PROBLEM_DETAIL_BUFFER_BYTES: usize = 64 * meka_base::text::KIB;
    let bytes = match axum::body::to_bytes(body, PROBLEM_DETAIL_BUFFER_BYTES).await {
        Ok(bytes) => bytes,
        Err(error) => {
            tracing::warn!("failed to buffer a problem detail response body: {error}");
            return axum::response::Response::from_parts(parts, axum::body::Body::empty());
        }
    };
    let mut value: serde_json::Value = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(_) => {
            // Body claimed `application/problem+json` but isn't valid JSON; pass through
            // untouched rather than mangle the response.
            return axum::response::Response::from_parts(parts, axum::body::Body::from(bytes));
        }
    };
    if let Some(object) = value.as_object_mut()
        && !object.contains_key("instance")
    {
        object.insert("instance".to_string(), serde_json::Value::String(path));
    }
    let rewritten = match serde_json::to_vec(&value) {
        Ok(bytes) => axum::body::Body::from(bytes),
        Err(error) => {
            tracing::warn!("failed to re-serialize a problem detail response body: {error}");
            axum::body::Body::from(bytes)
        }
    };
    axum::response::Response::from_parts(parts, rewritten)
}

#[cfg(test)]
mod tests;
