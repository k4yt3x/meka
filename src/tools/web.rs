//! The web tool: `web_fetch`, an HTTP GET with HTML-to-markdown conversion or a multimodal image
//! return.

use std::sync::LazyLock;

use async_trait::async_trait;
use futures::StreamExt;
use html2md::rewrite_html_custom_with_url;
use meka_base::{
    config::{MinTlsVersion, WebClientConfig},
    error::{MekaError, Result},
    image::{ImageHandling, classify_content_type},
    permission::Permission,
};
use meka_provider::ToolDefinition;

use super::{
    Tool, ToolOutput,
    util::{
        compile_user_regex, optional_object, optional_str, redirects_to_scratchpad, require_str,
    },
};
use crate::tools::util::build_image_tool_output;

/// The two switches that keep a fetch from an address, and which of them refuses a given one.
///
/// One guard for both because they hold the same three doors: the URL `web_fetch` is given, every
/// redirect hop the client follows, and every name the client resolves. The private switch is
/// `[web].refuse_private_destinations`; the own-address switch is `[permissions].network =
/// "remote"`, under which `web_fetch` reaches other machines alone, as the shell does.
#[derive(Debug, Clone, Copy)]
struct DestinationGuard {
    refuse_private: bool,
    refuse_own: bool,
}

impl DestinationGuard {
    /// Whether either switch is on, which is what decides whether the client's resolver and
    /// redirect policy judge at all.
    fn is_on(self) -> bool {
        self.refuse_private || self.refuse_own
    }

    /// The switch that refuses `address`, named as the user set it, or `None` where the address
    /// is admitted. The private switch answers first where both are on, since every own address
    /// is a private one and that switch is the broader setting.
    fn refusal(self, address: std::net::IpAddr) -> Option<&'static str> {
        if self.refuse_private && is_private_destination(address) {
            return Some("`[web].refuse_private_destinations`");
        }
        if self.refuse_own && is_own_address(address) {
            return Some("`[permissions].network = \"remote\"`");
        }
        None
    }
}

/// The redirect policy: `0` follows no redirect and returns the 3xx as the response, any other
/// cap follows that many hops. With a guard on, a hop naming a refused literal address is refused
/// as well; a hop naming a host is judged by the resolver when it connects.
fn redirect_policy(max_redirects: usize, guard: DestinationGuard) -> reqwest::redirect::Policy {
    if !guard.is_on() {
        return if max_redirects == 0 {
            reqwest::redirect::Policy::none()
        } else {
            reqwest::redirect::Policy::limited(max_redirects)
        };
    }
    reqwest::redirect::Policy::custom(move |attempt| {
        if max_redirects == 0 {
            return attempt.stop();
        }
        if attempt.previous().len() > max_redirects {
            return attempt.error("too many redirects");
        }
        match refused_literal_destination(attempt.url().as_str(), guard) {
            Some((address, switch)) => {
                attempt.error(format!("a redirect to {address}, which {switch} refuses"))
            }
            None => attempt.follow(),
        }
    })
}

/// The address a URL names outright and the switch that refuses it, when it names a refused one:
/// the door for a literal, which hyper connects to without resolving. A host name answers `None`
/// here and is judged by the guard's resolver when it is resolved.
fn refused_literal_destination(
    url: &str,
    guard: DestinationGuard,
) -> Option<(std::net::IpAddr, &'static str)> {
    let address = match url::Url::parse(url).ok()?.host()? {
        url::Host::Ipv4(address) => std::net::IpAddr::V4(address),
        url::Host::Ipv6(address) => std::net::IpAddr::V6(address),
        url::Host::Domain(_) => return None,
    };
    guard.refusal(address).map(|switch| (address, switch))
}

/// The resolver a guard installs: every name the client connects to is looked up here, and one
/// that answers with an address a switch refuses is refused whole.
///
/// On the client's resolver rather than on the URL, so every connection is judged on the
/// addresses it would actually use: a redirect's target, a literal address, and a name that
/// answers differently on a second lookup, which a check made on the first would let through. A
/// name that answers with an admitted address beside a refused one is refused too, since the
/// client would connect to whichever it tried first. With a proxy configured the proxy resolves
/// the target and this sees only the proxy's own name, which the config page says.
impl reqwest::dns::Resolve for DestinationGuard {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_string();
        let guard = *self;
        Box::pin(async move {
            let addresses: Vec<std::net::SocketAddr> =
                tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
            if let Some((address, switch)) = addresses
                .iter()
                .find_map(|address| guard.refusal(address.ip()).map(|switch| (address, switch)))
            {
                return Err(format!(
                    "'{host}' resolves to {}, which {switch} refuses",
                    address.ip()
                )
                .into());
            }
            Ok(Box::new(addresses.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// Whether an address is this machine's: loopback, unspecified, or one an interface here holds.
/// What `[permissions].network = "remote"` keeps `web_fetch` from, as a command under it is kept
/// off this machine; another machine on the LAN stays reachable, which is what sets the switch
/// apart from `[web].refuse_private_destinations`.
///
/// An interface's address is told by routing rather than by binding: connecting a UDP socket
/// sends nothing and makes the kernel pick the source address for the destination, which is the
/// destination itself exactly when the destination is local. A bind would say yes to any address
/// on a host with `ip_nonlocal_bind` on. An address this machine cannot route to, or whose family
/// it has no stack for, is not one it holds, which keeps a dual-stack name reachable from a host
/// without IPv6; any other error leaves the question unanswered and is read as "own", since
/// admitting is the direction that loses the boundary.
fn is_own_address(address: std::net::IpAddr) -> bool {
    if address.is_loopback() || address.is_unspecified() {
        return true;
    }
    if let std::net::IpAddr::V6(v6) = address
        && let Some(v4) = v6.to_ipv4_mapped()
    {
        return is_own_address(std::net::IpAddr::V4(v4));
    }
    let unspecified: std::net::IpAddr = match address {
        std::net::IpAddr::V4(_) => std::net::Ipv4Addr::UNSPECIFIED.into(),
        std::net::IpAddr::V6(_) => std::net::Ipv6Addr::UNSPECIFIED.into(),
    };
    let probe = std::net::UdpSocket::bind((unspecified, 0)).and_then(|socket| {
        socket
            .connect((address, ROUTE_PROBE_PORT))
            .and_then(|()| socket.local_addr())
    });
    match probe {
        Ok(local) => local.ip() == address,
        Err(error) => !is_unreachable_from_here(&error),
    }
}

/// The port the route probe in [`is_own_address`] connects to: any nonzero one serves, since a
/// connected UDP socket sends nothing; the discard port names the intent.
const ROUTE_PROBE_PORT: u16 = 9;

/// Whether a route probe's error says the address is beyond this machine: no route to it, or no
/// stack for its family at all. Every address an interface here holds has a route.
fn is_unreachable_from_here(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::NetworkUnreachable
            | std::io::ErrorKind::HostUnreachable
            | std::io::ErrorKind::AddrNotAvailable
    ) || error.raw_os_error() == Some(ADDRESS_FAMILY_UNSUPPORTED)
}

/// `EAFNOSUPPORT`: the socket for the family cannot be made here, so no address of that family is
/// this machine's. Not among `std::io::ErrorKind`'s names, so matched by number.
#[cfg(unix)]
const ADDRESS_FAMILY_UNSUPPORTED: i32 = libc::EAFNOSUPPORT;
/// `WSAEAFNOSUPPORT`, Winsock's spelling of the same.
#[cfg(windows)]
const ADDRESS_FAMILY_UNSUPPORTED: i32 = 10047;

/// Whether an address is one a fetch must not reach under `[web].refuse_private_destinations`:
/// loopback, private, link-local, carrier-grade NAT, unspecified and broadcast, and an IPv6
/// address that maps one of those.
fn is_private_destination(address: std::net::IpAddr) -> bool {
    match address {
        std::net::IpAddr::V4(v4) => {
            let [first, second, ..] = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || (first == 100 && (64..=127).contains(&second))
        }
        std::net::IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_unique_local()
                || v6.is_unicast_link_local()
                || v6
                    .to_ipv4_mapped()
                    .is_some_and(|v4| is_private_destination(std::net::IpAddr::V4(v4)))
        }
    }
}

/// Whether `web_fetch` is registered under `network`: the fetch runs in the Meka process, where
/// no sandbox reaches, so the one way to keep a session off the network is to give it no tool
/// that is on it. One predicate for the registry and for `meka tool list`, which shows the tool
/// as disabled rather than dropping its row.
pub(crate) fn web_fetch_registered(network: meka_base::config::Network) -> bool {
    network != meka_base::config::Network::None
}

/// Whether `web_fetch` refuses this machine's own addresses under `network`: how the in-process
/// tool holds `remote`, which keeps a session off this machine while other machines stay in
/// reach. One predicate for the registry's tool and its client.
pub(crate) fn web_fetch_refuses_own_addresses(network: meka_base::config::Network) -> bool {
    network == meka_base::config::Network::Remote
}

/// Build the `reqwest::Client` for `web_fetch` from the resolved
/// [`WebClientConfig`].
///
/// Refused as [`MekaError::Installation`] rather than built from a fallback that ignores the
/// user's intent. `crate::host::build_shared_deps` builds one at startup, which is what makes a bad
/// proxy URL or CA file fail the process with the message at the terminal before any session
/// exists; each session's registry then builds its own from the same settings. The message names
/// a path or a URL out of `config.toml`, which is why its class keeps it off the wire on the hosts
/// a remote caller reaches. `refuse_own_addresses` is what `[permissions].network = "remote"`
/// asks of the client, beside the `[web]` switch the config carries.
pub(crate) fn build_web_client(
    config: &WebClientConfig,
    refuse_own_addresses: bool,
) -> Result<reqwest::Client> {
    // Title case on HTTP/1.1, as browsers and curl write header names; HTTP/2 lowercases every
    // name by its spec. The headers themselves are each request's, from the tool's own set.
    let mut builder = reqwest::Client::builder()
        .http1_title_case_headers()
        .timeout(config.request_timeout);
    // The guard has two doors here, since hyper resolves a name through the client's resolver and
    // connects to a literal address without asking it: the resolver below judges every name, and
    // the redirect policy judges every hop a literal names, as `web_fetch` judges the URL it is
    // given.
    let guard = DestinationGuard {
        refuse_private: config.refuse_private_destinations,
        refuse_own: refuse_own_addresses,
    };
    if guard.is_on() {
        builder = builder.dns_resolver(std::sync::Arc::new(guard));
    }

    if let Some(timeout) = config.connect_timeout {
        builder = builder.connect_timeout(timeout);
    }
    if let Some(timeout) = config.read_timeout {
        builder = builder.read_timeout(timeout);
    }

    builder = builder.redirect(redirect_policy(config.max_redirects, guard));

    match config.proxy.as_deref() {
        None => {}
        Some("") | Some("none") => {
            // Explicit opt-out of reqwest's env-proxy auto-detection. Useful to override a
            // host-level `HTTP_PROXY` env var without unsetting it.
            builder = builder.no_proxy();
        }
        Some(url) => {
            // `reqwest::Proxy::all` accepts `"not-a-url"` as `http://not-a-url/`, which would
            // silently route traffic through a non-existent host.
            const ALLOWED_SCHEMES: &[&str] = &[
                "http://",
                "https://",
                "socks5://",
                "socks5h://",
                "socks4://",
            ];
            if !ALLOWED_SCHEMES.iter().any(|s| url.starts_with(s)) {
                return Err(MekaError::Installation(format!(
                    "`[web].proxy` '{}' is not a proxy URL: expected one of {}",
                    url,
                    ALLOWED_SCHEMES.join(", ")
                )));
            }
            let proxy = reqwest::Proxy::all(url).map_err(|error| {
                MekaError::Installation(format!(
                    "`[web].proxy` '{url}' is not a proxy URL: {error}"
                ))
            })?;
            builder = builder.proxy(proxy);
        }
    }

    if let Some(path) = &config.ca_cert_file {
        let bytes = std::fs::read(path).map_err(|error| {
            MekaError::Installation(format!(
                "failed to read `[web].ca_cert_file` '{}': {}",
                path.display(),
                error
            ))
        })?;
        let certs = reqwest::Certificate::from_pem_bundle(&bytes).map_err(|error| {
            MekaError::Installation(format!(
                "`[web].ca_cert_file` '{}' is not valid PEM: {}",
                path.display(),
                error
            ))
        })?;
        // `from_pem_bundle` returns an empty list for a file with no PEM blocks, which would ship
        // a client with zero added CAs.
        if certs.is_empty() {
            return Err(MekaError::Installation(format!(
                "`[web].ca_cert_file` '{}' holds no PEM certificates",
                path.display()
            )));
        }
        for cert in certs {
            builder = builder.add_root_certificate(cert);
        }
    }

    if config.https_only {
        builder = builder.https_only(true);
    }

    if let Some(version) = config.min_tls_version {
        let minimum = match version {
            MinTlsVersion::V1_0 => reqwest::tls::Version::TLS_1_0,
            MinTlsVersion::V1_1 => reqwest::tls::Version::TLS_1_1,
            MinTlsVersion::V1_2 => reqwest::tls::Version::TLS_1_2,
            MinTlsVersion::V1_3 => reqwest::tls::Version::TLS_1_3,
        };
        builder = builder.min_tls_version(minimum);
    }

    if config.danger_accept_invalid_certs {
        tracing::warn!(
            "`[web].danger_accept_invalid_certs` is enabled; a forged certificate can spoof any HTTPS response"
        );
        builder = builder.danger_accept_invalid_certs(true);
    }
    if config.danger_accept_invalid_hostnames {
        tracing::warn!(
            "`[web].danger_accept_invalid_hostnames` is enabled; a certificate for any name can \
             spoof any HTTPS response"
        );
        builder = builder.danger_accept_invalid_hostnames(true);
    }

    builder
        .build()
        .map_err(|error| MekaError::Installation(format!("failed to build web client: {error}")))
}

/// Matches the open/close tags of `<nav>` and `<footer>` elements (with any attributes). The name
/// is anchored by the trailing `(\s|>|/)` group so sibling elements like `<navbar>` or a custom
/// `<nav-menu>` are left untouched.
#[allow(
    clippy::expect_used,
    reason = "a literal regex; a parse failure is a typo the first test run catches"
)]
static BOILERPLATE_CONTAINER_TAG: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"(?i)<(/?)(?:nav|footer)(\s[^>]*)?>").expect("static regex")
});

/// Rewrite `<nav>` / `<footer>` container tags to `<div>` before HTML-to-markdown conversion.
///
/// `fast_html2md` unconditionally drops the entire subtree of `head, nav, footer, script, noscript,
/// style` as boilerplate (it calls lol_html's `el.remove()`, which deletes the element and all its
/// content). That is reasonable for `script` / `style`, but modern sites (Next.js and friends) put
/// primary navigation and useful footer links inside `<nav>` / `<footer>`, so those links (text and
/// href alike) silently vanish from the converted markdown. Renaming just the open/close tags to a
/// neutral `<div>` keeps the content while leaving `script` / `style` / `head` stripping intact.
fn keep_boilerplate_container_content(html: &str) -> std::borrow::Cow<'_, str> {
    BOILERPLATE_CONTAINER_TAG.replace_all(html, "<${1}div${2}>")
}

/// Convert fetched HTML to Markdown exactly the way `web_fetch` does. Two steps: rewrite `<nav>` /
/// `<footer>` containers so their links survive [`keep_boilerplate_container_content`], then run
/// `fast_html2md` with the document's URL as the base so root-relative links (`/docs`) resolve to
/// absolute URLs (`https://host/docs`) the model can follow directly. A `None` base leaves relative
/// links relative (the converter only rewrites hrefs that start with `/`).
fn html_to_markdown(html: &str, base_url: &Option<url::Url>) -> String {
    rewrite_html_custom_with_url(
        &keep_boilerplate_container_content(html),
        &None,
        false,
        base_url,
    )
}

/// Default `limit` applied when the caller doesn't pass one. Single source of truth for both the
/// parameter unwrap and the description shown to the agent. Pass `0` to disable the cap.
const DEFAULT_LIMIT_CHARS: usize = 30_000;

/// The headers a call sends: `defaults` in their order, with each one the call's `headers` names
/// replaced where it stands, then the call's other headers. Refused naming the field when they are
/// not an object of strings, or name a header that is not one or that Meka sets itself: a header
/// dropped would send the request without what it asked for.
fn request_headers(
    defaults: &reqwest::header::HeaderMap,
    input: &serde_json::Value,
) -> Result<reqwest::header::HeaderMap> {
    let mut headers = defaults.clone();
    let Some(given) = optional_object(input, "headers", "web_fetch")? else {
        return Ok(headers);
    };
    let refused = |message: String| MekaError::ToolExecution {
        tool_name: "web_fetch".to_string(),
        message,
    };
    for (name, value) in given {
        let Some(value) = value.as_str() else {
            return Err(refused(
                "every value in 'headers' must be a string".to_string(),
            ));
        };
        let Ok(header) = reqwest::header::HeaderName::from_bytes(name.as_bytes()) else {
            return Err(refused(format!(
                "'{name}' in 'headers' is not a header name"
            )));
        };
        if meka_base::config::is_reserved_web_header(&header) {
            return Err(refused(format!(
                "`{name}` is set by Meka on every request; leave it out of 'headers'"
            )));
        }
        let Ok(value) = reqwest::header::HeaderValue::from_str(value) else {
            return Err(refused(format!(
                "the value of '{name}' in 'headers' is not a header value"
            )));
        };
        headers.insert(header, value);
    }
    Ok(headers)
}

pub(super) struct FetchUrlTool {
    /// `[web].refuse_private_destinations`: whether a URL naming a private literal address is
    /// refused before the request, the one door of the guard the client itself cannot hold.
    pub(super) refuse_private_destinations: bool,
    /// Whether a URL naming one of this machine's addresses is refused at the same door, which is
    /// how the tool holds `[permissions].network = "remote"`.
    pub(super) refuse_own_addresses: bool,
    pub(crate) client: reqwest::Client,
    /// The headers every fetch starts from: `[web].headers`, else Chrome's.
    pub(super) headers: reqwest::header::HeaderMap,
}

#[async_trait]
impl Tool for FetchUrlTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "web_fetch".to_string(),
            description: "Fetch a URL as Markdown, or raw HTML with `raw`. Supported raster images are returned as image content, with non-native formats converted to PNG; `limit`, `regex`, and `raw` do not apply to them. Request images only when image input is enabled.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "url": {
                        "type": "string",
                        "description": "The URL to fetch."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 0,
                        "default": DEFAULT_LIMIT_CHARS,
                        "description": format!(
                            "Maximum number of characters to return. Default: {DEFAULT_LIMIT_CHARS}. Set to 0 for no limit."
                        )
                    },
                    "headers": {
                        "type": "object",
                        "description": "HTTP headers, each replacing the default header of its name.",
                        "additionalProperties": { "type": "string" }
                    },
                    "regex": {
                        "type": "string",
                        "description": "Optional regex pattern. If provided, only matching content is returned (all matches joined by newlines)."
                    },
                    "raw": {
                        "type": "boolean",
                        "default": false,
                        "description": "Return raw HTML instead of converting it to markdown. Default: false."
                    },
                    "scratchpad": {
                        "type": "string",
                        "description": "If provided, save the output to the scratchpad under this name instead of returning it inline."
                    }
                },
                "required": ["url"]
            }),
            ..Default::default()
        }
    }

    fn required_permission(&self) -> Permission {
        Permission::Read
    }

    fn as_detachable(&self) -> Option<&dyn crate::tools::Detachable> {
        Some(self)
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        context: crate::tools::ToolContext,
    ) -> Result<ToolOutput> {
        crate::tools::start_and_run(self, input, context).await
    }
}

#[async_trait]
impl crate::tools::Detachable for FetchUrlTool {
    /// Every argument and the destination guard, with the request built; the run sends it.
    async fn start(
        &self,
        input: serde_json::Value,
        _context: &crate::tools::ToolContext,
    ) -> Result<crate::tools::Started> {
        let url = require_str(&input, "url", "web_fetch")?;
        let guard = DestinationGuard {
            refuse_private: self.refuse_private_destinations,
            refuse_own: self.refuse_own_addresses,
        };
        if let Some((address, switch)) = refused_literal_destination(&url, guard) {
            return Err(MekaError::ToolExecution {
                tool_name: "web_fetch".to_string(),
                message: format!("'{url}' names {address}, which {switch} refuses"),
            });
        }
        // Every argument is read ahead of the request, so a call refused for one sends nothing.
        let raw = super::util::optional_bool(&input, "raw", "web_fetch")?.unwrap_or(false);
        // When the caller redirects to the scratchpad we produce full content regardless of
        // `limit`, the scratchpad being the overflow buffer, though a `limit` sent is read all the
        // same, so one of the wrong type is refused either way.
        let limit = super::util::optional_count(&input, "limit", "web_fetch")?
            .unwrap_or(DEFAULT_LIMIT_CHARS);
        let limit = if redirects_to_scratchpad(&input) {
            0
        } else {
            limit
        };
        let pattern = optional_str(&input, "regex", "web_fetch")?
            .map(|pattern| compile_user_regex(pattern, "web_fetch"))
            .transpose()?;
        // Built here, since the builder holds a malformed URL until it is asked for the request,
        // and the run would only find out when it sent it.
        let request = self
            .client
            .get(&url)
            .headers(request_headers(&self.headers, &input)?)
            .build()
            .map_err(|error| fetch_failure(&url, &error))?;
        let client = self.client.clone();
        Ok(crate::tools::Started::running(None, move |context| {
            fetch(
                client,
                url,
                raw,
                limit,
                pattern,
                request,
                context.cancellation,
            )
        }))
    }
}

/// The error for a request to `url` that `error` stopped.
fn fetch_failure(url: &str, error: &reqwest::Error) -> MekaError {
    MekaError::ToolExecution {
        tool_name: "web_fetch".to_string(),
        message: format!(
            "failed to fetch '{url}': {}",
            meka_base::error::format_reqwest_error(error)
        ),
    }
}

/// Send the request `web_fetch` built and turn the response into the result. Every wait is raced
/// against the call's cancellation, as `shell_execute` races its child: the agent awaits every
/// tool future, so a fetch that ignored the token held a canceled turn until the peer answered or
/// `[web] request_timeout` ran out. Dropping the send or the body read aborts the request; a
/// conversion already running off the runtime finishes on its own and is discarded.
async fn fetch(
    client: reqwest::Client,
    url: String,
    raw: bool,
    limit: usize,
    pattern: Option<regex::Regex>,
    request: reqwest::Request,
    cancellation: tokio_util::sync::CancellationToken,
) -> Result<ToolOutput> {
    let response = unless_canceled(&cancellation, client.execute(request))
        .await?
        .map_err(|error| fetch_failure(&url, &error))?;

    let status = response.status();
    if !status.is_success() {
        return Ok(ToolOutput::text(format!("HTTP {status} for '{url}'"), true));
    }

    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_string();

    // Capture the document's final (post-redirect) URL to resolve relative links against. Taken
    // before `read_body_capped` consumes the response; re-parsed through our own `url` crate so
    // the type matches `html_to_markdown` regardless of reqwest's `url` re-export.
    let document_url: Option<url::Url> = url::Url::parse(response.url().as_str()).ok();

    let body_bytes = unless_canceled(&cancellation, read_body_capped(response)).await??;

    // A response the server labeled as an image becomes a multimodal Image block rather than
    // going through html2md. `Content-Type` only gates whether to try: the media type comes
    // from the bytes, and a body that isn't an image at all (an HTML error page served
    // as `image/png`, which is common) falls through to the text path below instead of
    // shipping a block the provider will reject.
    if !matches!(
        classify_content_type(&content_type),
        ImageHandling::Unsupported
    ) {
        let sniffed = meka_base::image::classify_bytes(&body_bytes);
        if !matches!(sniffed, ImageHandling::Unsupported) {
            let marker = format!("Image fetched from {url}");
            // Off the runtime, as `file_read` does it: decoding and re-encoding a
            // multi-megapixel image is tens of milliseconds of pure CPU, and on the runtime it
            // blocks every other task on that worker.
            let marker = marker.clone();
            return unless_canceled(
                &cancellation,
                tokio::task::spawn_blocking(move || {
                    build_image_tool_output(&marker, sniffed, &body_bytes)
                }),
            )
            .await?
            .map_err(|error| MekaError::ToolExecution {
                tool_name: "web_fetch".to_string(),
                message: format!("image decode task failed: {error}"),
            });
        }
    }

    let html = String::from_utf8_lossy(&body_bytes).into_owned();

    // Parsing and converting up to ten megabytes of HTML is pure CPU, and on the runtime it
    // blocks every other task on that worker.
    let body = if raw {
        html
    } else {
        let document_url = document_url.clone();
        unless_canceled(
            &cancellation,
            tokio::task::spawn_blocking(move || html_to_markdown(&html, &document_url)),
        )
        .await?
        .map_err(|error| MekaError::ToolExecution {
            tool_name: "web_fetch".to_string(),
            message: format!("HTML conversion task failed: {error}"),
        })?
    };

    // The regex runs against the whole document, before any truncation: run after, `limit`
    // would decide which matches existed, and "No matches found" would read as a fact about
    // the page. The cap then applies to the match list.
    let matched = match pattern {
        Some(re) => {
            let mut matches = re.find_iter(&body).map(|found| found.as_str());
            let Some(first) = matches.next() else {
                return Ok(ToolOutput::text(
                    "No matches found for the given regex pattern.".to_string(),
                    false,
                ));
            };
            let mut joined = first.to_string();
            let mut joined_chars = first.chars().count();
            // Past `limit` the rest is cut anyway, and a pattern that matches every character
            // of a large page would otherwise build a list as long as the page first.
            for found in matches {
                if limit > 0 && joined_chars > limit {
                    break;
                }
                joined.push('\n');
                joined.push_str(found);
                joined_chars += 1 + found.chars().count();
            }
            Some(joined)
        }
        None => None,
    };
    let content = matched.unwrap_or(body);

    Ok(ToolOutput::text(truncate_to_chars(content, limit), false))
}

/// `content` cut to its first `limit` characters with a note saying so, or whole when it fits or
/// `limit` is zero. Characters, as the schema promises: a count of bytes cut non-ASCII text far
/// short of the number asked for, and a small limit could return none of it.
fn truncate_to_chars(content: String, limit: usize) -> String {
    if limit == 0 {
        return content;
    }
    match content.char_indices().nth(limit) {
        Some((cut, _)) => format!(
            "{}\n\n... (truncated, showing first {limit} characters)",
            &content[..cut]
        ),
        None => content,
    }
}

/// `future`'s output, or [`MekaError::Interrupted`] the moment the turn is canceled, whichever
/// comes first. The future is dropped on a stop, which is what aborts a request in flight.
async fn unless_canceled<T>(
    cancellation: &tokio_util::sync::CancellationToken,
    future: impl std::future::Future<Output = T>,
) -> Result<T> {
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => Err(MekaError::Interrupted),
        output = future => Ok(output),
    }
}

/// The most a single HTTP response body may occupy in memory, decompressed.
const MAX_RESPONSE_BYTES: usize = 10 * meka_base::text::MIB;

/// Read a response body into memory, refusing to grow past [`MAX_RESPONSE_BYTES`].
///
/// Streamed rather than buffered through `text()` so the cap is checked incrementally: reqwest is
/// built with gzip, deflate and brotli, so a small compressed payload can expand into gigabytes,
/// and `text()` would have allocated all of it before anything could object. `Content-Length` is
/// checked first when the server offers one, which turns the common case into one refusal instead
/// of ten megabytes of reading.
async fn read_body_capped(response: reqwest::Response) -> Result<Vec<u8>> {
    if let Some(len) = response.content_length()
        && len as usize > MAX_RESPONSE_BYTES
    {
        return Err(MekaError::ToolExecution {
            tool_name: "web_fetch".to_string(),
            message: format!(
                "response Content-Length {len} exceeds cap {MAX_RESPONSE_BYTES} bytes"
            ),
        });
    }

    let mut body_bytes: Vec<u8> = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| MekaError::ToolExecution {
            tool_name: "web_fetch".to_string(),
            message: format!("failed to read response body: {error}"),
        })?;
        if body_bytes.len() + chunk.len() > MAX_RESPONSE_BYTES {
            return Err(MekaError::ToolExecution {
                tool_name: "web_fetch".to_string(),
                message: format!(
                    "response body exceeded {MAX_RESPONSE_BYTES} bytes during streaming \
                     (possible decompression bomb)"
                ),
            });
        }
        body_bytes.extend_from_slice(&chunk);
    }
    Ok(body_bytes)
}

#[cfg(test)]
mod tests;
