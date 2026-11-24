//! The scope catalog and the check every authenticated handler runs against it.
//!
//! Scopes gate verbs, not rows: there are no tenants, so every configured token shares one session
//! namespace and a scope only decides which endpoints a token may reach. See
//! [`crate::host::http::auth`] for how a token resolves to a [`Principal`].
//!
//! The catalog lives here rather than next to the router because two very distant places need to
//! agree on it: the handlers, which demand a scope, and config resolution, which warns about a
//! configured scope no handler will ever ask for.

use axum::http::StatusCode;

use super::{
    auth::Principal,
    errors::{ErrorKind, ProblemDetail},
};

/// Every scope Meka recognizes.
///
/// Session-scoped operations (turns, compaction, rewind, export, background tasks) sit under
/// `sessions:*`, because the thing being read or changed is one conversation. The stores Meka owns
/// process-wide get their own pairs, so an operator can hand a bridge the ability to run turns
/// without also handing it the ability to empty the memory store.
///
/// Kept sorted, and kept in lockstep with the scope table in the HTTP API docs and the `bearerAuth`
/// description in [`crate::host::http::openapi`].
pub(crate) const KNOWN_SCOPES: &[&str] = &[
    "config:r",
    "config:w",
    "mcp:r",
    "mcp:w",
    "memory:r",
    "memory:w",
    "schedule:r",
    "schedule:w",
    "sessions:r",
    "sessions:w",
    "skills:r",
    "skills:w",
];

/// Scopes that admit the server-level discovery endpoints (`/v1/info`, `/v1/skills`, `/v1/mcp`,
/// `/v1/profiles`).
///
/// Any read scope is enough, deliberately: a token configured with `sessions:r` so a client can
/// list sessions should also be able to see which model it is talking to, without an operator
/// having to also grant `mcp:r` and `skills:r` for what is not sensitive information.
pub(crate) const ANY_READ_SCOPES: &[&str] = &[
    "sessions:r",
    "mcp:r",
    "skills:r",
    "memory:r",
    "schedule:r",
    "config:r",
];

// `ProblemDetail` is ~128 bytes and only constructed on the rejection path. Same trade-off as
// `extract_bearer` in auth.rs; see the rationale there.
/// Require one named scope. The rejection names the missing scope, so a client that gets a 403
/// learns what to ask its operator for rather than having to diff against the docs.
pub(crate) fn require(principal: &Principal, scope: &str) -> Result<(), ProblemDetail> {
    if principal.has_scope(scope) {
        return Ok(());
    }
    Err(ProblemDetail::new(
        ErrorKind::AuthScope,
        StatusCode::FORBIDDEN,
        format!("scope '{scope}' is required"),
    ))
}

/// Require at least one of `scopes`. Used by the discovery endpoints; see [`ANY_READ_SCOPES`].
pub(crate) fn require_any(principal: &Principal, scopes: &[&str]) -> Result<(), ProblemDetail> {
    if scopes.iter().any(|scope| principal.has_scope(scope)) {
        return Ok(());
    }
    let names = scopes
        .iter()
        .map(|scope| format!("'{scope}'"))
        .collect::<Vec<_>>()
        .join(", ");
    Err(ProblemDetail::new(
        ErrorKind::AuthScope,
        StatusCode::FORBIDDEN,
        format!("one of {names} is required"),
    ))
}

/// A scope a handler requires, as a type: the requirement is the handler's signature rather than a
/// call it has to remember to make, so a handler that takes a [`Scoped`] cannot run without it.
pub(crate) trait Required: Send + Sync + 'static {
    /// Any one of these admits the caller.
    const SCOPES: &'static [&'static str];
}

/// `config.toml`'s accounts, profiles and MCP servers, and the instructions file: the
/// installation itself.
pub(crate) struct ConfigRead;
/// Writes to the same. The widest grant on the API: an MCP server added as a command runs that
/// command as the user `meka serve` runs as.
pub(crate) struct ConfigWrite;
pub(crate) struct McpRead;
pub(crate) struct McpWrite;
pub(crate) struct MemoryRead;
pub(crate) struct MemoryWrite;
pub(crate) struct ScheduleRead;
pub(crate) struct ScheduleWrite;
pub(crate) struct SessionsRead;
pub(crate) struct SessionsWrite;
pub(crate) struct SkillsRead;
pub(crate) struct SkillsWrite;
/// Any read scope at all: the read-only surfaces that describe the server rather than a store.
pub(crate) struct AnyRead;

impl Required for ConfigRead {
    const SCOPES: &'static [&'static str] = &["config:r"];
}
impl Required for ConfigWrite {
    const SCOPES: &'static [&'static str] = &["config:w"];
}
impl Required for McpRead {
    const SCOPES: &'static [&'static str] = &["mcp:r"];
}
impl Required for McpWrite {
    const SCOPES: &'static [&'static str] = &["mcp:w"];
}
impl Required for MemoryRead {
    const SCOPES: &'static [&'static str] = &["memory:r"];
}
impl Required for MemoryWrite {
    const SCOPES: &'static [&'static str] = &["memory:w"];
}
impl Required for ScheduleRead {
    const SCOPES: &'static [&'static str] = &["schedule:r"];
}
impl Required for ScheduleWrite {
    const SCOPES: &'static [&'static str] = &["schedule:w"];
}
impl Required for SessionsRead {
    const SCOPES: &'static [&'static str] = &["sessions:r"];
}
impl Required for SessionsWrite {
    const SCOPES: &'static [&'static str] = &["sessions:w"];
}
impl Required for SkillsRead {
    const SCOPES: &'static [&'static str] = &["skills:r"];
}
impl Required for SkillsWrite {
    const SCOPES: &'static [&'static str] = &["skills:w"];
}
impl Required for AnyRead {
    const SCOPES: &'static [&'static str] = ANY_READ_SCOPES;
}

/// The caller, admitted for `R`. Extracting it is the scope check.
pub(crate) struct Scoped<R: Required> {
    pub(crate) principal: Principal,
    required: std::marker::PhantomData<R>,
}

impl<S, R> axum::extract::FromRequestParts<S> for Scoped<R>
where
    S: Send + Sync,
    R: Required,
{
    type Rejection = ProblemDetail;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _state: &S,
    ) -> Result<Self, Self::Rejection> {
        // The auth layer puts the principal on every authenticated route; a route without one is a
        // routing mistake, not a caller's, and says so as a 500 rather than a 403.
        let principal = parts
            .extensions
            .get::<Principal>()
            .cloned()
            .ok_or_else(|| {
                ProblemDetail::new(
                    ErrorKind::Internal,
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "no principal on an authenticated route",
                )
            })?;
        admitted(&principal, R::SCOPES)?;
        Ok(Self {
            principal,
            required: std::marker::PhantomData,
        })
    }
}

/// The single-scope wording for a single scope, the any-of wording otherwise.
fn admitted(principal: &Principal, scopes: &[&str]) -> Result<(), ProblemDetail> {
    match scopes {
        [scope] => require(principal, scope),
        _ => require_any(principal, scopes),
    }
}

/// The configured scopes no handler will ever demand, each said with the scopes there are.
///
/// Said rather than refused, in both directions: refusing would mean a config written for a newer
/// Meka cannot start an older binary, and staying silent would mean a plausible typo like
/// `sessions:write` grants nothing at all while looking like it grants everything.
pub(crate) fn unknown_scopes(scopes: &[String]) -> Vec<String> {
    scopes
        .iter()
        .filter(|scope| !KNOWN_SCOPES.contains(&scope.as_str()))
        .map(|scope| meka_base::text::unknown_name("scope", scope, KNOWN_SCOPES))
        .collect()
}

#[cfg(test)]
mod tests;
