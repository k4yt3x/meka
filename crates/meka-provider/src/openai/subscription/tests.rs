use std::sync::Arc;

use super::*;
use crate::{StopReason, aggregate_stream};

/// Codex's user agent: its originator and release, the operating system as `os_info` names
/// it, and the terminal as Codex names none.
#[test]
fn the_user_agent_is_codex_s() {
    assert_eq!(
        codex_user_agent(&os_info::Info::with_type(os_info::Type::Arch)),
        format!("codex_cli_rs/{CODEX_VERSION} (Arch Linux Unknown; unknown) unknown")
    );
}

fn credential_for_test() -> AuthCredential {
    AuthCredential::OAuthToken {
        access_token: "access-test".to_string(),
        refresh_token: Some("refresh-test".to_string()),
        // 1 day in the future to avoid the refresh path during construction.
        expires_at: Some(crate::credential::now_epoch_millis() + 86_400_000),
        account_id: Some("workspace-test".to_string()),
        scopes: None,
    }
}

fn provider_for_test() -> ChatGptSubscriptionProvider {
    ChatGptSubscriptionProvider::from_settings(
        crate::ProviderBuilder::new(
            meka_base::config::Backend::ChatGptSubscription,
            credential_for_test(),
            "gpt-5".to_string(),
        )
        .base_url(None)
        .client_id(None)
        .oauth_token_url(None)
        .token_store(None)
        .credential_key(Some("test".to_string()))
        .effort(Some("high".to_string()))
        .max_output_tokens(None),
    )
    .expect("provider")
}

/// A stream that never started is retryable here too.
///
/// The Codex sibling of the pair in `provider::anthropic::subscription`: its own `.send()`
/// site, so its own wiring into [`meka_base::error::provider_transport_error`] and its own chance
/// to return a bare `MekaError::Provider` that the agent loop discards.
/// `credential_for_test`'s expiry is a day out, so `ensure_valid_credential` takes no
/// refresh round trip first.
#[tokio::test]
async fn a_stream_that_could_not_start_reports_a_retryable_failure() {
    // Held to the end of the test: a port bound and dropped can be handed to another test's
    // listener a moment later, and then it answers.
    let refused = meka_base::error::RefusedPort::for_test();
    let port = refused.port();

    let provider = ChatGptSubscriptionProvider::from_settings(
        crate::ProviderBuilder::new(
            meka_base::config::Backend::ChatGptSubscription,
            credential_for_test(),
            "gpt-5".to_string(),
        )
        .base_url(Some(format!("http://127.0.0.1:{port}/v1")))
        .client_id(None)
        .oauth_token_url(None)
        .token_store(None)
        .credential_key(Some("test".to_string()))
        .effort(Some("high".to_string()))
        .max_output_tokens(None),
    )
    .expect("provider");
    let (sender, _receiver) = mpsc::channel(8);
    let error = provider
        .stream(
            CompletionRequest::new("", &[Message::user("hello")], &[]),
            sender,
            CancellationToken::new(),
        )
        .await
        .expect_err("nothing is listening there");

    assert!(
        matches!(error, MekaError::RetryableProvider { .. }),
        "a stream that never started must be retryable, got: {error}"
    );
}

/// A mock endpoint that captures the head of the one request it receives, lowercased, and
/// rejects it: the request is the point of the tests that use it, not an answer.
async fn mock_endpoint_capturing_the_head()
-> (std::net::SocketAddr, tokio::sync::oneshot::Receiver<String>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind a mock responses endpoint");
    let local = listener.local_addr().expect("local addr");
    let (head_sender, head_receiver) = tokio::sync::oneshot::channel::<String>();
    tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let mut buffer = Vec::with_capacity(4096);
        loop {
            let mut chunk = [0u8; 2048];
            let read = match socket.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(read) => read,
            };
            buffer.extend_from_slice(&chunk[..read]);
            if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
                break;
            }
        }
        let end = buffer
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .unwrap_or(buffer.len());
        let head = String::from_utf8_lossy(&buffer[..end]).to_ascii_lowercase();
        // The test does not need an answer, so the shortest rejection will do.
        let response =
            "HTTP/1.1 400 Bad Request\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
        if socket.write_all(response.as_bytes()).await.is_err() {
            return;
        }
        if socket.shutdown().await.is_err() {
            return;
        }
        if head_sender.send(head).is_err() {
            tracing::debug!("the test dropped its receiver before the head arrived");
        }
    });

    (local, head_receiver)
}

/// The turn request names its content type once. Set by `apply_headers` too, beside the shared
/// send that attaches the serialized body, it would go out twice: `reqwest` appends rather than
/// replaces, and the backend rejects a request with two of them as an unsupported content type.
#[tokio::test]
async fn a_turn_request_carries_one_content_type_header() {
    let (local, head_receiver) = mock_endpoint_capturing_the_head().await;
    let provider = ChatGptSubscriptionProvider::from_settings(
        crate::ProviderBuilder::new(
            meka_base::config::Backend::ChatGptSubscription,
            credential_for_test(),
            "gpt-5".to_string(),
        )
        .base_url(Some(format!("http://{local}")))
        .client_id(None)
        .oauth_token_url(None)
        .token_store(None)
        .credential_key(Some("test".to_string()))
        .effort(Some("high".to_string()))
        .max_output_tokens(None),
    )
    .expect("provider");
    let (sender, _receiver) = mpsc::channel(8);
    // The rejection is the point of the mock, not of the test.
    if let Ok(()) = provider
        .stream(
            CompletionRequest::new("", &[Message::user("hello")], &[]),
            sender,
            CancellationToken::new(),
        )
        .await
    {
        panic!("a 400 from the endpoint must not read as a completed stream");
    }
    let head = head_receiver.await.expect("the mock saw the request");
    let content_types = head
        .lines()
        .filter(|line| line.starts_with("content-type:"))
        .count();
    assert_eq!(
        content_types, 1,
        "the turn request must carry exactly one Content-Type header; head:\n{head}"
    );
}

/// A profile's program goes out as Codex sends it, and a profile stating none sends no field,
/// which leaves the program to the server.
#[test]
fn only_a_profile_naming_a_program_sends_access_programs() {
    let body_for = |program: Option<&str>| {
        ChatGptSubscriptionProvider {
            cyber_access_program: program.map(str::to_string),
            ..provider_for_test()
        }
        .build_body("s", &[Message::user("hi")], &[], &[], &Default::default())
    };
    assert_eq!(
        body_for(Some("daybreak_blue"))["access_programs"],
        serde_json::json!({"cyber": "daybreak_blue"})
    );
    let unset = body_for(None);
    assert!(unset.get("access_programs").is_none(), "{unset}");
}

/// One conversation's requests have to reach the machine holding its cached prefix. Codex
/// names its thread in `prompt_cache_key`, and the endpoint routes on it; measured without
/// it, the cache answered one request in four of a conversation whose prefix never changed.
#[test]
fn a_turn_names_its_session_as_the_prompt_cache_key() {
    let session_id = uuid::Uuid::new_v4();
    let attribution = crate::Attribution {
        session_id: Some(session_id),
        ..Default::default()
    };
    let body = provider_for_test().build_body("s", &[Message::user("hi")], &[], &[], &attribution);
    assert_eq!(body["prompt_cache_key"], session_id.to_string(), "{body}");

    // A side query that serves no session sends no key rather than an empty one.
    let bare =
        provider_for_test().build_body("s", &[Message::user("hi")], &[], &[], &Default::default());
    assert!(bare.get("prompt_cache_key").is_none(), "{bare}");
}

/// The headers Codex sends beside the key: the endpoint derives cache affinity from
/// `session-id`, so a request that carries the key in the body alone is still spread.
#[tokio::test]
async fn a_turn_request_carries_its_session_in_the_affinity_headers() {
    let (local, head_receiver) = mock_endpoint_capturing_the_head().await;
    let provider = ChatGptSubscriptionProvider::from_settings(
        crate::ProviderBuilder::new(
            meka_base::config::Backend::ChatGptSubscription,
            credential_for_test(),
            "gpt-5".to_string(),
        )
        .base_url(Some(format!("http://{local}")))
        .client_id(None)
        .oauth_token_url(None)
        .token_store(None)
        .credential_key(Some("test".to_string()))
        .effort(Some("high".to_string()))
        .max_output_tokens(None),
    )
    .expect("provider");
    let session_id = uuid::Uuid::new_v4();
    let attribution = crate::Attribution {
        session_id: Some(session_id),
        ..Default::default()
    };
    let (sender, _receiver) = mpsc::channel(8);
    // The rejection is the point of the mock, not of the test.
    if let Ok(()) = provider
        .stream(
            CompletionRequest::new("", &[Message::user("hello")], &[]).attributed(attribution),
            sender,
            CancellationToken::new(),
        )
        .await
    {
        panic!("a 400 from the endpoint must not read as a completed stream");
    }
    let head = head_receiver.await.expect("the mock saw the request");
    for header in ["session-id", "thread-id"] {
        assert!(
            head.lines()
                .any(|line| line == format!("{header}: {session_id}")),
            "the turn request must carry `{header}`; head:\n{head}"
        );
    }
}

/// An account read that an endpoint accepts and never answers ends on its own timeout, as the
/// Claude sibling's does: no stop reaches one, and a screen or an editor awaits it.
#[tokio::test]
async fn an_account_read_nobody_answers_ends_on_its_own_timeout() {
    let endpoint = crate::credential::testing::SilentEndpoint::after(&[]).await;
    let provider = ChatGptSubscriptionProvider::from_settings(
        crate::ProviderBuilder::new(
            meka_base::config::Backend::ChatGptSubscription,
            credential_for_test(),
            "gpt-5".to_string(),
        )
        .base_url(Some(format!("{}/v1", endpoint.base_url)))
        .client_id(None)
        .oauth_token_url(None)
        .token_store(None)
        .credential_key(Some("test".to_string()))
        .effort(Some("high".to_string()))
        .max_output_tokens(None),
    )
    .expect("provider");

    let error = endpoint
        .outcome_of(provider.fetch_usage())
        .await
        .expect_err("an unanswered read is a failure");
    assert!(
        matches!(error, MekaError::RetryableProvider { .. }),
        "{error}"
    );
}

/// The stats probe classifies a dead endpoint the same way the turn path does.
///
/// Its own `.send()` and response-read, so its own chance to bypass the shared classifier.
///
/// Nothing retries this -- its caller is `meka account stats`, outside any retry loop -- so
/// classifying it changes only how the failure reads. Worth pinning anyway: it is the same
/// classifier the turn path depends on, and a probe that stops calling it has grown its own
/// private rules.
#[tokio::test]
async fn the_stats_probe_reports_a_dead_endpoint_as_retryable() {
    // Held to the end of the test: a port bound and dropped can be handed to another test's
    // listener a moment later, and then it answers.
    let refused = meka_base::error::RefusedPort::for_test();
    let port = refused.port();

    let provider = ChatGptSubscriptionProvider::from_settings(
        crate::ProviderBuilder::new(
            meka_base::config::Backend::ChatGptSubscription,
            credential_for_test(),
            "gpt-5".to_string(),
        )
        .base_url(Some(format!("http://127.0.0.1:{port}/v1")))
        .client_id(None)
        .oauth_token_url(None)
        .token_store(None)
        .credential_key(Some("test".to_string()))
        .effort(Some("high".to_string()))
        .max_output_tokens(None),
    )
    .expect("provider");
    let error = provider
        .fetch_usage_stats()
        .await
        .expect_err("nothing is listening there");

    assert!(
        matches!(error, MekaError::RetryableProvider { .. }),
        "{error}"
    );
}

/// This backend keeps the `include` its API-key sibling refuses to send.
///
/// The other half of the split asserted in `openai-responses`: there, an OpenAI extension must
/// never reach an endpoint that may not implement it; here, the endpoint is always ChatGPT and
/// the first-party Codex client asks for the same thing, so reasoning survives the stateless
/// round trip. Dropping it here would be silent -- the requests would still succeed, just
/// without reasoning carried across turns.
#[test]
fn the_subscription_asks_chatgpt_to_round_trip_its_reasoning() {
    let body =
        provider_for_test().build_body("s", &[Message::user("hi")], &[], &[], &Default::default());
    assert_eq!(body["reasoning"]["effort"], "high");
    let include = body["include"].as_array().expect("include");
    assert!(
        include
            .iter()
            .any(|value| value == "reasoning.encrypted_content"),
        "{body}"
    );
}

/// The summary is the only part of the reasoning a person ever sees. Without it the model
/// still thinks, the stream carries no summary deltas, and a long think renders as a hang.
#[test]
fn the_subscription_asks_chatgpt_to_summarize_its_reasoning() {
    let body =
        provider_for_test().build_body("s", &[Message::user("hi")], &[], &[], &Default::default());
    assert_eq!(body["reasoning"]["summary"], "auto", "{body}");
}

/// Neither ask may hinge on an effort being configured: with none, the shared body omits
/// `reasoning` entirely, so there is nothing for the `include` to attach to, and the profile a
/// user gets by default would ask ChatGPT for neither a summary nor encrypted reasoning. Codex
/// sends `reasoning` on every request and omits only the fields it has no value for.
#[test]
fn an_unconfigured_profile_still_asks_for_a_summary_and_encrypted_reasoning() {
    let unconfigured = ChatGptSubscriptionProvider::from_settings(
        crate::ProviderBuilder::new(
            meka_base::config::Backend::ChatGptSubscription,
            credential_for_test(),
            "gpt-6-astra".to_string(),
        )
        .base_url(None)
        .client_id(None)
        .oauth_token_url(None)
        .token_store(None)
        .credential_key(Some("test".to_string()))
        .effort(None)
        .max_output_tokens(None),
    )
    .expect("provider");
    let body = unconfigured.build_body("s", &[Message::user("hi")], &[], &[], &Default::default());

    assert!(body["reasoning"].get("effort").is_none(), "{body}");
    assert_eq!(body["reasoning"]["summary"], "auto", "{body}");
    assert_eq!(
        body["include"],
        serde_json::json!(["reasoning.encrypted_content"]),
        "{body}"
    );
}

#[test]
fn an_unconfigured_profile_sends_no_reasoning_effort() {
    // Effort belongs to the provider: unset means the Responses API applies its own default,
    // which Meka asks for by omitting the field rather than by naming a tier.
    let unconfigured = ChatGptSubscriptionProvider::from_settings(
        crate::ProviderBuilder::new(
            meka_base::config::Backend::ChatGptSubscription,
            credential_for_test(),
            "gpt-6-astra".to_string(),
        )
        .base_url(None)
        .client_id(None)
        .oauth_token_url(None)
        .token_store(None)
        .credential_key(Some("test".to_string()))
        .effort(None)
        .max_output_tokens(None),
    )
    .expect("provider");
    assert_eq!(unconfigured.resolved_effort(), None);

    let configured = ChatGptSubscriptionProvider::from_settings(
        crate::ProviderBuilder::new(
            meka_base::config::Backend::ChatGptSubscription,
            credential_for_test(),
            "gpt-6-astra".to_string(),
        )
        .base_url(None)
        .client_id(None)
        .oauth_token_url(None)
        .token_store(None)
        .credential_key(Some("test".to_string()))
        .effort(Some("medium".to_string()))
        .max_output_tokens(None),
    )
    .expect("provider");
    assert_eq!(configured.resolved_effort().as_deref(), Some("medium"));
}

#[test]
fn usage_url_default_appends_backend_api_wham() {
    assert_eq!(
        provider_for_test().usage_url(),
        "https://chatgpt.com/backend-api/wham/usage"
    );
}

/// The account's usage as `/wham/usage` answered it in `body`, read as [`fetch_usage`] reads it.
///
/// [`fetch_usage`]: crate::Provider::fetch_usage
fn usage_of(body: &str) -> AccountUsage {
    let (modeled, whole) =
        crate::read_usage_response::<CodexUsageResponse>(body, "Codex usage").expect("usage");
    modeled.into_account_usage(whole)
}

#[test]
fn codex_usage_maps_windows_and_note() {
    // Shaped like the ChatGPT-backend `/wham/usage` body (RateLimitStatusPayload).
    let body = r#"{
            "plan_type": "plus",
            "rate_limit": {
                "allowed": true,
                "limit_reached": false,
                "primary_window": {"used_percent": 42, "limit_window_seconds": 18000, "reset_at": 123},
                "secondary_window": {"used_percent": 84, "limit_window_seconds": 604800, "reset_at": 456}
            },
            "credits": {"has_credits": true, "unlimited": false, "balance": "9.99"}
        }"#;
    let usage = usage_of(body);
    assert_eq!(usage.windows.len(), 2);
    // Named by the slot each fills, whatever its length.
    assert_eq!(usage.windows[0].id, "primary");
    assert_eq!(usage.windows[1].id, "secondary");
    // 18000s = 300min -> 5-hour; 604800s = 10080min -> Weekly.
    assert_eq!(usage.windows[0].label, "5-hour");
    assert_eq!(usage.windows[0].used_percent, 42.0);
    assert_eq!(usage.windows[0].resets_at, Some(123));
    assert_eq!(usage.windows[1].label, "Weekly");
    // Plan stays in the note; credits move to extra_usage.
    assert_eq!(usage.note.as_deref(), Some("plan: plus"));
    let extra = usage.extra_usage.expect("extra_usage");
    assert!(extra.enabled);
    assert_eq!(extra.balance, Some(9.99));
}

#[test]
fn codex_extra_usage_parses_spend_control() {
    let body = r#"{
            "plan_type": "pro",
            "credits": {"has_credits": true, "unlimited": false, "balance": "$5.00"},
            "spend_control": {"individual_limit": {"used": "$3.50", "used_percent": 70}}
        }"#;
    let extra = usage_of(body).extra_usage.expect("extra_usage");
    assert!(extra.enabled);
    assert_eq!(extra.balance, Some(5.0));
    assert_eq!(extra.used, Some(3.5));
    assert_eq!(extra.utilization, Some(70.0));
}

#[test]
fn codex_extra_usage_spend_only_is_enabled() {
    // No purchased credits, but recorded spend against a cap: must render as enabled, not
    // "disabled · $X spent".
    let body = r#"{
            "spend_control": {"individual_limit": {"used": "$3.50", "used_percent": 70}}
        }"#;
    let extra = usage_of(body).extra_usage.expect("extra_usage");
    assert!(extra.enabled);
    assert_eq!(extra.used, Some(3.5));
}

#[test]
fn codex_window_missing_used_percent_is_skipped_not_fatal() {
    // A partial window object (no `used_percent`) degrades to being dropped rather than failing
    // the whole payload; the complete sibling window still parses.
    let body = r#"{
            "rate_limit": {
                "primary_window": {"limit_window_seconds": 18000, "reset_at": 123},
                "secondary_window": {"used_percent": 84, "limit_window_seconds": 604800}
            }
        }"#;
    let usage = usage_of(body);
    assert_eq!(usage.windows.len(), 1);
    assert_eq!(usage.windows[0].id, "secondary");
    assert_eq!(usage.windows[0].label, "Weekly");
    assert_eq!(usage.windows[0].used_percent, 84.0);
}

#[test]
fn codex_profile_maps_usage_stats() {
    let body = r#"{
            "stats": {
                "lifetime_tokens": 1200000,
                "peak_daily_tokens": 45000,
                "current_streak_days": 3,
                "longest_streak_days": 12,
                "daily_usage_buckets": [
                    {"start_date": "2026-06-30", "tokens": 8100},
                    {"start_date": "2026-07-01", "tokens": 12300}
                ]
            }
        }"#;
    let stats = serde_json::from_str::<CodexProfileResponse>(body)
        .unwrap()
        .into_usage_stats();
    assert_eq!(stats.lifetime_tokens, Some(1_200_000));
    assert_eq!(stats.current_streak_days, Some(3));
    assert_eq!(stats.daily.len(), 2);
    assert_eq!(stats.daily[1].date, "2026-07-01");
    assert_eq!(stats.daily[1].tokens, 12300);
}

/// Codex types the bucket list as nullable, so a profile stating `null` keeps its other stats.
#[test]
fn codex_profile_with_null_buckets_keeps_its_stats() {
    let body = r#"{"stats": {"lifetime_tokens": 5, "daily_usage_buckets": null}}"#;
    let stats = serde_json::from_str::<CodexProfileResponse>(body)
        .unwrap()
        .into_usage_stats();
    assert_eq!(stats.lifetime_tokens, Some(5));
    assert!(stats.daily.is_empty());
}

#[test]
fn codex_usage_empty_rate_limit_is_no_windows() {
    let usage = usage_of(r#"{"plan_type": "pro"}"#);
    assert!(usage.windows.is_empty());
    assert_eq!(usage.note.as_deref(), Some("plan: pro"));
}

/// The body rides along whole, as the provider's response: a `/wham/usage` body as a business
/// seat answered it on 2026-12-27, its identifiers replaced, with the members Meka reads nothing
/// of and the order the server wrote them in.
#[test]
fn codex_usage_keeps_the_provider_s_response_whole() {
    let body = r#"{
        "user_id": "user-test",
        "account_id": "account-test",
        "email": "person@example.com",
        "plan_type": "self_serve_business_prolite",
        "rate_limit": {"allowed": true, "limit_reached": false, "primary_window": {"used_percent": 0, "limit_window_seconds": 604800, "reset_after_seconds": 604800, "reset_at": 1798996457}, "secondary_window": null},
        "code_review_rate_limit": null,
        "additional_rate_limits": null,
        "model_usage": {"gpt-6-astra": {"available": true, "available_at": null, "credits_would_enable": false}},
        "credits": {"has_credits": true, "unlimited": false, "overage_limit_reached": false, "balance": null},
        "spend_control": {"reached": false, "individual_limit": {"source": "workspace_spend_controls", "unit": "credit", "limit": "500", "used": "0.0", "remaining": "500.0", "used_percent": 0, "reset_at": 1798761601}}
    }"#;
    let usage = usage_of(body);
    assert_eq!(usage.windows.len(), 1);
    assert_eq!(
        (
            usage.windows[0].id.as_str(),
            usage.windows[0].label.as_str()
        ),
        ("primary", "Weekly")
    );
    let sent: serde_json::Value = serde_json::from_str(body).expect("the body");
    assert_eq!(usage.provider_response, sent);
    assert_eq!(
        usage.provider_response["model_usage"]["gpt-6-astra"]["available"],
        true
    );
    let members: Vec<&String> = usage
        .provider_response
        .as_object()
        .expect("an object")
        .keys()
        .collect();
    assert_eq!(members[..4], [
        "user_id",
        "account_id",
        "email",
        "plan_type"
    ]);
}

#[test]
fn responses_url_default_appends_backend_api_codex() {
    let provider = provider_for_test();
    assert_eq!(
        provider.responses_url(),
        "https://chatgpt.com/backend-api/codex/responses"
    );
}

#[test]
fn responses_url_user_supplied_backend_api_path_preserved() {
    let provider = ChatGptSubscriptionProvider::from_settings(
        crate::ProviderBuilder::new(
            meka_base::config::Backend::ChatGptSubscription,
            credential_for_test(),
            "gpt-5".to_string(),
        )
        .base_url(Some("https://example.com/backend-api/codex".to_string()))
        .client_id(None)
        .oauth_token_url(None)
        .token_store(None)
        .credential_key(Some("test".to_string()))
        .effort(None)
        .max_output_tokens(None),
    )
    .expect("provider");
    assert_eq!(
        provider.responses_url(),
        "https://example.com/backend-api/codex/responses"
    );
}

/// A host name is not a path. `https://codex.example.com` contains `/codex` as a substring,
/// and routed by it would reach `/responses` on a host that expects
/// `/backend-api/codex/responses`.
#[test]
fn a_host_named_codex_is_not_a_codex_path() {
    for (base, expected) in [
        (
            "https://codex.example.com",
            "https://codex.example.com/backend-api/codex/responses",
        ),
        (
            "https://proxy.example.com/codex-mirror",
            "https://proxy.example.com/codex-mirror/backend-api/codex/responses",
        ),
    ] {
        let provider = ChatGptSubscriptionProvider::from_settings(
            crate::ProviderBuilder::new(
                meka_base::config::Backend::ChatGptSubscription,
                credential_for_test(),
                "gpt-5".to_string(),
            )
            .base_url(Some(base.to_string()))
            .client_id(None)
            .oauth_token_url(None)
            .token_store(None)
            .credential_key(Some("test".to_string()))
            .effort(None)
            .max_output_tokens(None),
        )
        .expect("provider");
        assert_eq!(provider.responses_url(), expected, "for {base}");
    }
}

/// The two shapes the request paths are built by appending to, and nothing in between: a
/// `/backend-api` alone would take `/responses` and reach nothing, and a `/codex` under any
/// other prefix puts the account endpoints somewhere no server has them.
#[test]
fn a_base_url_is_one_of_two_shapes_or_refused() {
    for (base, shape) in [
        ("https://chatgpt.com", ChatGptBaseUrlShape::Root),
        ("https://chatgpt.com/", ChatGptBaseUrlShape::Root),
        (
            "https://proxy.example.com/openai",
            ChatGptBaseUrlShape::Root,
        ),
        ("https://codex.example.com", ChatGptBaseUrlShape::Root),
        (
            "https://chatgpt.com/backend-api/codex",
            ChatGptBaseUrlShape::CodexRoot,
        ),
        (
            "https://proxy.example.com/v1/backend-api/codex/",
            ChatGptBaseUrlShape::CodexRoot,
        ),
    ] {
        assert_eq!(
            chatgpt_base_url_shape(base).expect(base),
            shape,
            "for {base}"
        );
    }
    for base in [
        "https://chatgpt.com/backend-api",
        "https://proxy.example.com/codex",
        "https://chatgpt.com/codex/backend-api",
        "https://chatgpt.com/backend-api/codex/v1",
        "https://chatgpt.com/backend-api/codex/backend-api/codex",
        "chatgpt.com",
    ] {
        let error = chatgpt_base_url_shape(base).expect_err(base);
        // The class as well as the words. The message names the operator's endpoint, and as
        // `Config` it would be a refusal `meka serve` hands back verbatim in a 422; a caller can
        // do nothing about a `base_url` in someone else's `config.toml`. `meka account add`
        // asks the same question and still prints it, because there the reader typed it.
        assert!(
            matches!(error, MekaError::Installation(_)),
            "a `base_url` shape is the operator's to fix: {error:?}"
        );
        let error = error.to_string();
        assert!(error.contains(base), "names the value: {error}");
    }
}

/// The config.toml door: a hand-edited `base_url` is refused where the provider is built, so
/// the first turn reports the shape rather than a 404 from a path nothing serves.
#[test]
fn building_the_provider_refuses_a_base_url_of_neither_shape() {
    let error = ChatGptSubscriptionProvider::from_settings(
        crate::ProviderBuilder::new(
            meka_base::config::Backend::ChatGptSubscription,
            credential_for_test(),
            "gpt-5".to_string(),
        )
        .base_url(Some("https://chatgpt.com/backend-api".to_string()))
        .client_id(None)
        .oauth_token_url(None)
        .token_store(None)
        .credential_key(Some("test".to_string()))
        .effort(None)
        .max_output_tokens(None),
    )
    .err()
    .expect("refused")
    .to_string();
    assert!(error.contains("/backend-api/codex"), "{error}");
}

#[test]
fn responses_url_strips_trailing_slash() {
    let provider = ChatGptSubscriptionProvider::from_settings(
        crate::ProviderBuilder::new(
            meka_base::config::Backend::ChatGptSubscription,
            credential_for_test(),
            "gpt-5".to_string(),
        )
        .base_url(Some("https://chatgpt.com/".to_string()))
        .client_id(None)
        .oauth_token_url(None)
        .token_store(None)
        .credential_key(Some("test".to_string()))
        .effort(None)
        .max_output_tokens(None),
    )
    .expect("provider");
    assert_eq!(
        provider.responses_url(),
        "https://chatgpt.com/backend-api/codex/responses"
    );
}

#[tokio::test]
async fn ensure_valid_credential_returns_token_and_account_id() {
    let provider = provider_for_test();
    let (bearer, account_id) = provider
        .ensure_valid_credential()
        .await
        .expect("valid credential");
    assert_eq!(bearer, "access-test");
    assert_eq!(account_id.as_deref(), Some("workspace-test"));
}

#[tokio::test]
async fn ensure_valid_credential_rejects_api_key() {
    let provider = ChatGptSubscriptionProvider::from_settings(
        crate::ProviderBuilder::new(
            meka_base::config::Backend::ChatGptSubscription,
            AuthCredential::ApiKey("sk-test".to_string()),
            "gpt-5".to_string(),
        )
        .base_url(None)
        .client_id(None)
        .oauth_token_url(None)
        .token_store(None)
        .credential_key(Some("test".to_string()))
        .effort(None)
        .max_output_tokens(None),
    )
    .expect("provider");
    let result = provider.ensure_valid_credential().await;
    assert!(matches!(result, Err(MekaError::Provider(_))));
}

#[tokio::test]
async fn ensure_valid_credential_no_refresh_token_when_expired() {
    // Token already expired, no refresh available → error.
    let provider = ChatGptSubscriptionProvider::from_settings(
        crate::ProviderBuilder::new(
            meka_base::config::Backend::ChatGptSubscription,
            AuthCredential::OAuthToken {
                access_token: "old".to_string(),
                refresh_token: None,
                expires_at: Some(crate::credential::now_epoch_millis() - 1_000),
                account_id: None,
                scopes: None,
            },
            "gpt-5".to_string(),
        )
        .base_url(None)
        .client_id(None)
        .oauth_token_url(None)
        .token_store(None)
        .credential_key(Some("test".to_string()))
        .effort(None)
        .max_output_tokens(None),
    )
    .expect("provider");
    let result = provider.ensure_valid_credential().await;
    assert!(
        matches!(result, Err(MekaError::AccountLoginSpent { ref message, .. }) if message.contains("expired"))
    );
}

/// The Codex refresh path classifies by what the token endpoint answered, like its Claude twin.
///
/// The sibling of `anthropic::subscription::tests::
/// what_the_token_endpoint_answered_decides_whether_a_refresh_is_retried`. The classification
/// they exercise lives in one place (`meka_base::error::oauth_refresh_error`, reached through
/// `crate::credential::exchange_refresh_token`), so this is a wiring test: what it
/// proves is that *this* backend reaches that path, with its own `context`, and that its answer
/// still comes back as this backend's own message. A bare `MekaError::Provider` here kills a
/// turn `ensure_valid_credential` was called from the middle of, on an outage at the token
/// endpoint.
#[tokio::test]
async fn what_the_codex_token_endpoint_answered_decides_whether_a_refresh_is_retried() {
    for (status_line, body, retryable) in [
        (
            "503 Service Unavailable",
            r#"{"error":"temporarily_unavailable"}"#,
            true,
        ),
        ("400 Bad Request", r#"{"error":"invalid_grant"}"#, false),
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock OAuth endpoint");
        let local = listener.local_addr().expect("local addr");
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let mut scratch = [0u8; 4096];
            // One read is enough to know the request arrived; the response follows whatever
            // was sent, and the body is small enough to land in a single segment.
            if socket.read(&mut scratch).await.is_err() {
                return;
            }
            let response = format!(
                "HTTP/1.1 {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                status_line,
                body.len(),
                body
            );
            if socket.write_all(response.as_bytes()).await.is_err() {
                return;
            }
            if socket.shutdown().await.is_err() {
                tracing::debug!("mock Codex refresh endpoint did not shut down cleanly");
            }
        });

        let credential = AuthCredential::OAuthToken {
            access_token: "stale".to_string(),
            refresh_token: Some("rt".to_string()),
            expires_at: Some(crate::credential::now_epoch_millis()),
            account_id: None,
            scopes: None,
        };
        let provider = ChatGptSubscriptionProvider::from_settings(
            crate::ProviderBuilder::new(
                meka_base::config::Backend::ChatGptSubscription,
                credential,
                "gpt-5".to_string(),
            )
            .base_url(None)
            .client_id(None)
            .oauth_token_url(Some(format!("http://{local}/")))
            .token_store(None)
            .credential_key(Some("work".to_string()))
            .effort(None)
            .max_output_tokens(None),
        )
        .expect("build test provider");

        let error = provider
            .ensure_valid_credential()
            .await
            .expect_err("the endpoint did not hand back a usable token");

        // The `Codex` prefix is asserted because both backends compose their messages from
        // one shared exchange, and this is the half that would lose its own voice if the
        // `context` a call site passes stopped being read.
        match error {
            MekaError::RetryableProvider { message, .. } if retryable => assert!(
                message.starts_with("Codex OAuth token refresh failed ("),
                "{status_line}: {message}"
            ),
            MekaError::AccountLoginSpent { account, message } if !retryable => {
                assert!(
                    message.starts_with("Codex OAuth token refresh"),
                    "{status_line}: {message}"
                );
                assert_eq!(
                    account, "work",
                    "{status_line} should name the account to log in to"
                );
            }
            other => panic!("{status_line} was classified wrongly: {other}"),
        }
    }
}

/// A refresh is the request Codex 0.180.0 sends its token endpoint, as its capture shows it: under
/// the client's originator and user agent, the body's members in name order with why the client
/// refreshes, which is an expiry coming due or, after a 401, the recovery from it. It names no
/// scope, as Codex names none.
#[tokio::test]
async fn a_refresh_is_worded_as_codex_words_it() {
    let granted = ("200 OK", r#"{"access_token":"fresh"}"#);
    for (after_rejection, reason) in [(false, "proactive_expiry"), (true, "unauthorized_recovery")]
    {
        let endpoint = crate::credential::testing::ScriptedEndpoint::answering(&[granted]).await;
        let lifetime = if after_rejection { 86_400_000 } else { 0 };
        let provider = ChatGptSubscriptionProvider::from_settings(
            crate::ProviderBuilder::new(
                meka_base::config::Backend::ChatGptSubscription,
                AuthCredential::OAuthToken {
                    access_token: "stale".to_string(),
                    refresh_token: Some("rt".to_string()),
                    expires_at: Some(crate::credential::now_epoch_millis() + lifetime),
                    account_id: None,
                    scopes: None,
                },
                "gpt-5".to_string(),
            )
            .base_url(None)
            .client_id(None)
            .oauth_token_url(Some(endpoint.token_url()))
            .token_store(None)
            .credential_key(Some("work".to_string()))
            .effort(None)
            .max_output_tokens(None),
        )
        .expect("build test provider");
        if after_rejection {
            provider
                .credential
                .note_rejected(None, &crate::credential::testing::rejection())
                .await;
        }

        provider
            .ensure_valid_credential()
            .await
            .expect("the refresh is granted");

        let header = |name: &str, value: &str| (name.to_string(), value.to_string());
        let sent = endpoint.requests();
        let [request] = sent.as_slice() else {
            panic!("one request: {sent:?}");
        };
        assert_eq!(request.line, "POST /token");
        assert_eq!(
            request.headers.get(..3),
            Some(
                [
                    header("content-type", "application/json"),
                    header("originator", "codex_cli_rs"),
                    header("user-agent", CODEX_USER_AGENT.as_str()),
                ]
                .as_slice()
            )
        );
        assert_eq!(
            request.body,
            format!(
                r#"{{"client_id":"{}","grant_type":"refresh_token","refresh_reason":"{reason}","refresh_token":"rt"}}"#,
                crate::DEFAULT_CHATGPT_SUBSCRIPTION_CLIENT_ID
            )
        );
    }
}

/// An account read is the request Codex 0.180.0's backend client makes: the user agent, the
/// token and the account, in the client's order, and nothing a completion adds.
#[tokio::test]
async fn an_account_read_is_worded_as_codex_words_it() {
    let endpoint = crate::credential::testing::ScriptedEndpoint::answering(&[
        ("200 OK", "{}"),
        ("200 OK", "{}"),
    ])
    .await;
    let provider = ChatGptSubscriptionProvider::from_settings(
        crate::ProviderBuilder::new(
            meka_base::config::Backend::ChatGptSubscription,
            credential_for_test(),
            "gpt-5".to_string(),
        )
        .base_url(Some(format!("{}/backend-api/codex", endpoint.base_url)))
        .client_id(None)
        .oauth_token_url(None)
        .token_store(None)
        .credential_key(Some("test".to_string()))
        .effort(None)
        .max_output_tokens(None),
    )
    .expect("build test provider");

    provider.fetch_usage().await.expect("usage");
    provider.fetch_usage_stats().await.expect("stats");

    let lines: Vec<String> = endpoint
        .requests()
        .into_iter()
        .map(|request| request.line)
        .collect();
    assert_eq!(lines, [
        "GET /backend-api/wham/usage",
        "GET /backend-api/wham/profiles/me"
    ]);
    let header = |name: &str, value: &str| (name.to_string(), value.to_string());
    for request in endpoint.requests() {
        assert_eq!(
            request.headers.get(..4),
            Some(
                [
                    header("user-agent", CODEX_USER_AGENT.as_str()),
                    header("authorization", "Bearer access-test"),
                    header("chatgpt-account-id", "workspace-test"),
                    header("accept", "*/*"),
                ]
                .as_slice()
            ),
            "{}",
            request.line
        );
        assert!(
            request.headers.iter().all(|(name, _)| name != "originator"),
            "{:?}",
            request.headers
        );
    }
}

#[tokio::test]
async fn aggregate_stream_folds_events_into_message() {
    // chatgpt-subscription is streaming-only; it satisfies `complete` by folding its own SSE.
    // Feed the event sequence a summary turn would emit and assert it aggregates into
    // one assistant text message carrying the reported stop reason, with no spurious
    // notices.
    let (sender, receiver) = mpsc::channel::<StreamEvent>(16);
    sender
        .send(StreamEvent::TextDelta("Summary: ".to_string()))
        .await
        .unwrap();
    sender
        .send(StreamEvent::TextDelta("all done.".to_string()))
        .await
        .unwrap();
    sender
        .send(StreamEvent::MessageEnd {
            stop: crate::Stop::of(StopReason::EndTurn),
        })
        .await
        .unwrap();
    drop(sender);

    let crate::Completion {
        message,
        stop,
        notices,
        ..
    } = aggregate_stream(receiver).await;
    assert_eq!(message.text_content(), "Summary: all done.");
    assert_eq!(stop.reason, StopReason::EndTurn);
    assert!(notices.is_empty());
}

/// Answer every request with one fresh Codex token, counting the requests.
async fn answer_every_refresh(
    listener: tokio::net::TcpListener,
    hits: Arc<std::sync::atomic::AtomicUsize>,
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    while let Ok((mut socket, _)) = listener.accept().await {
        let hits = Arc::clone(&hits);
        tokio::spawn(async move {
            let mut buffer = Vec::with_capacity(4096);
            loop {
                let mut chunk = [0u8; 2048];
                let read = match socket.read(&mut chunk).await {
                    Ok(0) => return,
                    Ok(read) => read,
                    Err(_) => return,
                };
                buffer.extend_from_slice(&chunk[..read]);
                let Some(end) = buffer.windows(4).position(|window| window == b"\r\n\r\n") else {
                    continue;
                };
                let head = String::from_utf8_lossy(&buffer[..end]).to_ascii_lowercase();
                let length = head
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length:"))
                    .and_then(|value| value.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                if buffer.len() >= end + 4 + length {
                    break;
                }
            }
            hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let body = r#"{"access_token":"fresh-access","refresh_token":"fresh-refresh","id_token":null}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: \
                     {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(response.as_bytes()).await;
            let _ = socket.shutdown().await;
        });
    }
}

/// A rejection buys one forced refresh whatever the stored expiry says, and only one: the
/// refresh that replaces the rejected token clears it.
#[tokio::test]
async fn a_rejection_forces_one_refresh_despite_a_valid_expiry() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock token endpoint");
    let local = listener.local_addr().expect("local addr");
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    tokio::spawn(answer_every_refresh(listener, Arc::clone(&hits)));

    let provider = ChatGptSubscriptionProvider::from_settings(
        crate::ProviderBuilder::new(
            meka_base::config::Backend::ChatGptSubscription,
            AuthCredential::OAuthToken {
                access_token: "stale".to_string(),
                refresh_token: Some("rt".to_string()),
                expires_at: Some(crate::credential::now_epoch_millis() + 3_600_000),
                account_id: Some("workspace".to_string()),
                scopes: None,
            },
            "gpt-5".to_string(),
        )
        .base_url(None)
        .client_id(None)
        .oauth_token_url(Some(format!("http://{local}/token")))
        .token_store(None)
        .credential_key(Some("work".to_string()))
        .effort(None)
        .max_output_tokens(None),
    )
    .expect("provider");

    let (token, _) = provider
        .ensure_valid_credential()
        .await
        .expect("a token the store believes in is handed out as is");
    assert_eq!(token, "stale");
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);

    provider
        .credential
        .note_rejected(None, &crate::credential::testing::rejection())
        .await;
    let (token, account_id) = provider
        .ensure_valid_credential()
        .await
        .expect("the rejection forces a refresh");
    assert_eq!(token, "fresh-access");
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    // The endpoint answered with no id token, which says nothing about the account.
    assert_eq!(
        account_id.as_deref(),
        Some("workspace"),
        "a refresh that names no account keeps the one already known"
    );

    let (token, _) = provider
        .ensure_valid_credential()
        .await
        .expect("the rejection was cleared by the refresh");
    assert_eq!(token, "fresh-access");
    assert_eq!(
        hits.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "no second refresh: the new expiry is trusted again"
    );
}

/// A token the backend rejects again once it has been refreshed is past what a refresh mends: the
/// request fails naming the login that does, in the backend's words, and is not sent a third time.
#[tokio::test]
async fn a_token_rejected_again_after_its_refresh_names_the_login() {
    use crate::credential::testing::ScriptedEndpoint;

    let endpoint = ScriptedEndpoint::answering(&[
        ("401 Unauthorized", r#"{"detail":"Unauthorized"}"#),
        (
            "200 OK",
            r#"{"access_token":"fresh","refresh_token":"refresh-next"}"#,
        ),
        ("401 Unauthorized", r#"{"detail":"Still unauthorized"}"#),
    ])
    .await;
    let provider = ChatGptSubscriptionProvider::from_settings(
        crate::ProviderBuilder::new(
            meka_base::config::Backend::ChatGptSubscription,
            credential_for_test(),
            "gpt-5".to_string(),
        )
        .base_url(Some(endpoint.base_url.clone()))
        .oauth_token_url(Some(endpoint.token_url()))
        .token_store(None)
        .credential_key(Some("work".to_string())),
    )
    .expect("provider");

    let error = match provider.fetch_usage().await {
        Ok(_) => panic!("a token rejected twice fails the request"),
        Err(error) => error,
    };

    assert!(
        matches!(&error, MekaError::AccountLoginSpent { account, message }
            if account == "work" && message.contains("Still unauthorized")),
        "{error:?}"
    );
    let sent: Vec<(String, Option<String>)> = endpoint
        .requests()
        .into_iter()
        .map(|request| {
            let bearer = request
                .headers
                .into_iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("authorization"))
                .map(|(_, value)| value);
            (request.line, bearer)
        })
        .collect();
    let usage = |bearer: &str| {
        (
            "GET /backend-api/wham/usage".to_string(),
            Some(format!("Bearer {bearer}")),
        )
    };
    assert_eq!(sent, [
        usage("access-test"),
        ("POST /token".to_string(), None),
        usage("fresh"),
    ]);
}

/// Two requests rejected in the same window both get the replacement, for one refresh. With a
/// flag in place of the token's identity, the second read would find the flag spent, trust the
/// stored expiry, and send the rejected bearer again.
#[tokio::test]
async fn two_rejections_of_one_token_cost_one_refresh_and_both_get_the_new_one() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock token endpoint");
    let local = listener.local_addr().expect("local addr");
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    tokio::spawn(answer_every_refresh(listener, Arc::clone(&hits)));

    let provider = ChatGptSubscriptionProvider::from_settings(
        crate::ProviderBuilder::new(
            meka_base::config::Backend::ChatGptSubscription,
            AuthCredential::OAuthToken {
                access_token: "stale".to_string(),
                refresh_token: Some("rt".to_string()),
                expires_at: Some(crate::credential::now_epoch_millis() + 3_600_000),
                account_id: None,
                scopes: None,
            },
            "gpt-5".to_string(),
        )
        .base_url(None)
        .client_id(None)
        .oauth_token_url(Some(format!("http://{local}/token")))
        .token_store(None)
        .credential_key(Some("work".to_string()))
        .effort(None)
        .max_output_tokens(None),
    )
    .expect("provider");

    // Two request sites, both rejected for "stale".
    provider
        .credential
        .note_rejected(None, &crate::credential::testing::rejection())
        .await;
    provider
        .credential
        .note_rejected(None, &crate::credential::testing::rejection())
        .await;
    let (first, second) = tokio::join!(
        provider.ensure_valid_credential(),
        provider.ensure_valid_credential()
    );
    let (first, _) = first.expect("first refreshes");
    let (second, _) = second.expect("second waits for the refresh");
    assert_eq!(first, "fresh-access");
    assert_eq!(
        second, "fresh-access",
        "the rejected bearer is never sent again"
    );
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
}

/// A rejection that lands after a sibling request has already refreshed the token it names
/// records that token, not the replacement: the rejected bearer is the one the request carried,
/// and a slot that took whatever was current would refresh a token nothing rejected, rotating
/// the refresh token a second time for one rejection.
#[tokio::test]
async fn a_late_rejection_of_a_replaced_token_does_not_refresh_the_replacement() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock token endpoint");
    let local = listener.local_addr().expect("local addr");
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    tokio::spawn(answer_every_refresh(listener, Arc::clone(&hits)));

    let provider = ChatGptSubscriptionProvider::from_settings(
        crate::ProviderBuilder::new(
            meka_base::config::Backend::ChatGptSubscription,
            AuthCredential::OAuthToken {
                access_token: "stale".to_string(),
                refresh_token: Some("rt".to_string()),
                expires_at: Some(crate::credential::now_epoch_millis() + 3_600_000),
                account_id: None,
                scopes: None,
            },
            "gpt-5".to_string(),
        )
        .base_url(None)
        .client_id(None)
        .oauth_token_url(Some(format!("http://{local}/token")))
        .token_store(None)
        .credential_key(Some("work".to_string()))
        .effort(None)
        .max_output_tokens(None),
    )
    .expect("provider");

    // Request A, rejected for "stale", refreshes.
    provider
        .credential
        .note_rejected(
            Some("Bearer stale"),
            &crate::credential::testing::rejection(),
        )
        .await;
    let (token, _) = provider
        .ensure_valid_credential()
        .await
        .expect("the rejection forces a refresh");
    assert_eq!(token, "fresh-access");
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);

    // Request B, sent on "stale" before the refresh, has its rejection land after it.
    provider
        .credential
        .note_rejected(
            Some("Bearer stale"),
            &crate::credential::testing::rejection(),
        )
        .await;
    let (token, _) = provider
        .ensure_valid_credential()
        .await
        .expect("the replacement stands");
    assert_eq!(token, "fresh-access");
    assert_eq!(
        hits.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "a token nothing rejected is not refreshed"
    );
}

/// A rejection of a token already replaced must not erase a live rejection of its replacement:
/// request D was rejected on the current token and recorded it, and request B's rejection of
/// the token before it lands late. Taken at face value it would overwrite the slot with a
/// token that is gone, and D's retry would then trust the expiry, re-send the rejected
/// bearer and fail with the login remedy where a refresh recovers.
#[tokio::test]
async fn a_late_rejection_of_an_old_token_keeps_a_live_rejection_of_the_current_one() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock token endpoint");
    let local = listener.local_addr().expect("local addr");
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    tokio::spawn(answer_every_refresh(listener, Arc::clone(&hits)));

    let provider = ChatGptSubscriptionProvider::from_settings(
        crate::ProviderBuilder::new(
            meka_base::config::Backend::ChatGptSubscription,
            AuthCredential::OAuthToken {
                access_token: "stale".to_string(),
                refresh_token: Some("rt".to_string()),
                expires_at: Some(crate::credential::now_epoch_millis() + 3_600_000),
                account_id: None,
                scopes: None,
            },
            "gpt-5".to_string(),
        )
        .base_url(None)
        .client_id(None)
        .oauth_token_url(Some(format!("http://{local}/token")))
        .token_store(None)
        .credential_key(Some("work".to_string()))
        .effort(None)
        .max_output_tokens(None),
    )
    .expect("provider");

    provider
        .credential
        .note_rejected(
            Some("Bearer stale"),
            &crate::credential::testing::rejection(),
        )
        .await;
    let (token, _) = provider
        .ensure_valid_credential()
        .await
        .expect("the first rejection refreshes");
    assert_eq!(token, "fresh-access");
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);

    // The replacement is rejected by a request that carried it; then the old rejection lands.
    provider
        .credential
        .note_rejected(
            Some("Bearer fresh-access"),
            &crate::credential::testing::rejection(),
        )
        .await;
    provider
        .credential
        .note_rejected(
            Some("Bearer stale"),
            &crate::credential::testing::rejection(),
        )
        .await;
    provider
        .ensure_valid_credential()
        .await
        .expect("the live rejection still refreshes");
    assert_eq!(
        hits.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "the rejection of the current token stands; the late one records nothing"
    );
}

/// A grant the issuer rejects because a sibling process spent it first is not a dead login:
/// the row has moved past what this refresh set out from, and what the sibling stored there
/// is adopted. The endpoint stands in for the sibling, writing the row before it rejects.
#[tokio::test]
async fn a_rejected_refresh_adopts_the_credential_a_sibling_stored() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let store = meka_store::Store::for_test().await;
    let token_store = store.token_store();
    let stale = AuthCredential::OAuthToken {
        access_token: "stale".to_string(),
        refresh_token: Some("rt".to_string()),
        expires_at: Some(crate::credential::now_epoch_millis() - 1_000),
        account_id: None,
        scopes: None,
    };
    token_store
        .save_account_credential("work", &stale)
        .await
        .expect("the row");

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock token endpoint");
    let local = listener.local_addr().expect("local addr");
    tokio::spawn({
        let token_store = token_store.clone();
        async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut head = Vec::new();
            let mut chunk = [0u8; 1024];
            while !head.windows(4).any(|window| window == b"\r\n\r\n") {
                let read = socket.read(&mut chunk).await.expect("the request arrives");
                assert!(read > 0, "the client closed the connection");
                head.extend_from_slice(&chunk[..read]);
            }
            token_store
                .save_account_credential("work", &AuthCredential::OAuthToken {
                    access_token: "fresh-from-sibling".to_string(),
                    refresh_token: Some("rt-2".to_string()),
                    expires_at: Some(crate::credential::now_epoch_millis() + 3_600_000),
                    account_id: None,
                    scopes: None,
                })
                .await
                .expect("the sibling's write");
            let body = r#"{"error":"invalid_grant"}"#;
            socket
                .write_all(
                    format!(
                        "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\n\
                             content-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await
                .expect("reject the grant");
        }
    });

    let provider = ChatGptSubscriptionProvider::from_settings(
        crate::ProviderBuilder::new(
            meka_base::config::Backend::ChatGptSubscription,
            stale,
            "gpt-5".to_string(),
        )
        .base_url(None)
        .client_id(None)
        .oauth_token_url(Some(format!("http://{local}/token")))
        .token_store(Some(Arc::new(token_store)))
        .credential_key(Some("work".to_string()))
        .effort(None)
        .max_output_tokens(None),
    )
    .expect("provider");
    let (token, _) = provider
        .ensure_valid_credential()
        .await
        .expect("the sibling's credential is adopted rather than the rejection reported");
    assert_eq!(token, "fresh-from-sibling");
}

/// A token endpoint that records the grant each refresh presents.
async fn answer_refreshes_recording_grants(
    listener: tokio::net::TcpListener,
    grants: Arc<std::sync::Mutex<Vec<String>>>,
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    while let Ok((mut socket, _)) = listener.accept().await {
        let grants = Arc::clone(&grants);
        tokio::spawn(async move {
            let mut buffer = Vec::with_capacity(4096);
            let body_start = loop {
                let mut chunk = [0u8; 2048];
                let read = match socket.read(&mut chunk).await {
                    Ok(0) => return,
                    Ok(read) => read,
                    Err(_) => return,
                };
                buffer.extend_from_slice(&chunk[..read]);
                let Some(end) = buffer.windows(4).position(|window| window == b"\r\n\r\n") else {
                    continue;
                };
                let head = String::from_utf8_lossy(&buffer[..end]).to_ascii_lowercase();
                let length = head
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length:"))
                    .and_then(|value| value.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                if buffer.len() >= end + 4 + length {
                    break end + 4;
                }
            };
            let grant = serde_json::from_slice::<serde_json::Value>(&buffer[body_start..])
                .ok()
                .and_then(|body| body.get("refresh_token")?.as_str().map(str::to_string))
                .unwrap_or_default();
            grants.lock().expect("grants").push(grant);
            let body = r#"{"access_token":"fresh-access","refresh_token":"fresh-refresh","id_token":null}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: \
                     {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(response.as_bytes()).await;
            let _ = socket.shutdown().await;
        });
    }
}

/// A store row older than the credential in memory is not installed over it before a refresh.
///
/// The row falls behind in one way: a refresh in this process whose persist failed. Installed
/// at the next refresh's re-read, the stale credential would present its retired refresh token
/// to the issuer, which answers `invalid_grant` for a session that holds a live one.
#[tokio::test]
async fn a_stale_row_is_not_installed_over_a_newer_credential_in_memory() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock token endpoint");
    let local = listener.local_addr().expect("local addr");
    let grants = Arc::new(std::sync::Mutex::new(Vec::new()));
    tokio::spawn(answer_refreshes_recording_grants(
        listener,
        Arc::clone(&grants),
    ));

    let store = meka_store::Store::for_test().await;
    let token_store = Arc::new(store.token_store());
    let now = crate::credential::now_epoch_millis();
    token_store
        .save_account_credential("work", &AuthCredential::OAuthToken {
            access_token: "older".to_string(),
            refresh_token: Some("rt-spent".to_string()),
            expires_at: Some(now - 7_200_000),
            account_id: None,
            scopes: None,
        })
        .await
        .expect("the row the failed persist left behind");

    let provider = ChatGptSubscriptionProvider::from_settings(
        crate::ProviderBuilder::new(
            meka_base::config::Backend::ChatGptSubscription,
            AuthCredential::OAuthToken {
                access_token: "newer-but-due".to_string(),
                refresh_token: Some("rt-live".to_string()),
                expires_at: Some(now - 60_000),
                account_id: None,
                scopes: None,
            },
            "gpt-5".to_string(),
        )
        .base_url(None)
        .client_id(None)
        .oauth_token_url(Some(format!("http://{local}/token")))
        .token_store(Some(token_store))
        .credential_key(Some("work".to_string()))
        .effort(None)
        .max_output_tokens(None),
    )
    .expect("provider");

    let (token, _) = provider
        .ensure_valid_credential()
        .await
        .expect("the refresh runs on the live grant");
    assert_eq!(token, "fresh-access");
    assert_eq!(
        *grants.lock().expect("grants"),
        vec!["rt-live".to_string()],
        "the issuer must see the live refresh token, not the one the stale row holds"
    );
}

/// A credential with nothing to refresh with names the remedy, as every exit from the refresh
/// path does: without it a revoked token whose issuer returned no refresh token reads as an
/// expiry with no way forward.
#[tokio::test]
async fn a_token_with_no_refresh_token_names_the_login_remedy() {
    let provider = ChatGptSubscriptionProvider::from_settings(
        crate::ProviderBuilder::new(
            meka_base::config::Backend::ChatGptSubscription,
            AuthCredential::OAuthToken {
                access_token: "expired".to_string(),
                refresh_token: None,
                expires_at: Some(crate::credential::now_epoch_millis() - 60_000),
                account_id: None,
                scopes: None,
            },
            "gpt-5".to_string(),
        )
        .base_url(None)
        .client_id(None)
        .oauth_token_url(None)
        .token_store(None)
        .credential_key(Some("work".to_string()))
        .effort(None)
        .max_output_tokens(None),
    )
    .expect("provider");

    let error = provider
        .ensure_valid_credential()
        .await
        .expect_err("nothing to refresh with");
    assert!(
        error.to_string().contains("meka account login work"),
        "{error}"
    );
}

/// A `base_url` ending in `/backend-api/codex`, which `responses_url` accepts, puts the account
/// endpoints beside `codex`, not under it.
#[test]
fn account_urls_for_a_codex_base_land_beside_it() {
    let provider = ChatGptSubscriptionProvider::from_settings(
        crate::ProviderBuilder::new(
            meka_base::config::Backend::ChatGptSubscription,
            credential_for_test(),
            "gpt-5".to_string(),
        )
        .base_url(Some("https://chatgpt.com/backend-api/codex".to_string()))
        .client_id(None)
        .oauth_token_url(None)
        .token_store(None)
        .credential_key(Some("test".to_string()))
        .effort(None)
        .max_output_tokens(None),
    )
    .expect("provider");
    assert_eq!(
        provider.responses_url(),
        "https://chatgpt.com/backend-api/codex/responses"
    );
    assert_eq!(
        provider.usage_url(),
        "https://chatgpt.com/backend-api/wham/usage"
    );
    assert_eq!(
        provider.profiles_url(),
        "https://chatgpt.com/backend-api/wham/profiles/me"
    );
}
