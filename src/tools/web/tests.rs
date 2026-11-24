// The raw, un-pre-processed converter, used below to demonstrate the boilerplate-drop that
// `html_to_markdown` works around. Production code goes through `html_to_markdown`.
use html2md::rewrite_html;
use regex::Regex;

use super::*;

#[test]
fn nav_links_survive_markdown_conversion() {
    // `fast_html2md` drops the whole subtree of `<nav>` and `<footer>`, link text and href
    // included; the pre-pass rewrites those containers to `<div>` so the links survive.
    let html = r#"<nav class="x"><a href="/docs">Docs</a></nav>"#;
    assert_eq!(rewrite_html(html, false), "");
    let fixed = rewrite_html(&keep_boilerplate_container_content(html), false);
    assert!(fixed.contains("[Docs](/docs)"), "got: {fixed:?}");

    let footer = r#"<footer><a href="/terms">Terms</a></footer>"#;
    let fixed_footer = rewrite_html(&keep_boilerplate_container_content(footer), false);
    assert!(
        fixed_footer.contains("[Terms](/terms)"),
        "got: {fixed_footer:?}"
    );
}

#[test]
fn keep_boilerplate_container_content_is_bounded() {
    // <navbar> / custom <nav-menu> share a prefix with <nav> but must not be rewritten.
    assert_eq!(
        keep_boilerplate_container_content("<navbar>x</navbar>"),
        "<navbar>x</navbar>"
    );
    assert_eq!(
        keep_boilerplate_container_content("<nav-menu>x</nav-menu>"),
        "<nav-menu>x</nav-menu>"
    );
    // Real nav/footer tags (with and without attributes) become div, preserving attributes.
    assert_eq!(
        keep_boilerplate_container_content(r#"<nav class="top"><a>x</a></nav>"#),
        r#"<div class="top"><a>x</a></div>"#
    );
    // <script> is still stripped by the converter even though we don't touch it here.
    let md = rewrite_html(
        &keep_boilerplate_container_content("<div>keep<script>var x=1;</script></div>"),
        false,
    );
    assert_eq!(md.trim(), "keep");
}

#[test]
fn html_to_markdown_resolves_relative_links() {
    let html = r#"<a href="/docs">Docs</a>"#;
    // With a base URL, root-relative hrefs become absolute and followable.
    let base = url::Url::parse("https://example.test/").expect("base url");
    let absolute = html_to_markdown(html, &Some(base));
    assert!(
        absolute.contains("[Docs](https://example.test/docs)"),
        "got: {absolute:?}"
    );
    // Without a base URL, the href is preserved verbatim (still better than being dropped).
    let relative = html_to_markdown(html, &None);
    assert!(relative.contains("[Docs](/docs)"), "got: {relative:?}");
}

#[test]
fn html_to_markdown_synthetic_page_end_to_end() {
    // Synthetic page (not a real site) exercising the full web_fetch conversion: a nav and a
    // footer holding the only links, plus a script that must be stripped. Mirrors the layout of
    // modern SPA sites where primary navigation lives in <nav>/<footer>.
    let html = r#"
            <!doctype html><html>
            <head><title>Widget Co</title><style>.a{color:red}</style></head>
            <body>
              <nav class="topbar">
                <a href="/">Home</a><a href="/products">Products</a><a href="/docs">Docs</a>
                <a href="https://app.widget.test">Launch</a>
              </nav>
              <main>
                <h1>Widget Co</h1>
                <p>Durable widgets. See our <a href="/pricing">pricing</a>.</p>
                <script>trackVisitor("secret-token");</script>
              </main>
              <footer>
                <a href="/legal/terms">Terms</a><a href="https://status.widget.test">Status</a>
              </footer>
            </body></html>
        "#;
    let base = url::Url::parse("https://widget.test/").expect("base url");
    let md = html_to_markdown(html, &Some(base));

    // Nav links survive the boilerplate strip and are resolved to absolute URLs.
    assert!(md.contains("[Home](https://widget.test/)"), "got: {md}");
    assert!(
        md.contains("[Products](https://widget.test/products)"),
        "got: {md}"
    );
    assert!(md.contains("[Docs](https://widget.test/docs)"), "got: {md}");
    // Footer links survive too.
    assert!(
        md.contains("[Terms](https://widget.test/legal/terms)"),
        "got: {md}"
    );
    // Body link resolved; absolute links pass through unchanged.
    assert!(
        md.contains("[pricing](https://widget.test/pricing)"),
        "got: {md}"
    );
    assert!(md.contains("[Launch](https://app.widget.test"), "got: {md}");
    assert!(
        md.contains("[Status](https://status.widget.test"),
        "got: {md}"
    );
    // Body text is kept; the script (and its payload) is dropped.
    assert!(md.contains("Widget Co"), "got: {md}");
    assert!(!md.contains("trackVisitor"), "script not stripped: {md}");
    assert!(!md.contains("secret-token"), "script not stripped: {md}");
}

#[test]
fn build_web_client_defaults_succeeds() {
    let config = WebClientConfig::default();
    assert!(build_web_client(&config, false).is_ok());
}

#[test]
fn build_web_client_with_socks_proxy_succeeds() {
    let config = WebClientConfig {
        proxy: Some("socks5h://127.0.0.1:1080".to_string()),
        ..WebClientConfig::default()
    };
    // We don't actually connect; we just verify reqwest accepts the proxy URL shape.
    assert!(build_web_client(&config, false).is_ok());
}

#[test]
fn build_web_client_with_http_proxy_succeeds() {
    let config = WebClientConfig {
        proxy: Some("http://proxy.local:8080".to_string()),
        ..WebClientConfig::default()
    };
    assert!(build_web_client(&config, false).is_ok());
}

#[test]
fn build_web_client_explicit_none_proxy_succeeds() {
    // `"none"` → `.no_proxy()`, suppresses env-var auto-detection.
    let config = WebClientConfig {
        proxy: Some("none".to_string()),
        ..WebClientConfig::default()
    };
    assert!(build_web_client(&config, false).is_ok());
}

#[test]
fn build_web_client_rejects_bad_proxy() {
    let config = WebClientConfig {
        proxy: Some("not-a-url".to_string()),
        ..WebClientConfig::default()
    };
    let error = build_web_client(&config, false).expect_err("bad proxy URL should fail");
    let message = format!("{error}");
    assert!(
        message.contains("[web].proxy") && message.contains("not-a-url"),
        "expected proxy error naming the bad value, got: {message}"
    );
    // The class, not just the words: as `Config` this would be a refusal every host relays
    // verbatim, and `meka serve` would publish the operator's proxy URL in a 422.
    assert!(
        matches!(error, MekaError::Installation(_)),
        "a client Meka cannot build is the operator's to fix: {error:?}"
    );
}

#[test]
fn build_web_client_missing_ca_cert_errors() {
    let config = WebClientConfig {
        ca_cert_file: Some(std::path::PathBuf::from(
            "/definitely/does/not/exist/ca.pem",
        )),
        ..WebClientConfig::default()
    };
    let error = build_web_client(&config, false).expect_err("missing CA file should fail");
    let message = format!("{error}");
    assert!(
        message.contains("[web].ca_cert_file") && message.contains("/definitely/does/not/exist"),
        "expected CA error naming the path, got: {message}"
    );
    // See `build_web_client_rejects_bad_proxy`: the path in that message is exactly why the
    // class matters.
    assert!(
        matches!(error, MekaError::Installation(_)),
        "a CA file the operator named is the operator's to fix: {error:?}"
    );
}

#[test]
fn build_web_client_non_pem_ca_cert_errors() {
    // An existing but non-PEM file produces a clear parse error rather than a silent failure.
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("not-a-cert.bin");
    std::fs::write(&path, b"this is definitely not a PEM").expect("write");
    let config = WebClientConfig {
        ca_cert_file: Some(path),
        ..WebClientConfig::default()
    };
    let error = build_web_client(&config, false).expect_err("non-PEM CA file should fail");
    let message = format!("{error}");
    assert!(
        message.contains("[web].ca_cert_file"),
        "expected CA error, got: {message}"
    );
}

#[test]
fn build_web_client_zero_redirects_builds() {
    // max_redirects = 0 → Policy::none(); reqwest accepts it.
    let config = WebClientConfig {
        max_redirects: 0,
        ..WebClientConfig::default()
    };
    assert!(build_web_client(&config, false).is_ok());
}

#[test]
fn build_web_client_https_only_builds() {
    let config = WebClientConfig {
        https_only: true,
        ..WebClientConfig::default()
    };
    assert!(build_web_client(&config, false).is_ok());
}

#[test]
fn build_web_client_with_min_tls_1_2_succeeds() {
    let config = WebClientConfig {
        min_tls_version: Some(MinTlsVersion::V1_2),
        ..WebClientConfig::default()
    };
    // rustls (our pinned backend) supports TLS 1.2; must build.
    assert!(build_web_client(&config, false).is_ok());
}

#[test]
fn build_web_client_with_danger_flags_builds() {
    // The `warn!` per flag is not asserted: tracing capture would add plumbing for negligible
    // value.
    let config = WebClientConfig {
        danger_accept_invalid_certs: true,
        danger_accept_invalid_hostnames: true,
        ..WebClientConfig::default()
    };
    assert!(build_web_client(&config, false).is_ok());
}

/// A header map of `pairs`, in their order.
fn header_map(pairs: &[(&'static str, &'static str)]) -> reqwest::header::HeaderMap {
    pairs
        .iter()
        .map(|(name, value)| {
            (
                reqwest::header::HeaderName::from_static(name),
                reqwest::header::HeaderValue::from_static(value),
            )
        })
        .collect()
}

/// The names and values of `headers`, in their order.
fn pairs_of(headers: &reqwest::header::HeaderMap) -> Vec<(String, String)> {
    headers
        .iter()
        .map(|(name, value)| {
            (
                name.to_string(),
                value.to_str().expect("visible ASCII").to_string(),
            )
        })
        .collect()
}

/// A call's header replaces the default of its name where it stands, whatever its case, and
/// one the defaults lack goes after them; with none given the defaults go as they are.
#[test]
fn a_call_s_headers_replace_the_defaults_of_their_names_in_place() {
    let defaults = header_map(&[
        ("user-agent", "browser"),
        ("accept", "text/html"),
        ("accept-language", "en"),
    ]);
    let input = serde_json::json!({
        "headers": { "Accept": "application/json", "Authorization": "Bearer x" }
    });
    assert_eq!(
        pairs_of(&request_headers(&defaults, &input).expect("headers")),
        [
            ("user-agent", "browser"),
            ("accept", "application/json"),
            ("accept-language", "en"),
            ("authorization", "Bearer x"),
        ]
        .map(|(name, value)| (name.to_string(), value.to_string()))
    );
    assert_eq!(
        pairs_of(&request_headers(&defaults, &serde_json::json!({})).expect("headers")),
        pairs_of(&defaults)
    );
}

/// Headers of another shape, a value that is not a string or not a header value, a name that
/// is not a header's, and a header Meka sets itself are refused rather than left off the
/// request.
#[test]
fn headers_a_request_cannot_carry_are_refused() {
    for headers in [
        serde_json::json!({ "X-Valid": "good", "X-Invalid": 123 }),
        serde_json::json!("{\"Authorization\": \"Bearer x\"}"),
        serde_json::json!({ "X-Bad": "line\nbreak" }),
        serde_json::json!({ "Bad Name": "value" }),
        serde_json::json!({ "Host": "example.org" }),
        serde_json::json!({ "accept-encoding": "zstd" }),
    ] {
        let input = serde_json::json!({ "headers": headers });
        let refused =
            request_headers(&reqwest::header::HeaderMap::new(), &input).expect_err("refused");
        assert!(refused.to_string().contains("headers"), "{refused}");
    }
}

/// A fetch sends its headers in their order, title-cased on HTTP/1.1, with the encodings the
/// client decodes added by the client.
#[tokio::test]
async fn a_fetch_sends_its_headers_in_order_and_title_cased() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    let peer = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let mut request = Vec::new();
        let mut buffer = [0_u8; 4096];
        while !request.windows(4).any(|window| window == b"\r\n\r\n") {
            let read = socket.read(&mut buffer).await.expect("read");
            if read == 0 {
                break;
            }
            request.extend_from_slice(&buffer[..read]);
        }
        socket
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\n\r\nok",
            )
            .await
            .expect("answer");
        String::from_utf8(request).expect("an ASCII request")
    });
    let tool = FetchUrlTool {
        refuse_private_destinations: false,
        refuse_own_addresses: false,
        client: build_web_client(&WebClientConfig::default(), false).expect("client"),
        headers: header_map(&[("sec-ch-ua-mobile", "?0"), ("user-agent", "browser")]),
    };
    tool.execute(
        serde_json::json!({ "url": format!("http://{address}/"), "headers": { "X-Last": "1" } }),
        crate::tools::ToolContext::for_test(tokio_util::sync::CancellationToken::new()),
    )
    .await
    .expect("the fetch answers");
    let request = peer.await.expect("the peer read the request");
    let names: Vec<&str> = request
        .lines()
        .skip(1)
        .filter_map(|line| line.split_once(':').map(|(name, _)| name))
        .filter(|name| *name != "Host")
        .collect();
    assert_eq!(
        names,
        [
            "Sec-Ch-Ua-Mobile",
            "User-Agent",
            "X-Last",
            "Accept",
            "Accept-Encoding"
        ],
        "{request}"
    );
}

#[test]
fn regex_filters_content() {
    let content = "Hello world\nfoo 123 bar\nbaz 456 qux\nend";
    let re = Regex::new(r"\d+").unwrap();
    let matches: Vec<&str> = re.find_iter(content).map(|m| m.as_str()).collect();
    assert_eq!(matches.join("\n"), "123\n456");
}

#[test]
fn regex_no_matches() {
    let content = "Hello world";
    let re = Regex::new(r"\d+").unwrap();
    let matches: Vec<&str> = re.find_iter(content).map(|m| m.as_str()).collect();
    assert!(matches.is_empty());
}

#[test]
#[allow(
    clippy::invalid_regex,
    reason = "intentionally invalid: tests parser rejection"
)]
fn regex_invalid_pattern() {
    assert!(Regex::new(r"[invalid").is_err());
}

#[test]
fn fetch_url_definition_has_headers_regex_and_raw() {
    let tool = FetchUrlTool {
        refuse_private_destinations: false,

        refuse_own_addresses: false,
        client: reqwest::Client::new(),
        headers: reqwest::header::HeaderMap::new(),
    };
    let def = tool.definition();
    let props = &def.parameters["properties"];
    assert!(props.get("headers").is_some());
    assert!(props.get("regex").is_some());
    assert!(props.get("raw").is_some());
}

/// A URL or a header the request cannot be built from is refused by the start step, so a call
/// in the background hears it at once rather than in its report.
#[tokio::test]
async fn a_request_that_cannot_be_built_is_refused_at_the_start() {
    use crate::tools::Detachable;

    let tool = FetchUrlTool {
        refuse_private_destinations: false,
        refuse_own_addresses: false,
        client: build_web_client(&WebClientConfig::default(), false).expect("client"),
        headers: meka_base::config::default_web_headers(),
    };
    for (input, says) in [
        (
            serde_json::json!({ "url": "example.com/page" }),
            "failed to fetch",
        ),
        (
            serde_json::json!({
                "url": "https://example.com/",
                "headers": { "X-Bad": "line\nbreak" },
            }),
            "not a header value",
        ),
    ] {
        let refused = tool
            .start(
                input.clone(),
                &crate::tools::ToolContext::for_test(tokio_util::sync::CancellationToken::new()),
            )
            .await;
        assert!(
            matches!(&refused, Err(error) if error.to_string().contains(says)),
            "{input}"
        );
    }
}

/// The agent awaits every tool future, so a fetch that ignores the turn's token holds a
/// canceled turn until the peer answers or `[web] request_timeout` runs out. The peer here
/// accepts the connection and never answers.
#[tokio::test]
async fn a_fetch_stops_when_the_turn_is_canceled() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    let peer = tokio::spawn(async move {
        let (_socket, _) = listener.accept().await.expect("accept");
        std::future::pending::<()>().await;
    });
    let tool = FetchUrlTool {
        refuse_private_destinations: false,

        refuse_own_addresses: false,
        client: build_web_client(&WebClientConfig::default(), false).expect("client"),
        headers: meka_base::config::default_web_headers(),
    };
    let cancellation = tokio_util::sync::CancellationToken::new();
    let stop = tokio::spawn({
        let cancellation = cancellation.clone();
        async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            cancellation.cancel();
        }
    });
    let started = std::time::Instant::now();
    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        tool.execute(
            serde_json::json!({ "url": format!("http://{address}/") }),
            crate::tools::ToolContext::for_test(cancellation),
        ),
    )
    .await
    .expect("the stop must end the fetch, not the test's own deadline");
    stop.await.expect("the stop landed");
    assert!(
        matches!(outcome, Err(MekaError::Interrupted)),
        "a stop is reported as the interruption it is: {outcome:?}"
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "the stop must end the fetch at once: {:?}",
        started.elapsed()
    );
    peer.abort();
}

#[test]
fn the_limit_counts_characters_not_bytes() {
    assert_eq!(
        truncate_to_chars("你好吗".to_string(), 2),
        "你好\n\n... (truncated, showing first 2 characters)"
    );
    assert_eq!(truncate_to_chars("你好吗".to_string(), 3), "你好吗");
    assert_eq!(
        truncate_to_chars("abcd".to_string(), 2),
        "ab\n\n... (truncated, showing first 2 characters)"
    );
    assert_eq!(truncate_to_chars("abcd".to_string(), 0), "abcd");
}

/// A canary on the response cap, which `web_fetch` reads through. It catches an accidental
/// bump in either direction; end-to-end coverage of the streaming check itself needs a real
/// server and lives in the manual verification step.
#[test]
fn fetch_url_size_cap_is_10_mib() {
    assert_eq!(MAX_RESPONSE_BYTES, 10_485_760);
}

#[test]
fn redirects_to_scratchpad_logic() {
    // Mirrors the branch used in `web_fetch`'s execute. When redirecting, we force `limit` to 0
    // (unlimited).
    let with = serde_json::json!({ "scratchpad": "out", "limit": 100 });
    let without = serde_json::json!({ "limit": 100 });
    assert!(redirects_to_scratchpad(&with));
    assert!(!redirects_to_scratchpad(&without));
}

/// What `[web].refuse_private_destinations` keeps a fetch from: loopback, private, link-local,
/// carrier-grade NAT, unspecified and broadcast, in both families and through a mapped
/// address; a public address is admitted.
#[test]
fn a_private_destination_is_every_address_a_fetch_must_not_reach() {
    use std::net::IpAddr;
    for refused in [
        "127.0.0.1",
        "127.9.9.9",
        "10.1.2.3",
        "172.16.0.1",
        "192.168.1.1",
        "169.254.169.254",
        "100.64.0.1",
        "0.0.0.0",
        "255.255.255.255",
        "::1",
        "::",
        "fc00::1",
        "fe80::1",
        "::ffff:10.0.0.1",
    ] {
        let address: IpAddr = refused.parse().expect("an address");
        assert!(is_private_destination(address), "{refused} must be refused");
    }
    for admitted in ["93.184.216.34", "1.1.1.1", "2606:4700:4700::1111"] {
        let address: IpAddr = admitted.parse().expect("an address");
        assert!(
            !is_private_destination(address),
            "{admitted} must be admitted"
        );
    }
}

/// What `[permissions].network = "remote"` keeps a fetch from: this machine's own addresses,
/// loopback and unspecified in both families, a mapped loopback, and an address an interface
/// here holds; a public address and a private one no interface here holds are admitted, which
/// is the difference from the private switch.
#[test]
fn an_own_address_is_one_this_machine_holds() {
    use std::net::IpAddr;
    for refused in [
        "127.0.0.1",
        "127.9.9.9",
        "0.0.0.0",
        "::1",
        "::",
        "::ffff:127.0.0.1",
    ] {
        let address: IpAddr = refused.parse().expect("an address");
        assert!(is_own_address(address), "{refused} must be refused");
    }
    for admitted in ["93.184.216.34", "2606:4700:4700::1111", "10.255.255.254"] {
        let address: IpAddr = admitted.parse().expect("an address");
        assert!(!is_own_address(address), "{admitted} must be admitted");
    }
    // The address this machine would send from, learned without sending: a route is needed
    // to learn it, and a host without one has nothing further to assert.
    let outbound = std::net::UdpSocket::bind("0.0.0.0:0")
        .and_then(|socket| socket.connect("1.1.1.1:53").map(|()| socket))
        .and_then(|socket| socket.local_addr())
        .map(|address| address.ip());
    match outbound {
        Ok(address) if !address.is_unspecified() => {
            assert!(is_own_address(address), "{address} is this machine's");
        }
        _ => eprintln!("skipping the interface leg: no route to learn an address from"),
    }
}

/// `web_fetch` is withheld under `none` alone; under `remote` it is registered and refuses
/// this machine's addresses.
#[test]
fn web_fetch_is_registered_unless_the_network_is_none() {
    use meka_base::config::Network;
    assert!(web_fetch_registered(Network::Host));
    assert!(web_fetch_registered(Network::Remote));
    assert!(!web_fetch_registered(Network::None));
    assert!(!web_fetch_refuses_own_addresses(Network::Host));
    assert!(web_fetch_refuses_own_addresses(Network::Remote));
}

/// The own-address guard refuses a loopback literal and `localhost` naming the switch, and
/// admits a private address no interface here holds, on both the resolver door and the
/// literal door.
#[tokio::test]
async fn the_own_address_guard_judges_a_name_by_its_addresses() {
    use reqwest::dns::Resolve;
    let guard = DestinationGuard {
        refuse_private: false,
        refuse_own: true,
    };
    for refused in ["127.0.0.1", "localhost"] {
        let name: reqwest::dns::Name = refused.parse().expect("a name");
        let error = guard
            .resolve(name)
            .await
            .err()
            .unwrap_or_else(|| panic!("{refused} must be refused"))
            .to_string();
        assert!(
            error.contains(refused) && error.contains("`[permissions].network = \"remote\"`"),
            "{error}"
        );
    }
    let name: reqwest::dns::Name = "10.255.255.254".parse().expect("a name");
    assert!(
        guard.resolve(name).await.is_ok(),
        "a private address this machine does not hold stays reachable under `remote`"
    );
    // The address this machine would send from, learned without sending; a host with no route
    // has nothing further to assert.
    let outbound = std::net::UdpSocket::bind("0.0.0.0:0")
        .and_then(|socket| socket.connect("1.1.1.1:53").map(|()| socket))
        .and_then(|socket| socket.local_addr())
        .map(|address| address.ip());
    if let Ok(address) = outbound
        && !address.is_unspecified()
    {
        let name: reqwest::dns::Name = address.to_string().parse().expect("a name");
        let error = guard
            .resolve(name)
            .await
            .err()
            .unwrap_or_else(|| panic!("{address}, this machine's own, must be refused"))
            .to_string();
        assert!(
            error.contains("`[permissions].network = \"remote\"`"),
            "{error}"
        );
    }
    let refused = refused_literal_destination("http://127.0.0.1:1/x", guard);
    assert_eq!(
        refused.map(|(address, switch)| (address.to_string(), switch)),
        Some((
            "127.0.0.1".to_string(),
            "`[permissions].network = \"remote\"`"
        ))
    );
    assert!(refused_literal_destination("http://10.255.255.254/x", guard).is_none());
    assert!(refused_literal_destination("http://example.com/x", guard).is_none());
}

/// The guard refuses a name on its addresses, a literal and `localhost` alike, with the
/// address in the refusal, and admits a public literal.
#[tokio::test]
async fn the_private_destination_guard_judges_a_name_by_its_addresses() {
    use reqwest::dns::Resolve;
    let guard = DestinationGuard {
        refuse_private: true,
        refuse_own: false,
    };
    for refused in ["127.0.0.1", "localhost", "10.0.0.7"] {
        let name: reqwest::dns::Name = refused.parse().expect("a name");
        let error = guard
            .resolve(name)
            .await
            .err()
            .unwrap_or_else(|| panic!("{refused} must be refused"))
            .to_string();
        assert!(
            error.contains(refused) && error.contains("refuse_private_destinations"),
            "{error}"
        );
    }
    let name: reqwest::dns::Name = "93.184.216.34".parse().expect("a name");
    let addresses: Vec<std::net::SocketAddr> = guard
        .resolve(name)
        .await
        .expect("a public literal is admitted")
        .collect();
    assert_eq!(addresses.len(), 1);
    assert_eq!(addresses[0].ip().to_string(), "93.184.216.34");
}

/// The switch holds both doors: `web_fetch` refuses a URL naming a loopback literal before
/// any connection is made, and the client refuses a redirect hop naming one; without the
/// switch the same fetch reaches the listener.
#[tokio::test]
async fn the_switch_keeps_a_fetch_off_a_loopback_listener() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("listen");
    let origin = format!("http://{}", listener.local_addr().expect("address"));
    let accepted = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    tokio::spawn({
        let accepted = accepted.clone();
        let origin = origin.clone();
        async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                accepted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut request = [0u8; 1024];
                let _ = tokio::io::AsyncReadExt::read(&mut socket, &mut request).await;
                let reply = if request.starts_with(b"GET /hop ") {
                    format!(
                        "HTTP/1.1 302 Found\r\nlocation: {origin}/private\r\ncontent-length: 0\r\n\r\n"
                    )
                } else {
                    "HTTP/1.1 204 No Content\r\ncontent-length: 0\r\n\r\n".to_string()
                };
                let _ = tokio::io::AsyncWriteExt::write_all(&mut socket, reply.as_bytes()).await;
            }
        }
    });
    // Both switches hold both doors the same way; each is tried on its own.
    for (refuse_private, refuse_own, switch) in [
        (true, false, "refuse_private_destinations"),
        (false, true, "`[permissions].network = \"remote\"`"),
    ] {
        let config = WebClientConfig {
            refuse_private_destinations: refuse_private,
            ..WebClientConfig::default()
        };
        let tool = FetchUrlTool {
            refuse_private_destinations: refuse_private,
            refuse_own_addresses: refuse_own,
            client: build_web_client(&config, refuse_own).expect("client"),
            headers: config.headers.clone(),
        };
        let error = tool
            .execute(
                serde_json::json!({ "url": format!("{origin}/") }),
                crate::tools::ToolContext::for_test(tokio_util::sync::CancellationToken::new()),
            )
            .await
            .expect_err("the tool refuses the literal")
            .to_string();
        assert!(
            error.contains("names 127.0.0.1") && error.contains(switch),
            "{error}"
        );
        assert_eq!(
            accepted.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "nothing may have connected"
        );

        // The client's own door, reached without the tool's: the first hop is accepted, the
        // redirect to a loopback literal is not.
        let error = build_web_client(&config, refuse_own)
            .expect("client")
            .get(format!("{origin}/hop"))
            .send()
            .await
            .expect_err("the hop is refused");
        let chain = std::iter::successors(Some(&error as &dyn std::error::Error), |error| {
            error.source()
        })
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(": ");
        assert!(chain.contains(switch), "{chain}");
        assert_eq!(accepted.swap(0, std::sync::atomic::Ordering::SeqCst), 1);
    }

    let open = build_web_client(&WebClientConfig::default(), false).expect("client");
    let response = open
        .get(format!("{origin}/"))
        .send()
        .await
        .expect("reaches the listener");
    assert_eq!(response.status(), reqwest::StatusCode::NO_CONTENT);
}
