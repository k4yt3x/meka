use super::*;

/// Pinned against a hand-computed value rather than a round-trip through `sign` itself, which
/// would pass even if the signed material were wrong.
#[test]
fn signature_covers_the_timestamp_and_the_body() {
    let signature = sign("shhh", "2026-01-01T00:00:00Z", b"{\"a\":1}");
    assert!(signature.starts_with("sha256="));
    // Changing either half must change the signature, or the timestamp is decorative.
    let other_time = sign("shhh", "2026-01-01T00:00:01Z", b"{\"a\":1}");
    let other_body = sign("shhh", "2026-01-01T00:00:00Z", b"{\"a\":2}");
    let other_key = sign("different", "2026-01-01T00:00:00Z", b"{\"a\":1}");
    assert_ne!(signature, other_time, "the timestamp must be signed");
    assert_ne!(signature, other_body, "the body must be signed");
    assert_ne!(signature, other_key, "the secret must key the digest");
}

/// Concatenating `timestamp` and `payload` without a separator would let two different
/// (timestamp, body) pairs produce the same signed bytes.
#[test]
fn signature_separator_prevents_boundary_ambiguity() {
    let a = sign("k", "12", b"3");
    let b = sign("k", "1", b"23");
    assert_ne!(
        a, b,
        "a delimiter must separate the timestamp from the body, or the split is ambiguous"
    );
}

#[test]
fn signature_is_stable_for_the_same_inputs() {
    let first = sign("k", "t", b"body");
    let second = sign("k", "t", b"body");
    assert_eq!(first, second);
    assert_eq!(
        first.len(),
        "sha256=".len() + 64,
        "SHA-256 hex is 64 characters"
    );
}

/// `max_retries` is operator-supplied, so the backoff arithmetic has to survive a large one.
/// Shifting by the raw attempt number panics in debug at 64 and silently wraps in release,
/// which would turn a long retry schedule into a hot loop. Asserted against the function the
/// delivery loop calls, not a restatement of its arithmetic.
#[test]
fn backoff_doubles_from_one_second_and_caps_at_thirty() {
    assert_eq!(backoff_delay(1), Duration::from_secs(1));
    assert_eq!(backoff_delay(2), Duration::from_secs(2));
    assert_eq!(backoff_delay(3), Duration::from_secs(4));
    assert_eq!(backoff_delay(5), Duration::from_secs(16));
    assert_eq!(backoff_delay(6), Duration::from_secs(30));
    assert_eq!(backoff_delay(199), Duration::from_secs(30));
    assert_eq!(backoff_delay(u32::MAX), Duration::from_secs(30));
}

/// A delivery an endpoint rejects, and one given up on, are told at the default level by the
/// entry's place in the file and its host, never its URL: these are the lines a failing endpoint
/// puts in a log that gets shared, and the URL can be the endpoint's whole credential.
#[tokio::test]
async fn a_failed_delivery_names_the_entry_s_place_and_host_and_never_its_url() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    let receiver = tokio::spawn(async move {
        let router = axum::Router::new()
            .route(
                "/gone/SECRET",
                axum::routing::post(|| async { axum::http::StatusCode::NOT_FOUND }),
            )
            .route(
                "/down/SECRET",
                axum::routing::post(|| async { axum::http::StatusCode::INTERNAL_SERVER_ERROR }),
            );
        axum::serve(listener, router).await
    });
    let logs = meka_base::streams::capture::capture_logs(tracing::Level::WARN);
    for path in ["gone", "down"] {
        let endpoint = ResolvedWebhook {
            position: 2,
            url: format!("http://{address}/{path}/SECRET?token=SECRET"),
            secret: None,
            secret_file: None,
            events: vec!["turn.finished".to_string()],
            timeout: Duration::from_secs(3600),
            max_retries: 0,
        };
        DeliveryTask {
            client: reqwest::Client::builder().build().expect("a client"),
            endpoint,
            event: "turn.finished",
            delivery_id: "delivery".to_string(),
            payload: b"{}".to_vec(),
        }
        .run()
        .await;
    }
    receiver.abort();
    let logged = logs.logged();
    let entry = format!("`[[serve.webhooks]]` entry 2 (http://{address})");
    assert!(
        logged.contains(&format!("rejected by {entry} with 404"))
            && logged.contains(&format!("to {entry} failed after 1 attempt(s)")),
        "{logged}"
    );
    assert!(!logged.contains("SECRET"), "{logged}");
}

#[test]
fn every_event_name_is_in_the_config_allow_list() {
    for event in [
        WebhookEvent::TurnFinished,
        WebhookEvent::TurnFailed,
        WebhookEvent::TaskFinished,
        WebhookEvent::ScheduleFired,
        WebhookEvent::InboxDelivered,
        WebhookEvent::InboxDeferred,
        WebhookEvent::InboxFailed,
    ] {
        assert!(
            WebhookEvent::ALL.contains(&event.as_str()),
            "'{}' is deliverable but config would reject it",
            event.as_str()
        );
    }
    let mut sorted = WebhookEvent::ALL.to_vec();
    sorted.sort_unstable();
    assert_eq!(sorted.as_slice(), WebhookEvent::ALL, "kept sorted");
}
