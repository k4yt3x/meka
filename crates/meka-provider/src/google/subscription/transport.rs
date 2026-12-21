//! The HTTP client Cloud Code is reached through, shaped as the Antigravity CLI's own: HTTP/1.1,
//! the client's headers in the client's order, its user agent, and a body gzipped past the client's
//! threshold. The token endpoint and Google's userinfo are reached as the CLI's Go client reaches
//! them, with nothing the CLI adds.
//!
//! One thing differs on the wire and cannot be helped here: reqwest adds `Accept: */*` after the
//! headers a request names, which the client being copied does not send and reqwest gives no way to
//! leave out.

use std::io::Write as _;

use meka_base::error::{MekaError, Result};
use reqwest::header;

/// The release of the Antigravity CLI whose requests these are shaped as, and the build number its
/// user agent names as `cl`. Pinned together to the session of that release captured on 2026-12-20,
/// and moved together at each parity check against the client.
const CLIENT_VERSION: &str = "1.6.1";
/// See [`CLIENT_VERSION`].
const CLIENT_BUILD: &str = "1048171266";

/// The user agent of Go's HTTP client, which is all the CLI's token calls and its userinfo read
/// name themselves as.
const GO_USER_AGENT: &str = "Go-http-client/1.1";

/// The smallest body the client gzips: its generate requests are past it, its control calls under
/// it.
const GZIP_MIN_BYTES: usize = 1024;

/// The Antigravity CLI's user agent on this machine.
static USER_AGENT: std::sync::LazyLock<String> =
    std::sync::LazyLock::new(|| user_agent(std::env::consts::OS, std::env::consts::ARCH));

/// The CLI's user agent for an operating system and an architecture as Rust names them, which the
/// client names as Go does.
fn user_agent(os: &str, architecture: &str) -> String {
    let os_type = match os {
        "macos" => "darwin",
        "windows" => "windows",
        _ => "linux",
    };
    let arch = match architecture {
        "aarch64" => "arm64",
        _ => "amd64",
    };
    format!(
        "antigravity/cli/{CLIENT_VERSION} (aidev_client; os_type={os_type}; arch={arch}; \
         cl={CLIENT_BUILD}; auth_method=consumer)"
    )
}

/// The client every request of this backend goes through: HTTP/1.1 alone, as the CLI speaks to
/// Cloud Code and to the token endpoint, with header names written in the case Go writes them.
pub fn http_client() -> Result<reqwest::Client> {
    crate::build_http_client("google-ai-subscription", |builder| {
        builder.http1_only().http1_title_case_headers()
    })
}

/// A request body as it goes on the wire: gzipped when the client would gzip it.
pub(super) struct Payload {
    bytes: Vec<u8>,
    gzipped: bool,
}

impl Payload {
    /// `json`, a serialized body, gzipped from [`GZIP_MIN_BYTES`] up. The gzip header is the one
    /// Go's writer leaves: no modification time, no name, no extra flags and an unknown operating
    /// system, at the default level.
    pub(super) fn from_json(json: String) -> Result<Self> {
        if json.len() < GZIP_MIN_BYTES {
            return Ok(Self {
                bytes: json.into_bytes(),
                gzipped: false,
            });
        }
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        let compressed = encoder
            .write_all(json.as_bytes())
            .and_then(|()| encoder.finish())
            .map_err(|error| MekaError::Provider(format!("failed to gzip the body: {error}")))?;
        Ok(Self {
            bytes: compressed,
            gzipped: true,
        })
    }
}

/// The `Host` a request to `url` names, which goes first as Go writes it; `None` for a URL that
/// does not parse, which the send then refuses in reqwest's own words.
fn host_of(url: &str) -> Option<String> {
    let url = url::Url::parse(url).ok()?;
    let host = url.host_str()?;
    Some(match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    })
}

/// `request` with the `Host` of `url` named first.
fn with_host(request: reqwest::RequestBuilder, url: &str) -> reqwest::RequestBuilder {
    match host_of(url) {
        Some(host) => request.header(header::HOST, host),
        None => request,
    }
}

/// A `POST` of `payload` to `url` on Cloud Code under `access_token`, carrying exactly the client's
/// headers, inserted in the order it sends them.
pub(super) fn post(
    client: &reqwest::Client,
    url: &str,
    access_token: &str,
    payload: &Payload,
) -> reqwest::RequestBuilder {
    let mut request = with_host(client.post(url), url)
        .header(header::USER_AGENT, USER_AGENT.as_str())
        .header(header::CONTENT_LENGTH, payload.bytes.len())
        .header(header::AUTHORIZATION, meka_base::text::bearer(access_token));
    if payload.gzipped {
        request = request.header(header::CONTENT_ENCODING, "gzip");
    }
    request
        .header(header::CONTENT_TYPE, "application/json")
        .header("X-Aicode-Account-Track", "consumer")
        .header(header::ACCEPT_ENCODING, "gzip")
        .body(payload.bytes.clone())
}

/// A `GET` of `url` under `access_token` as Go's HTTP client sends the CLI's read of Google's
/// userinfo.
pub(super) fn get(
    client: &reqwest::Client,
    url: &str,
    access_token: &str,
) -> reqwest::RequestBuilder {
    with_host(client.get(url), url)
        .header(header::USER_AGENT, GO_USER_AGENT)
        .header(header::AUTHORIZATION, meka_base::text::bearer(access_token))
        .header(header::ACCEPT_ENCODING, "gzip")
}

/// A token call as the CLI's Go client sends it: `form` posted to `token_url` as Go encodes one,
/// under exactly the headers Go's client writes for a form.
pub fn token_request(
    client: &reqwest::Client,
    token_url: &str,
    form: &[(&str, &str)],
) -> reqwest::RequestBuilder {
    let body = form_body(form);
    with_host(client.post(token_url), token_url)
        .header(header::USER_AGENT, GO_USER_AGENT)
        .header(header::CONTENT_LENGTH, body.len())
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(header::ACCEPT_ENCODING, "gzip")
        .body(body)
}

/// `form` as Go's `url.Values.Encode` writes it: its pairs sorted by key, a space as `+`, and every
/// byte but a letter, a digit and `-`, `_`, `.`, `~` percent-encoded in upper-case hex. Go's
/// escaping differs from a browser's form encoding in `~` and `*`, so it is written out here.
fn form_body(form: &[(&str, &str)]) -> String {
    fn escape(text: &str, into: &mut String) {
        for byte in text.bytes() {
            match byte {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    into.push(char::from(byte));
                }
                b' ' => into.push('+'),
                _ => into.push_str(&format!("%{byte:02X}")),
            }
        }
    }
    let mut pairs = form.to_vec();
    pairs.sort_by_key(|(key, _)| *key);
    let mut body = String::new();
    for (key, value) in pairs {
        if !body.is_empty() {
            body.push('&');
        }
        escape(key, &mut body);
        body.push('=');
        escape(value, &mut body);
    }
    body
}

#[cfg(test)]
mod tests;
