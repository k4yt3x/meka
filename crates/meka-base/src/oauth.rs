//! What a browser login shares, an account's and an MCP server's alike: the PKCE material and state
//! it mints, the request its loopback listener reads, and how it reaches the person who completes
//! it. Also the bound on a token refresh, which the wait for another process's refresh is measured
//! from, and the reading of the scopes a token response states.

use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use sha2::{Digest, Sha256};

use crate::error::Result;

/// How long an OAuth refresh round trip may take before it is abandoned.
///
/// A whole-request deadline is right here in a way it never is for a turn: this is a small request
/// to a well-known endpoint and nothing legitimate about it takes minutes. It also runs behind the
/// gate that serializes a profile's refreshes, and *inside* `complete`/`stream` via
/// `ensure_valid_credential`, so a token endpoint that accepts the connection and then goes quiet
/// would otherwise hold both the next refresher and the user's turn in progress.
///
/// It cannot usefully go below `CONNECT_TIMEOUT`, which is the trap in tightening it: reqwest's
/// per-request `timeout` runs from the start of connecting, not from the request being sent, so a
/// value under 30 seconds would abandon a connection this same client is still willing to spend 30
/// seconds establishing. The two numbers being equal means a slow connect can consume the whole
/// refresh budget, which is the correct precedence: the total is what bounds the user's wait.
pub const REFRESH_TIMEOUT: Duration = Duration::from_secs(30);
/// The scopes a token response states: its `scope`, a space-delimited list (RFC 6749 §3.3), in
/// the issuer's order. `None` when the response names none, which a blank `scope` does too.
pub fn stated_scopes(scope: Option<&str>) -> Option<Vec<String>> {
    let scopes: Vec<String> = scope?
        .split(' ')
        .filter(|scope| !scope.is_empty())
        .map(str::to_string)
        .collect();
    (!scopes.is_empty()).then_some(scopes)
}
/// A token response's `scope` for [`stated_scopes`]: the string, and nothing for a value of
/// another type, which Claude Code 2.1.334 reads as stating no scope while it keeps the token.
/// Failing the whole response over it would lose a grant the issuer has already rotated.
pub fn deserialize_stated_scope<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::Deserialize;
    Ok(match serde_json::Value::deserialize(deserializer)? {
        serde_json::Value::String(scope) => Some(scope),
        _ => None,
    })
}
/// A PKCE verifier and its S256 challenge, for a login's authorization request.
pub fn generate_pkce_pair() -> Result<(String, String)> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(std::io::Error::from)?;
    let code_verifier = URL_SAFE_NO_PAD.encode(bytes);
    let digest = Sha256::digest(code_verifier.as_bytes());
    let code_challenge = URL_SAFE_NO_PAD.encode(digest);
    Ok((code_verifier, code_challenge))
}
/// A fresh `state` value for a login's authorization request.
pub fn generate_state() -> Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(std::io::Error::from)?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

/// How long one connection to a login's loopback listener has to send its request's head.
///
/// Bounded apart from the login's own deadline because a listener reads one connection at a time:
/// a connection that never sends, a browser's speculative one or any local client's, would
/// otherwise hold the real callback behind it until the login timed out.
const CALLBACK_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// The most of one request on a login's callback port that is read before it is refused: room for
/// a browser's cookies, which can pass 4 KiB, and a bound on a client that never stops sending.
const MAX_CALLBACK_REQUEST_BYTES: usize = 64 * crate::text::KIB;

/// What one connection to a login's loopback listener sent.
pub enum CallbackRequest {
    /// The request's head, through the blank line that ends it.
    Head(Vec<u8>),
    /// More than [`MAX_CALLBACK_REQUEST_BYTES`] without the head ending.
    Oversized,
    /// The connection closed, failed or went quiet first, so there is nothing to answer and the
    /// wait goes on.
    Abandoned,
}

/// Read the head of the request on `stream`; `None` once the login's deadline passes, which ends
/// the login rather than this connection.
pub async fn read_callback_request(
    stream: &mut tokio::net::TcpStream,
    login_deadline: tokio::time::Instant,
) -> Option<CallbackRequest> {
    use tokio::io::AsyncReadExt;
    const HEAD_END: &[u8] = b"\r\n\r\n";
    let connection_deadline =
        login_deadline.min(tokio::time::Instant::now() + CALLBACK_REQUEST_TIMEOUT);
    let mut buffer = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    loop {
        if buffer
            .windows(HEAD_END.len())
            .any(|window| window == HEAD_END)
        {
            return Some(CallbackRequest::Head(buffer));
        }
        if buffer.len() >= MAX_CALLBACK_REQUEST_BYTES {
            return Some(CallbackRequest::Oversized);
        }
        match tokio::time::timeout_at(connection_deadline, stream.read(&mut chunk)).await {
            Ok(Ok(0)) => {
                let complete = buffer
                    .windows(HEAD_END.len())
                    .any(|window| window == HEAD_END);
                return Some(if complete {
                    CallbackRequest::Head(buffer)
                } else {
                    CallbackRequest::Abandoned
                });
            }
            Ok(Ok(read)) => buffer.extend(chunk.iter().take(read)),
            Ok(Err(error)) => {
                tracing::debug!("failed to read a request on the login's callback port: {error}");
                return Some(CallbackRequest::Abandoned);
            }
            Err(_) if tokio::time::Instant::now() >= login_deadline => return None,
            Err(_) => return Some(CallbackRequest::Abandoned),
        }
    }
}

/// The `state` a request on a login's callback port carries in its query, if any. Asked before a
/// request that reports an error or lacks a code is allowed to end the login: one that does not
/// carry this login's state is not its answer, whoever sent it.
pub fn callback_state(request_head: &str) -> Option<String> {
    let target = request_head.lines().next()?.split_whitespace().nth(1)?;
    let (_, query) = target.split_once('?')?;
    url::form_urlencoded::parse(query.as_bytes())
        .find(|(key, _)| key == "state")
        .map(|(_, value)| value.into_owned())
}

/// What a pasted line is taken as, when a browser login takes one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Paste {
    /// The URL the browser was sent to, for a browser that could not reach the listener.
    CallbackUrl,
    /// The code the authorization page shows, where no browser is sent back at all.
    AuthorizationCode,
}

/// What completes a browser login once its URL is out: a loopback listener awaited for some
/// seconds, a pasted line, or both raced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Completion {
    /// How long the listener is held for the browser to be sent back, when one is held.
    pub listener_seconds: Option<u64>,
    /// What a pasted line is read as, when one is read.
    pub paste: Option<Paste>,
}

/// How a browser login reaches the person who has to complete it: an account's, which `meka
/// account add` and `login` run, and an MCP server's, which `meka mcp login` runs.
///
/// Three sides exist. The terminal prints the URL and reads a line from stdin; the screen puts
/// both in one question; a request on the HTTP API carries the URL out and a paste back in. A
/// host that has none installed refuses a server whose stored credential is missing with the
/// command as the remedy, rather than printing a URL to a terminal nobody is watching.
#[async_trait::async_trait]
pub trait LoginPrompt: Send + Sync {
    /// Show `url` to the person who has to authorize, who opens it where they choose.
    fn authorize_at(&self, url: &str);
    /// Say what completes the login now that the URL is out.
    fn awaiting(&self, completion: Completion);
    /// Whether a pasted line can be read beside a listener: a terminal on stdin, for a browser
    /// that cannot reach the listener because Meka runs on another host. A login with no
    /// listener reads one regardless, since nothing else can complete it.
    fn accepts_paste(&self) -> bool;
    /// One pasted line. `Ok(None)` means nothing will ever be pasted (stdin closed), which leaves
    /// a listener waiting alone.
    async fn read_pasted_line(&self) -> std::result::Result<Option<String>, String>;
    /// A pasted line that did not carry what the login needs, with why, so the person can paste
    /// again.
    fn paste_refused(&self, reason: &str);
}

#[cfg(test)]
mod tests;
