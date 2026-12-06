//! The `[serve]` table: what the HTTP host listens on, how it authenticates, and where it announces
//! outcomes.

use std::time::Duration;

use meka_base::config::{ServeConfig, ServeTokenConfig, WebhookConfig, substitute_env};
pub(crate) use meka_runtime::process::DEFAULT_IDLE_TIMEOUT;
/// `[serve].shutdown_drain_timeout` when unset.
const DEFAULT_SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(30);
/// `[serve].stream_reattach_grace` when unset.
const DEFAULT_STREAM_REATTACH_GRACE: Duration = Duration::from_secs(30);
/// `[serve].max_body_bytes` when unset.
const DEFAULT_MAX_BODY_BYTES: usize = 10 * meka_base::text::MIB;
/// `[[serve.webhooks]].timeout` when unset.
const DEFAULT_WEBHOOK_TIMEOUT: Duration = Duration::from_secs(10);

/// `[[serve.tokens]]`, as [`entry_name`] takes it.
const TOKENS: &str = "tokens";
/// `[[serve.webhooks]]`, as [`entry_name`] takes it.
const WEBHOOKS: &str = "webhooks";

/// How an error or a warning names one entry of a `[serve]` list: by its place in the file, counted
/// from 1.
///
/// Never by a value of the entry: a token is a secret, a webhook's URL can carry one, two webhooks
/// can share a host, and the entry a refusal names may hold nothing that parses.
fn entry_name(list: &str, position: usize) -> String {
    format!("`[[serve.{list}]]` entry {position}")
}

/// Scheme + host of a webhook URL, for log lines that run at the default verbosity.
///
/// The path is dropped because it frequently *is* the secret (Slack, Discord, and every other
/// "unguessable URL" webhook). Enough to say where an endpoint is; not enough to call it.
///
/// Parsed rather than split on `"://"` and `'/'`: a URL has three other places to keep a secret (a
/// query, a fragment, and userinfo), and reconstructing from the parsed components keeps only what
/// is named here, so a component nobody thought of cannot ride along.
fn webhook_host(url: &str) -> String {
    let Ok(parsed) = url::Url::parse(url) else {
        return "<malformed>".to_string();
    };
    let Some(host) = parsed.host_str() else {
        return "<malformed>".to_string();
    };
    match parsed.port() {
        Some(port) => format!("{}://{}:{}", parsed.scheme(), host, port),
        None => format!("{}://{}", parsed.scheme(), host),
    }
}
/// Upper bound on `[[serve.webhooks]] max_retries`. See where it is applied for the reasoning.
const MAX_WEBHOOK_RETRIES: u32 = 10;
/// Validated webhook endpoint, with `${ENV}` substitution applied and `secret_file` loaded.
#[derive(Clone)]
pub(crate) struct ResolvedWebhook {
    /// The entry's place in `[[serve.webhooks]]`, counted from 1.
    pub(crate) position: usize,
    pub(crate) url: String,
    pub(crate) secret: Option<String>,
    /// The file `secret` was read from, for the startup advisory about who else can read it.
    pub(crate) secret_file: Option<std::path::PathBuf>,
    pub(crate) events: Vec<String>,
    pub(crate) timeout: std::time::Duration,
    pub(crate) max_retries: u32,
}
// Manual `Debug` so a configured secret never reaches a log line, matching `ResolvedServeToken`.
impl std::fmt::Debug for ResolvedWebhook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResolvedWebhook")
            .field("position", &self.position)
            .field("url", &self.url)
            .field(
                "secret",
                &self
                    .secret
                    .as_ref()
                    .map(|secret| format_args!("[REDACTED len={}]", secret.len()).to_string()),
            )
            .field("events", &self.events)
            .field("timeout", &self.timeout)
            .field("max_retries", &self.max_retries)
            .finish()
    }
}
impl ResolvedWebhook {
    /// The entry as a line at the default verbosity names it: its place, then its scheme and host.
    pub(crate) fn name(&self) -> String {
        format!(
            "{} ({})",
            entry_name(WEBHOOKS, self.position),
            webhook_host(&self.url)
        )
    }

    /// The entry at `position` as `meka serve` runs it, or why it is refused, named by its place.
    fn resolve(position: usize, raw: WebhookConfig) -> Result<Self, String> {
        Self::checked(position, raw)
            .map_err(|reason| format!("{}: {reason}", entry_name(WEBHOOKS, position)))
    }

    /// [`Self::resolve`] with each refusal a reason that names no entry, and never the URL:
    /// expanded, it holds what the operator kept out of the file, and the reason reaches the
    /// server's log.
    fn checked(position: usize, raw: WebhookConfig) -> Result<Self, String> {
        if raw.url.trim().is_empty() {
            return Err("`url` is empty".into());
        }
        let (url, _) = substitute_env("url", &raw.url)?;
        if !url.starts_with("https://") && !url.starts_with("http://") {
            return Err("`url` must start with https:// or http://".into());
        }
        let secret_file = raw.secret_file.clone();
        let secret = match (raw.secret, raw.secret_file) {
            (Some(_), Some(_)) => {
                return Err("`secret` and `secret_file` are both set; pick one".into());
            }
            (Some(inline), None) => {
                let (resolved, _) = substitute_env("secret", &inline)?;
                Some(resolved)
            }
            (None, Some(path)) => {
                let resolved = std::fs::read_to_string(&path)
                    .map(|contents| contents.trim().to_string())
                    .map_err(|error| {
                        format!("failed to read `secret_file` {}: {}", path.display(), error)
                    })?;
                Some(resolved)
            }
            (None, None) => None,
        };
        if raw.events.is_empty() {
            let known = crate::webhook::WebhookEvent::ALL.join(", ");
            return Err(format!(
                "`events` is empty; set it to one or more of: {known}"
            ));
        }
        // Checked here rather than where `[serve]` is parsed: the names are the webhook table's,
        // which `meka_base`, the parser, cannot name.
        for event in &raw.events {
            if !crate::webhook::WebhookEvent::ALL.contains(&event.as_str()) {
                // Refused rather than warned: an endpoint whose only subscription is a typo is
                // silently never called at all.
                return Err(meka_base::text::unknown_name(
                    "event",
                    event,
                    crate::webhook::WebhookEvent::ALL,
                ));
            }
        }
        if secret.as_deref().is_some_and(str::is_empty) {
            // An empty key still produces a well-formed HMAC, so the receiver would see a valid
            // `X-Meka-Signature` computed over nothing and the "unsigned deliveries" warning would
            // not fire. Rejected rather than treated as absent: reaching here means the operator
            // meant to sign, and an env var that resolved to empty is the likeliest cause.
            return Err("the resolved secret is empty".into());
        }
        if raw.timeout == Some(std::time::Duration::ZERO) {
            // reqwest treats a zero timeout as "already elapsed", so every delivery fails its
            // whole retry schedule and the only symptom is a warn per event with no hint why.
            return Err(format!(
                "`timeout = \"0s\"` fails every delivery; omit the field for the default ({})",
                humantime_serde::re::humantime::format_duration(DEFAULT_WEBHOOK_TIMEOUT)
            ));
        }
        Ok(Self {
            position,
            url,
            secret,
            secret_file,
            events: raw.events,
            timeout: raw.timeout.unwrap_or(DEFAULT_WEBHOOK_TIMEOUT),
            // Clamped rather than trusted: each retry holds a task and sleeps, so a config typo of
            // `max_retries = 100000` would keep one alive for days against an endpoint that is
            // plainly not coming back. Ten attempts spans about two minutes of backoff.
            max_retries: raw.max_retries.unwrap_or(3).min(MAX_WEBHOOK_RETRIES),
        })
    }
}
/// `[serve].cors_allowed_origins` once validated: which browser origins are answered with a CORS
/// grant. Absent (the key omitted or empty) means no CORS middleware at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CorsOrigins {
    /// `["*"]`: every origin, sent as the literal wildcard.
    Any,
    /// Exact origins in their ASCII serialization, deduplicated and sorted.
    Exact(Vec<String>),
}
impl CorsOrigins {
    fn resolve(raw: Option<Vec<String>>) -> Result<Option<Self>, String> {
        let raw = raw.unwrap_or_default();
        if raw.is_empty() {
            return Ok(None);
        }
        if raw.iter().any(|entry| entry.trim() == "*") {
            // The named entries beside a `*` would be dead, and a list written that way suggests
            // the operator expected something narrower than "any origin".
            if raw.iter().any(|entry| entry.trim() != "*") {
                return Err(
                    "[serve] `cors_allowed_origins` lists `*` beside other origins; `*` \
                            must be the only entry"
                        .into(),
                );
            }
            return Ok(Some(Self::Any));
        }
        let mut origins = raw
            .iter()
            .map(|entry| resolve_cors_origin(entry))
            .collect::<Result<Vec<_>, _>>()?;
        origins.sort();
        origins.dedup();
        Ok(Some(Self::Exact(origins)))
    }
}
/// One `cors_allowed_origins` entry as a browser sends it in `Origin`.
///
/// The URL parser accepts more than an origin: a path, a query, userinfo and a `*` inside the host
/// all parse, and each would normalize into an entry no browser ever presents. Refused by name so
/// the operator learns at startup that the entry is dead, rather than from a browser's opaque
/// failure. The ASCII serialization is what browsers send: lowercase host, default port dropped,
/// IPv6 compacted, IDNA punycoded.
fn resolve_cors_origin(raw: &str) -> Result<String, String> {
    let entry = raw.trim();
    if entry.is_empty() {
        return Err("[serve] `cors_allowed_origins` has an empty entry".into());
    }
    if entry == "null" {
        return Err(
            "[serve] `cors_allowed_origins` entry 'null' is the opaque origin and cannot be granted"
                .into(),
        );
    }
    let parsed = url::Url::parse(entry).map_err(|error| {
        format!("[serve] `cors_allowed_origins` entry '{entry}' is not an origin: {error}")
    })?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(format!(
            "[serve] `cors_allowed_origins` entry '{entry}' must start with https:// or http://"
        ));
    }
    if parsed.host_str().is_some_and(|host| host.contains('*')) {
        return Err(format!(
            "[serve] `cors_allowed_origins` entry '{entry}' is a pattern; list each origin in full"
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(format!(
            "[serve] `cors_allowed_origins` entry '{entry}' carries credentials; an origin is a \
             scheme, host and port"
        ));
    }
    let extra = if parsed.path() != "/" {
        Some("a path")
    } else if parsed.query().is_some() {
        Some("a query")
    } else if parsed.fragment().is_some() {
        Some("a fragment")
    } else {
        None
    };
    if let Some(extra) = extra {
        return Err(format!(
            "[serve] `cors_allowed_origins` entry '{entry}' has {extra}; an origin is a scheme, \
             host and port"
        ));
    }
    Ok(parsed.origin().ascii_serialization())
}
/// Validated, defaults-filled view of [`ServeConfig`]. Constructed at config-load time by
/// [`ResolvedServeConfig::resolve`].
// Individual fields mirror [`ServeConfig`]; see its per-field documentation.
#[derive(Debug, Clone)]
pub(crate) struct ResolvedServeConfig {
    pub(crate) bind: String,
    pub(crate) cors_allowed_origins: Option<CorsOrigins>,
    pub(crate) idle_timeout: std::time::Duration,
    pub(crate) delete_on_idle: bool,
    pub(crate) shutdown_drain_timeout: std::time::Duration,
    pub(crate) max_concurrent_turns: Option<usize>,
    pub(crate) max_body_bytes: usize,
    /// Whether a 502 carries the provider's own response as a `provider_response` member. On
    /// unless turned off.
    pub(crate) relay_provider_errors: bool,
    /// Whether `/v1/openapi.json` is served. Off unless asked for.
    pub(crate) docs: bool,
    /// How many of a session feed's latest SSE events to retain for `Last-Event-ID` replay.
    pub(crate) stream_replay_events: usize,
    /// How long a streaming turn keeps running after its SSE consumer disconnects, waiting for a
    /// reconnect. Zero cancels the turn the moment the stream drops.
    pub(crate) stream_reattach_grace: std::time::Duration,
    /// How long a queued inbox item is retried for, from its enqueue, before it is given up on.
    /// Zero gives an item up on its first failure.
    pub(crate) inbox_retry_ceiling: std::time::Duration,
    pub(crate) tokens: Vec<ResolvedServeToken>,
    pub(crate) webhooks: Vec<ResolvedWebhook>,
}
/// Validated token entry. The `token` field carries the final secret value with `${ENV}`
/// substitution applied and `token_file` contents loaded; call sites compare against this
/// directly via constant-time equality.
#[derive(Clone)]
pub(crate) struct ResolvedServeToken {
    /// The entry's place in `[[serve.tokens]]`, counted from 1.
    pub(crate) position: usize,
    pub(crate) token: String,
    pub(crate) description: Option<String>,
    pub(crate) scopes: Vec<String>,
    /// Where the token value originated, used at startup to nudge operators away from inline
    /// plaintext. See [`TokenSource`]. Not security-sensitive itself.
    pub(crate) source: TokenSource,
}
impl std::fmt::Debug for ResolvedServeToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResolvedServeToken")
            .field("position", &self.position)
            .field(
                "token",
                &format_args!("[REDACTED len={}]", self.token.len()),
            )
            .field("description", &self.description)
            .field("scopes", &self.scopes)
            .field("source", &self.source)
            .finish()
    }
}
/// Provenance of a configured token. Determines whether `meka serve` emits a `warn!` at startup
/// (inline plaintext) or file-backed.
#[derive(Debug, Clone)]
pub(crate) enum TokenSource {
    /// A value the file states, written plainly or as the default a `${ENV:-default}` fell to;
    /// discouraged outside development.
    Inline,
    /// `token = "${ENV_VAR}"` substituted at config-load time.
    EnvVar,
    /// `token_file = "/path/to/token"` read at config-load time.
    File(std::path::PathBuf),
}
impl ResolvedServeConfig {
    /// Resolve a [`ServeConfig`] (or its absence) into a [`ResolvedServeConfig`] with all
    /// defaults filled and tokens read from disk / env. Errors are returned for caller
    /// configuration problems (both `token` and `token_file` set, env var unset, file missing).
    pub(crate) fn resolve(raw: Option<ServeConfig>) -> Result<Self, String> {
        let raw = raw.unwrap_or_default();
        // Read before the fields below consume `raw`, and through the shared reading so `meka acp`
        // and `meka serve` cannot come to disagree about what a deployment configured to withhold
        // withholds.
        let relay_provider_errors = meka_host::relay_provider_errors(Some(&raw));
        // Through the reading `meka inbox list` shares, so the deadline it prints is this server's.
        let inbox_retry_ceiling = meka_runtime::process::inbox_retry_ceiling(Some(&raw));
        // A zero `max_*` is refused at config time: it would 429 every turn or 413 every request,
        // and "unbounded" is spelled by omitting the field.
        if let Some(0) = raw.max_concurrent_turns {
            return Err(
                "[serve] `max_concurrent_turns = 0` would refuse every turn; omit the field to \
                 disable the cap"
                    .into(),
            );
        }
        if let Some(0) = raw.max_body_bytes {
            return Err(format!(
                "[serve] `max_body_bytes = 0` would refuse every request body; omit the field for \
                 the default ({})",
                meka_base::text::format_size(DEFAULT_MAX_BODY_BYTES)
            ));
        }
        let tokens = raw
            .tokens
            .unwrap_or_default()
            .into_iter()
            .enumerate()
            .map(|(index, entry)| ResolvedServeToken::resolve(index + 1, entry))
            .collect::<Result<Vec<_>, _>>()?;
        let webhooks = raw
            .webhooks
            .unwrap_or_default()
            .into_iter()
            .enumerate()
            .map(|(index, entry)| ResolvedWebhook::resolve(index + 1, entry))
            .collect::<Result<Vec<_>, _>>()?;
        let cors_allowed_origins = CorsOrigins::resolve(raw.cors_allowed_origins)?;
        Ok(Self {
            bind: raw.bind.unwrap_or_else(|| "127.0.0.1:8080".to_string()),
            cors_allowed_origins,
            idle_timeout: raw.idle_timeout.unwrap_or(DEFAULT_IDLE_TIMEOUT),
            delete_on_idle: raw.delete_on_idle.unwrap_or(false),
            shutdown_drain_timeout: raw
                .shutdown_drain_timeout
                .unwrap_or(DEFAULT_SHUTDOWN_DRAIN_TIMEOUT),
            max_concurrent_turns: raw.max_concurrent_turns,
            max_body_bytes: raw.max_body_bytes.unwrap_or(DEFAULT_MAX_BODY_BYTES),
            relay_provider_errors,
            docs: raw.docs.unwrap_or(false),
            // Matches the broadcast channel's capacity: retaining more than the live channel can
            // buffer would let a client replay events a *connected* consumer would have been
            // dropped for missing.
            stream_replay_events: raw.stream_replay_events.unwrap_or(256),
            stream_reattach_grace: raw
                .stream_reattach_grace
                .unwrap_or(DEFAULT_STREAM_REATTACH_GRACE),
            inbox_retry_ceiling,
            tokens,
            webhooks,
        })
    }
}
impl ResolvedServeConfig {
    /// What resolving found worth saying and not refusing: a token or a webhook secret in a file
    /// others can read, a webhook whose deliveries go unsigned or in plaintext. Apart from
    /// [`Self::resolve`], which serving the file asks again on every write, so `meka serve` says
    /// them once, at startup.
    ///
    /// A webhook is named by its place and its host, never its URL: these lines land in logs an
    /// operator may well paste elsewhere, and for a Slack- or Discord-style endpoint the URL path
    /// *is* the credential.
    pub(crate) fn advisories(&self) -> Vec<String> {
        let mut advisories = Vec::new();
        for token in &self.tokens {
            if let TokenSource::File(path) = &token.source
                && let Some(mode) = readable_by_others(path)
            {
                advisories.push(format!(
                    "{entry}: `token_file` '{path}' has mode {mode:04o}; run `chmod 0600` on it",
                    entry = token.name(),
                    path = path.display()
                ));
            }
        }
        for webhook in &self.webhooks {
            let endpoint = webhook.name();
            if let Some(path) = &webhook.secret_file
                && let Some(mode) = readable_by_others(path)
            {
                advisories.push(format!(
                    "{endpoint}: `secret_file` '{path}' has mode {mode:04o}; run `chmod 0600` on \
                     it",
                    path = path.display()
                ));
            }
            if webhook.secret.is_none() {
                advisories.push(format!(
                    "{endpoint} has no `secret`, so its deliveries are unsigned"
                ));
            }
            if webhook.url.starts_with("http://") {
                advisories.push(format!(
                    "{endpoint} uses plaintext http, so its deliveries are not encrypted"
                ));
            }
        }
        advisories
    }
}
impl ResolvedServeToken {
    /// The entry as an error or a warning names it: its place.
    pub(crate) fn name(&self) -> String {
        entry_name(TOKENS, self.position)
    }

    /// The entry at `position` as `meka serve` checks it, or why it is refused, named by its place.
    fn resolve(position: usize, raw: ServeTokenConfig) -> Result<Self, String> {
        Self::checked(position, raw)
            .map_err(|reason| format!("{}: {reason}", entry_name(TOKENS, position)))
    }

    /// [`Self::resolve`] with each refusal a reason that names no entry.
    fn checked(position: usize, raw: ServeTokenConfig) -> Result<Self, String> {
        // Refused rather than granted nothing: a token whose scope is a typo would start the
        // server holding less than its file says, told only in a line of the log.
        if let Some(unknown) = raw
            .scopes
            .iter()
            .find(|scope| !crate::scope::KNOWN_SCOPES.contains(&scope.as_str()))
        {
            return Err(meka_base::text::unknown_name(
                "scope",
                unknown,
                crate::scope::KNOWN_SCOPES,
            ));
        }
        let (token, source) = match (raw.token, raw.token_file) {
            (Some(_), Some(_)) => {
                return Err("`token` and `token_file` are both set; pick one".into());
            }
            (Some(inline), None) => {
                let (resolved, substituted) = substitute_env("token", &inline)?;
                let source = if substituted {
                    TokenSource::EnvVar
                } else {
                    TokenSource::Inline
                };
                (resolved, source)
            }
            (None, Some(path)) => {
                let resolved = std::fs::read_to_string(&path)
                    .map(|s| s.trim().to_string())
                    .map_err(|error| {
                        format!("failed to read `token_file` {}: {}", path.display(), error)
                    })?;
                (resolved, TokenSource::File(path))
            }
            (None, None) => {
                return Err("neither `token` nor `token_file` is set".into());
            }
        };
        if token.is_empty() {
            return Err("the resolved token is empty".into());
        }
        Ok(Self {
            position,
            token,
            description: raw.description,
            scopes: raw.scopes,
            source,
        })
    }
}
/// The mode of `path` when group or others can read it, on Unix; `None` elsewhere, and when the
/// file is private or cannot be read for its metadata.
fn readable_by_others(path: &std::path::Path) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(path).ok()?.permissions().mode() & 0o777;
        (mode & 0o077 != 0).then_some(mode)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

#[cfg(test)]
mod tests;
