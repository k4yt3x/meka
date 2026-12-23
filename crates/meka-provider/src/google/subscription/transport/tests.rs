//! The requests are read off a local listener as the bytes the real client wrote, and held to what
//! the Antigravity CLI 1.6.1 sent in the session captured on 2026-12-20.

use std::io::Read as _;

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::*;

/// One request as a listener read it: the request line, every header line in the order sent, and
/// the body's bytes.
struct Received {
    line: String,
    headers: Vec<String>,
    body: Vec<u8>,
}

/// A listener that reads one request, answers it `{}` and hands back what it read, beside the
/// origin it listens at.
async fn listen_once() -> (String, tokio::task::JoinHandle<Received>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let origin = format!("http://{}", listener.local_addr().expect("address"));
    let peer = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let mut request = Vec::new();
        let mut chunk = [0u8; 4096];
        let (head_end, length) = loop {
            let read = socket.read(&mut chunk).await.expect("read");
            assert_ne!(read, 0, "the request ended before its head did");
            request.extend_from_slice(&chunk[..read]);
            if let Some(head_end) = request.windows(4).position(|window| window == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&request[..head_end]).to_string();
                let length = head
                    .split("\r\n")
                    .find_map(|line| line.strip_prefix("Content-Length: "))
                    .map_or(0, |length| length.parse::<usize>().expect("a length"));
                break (head_end, length);
            }
        };
        while request.len() < head_end + 4 + length {
            let read = socket.read(&mut chunk).await.expect("read");
            assert_ne!(read, 0, "the request ended before its body did");
            request.extend_from_slice(&chunk[..read]);
        }
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
            .await
            .expect("answer");
        let head = String::from_utf8_lossy(&request[..head_end]).to_string();
        let mut lines = head.split("\r\n").map(str::to_string);
        Received {
            line: lines.next().expect("a request line"),
            headers: lines.collect(),
            body: request[head_end + 4..].to_vec(),
        }
    });
    (origin, peer)
}

/// `request` sent, and what the listener read of it.
async fn sent(
    request: reqwest::RequestBuilder,
    peer: tokio::task::JoinHandle<Received>,
) -> Received {
    let response = request.send().await.expect("send");
    assert!(response.status().is_success());
    peer.await.expect("the listener")
}

/// The user agent the client sends from this machine.
fn this_machine_s_user_agent() -> String {
    user_agent(std::env::consts::OS, std::env::consts::ARCH)
}

/// A generate request goes out as the client's does: its headers and no other but reqwest's
/// `Accept`, in the client's order and case, over a body that gunzips to the JSON sent.
#[tokio::test]
async fn a_request_carries_the_client_s_headers_in_order_over_a_gzipped_body() {
    let (origin, peer) = listen_once().await;
    let json = serde_json::json!({"project": "p", "padding": "x".repeat(GZIP_MIN_BYTES)});
    let payload = Payload::from_json(json.to_string()).expect("payload");
    let url = format!("{origin}/v1internal:streamGenerateContent?alt=sse");
    let received = sent(
        post(&http_client().expect("client"), &url, "TOKEN", &payload),
        peer,
    )
    .await;

    assert_eq!(
        received.line,
        "POST /v1internal:streamGenerateContent?alt=sse HTTP/1.1"
    );
    assert_eq!(received.headers, [
        format!("Host: {}", origin.trim_start_matches("http://")),
        format!("User-Agent: {}", this_machine_s_user_agent()),
        format!("Content-Length: {}", received.body.len()),
        "Authorization: Bearer TOKEN".to_string(),
        "Content-Encoding: gzip".to_string(),
        "Content-Type: application/json".to_string(),
        "X-Aicode-Account-Track: consumer".to_string(),
        "Accept-Encoding: gzip".to_string(),
        // reqwest's own, which the client does not send.
        "Accept: */*".to_string(),
    ]);
    let mut unzipped = String::new();
    flate2::read::GzDecoder::new(received.body.as_slice())
        .read_to_string(&mut unzipped)
        .expect("the body is gzip");
    assert_eq!(unzipped, json.to_string());
}

/// The protocols a TLS `ClientHello` offers in its ALPN extension, in its order: `hello` is the
/// handshake message, as the record that carries it holds it.
fn offered_protocols(hello: &[u8]) -> Vec<String> {
    let sized = |at: usize, width: usize| {
        hello[at..at + width]
            .iter()
            .fold(0_usize, |size, byte| size << 8 | usize::from(*byte))
    };
    // The handshake's type and length, the version and the random, then three vectors each
    // behind its own length: the session id, the cipher suites and the compression methods.
    let mut at = 4 + 2 + 32;
    for width in [1, 2, 1] {
        at += width + sized(at, width);
    }
    let end = at + 2 + sized(at, 2);
    at += 2;
    while at + 4 <= end {
        let (kind, length) = (sized(at, 2), sized(at + 2, 2));
        at += 4;
        // The application-layer protocol negotiation extension: a list of names, each behind its
        // length.
        if kind == 16 {
            let mut protocols = Vec::new();
            let mut entry = at + 2;
            while entry < at + length {
                let size = usize::from(hello[entry]);
                protocols.push(
                    String::from_utf8_lossy(&hello[entry + 1..entry + 1 + size]).into_owned(),
                );
                entry += 1 + size;
            }
            return protocols;
        }
        at += length;
    }
    Vec::new()
}

/// The client speaks HTTP/1.1 alone, as the CLI does to Cloud Code and to the token endpoint: where
/// a connection negotiates its protocol, in the TLS handshake, HTTP/1.1 is all the client offers.
/// Over plain TCP nothing is negotiated, so this is the one place the choice shows.
#[tokio::test]
async fn a_tls_handshake_offers_http_1_1_alone() {
    use tokio::io::AsyncReadExt as _;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind an ephemeral port");
    let port = listener.local_addr().expect("the bound address").port();
    // The hello is all the listener reads: it answers nothing and hangs up.
    let hello = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("a connection");
        let mut header = [0_u8; 5];
        socket.read_exact(&mut header).await.expect("a record");
        let mut record = vec![0_u8; usize::from(u16::from_be_bytes([header[3], header[4]]))];
        socket.read_exact(&mut record).await.expect("the hello");
        record
    });

    let outcome = http_client()
        .expect("client")
        .get(format!("https://127.0.0.1:{port}/"))
        .timeout(std::time::Duration::from_secs(30))
        .send()
        .await;
    assert!(outcome.is_err(), "a handshake nobody answers");

    assert_eq!(offered_protocols(&hello.await.expect("the listener")), [
        "http/1.1"
    ]);
}

/// A control call's body is under the client's threshold and goes as it is, with no
/// `Content-Encoding`.
#[tokio::test]
async fn a_small_body_goes_as_it_is() {
    let (origin, peer) = listen_once().await;
    let json = r#"{"metadata":{"ideType":"ANTIGRAVITY"}}"#;
    let payload = Payload::from_json(json.to_string()).expect("payload");
    let url = format!("{origin}/v1internal:loadCodeAssist");
    let received = sent(
        post(&http_client().expect("client"), &url, "TOKEN", &payload),
        peer,
    )
    .await;

    assert_eq!(received.line, "POST /v1internal:loadCodeAssist HTTP/1.1");
    assert_eq!(received.headers, [
        format!("Host: {}", origin.trim_start_matches("http://")),
        format!("User-Agent: {}", this_machine_s_user_agent()),
        format!("Content-Length: {}", json.len()),
        "Authorization: Bearer TOKEN".to_string(),
        "Content-Type: application/json".to_string(),
        "X-Aicode-Account-Track: consumer".to_string(),
        "Accept-Encoding: gzip".to_string(),
        "Accept: */*".to_string(),
    ]);
    assert_eq!(received.body, json.as_bytes());
}

/// The threshold is the client's: a body of 1024 bytes is gzipped and one a byte shorter is not.
#[test]
fn a_body_is_gzipped_from_the_client_s_threshold_up() {
    let under = Payload::from_json("x".repeat(1023)).expect("payload");
    assert!(!under.gzipped);
    assert_eq!(under.bytes, "x".repeat(1023).into_bytes());

    let at = Payload::from_json("x".repeat(1024)).expect("payload");
    assert!(at.gzipped);
    assert_ne!(at.bytes, "x".repeat(1024).into_bytes());
}

/// The gzip header is the ten bytes Go's writer leaves at the default level: the magic and the
/// method, no flags, no modification time, no extra flags and an unknown operating system.
#[test]
fn the_gzip_header_is_the_one_go_writes() {
    let payload = Payload::from_json("x".repeat(GZIP_MIN_BYTES)).expect("payload");
    assert_eq!(
        payload.bytes.get(..10),
        Some([0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff].as_slice())
    );
}

/// The user agent is the captured one on the machine it was captured on, and names every other
/// operating system and architecture as Go names them.
#[test]
fn the_user_agent_names_the_machine_as_go_does() {
    assert_eq!(
        user_agent("linux", "x86_64"),
        "antigravity/cli/1.6.1 (aidev_client; os_type=linux; arch=amd64; cl=1048171266; \
         auth_method=consumer)"
    );
    assert!(user_agent("macos", "aarch64").contains("os_type=darwin; arch=arm64;"));
    assert!(user_agent("windows", "x86_64").contains("os_type=windows; arch=amd64;"));
}

/// A form is written by key, as Go's `url.Values.Encode` sorts one, in whatever order a caller
/// names its pairs.
#[test]
fn a_form_is_written_by_key_as_go_sorts_it() {
    assert_eq!(
        form_body(&[
            ("scope", "a b"),
            ("client_id", "id"),
            ("grant_type", "refresh_token"),
            ("client_secret", "s"),
        ]),
        "client_id=id&client_secret=s&grant_type=refresh_token&scope=a+b"
    );
}

/// A token call is the form Go's HTTP client posts for the CLI: its three headers beside the host
/// and the length, and the pairs by key, escaped as Go escapes them.
#[tokio::test]
async fn a_token_call_is_the_form_go_s_client_posts() {
    let (origin, peer) = listen_once().await;
    let body = "client_id=id.apps.googleusercontent.com&grant_type=refresh_token&\
                refresh_token=1%2F%2Frt-_.~%2A&scope=https%3A%2F%2Fwww.googleapis.com%2Fauth%\
                2Fcloud-platform+https%3A%2F%2Fwww.googleapis.com%2Fauth%2Faicode";
    let received = sent(
        token_request(
            &http_client().expect("client"),
            &format!("{origin}/token"),
            &[
                ("client_id", "id.apps.googleusercontent.com"),
                ("grant_type", "refresh_token"),
                ("refresh_token", "1//rt-_.~*"),
                (
                    "scope",
                    "https://www.googleapis.com/auth/cloud-platform \
                     https://www.googleapis.com/auth/aicode",
                ),
            ],
        ),
        peer,
    )
    .await;

    assert_eq!(received.line, "POST /token HTTP/1.1");
    assert_eq!(received.headers, [
        format!("Host: {}", origin.trim_start_matches("http://")),
        "User-Agent: Go-http-client/1.1".to_string(),
        format!("Content-Length: {}", body.len()),
        "Content-Type: application/x-www-form-urlencoded".to_string(),
        "Accept-Encoding: gzip".to_string(),
        "Accept: */*".to_string(),
    ]);
    assert_eq!(String::from_utf8_lossy(&received.body), body);
}

/// The read of Google's userinfo is Go's `GET` under the token, with no header of Cloud Code's.
#[tokio::test]
async fn a_userinfo_read_is_go_s_get() {
    let (origin, peer) = listen_once().await;
    let url = format!("{origin}/oauth2/v2/userinfo");
    let received = sent(get(&http_client().expect("client"), &url, "TOKEN"), peer).await;

    assert_eq!(received.line, "GET /oauth2/v2/userinfo HTTP/1.1");
    assert_eq!(received.headers, [
        format!("Host: {}", origin.trim_start_matches("http://")),
        "User-Agent: Go-http-client/1.1".to_string(),
        "Authorization: Bearer TOKEN".to_string(),
        "Accept-Encoding: gzip".to_string(),
        "Accept: */*".to_string(),
    ]);
    assert!(received.body.is_empty());
}
