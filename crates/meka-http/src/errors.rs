//! RFC 9457 Problem Details for HTTP APIs. Every error response from `meka serve` uses this
//! shape, with content type `application/problem+json`. Stable `type` URIs under
//! `https://meka.bot/errors/` act as machine-readable error codes that survive HTTP-status
//! collisions (multiple 404 meanings, multiple 409 meanings); see the HTTP API docs for the full
//! catalog.
//!
//! Mid-stream failures (after the SSE response has started) are emitted as an in-band
//! `turn.failed` SSE event carrying the same JSON shape; this module owns the wire type and
//! `axum` integration for the HTTP-level path.

use std::collections::BTreeMap;

use axum::{
    Json,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use meka_base::error::{INTERNAL_SENTENCE, MekaError, bounded_upstream_body};
use serde::Serialize;
use serde_json::Value;
use utoipa::ToSchema;

/// RFC 9457 Problem Details body. The five core members (`type`, `title`, `status`, `detail`,
/// `instance`) are first-class; Meka-specific extension members ride in `extensions` and get
/// flattened into the top-level JSON object on serialization.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub(crate) struct ProblemDetail {
    /// Stable URI identifying the error class. Always set; opaque to clients beyond exact
    /// comparison. URIs are documented (not dereferenced); clients should never fetch them.
    #[serde(rename = "type")]
    pub(crate) type_uri: String,
    /// Short, human-readable summary. Stable for a given `type_uri`.
    pub(crate) title: String,
    /// HTTP status code that accompanied this response, mirrored into the body for clients that
    /// only see the body.
    pub(crate) status: u16,
    /// Instance-specific message. May vary between occurrences of the same `type_uri`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) detail: Option<String>,
    /// URI (typically a request path) identifying the specific occurrence.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) instance: Option<String>,
    /// Extension members (e.g. `session_id`, `request_id`, `retry_after`). Serialized as
    /// top-level JSON fields via `#[serde(flatten)]`.
    #[serde(flatten)]
    #[schema(value_type = Object)]
    pub(crate) extensions: BTreeMap<String, Value>,
    /// When present, surfaced as an HTTP `Retry-After: <n>` response header (seconds). Not
    /// serialized into the body; [`Self::with_retry_after`] mirrors it into the `retry_after` body
    /// extension for clients that only parse JSON.
    #[serde(skip)]
    #[schema(value_type = Option<u32>)]
    pub(crate) retry_after_seconds: Option<u32>,
}

impl ProblemDetail {
    /// Whether this problem is of `kind`. The kind travels as its type URI, so this is the one
    /// place that comparison is written.
    pub(crate) fn is(&self, kind: ErrorKind) -> bool {
        self.type_uri == kind.type_uri()
    }

    pub(crate) fn new(error: ErrorKind, status: StatusCode, detail: impl Into<String>) -> Self {
        Self {
            type_uri: error.type_uri().to_string(),
            title: error.title().to_string(),
            status: status.as_u16(),
            detail: Some(detail.into()),
            instance: None,
            extensions: BTreeMap::new(),
            retry_after_seconds: None,
        }
    }

    /// Attach the request path as `instance` (RFC 9457's "URI reference that identifies the
    /// specific occurrence").
    #[must_use]
    pub(crate) fn instance(mut self, instance: impl Into<String>) -> Self {
        self.instance = Some(instance.into());
        self
    }

    /// Attach an extension member. Common keys: `session_id`, `turn_id`, `request_id`,
    /// `retry_after`. Caller is responsible for the value's JSON shape.
    #[must_use]
    pub(crate) fn with(mut self, key: impl Into<String>, value: impl Into<Value>) -> Self {
        self.extensions.insert(key.into(), value.into());
        self
    }

    /// Attach the delay as both the `Retry-After: <seconds>` response header and the `retry_after`
    /// body extension. The spec requires the header on every 429 (concurrency limit, idempotency
    /// cache cap); the extension is for clients that only parse JSON. One method rather than one
    /// per half, so no caller can ship a response the two kinds of client disagree about.
    #[must_use]
    pub(crate) fn with_retry_after(mut self, seconds: u32) -> Self {
        self.retry_after_seconds = Some(seconds);
        self.with("retry_after", Value::from(seconds))
    }

    /// Build a 500 Problem Detail whose body carries a generic message while the full error
    /// detail is logged server-side, so the wire response doesn't leak internal details.
    ///
    /// `context` is a short operator-readable description logged alongside the error.
    pub(crate) fn internal_sanitized(context: &str, error: impl std::fmt::Display) -> Self {
        tracing::error!("{context}: {error}");
        Self::new(
            ErrorKind::Internal,
            StatusCode::INTERNAL_SERVER_ERROR,
            INTERNAL_SENTENCE,
        )
    }

    /// The 422 for a request body that did not parse, from every door that parses one.
    ///
    /// One definition so the doors agree on what a parse failure says. The parser's diagnostic
    /// travels because it names the field at fault, and those names are the wire schema rather than
    /// anything internal: a client sending a field the body does not take is told which one, and
    /// the OpenAPI document says what was expected instead. `what` names the endpoint's body, as
    /// in `"turn"` or `"session patch"`.
    pub(crate) fn invalid_body(what: &str, error: impl std::fmt::Display) -> Self {
        Self::new(
            ErrorKind::InvalidBody,
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("invalid {what} request body: {error}"),
        )
    }
}

/// The longest `Retry-After` Meka will relay from an upstream: one hour.
///
/// Not a judgment about how long a client should wait, which is the upstream's to make, but a
/// bound on what Meka will repeat: `parse_retry_after` returns whatever the header said, and a
/// header saying a year is a broken or hostile upstream steering every client of this server into a
/// stall. An hour is far past any real rate-limit window and far short of that.
const RELAYED_RETRY_AFTER_CAP: std::time::Duration = std::time::Duration::from_secs(60 * 60);

pub(crate) use meka_base::error::ErrorKind;

/// A refusal whose remedy is a command, worded with this API's route where its display names
/// the shell's: the one place every route words them, so a refusal reads the same whichever route
/// raised it. `None` for every other error, whose sentence is the same on every surface.
fn api_sentence(error: &MekaError) -> Option<String> {
    Some(match error {
        MekaError::McpCredentialInTheWay {
            server_name,
            obstacle,
        } => {
            let remedy = match obstacle {
                meka_base::error::McpCredentialObstacle::BearerOverridesLogin => {
                    format!("`POST /v1/mcp/{server_name}/logout`")
                }
                meka_base::error::McpCredentialObstacle::LeftFromRemovedServer => {
                    format!("`DELETE /v1/mcp/{server_name}`")
                }
            };
            obstacle.sentence(server_name, &remedy)
        }
        MekaError::AccountLoginRequired { account } => format!(
            "account '{account}' has no stored credential; log in with \
             `POST /v1/accounts/{account}/login`"
        ),
        MekaError::AccountLoginSpent { account, .. } => format!(
            "account '{account}' must sign in again; log in with \
             `POST /v1/accounts/{account}/login`"
        ),
        MekaError::AccountCredentialGone { account } => format!(
            "account '{account}' was renamed or removed while in use; read the file again with \
             `POST /v1/config/reload`"
        ),
        MekaError::ProfileNotServed { name } => format!(
            "this session was moved to profile '{name}' after the server read `config.toml`; read \
             the file again with `POST /v1/config/reload`"
        ),
        MekaError::ImportNamesUnknownProfile { name, known } => format!(
            "{}; the archive names it, so add it with `POST /v1/profiles` first",
            meka_base::text::unknown_name("profile", name, known)
        ),
        MekaError::ImportNamesNoProfile => "this archive names no profile and no default profile \
                                            is set; make one the default with `PATCH \
                                            /v1/profiles/{name}` and `\"default\": true`"
            .to_string(),
        MekaError::ImportNamesUnknownProject { name, known } => format!(
            "{}; the archive names it, so add it with `POST /v1/projects` first",
            meka_base::text::unknown_name("project", name, known)
        ),
        MekaError::McpLoginRequired { server_name } => format!(
            "MCP server '{server_name}' has no OAuth credentials for its URL; log in with \
             `POST /v1/mcp/{server_name}/login`"
        ),
        MekaError::McpSecretForAnotherUrl {
            server_name,
            secret,
            stored_for,
        } => {
            let key = match secret {
                meka_base::error::McpSecretKind::Bearer => "auth_token",
                meka_base::error::McpSecretKind::ClientSecret => "client_secret",
            };
            secret.sentence(
                server_name,
                stored_for.as_deref(),
                &format!("`POST /v1/mcp/{server_name}/login` and `{key}`"),
            )
        }
        MekaError::ProfileDefaultStillNeeded { name, remaining } => format!(
            "'{name}' is the default profile and {remaining} would remain; make one of them the \
             default first with `PATCH /v1/profiles/{{name}}` and `\"default\": true`",
            remaining = remaining.join(", ")
        ),
        MekaError::AccountCredentialKind {
            account,
            backend,
            key_given: true,
        } => format!(
            "'{account}' is on '{backend}', which logs in through the browser and takes no API \
             key; drop `api_key`"
        ),
        MekaError::AccountCredentialKind {
            account,
            backend,
            key_given: false,
        } => format!("'{account}' is on '{backend}', which takes an API key; send it as `api_key`"),
        MekaError::AccountCredentialLeftOver { account } => format!(
            "'{account}' has a stored credential left over from a removed account; clear it first \
             with `DELETE /v1/accounts/{account}`"
        ),
        MekaError::ProfileNamesNoModel { profile } => {
            format!("profile '{profile}' names no model; give it one as `model`")
        }
        MekaError::ProfileReadsNoImages { profile } => format!(
            "profile '{profile}' does not read images; turn its `vision` on with \
             `PATCH /v1/profiles/{profile}` and `\"vision\": true`"
        ),
        MekaError::ProfileRecordedBySessions { profile, sessions } => format!(
            "{sessions} session(s) already record the profile '{profile}'; move them first with \
             `PATCH /v1/sessions/{{id}}` and `profile`"
        ),
        // The shell's sentence names `meka account add` and `meka profile use`, which a client
        // managing the installation over HTTP cannot run, where it can `POST /v1/accounts`,
        // `POST /v1/profiles` and set `"default": true` on a `PATCH`.
        MekaError::ProfileUnselected(refusal) => {
            use meka_base::error::{ProfileRefusal, ProfileRequest};
            match refusal {
                ProfileRefusal::NoProfiles => "no profile configured; add an account with `POST \
                                               /v1/accounts`, then a profile with `POST \
                                               /v1/profiles`"
                    .to_string(),
                ProfileRefusal::NoDefault { configured } => format!(
                    "multiple profiles configured ({}) and no `default_profile`; pick one with \
                     `PATCH /v1/profiles/{{name}}` and `\"default\": true`",
                    configured.join(", ")
                ),
                ProfileRefusal::Unknown {
                    requested,
                    source,
                    configured,
                } => format!(
                    "{}; {}",
                    meka_base::text::unknown_name("profile", requested, configured),
                    match (source, configured.is_empty()) {
                        (_, true) => "add one with `POST /v1/profiles`",
                        (ProfileRequest::Flag, false) => {
                            "the server was started with `--profile`; restart it with a \
                             configured name"
                        }
                        (ProfileRequest::DefaultProfile, false) => {
                            "point `default_profile` at one with `PATCH /v1/profiles/{name}` and \
                             `\"default\": true`"
                        }
                    }
                ),
            }
        }
        MekaError::ProfilePinnedBySubagents { profile, under } => {
            meka_base::error::profile_pinned_sentence(profile, under, "`DELETE /v1/sessions/{id}`")
        }
        // The process's sentence names turns, and on this API every route is refused alike.
        MekaError::Leaving => "the server is shutting down".to_string(),
        _ => return None,
    })
}

/// What this API says about `error`: [`api_sentence`]'s wording where a refusal names a remedy,
/// the sentence every surface shares otherwise. For a route that reports an error inside a body
/// rather than as the problem it answers with.
pub(crate) fn api_wording(error: &MekaError) -> String {
    api_sentence(error).unwrap_or_else(|| error.sentence())
}

/// Log a failure for the operator, with the upstream's text where it has one.
pub(crate) fn log_failure(error: &MekaError) {
    let kind = error.kind();
    match error {
        MekaError::Provider(message)
        | MekaError::InvalidRequest(message)
        | MekaError::StreamError(message)
        | MekaError::RetryableProvider { message, .. }
        | MekaError::ProviderExhausted { message, .. } => {
            tracing::warn!("provider error: {message}");
        }
        MekaError::AccountLoginSpent { .. } => tracing::warn!("{error}"),
        MekaError::ContextOverflow(message) => tracing::warn!("context overflow: {message}"),
        MekaError::OutputCapTooLarge { message, .. } => {
            tracing::warn!("context overflow over the output cap: {message}");
        }
        MekaError::McpTurnGated { .. } => tracing::warn!("mcp gate declined a turn: {error}"),
        // Their sentence sends the operator here for the reason, which the error's own words are.
        MekaError::McpServerDisabled { .. } | MekaError::McpReconnectFailed { .. } => {
            tracing::warn!("{error}");
        }
        MekaError::Installation(message) => tracing::error!("installation error: {message}"),
        other if kind == ErrorKind::Internal => {
            tracing::error!("unhandled agent error mapped to 500: {other}");
        }
        _ => {}
    }
}

/// The status each catalog entry answers with where the kind alone decides it. Two vary by site
/// and take their common one here: `Idempotency` is 429 at the cache cap, and `InvalidBody` is
/// 400 for a path or query the router refused; those sites say so themselves.
pub(crate) fn status_of(kind: ErrorKind) -> StatusCode {
    match kind {
        ErrorKind::Auth => StatusCode::UNAUTHORIZED,
        ErrorKind::AuthScope | ErrorKind::SessionPermission => StatusCode::FORBIDDEN,
        ErrorKind::SessionNotFound | ErrorKind::NotFound | ErrorKind::RequestNotFound => {
            StatusCode::NOT_FOUND
        }
        ErrorKind::SessionLocked
        | ErrorKind::SessionNotLoaded
        | ErrorKind::SubagentNotRunning
        | ErrorKind::TurnInFlight
        | ErrorKind::TurnCanceled
        | ErrorKind::Idempotency
        | ErrorKind::InboxAppended
        | ErrorKind::TurnMismatch
        | ErrorKind::StoreReadOnly
        | ErrorKind::InstructionsOverridden
        | ErrorKind::AccountInUse => StatusCode::CONFLICT,
        ErrorKind::PreconditionFailed => StatusCode::PRECONDITION_FAILED,
        ErrorKind::PayloadTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
        ErrorKind::InvalidBody | ErrorKind::SessionNotDrivable | ErrorKind::RequestTooLarge => {
            StatusCode::UNPROCESSABLE_ENTITY
        }
        ErrorKind::ConcurrencyLimit => StatusCode::TOO_MANY_REQUESTS,
        ErrorKind::Provider
        | ErrorKind::ProviderUnavailable
        | ErrorKind::ProviderExhausted
        | ErrorKind::ContextOverflow
        | ErrorKind::OutputCapTooLarge => StatusCode::BAD_GATEWAY,
        ErrorKind::McpUnavailable | ErrorKind::ShuttingDown => StatusCode::SERVICE_UNAVAILABLE,
        ErrorKind::StreamDetached | ErrorKind::SseLag | ErrorKind::Internal => {
            StatusCode::INTERNAL_SERVER_ERROR
        }
    }
}

impl IntoResponse for ProblemDetail {
    fn into_response(self) -> Response {
        let status = StatusCode::from_u16(self.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let retry_after = self.retry_after_seconds;
        let mut response = (status, Json(&self)).into_response();
        // RFC 9457 mandates `application/problem+json` instead of axum's default
        // `application/json`.
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("application/problem+json"),
        );
        if let Some(seconds) = retry_after
            && let Ok(value) = header::HeaderValue::from_str(&seconds.to_string())
        {
            response.headers_mut().insert(header::RETRY_AFTER, value);
        }
        // RFC 9110 §15.5.2: 401 responses MUST include WWW-Authenticate.
        if status == StatusCode::UNAUTHORIZED {
            response.headers_mut().insert(
                header::WWW_AUTHENTICATE,
                header::HeaderValue::from_static(r#"Bearer realm="meka""#),
            );
        }
        response
    }
}

impl ProblemDetail {
    /// Best-effort mapping from internal `MekaError` to a Problem Detail. Used by handlers that
    /// propagate agent-layer errors back to the client. Variants without a dedicated HTTP shape
    /// land on `internal` (500). Refine on demand as new error paths surface.
    ///
    /// `relay_provider_errors` is `[serve] relay_provider_errors`, and it decides whether the five
    /// upstream arms attach the provider's own response as a `provider_response` extension member.
    /// It does not touch `detail`, which is Meka's own sentence and identical in both states. A
    /// parameter rather than a `From` impl precisely so it cannot be forgotten: a `.into()` that
    /// silently picked one policy is how a deployment configured to withhold would have gone on
    /// publishing from whichever call site missed the memo.
    ///
    /// Deliberately not extended to [`MekaError::McpTurnGated`], whose reasons are Meka's own
    /// subprocess text rather than a provider's response; see the key's own documentation.
    ///
    /// The failure is logged here, where it is concluded, whatever the surface shows: the
    /// upstream's text goes to the log unconditionally, and a fault that reaches a caller as a 500
    /// is the operator's to read about there. Another view of a failure concluded elsewhere is
    /// [`Self::for_logged_error`], so each is logged once.
    pub(crate) fn for_error(error: &MekaError, relay_provider_errors: bool) -> Self {
        log_failure(error);
        Self::for_logged_error(error, relay_provider_errors)
    }

    /// [`Self::for_error`] for a failure already logged where it was concluded: a turn's, by the
    /// terminal every turn records; an inbox item's, by the scheduler that gave it up or deferred
    /// it.
    pub(crate) fn for_logged_error(error: &MekaError, relay_provider_errors: bool) -> Self {
        let kind = error.kind();
        let mut problem = Self::new(kind, status_of(kind), api_wording(error));
        // An extension member rather than a replacement for `detail`, because the two carry
        // different things and neither substitutes for the other. `detail` is Meka's own sentence
        // and for a context overflow it is the entire remedy ("compact it before retrying"), which
        // relaying by overwrite would have deleted in exchange for a JSON blob. A client wanting to
        // branch on the upstream's error type also wants one well-known field, not prose to parse.
        if relay_provider_errors && let Some(body) = error.upstream_body() {
            problem = problem.with(
                "provider_response",
                Value::from(bounded_upstream_body(body)),
            );
        }
        match error {
            MekaError::RetryableProvider {
                retry_after: Some(delay),
                ..
            }
            | MekaError::ProviderExhausted {
                resets_after: Some(delay),
                ..
            // Worth relaying because it is fresh rather than spent: read from the headers of the
            // final attempt, after which the agent loop gives up rather than sleeping again, so
            // nothing has elapsed against it. Clamped, because `parse_retry_after` relays
            // whatever the header said and a broken or hostile upstream can say a year; `u32`
            // seconds is what `ProblemDetail` carries, so an unclamped `u64` would wrap rather
            // than saturate.
            } => problem.with_retry_after(
                u32::try_from(delay.min(&RELAYED_RETRY_AFTER_CAP).as_secs()).unwrap_or(u32::MAX),
            ),
            MekaError::McpTurnGated { servers } => {
                let names: Vec<&str> = servers.iter().map(|(name, _)| name.as_str()).collect();
                problem.with("servers", Value::from(names))
            }
            MekaError::SessionLocked(id) | MekaError::SessionNotFound(id) => {
                problem.with("session_id", id.to_string())
            }
            _ => problem,
        }
    }
}

#[cfg(test)]
mod tests;
