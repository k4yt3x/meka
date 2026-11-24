use meka_base::error::MekaError;

use super::*;

fn provider_for_test() -> AnthropicMessagesProvider {
    provider("claude-sonnet-4-20250514", None)
}

fn provider(model: &str, effort: Option<&str>) -> AnthropicMessagesProvider {
    provider_with_base(model, effort, None)
}

fn provider_with_base(
    model: &str,
    effort: Option<&str>,
    base_url: Option<&str>,
) -> AnthropicMessagesProvider {
    {
        let api_key: String = "test-key".to_string();
        AnthropicMessagesProvider::from_settings(
            api_key.clone(),
            crate::provider::ProviderBuilder::new(
                meka_base::config::Backend::AnthropicMessages,
                crate::store::AuthCredential::ApiKey(api_key),
                model.to_string(),
            )
            .base_url(base_url.map(str::to_string))
            .thinking(ThinkingMode::Off, 10000)
            .effort(effort.map(str::to_string))
            .max_output_tokens(None)
            .max_request_bytes(None),
        )
    }
    .expect("build test provider")
}

/// A backend that could not reach its endpoint reports a failure the agent loop will retry.
///
/// This is the wiring rather than the rule: [`meka_base::error::provider_transport_error`] has its
/// own tests, and what this one asserts is that a real `.send()` site actually calls it. Every
/// such site in every backend was hand-rolling a bare `MekaError::Provider`, which the retry
/// loop discards, so a site that quietly goes back to doing that is the regression worth
/// catching. One backend stands for the pattern; the classifier they all share is what makes
/// that enough.
#[tokio::test]
async fn a_backend_that_could_not_reach_its_endpoint_reports_a_retryable_failure() {
    // Held to the end of the test: a port bound and dropped can be handed to another test's
    // listener a moment later, and then it answers.
    let refused = meka_base::error::RefusedPort::for_test();
    let port = refused.port();

    let provider = provider_with_base(
        "claude-sonnet-4-20250514",
        None,
        Some(&format!("http://127.0.0.1:{port}")),
    );
    let error = provider
        .complete(
            CompletionRequest::new("", &[Message::user("hello")], &[]),
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .expect_err("nothing is listening there");

    assert!(
        matches!(error, MekaError::RetryableProvider { .. }),
        "a call that never reached the provider must be retryable, got: {error}"
    );
}

/// The same, for the streaming path, which is the one an interactive turn actually takes.
///
/// Worth its own test rather than trusting the sibling above: `complete` and `stream` build and
/// send their requests separately, so they are two wirings, and it was the streaming one that
/// ended a real session by reporting a connection reset as terminal.
#[tokio::test]
async fn a_backend_whose_stream_could_not_start_reports_a_retryable_failure() {
    // Held to the end of the test: a port bound and dropped can be handed to another test's
    // listener a moment later, and then it answers.
    let refused = meka_base::error::RefusedPort::for_test();
    let port = refused.port();

    let provider = provider_with_base(
        "claude-sonnet-4-20250514",
        None,
        Some(&format!("http://127.0.0.1:{port}")),
    );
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

/// A read that fails after the headers arrived keeps the hint those headers carried.
///
/// Parsing `Retry-After` and passing it on are separate acts: a read site that parses the
/// header into a local and then hands [`meka_base::error::provider_transport_error`] a `None`
/// retries a provider that just said "wait 60 seconds" on plain 1s/2s backoff. The classifier's
/// own tests cannot catch that, because they supply the argument themselves; this one makes a
/// real site parse a real header, and a body that stops short must not lose it on the way.
#[tokio::test]
async fn a_truncated_body_keeps_the_rate_limit_hint() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind an ephemeral port");
    let port = listener.local_addr().expect("the bound address").port();
    tokio::spawn(async move {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        // Read the request out in full before answering. A response written while the client is
        // still uploading can be lost to the reset that closing an unread socket sends.
        let mut request = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let read = match socket.read(&mut chunk).await {
                Ok(0) => break,
                Ok(read) => read,
                Err(_) => return,
            };
            request.extend_from_slice(&chunk[..read]);
            let Some(head_end) = request.windows(4).position(|window| window == b"\r\n\r\n") else {
                continue;
            };
            let length: usize = String::from_utf8_lossy(&request[..head_end])
                .split("\r\n")
                .filter_map(|line| line.split_once(':'))
                .find(|(name, _)| name.trim().eq_ignore_ascii_case("content-length"))
                .and_then(|(_, value)| value.trim().parse().ok())
                .unwrap_or(0);
            if request.len() >= head_end + 4 + length {
                break;
            }
        }

        // A `Content-Length` the body then stops short of, so the read ends at EOF with the
        // status and headers already delivered.
        let head = "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 60\r\n\
                        Content-Type: application/json\r\nContent-Length: 4096\r\n\r\n";
        if socket.write_all(head.as_bytes()).await.is_err() {
            return;
        }
        if socket.write_all(b"{\"error\":").await.is_err() {
            return;
        }
        if socket.shutdown().await.is_err() {
            tracing::debug!("mock endpoint failed to shut its socket down cleanly");
        }
    });

    let provider = provider_with_base(
        "claude-sonnet-4-20250514",
        None,
        Some(&format!("http://127.0.0.1:{port}")),
    );
    let error = provider
        .complete(
            CompletionRequest::new("", &[Message::user("hello")], &[]),
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .expect_err("the body stops short of its declared length");

    match error {
        MekaError::RetryableProvider {
            message,
            retry_after,
            ..
        } => {
            // The status is classified ahead of the body on every path, and a body that
            // stops short leaves the status to describe itself; the hint is what must
            // survive.
            assert!(
                message.contains("429"),
                "expected the status classifier's words: {message}"
            );
            assert_eq!(retry_after, Some(std::time::Duration::from_secs(60)));
        }
        other => panic!("expected a retryable failure carrying the hint, got: {other}"),
    }
}

#[test]
fn a_claude_base_url_is_normalized_at_construction() {
    // The shape a gateway publishes for its Anthropic endpoint; Meka appends `/v1/messages`
    // itself, so leaving this would request `/v1/v1/messages`.
    let versioned = provider_with_base(
        "claude-sonnet-4-20250514",
        None,
        Some("https://api.synthetic.new/anthropic/v1"),
    );
    assert_eq!(versioned.base_url, "https://api.synthetic.new/anthropic");

    let trailing = provider_with_base(
        "claude-sonnet-4-20250514",
        None,
        Some("https://api.anthropic.com/"),
    );
    assert_eq!(trailing.base_url, "https://api.anthropic.com");

    assert_eq!(provider_for_test().base_url, "https://api.anthropic.com");
}

/// Whether the endpoint takes the beta is the account's to say: withheld, thinking stays on
/// and the header stays home; unset, the direct API's answer is sent.
#[test]
fn an_account_that_withholds_the_beta_sends_no_beta_header() {
    let build = |interleaved_thinking: bool| {
        AnthropicMessagesProvider::from_settings(
            "test-key".to_string(),
            crate::provider::ProviderBuilder::new(
                meka_base::config::Backend::AnthropicMessages,
                crate::store::AuthCredential::ApiKey("test-key".to_string()),
                "claude-opus-5-5".to_string(),
            )
            .thinking(meka_base::config::ThinkingMode::Adaptive, 0)
            .interleaved_thinking(interleaved_thinking),
        )
        .expect("provider")
    };
    assert_eq!(build(false).compute_betas(false), None);
    // The deferred-tools beta rides only on a request that declares one, whatever the
    // account says about thinking.
    assert_eq!(
        build(false).compute_betas(true).as_deref(),
        Some("advanced-tool-use-2025-11-20")
    );
    assert_eq!(
        build(true).compute_betas(false).as_deref(),
        Some("interleaved-thinking-2025-05-14")
    );
}

#[test]
fn an_unconfigured_profile_sends_no_output_config_whatever_the_model() {
    // No model name earns an effort tier. `anthropic-messages` reaches any Anthropic-compatible
    // endpoint, so Meka cannot know which tiers the far side implements; omitting the field is
    // how it asks for whatever that endpoint's default is.
    for model in [
        "claude-opus-4-8",
        "claude-opus-5",
        "claude-opus-5-5",
        "claude-sonnet-4-20250514",
        "hf.co/bartowski/Qwen3.8-27B-GGUF:Q8_0",
    ] {
        let body =
            provider(model, None).build_request_body("s", &[Message::user("hi")], &[], false);
        assert!(body.get("output_config").is_none(), "{model}");
    }
    // A configured value is absolute: sent verbatim on any model, including one Meka has never
    // heard of, because the user knows their endpoint and Meka does not.
    for model in ["claude-opus-4-8", "hf.co/bartowski/Qwen3.8-27B-GGUF:Q8_0"] {
        let body = provider(model, Some("medium")).build_request_body(
            "s",
            &[Message::user("hi")],
            &[],
            false,
        );
        assert_eq!(body["output_config"]["effort"], "medium", "{model}");
    }
}

/// Every field this builder writes is one a profile's `parameters` may not name, and the
/// parameters go out beside them.
#[test]
fn the_reserved_fields_are_what_the_builder_writes() {
    let provider = AnthropicMessagesProvider::from_settings(
        "test-key".to_string(),
        crate::provider::ProviderBuilder::new(
            meka_base::config::Backend::AnthropicMessages,
            crate::store::AuthCredential::ApiKey("test-key".to_string()),
            "claude-opus-5-5".to_string(),
        )
        .thinking(ThinkingMode::Budgeted, 10_000)
        .effort(Some("high".to_string()))
        .max_output_tokens(Some(64_000))
        .parameters(crate::provider::parameters_for_test()),
    )
    .expect("build test provider");
    let tools = [ToolDefinition::new(
        "read",
        "reads",
        serde_json::json!({"type": "object"}),
    )];
    let body = provider.build_request_body("s", &[Message::user("hi")], &tools, true);
    crate::provider::assert_writes_its_reserved_fields(
        meka_base::config::Backend::AnthropicMessages,
        &body,
    );
}

#[test]
fn betas_omit_context_1m() {
    // The direct Messages API serves 1M context by default for 1M-capable models with no beta
    // header, so anthropic-messages never sends `context-1m-2025-08-07` (unlike
    // claude-subscription, which mirrors Claude Code's captured wire). A
    // thinking-enabled request still sends only the interleaved beta.
    let thinking_on = {
        let api_key: String = "test-key".to_string();
        AnthropicMessagesProvider::from_settings(
            api_key.clone(),
            crate::provider::ProviderBuilder::new(
                meka_base::config::Backend::AnthropicMessages,
                crate::store::AuthCredential::ApiKey(api_key),
                "claude-opus-4-8".to_string(),
            )
            .base_url(None)
            .thinking(ThinkingMode::Adaptive, 10000)
            .effort(None)
            .max_output_tokens(None)
            .max_request_bytes(None),
        )
    }
    .expect("build test provider");
    let betas = thinking_on.compute_betas(false).unwrap_or_default();
    assert!(betas.contains("interleaved-thinking-2025-05-14"));
    assert!(
        !betas.contains("context-1m"),
        "1M is the API default; no beta expected: {betas}"
    );
    // Thinking off on a 1M-capable model → no betas at all.
    assert!(
        provider("claude-opus-4-8", None)
            .compute_betas(false)
            .is_none()
    );
}

/// A repaired `tool_use` reaches the wire with the arguments the repair put on it, unexamined.
///
/// `DegradeTier::ToolExchanges` empties a refused call in place, which leaves its `input` no
/// longer matching the tool's declared schema. That is only safe because a replayed `tool_use`
/// is a record of what happened rather than a request to validate, so nothing on the way out
/// should be checking it. This pins Meka's half of that: whatever the repair wrote is what gets
/// sent. The other half, that the provider accepts it, is the provider's and cannot be asserted
/// here.
#[test]
fn a_repaired_tool_use_reaches_the_wire_with_its_arguments_unexamined() {
    let provider = provider_for_test();
    let messages = vec![Message::user("read my notes"), Message {
        role: meka_base::conversation::Role::Assistant,
        content: vec![meka_base::conversation::ContentBlock::ToolUse {
            id: "call_1".to_string(),
            name: "file_read".to_string(),
            // What the repair leaves behind: no arguments, its result saying what was taken.
            input: serde_json::json!({}),
            unparsed: None,
            provider_fields: None,
        }],
        provider_fields: None,
    }];
    let body = provider.build_request_body("be nice", &messages, &[], false);

    let serialized = serde_json::to_string(&body).expect("serialize");
    assert!(
        serialized.contains(r#""input":{}"#),
        "the repaired input must survive to the wire verbatim: {serialized}"
    );
    assert!(
        serialized.contains("file_read") && serialized.contains("call_1"),
        "and the call keeps its identity, so its result is not orphaned: {serialized}"
    );
}

#[test]
fn api_body_has_no_billing_header() {
    let provider = provider_for_test();
    let messages = vec![Message::user("hello")];
    let body = provider.build_request_body("be nice", &messages, &[], false);

    let serialized = serde_json::to_string(&body).unwrap();
    assert!(
        !serialized.contains("cc_version"),
        "anthropic-messages body must not contain Claude Code billing header: {serialized}"
    );
    assert!(
        !serialized.contains("cc_entrypoint"),
        "anthropic-messages body must not contain Claude Code entrypoint tag: {serialized}"
    );
    assert!(
        !serialized.contains("cch="),
        "anthropic-messages body must not contain cch attestation placeholder: {serialized}"
    );
}

#[test]
fn api_body_has_no_metadata() {
    let provider = provider_for_test();
    let body = provider.build_request_body("", &[Message::user("hi")], &[], false);
    assert!(
        body.get("metadata").is_none(),
        "anthropic-messages body must not include metadata.user_id"
    );
}

#[test]
fn api_body_plain_string_system_prompt() {
    let provider = provider_for_test();
    let body = provider.build_request_body("my system", &[Message::user("hi")], &[], false);
    let system = body.get("system").unwrap();
    assert_eq!(
        system.as_str(),
        Some("my system"),
        "anthropic-messages should serialize `system` as a plain string"
    );
}

#[test]
fn api_body_omits_system_when_empty() {
    let provider = provider_for_test();
    let body = provider.build_request_body("", &[Message::user("hi")], &[], false);
    assert!(
        body.get("system").is_none(),
        "anthropic-messages should omit `system` when the prompt is empty"
    );
}

/// Whether the breakpoint goes out is the profile's to say: withheld, no block anywhere in the
/// body carries one, so a gateway that would turn it into a paid cache of the whole prompt has
/// nothing to turn; unset, the direct API's answer is sent.
#[test]
fn a_profile_that_withholds_the_breakpoint_sends_no_cache_control() {
    fn mentions_cache_control(value: &serde_json::Value) -> bool {
        match value {
            serde_json::Value::Object(map) => {
                map.contains_key("cache_control") || map.values().any(mentions_cache_control)
            }
            serde_json::Value::Array(items) => items.iter().any(mentions_cache_control),
            _ => false,
        }
    }
    let build = |cache_control: bool| {
        AnthropicMessagesProvider::from_settings(
            "test-key".to_string(),
            crate::provider::ProviderBuilder::new(
                meka_base::config::Backend::AnthropicMessages,
                crate::store::AuthCredential::ApiKey("test-key".to_string()),
                "google/gemini-3.8-flash".to_string(),
            )
            .cache_control(cache_control),
        )
        .expect("provider")
    };
    let messages = vec![
        Message::user("first"),
        Message::assistant_text("reply"),
        Message::user("second"),
    ];
    let body = |cache_control: bool| {
        build(cache_control).build_request_body("be terse", &messages, &[], true)
    };

    let withheld = body(false);
    assert!(
        !mentions_cache_control(&withheld),
        "a profile that withholds the breakpoint sends none: {withheld}"
    );
    let sent = body(true);
    assert_eq!(
        sent["messages"][2]["content"][0]["cache_control"],
        serde_json::json!({"type": "ephemeral"}),
        "the default is the direct API's moving breakpoint: {sent}"
    );
}

/// A completion is the stream folded in place: the wire sees one request shape, `stream: true`,
/// and the caller gets the message, stop reason and usage the frames described. One shape is
/// what keeps a checkpoint or a summary on the turn's cache where a gateway caches the two
/// shapes apart.
#[tokio::test]
async fn a_completion_is_the_stream_folded() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind an ephemeral port");
    let port = listener.local_addr().expect("the bound address").port();
    let (saw_body, body_seen) = tokio::sync::oneshot::channel::<String>();
    tokio::spawn(async move {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let mut request = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let read = match socket.read(&mut chunk).await {
                Ok(0) => break,
                Ok(read) => read,
                Err(_) => return,
            };
            request.extend_from_slice(&chunk[..read]);
            let Some(head_end) = request.windows(4).position(|window| window == b"\r\n\r\n") else {
                continue;
            };
            let length: usize = String::from_utf8_lossy(&request[..head_end])
                .split("\r\n")
                .filter_map(|line| line.split_once(':'))
                .find(|(name, _)| name.trim().eq_ignore_ascii_case("content-length"))
                .and_then(|(_, value)| value.trim().parse().ok())
                .unwrap_or(0);
            if request.len() >= head_end + 4 + length {
                let body = String::from_utf8_lossy(&request[head_end + 4..]).into_owned();
                if saw_body.send(body).is_err() {
                    return;
                }
                break;
            }
        }
        let frames = concat!(
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"m\",\"content\":[],\"stop_reason\":null,\"usage\":{\"input_tokens\":7,\"output_tokens\":0}}}\n\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"max_tokens\"},\"usage\":{\"output_tokens\":1}}\n\n",
            "data: {\"type\":\"message_stop\"}\n\n",
        );
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\
                 Connection: close\r\n\r\n{frames}",
            frames.len()
        );
        if socket.write_all(response.as_bytes()).await.is_err() {
            return;
        }
        if socket.shutdown().await.is_err() {
            tracing::debug!("mock endpoint failed to shut its socket down cleanly");
        }
    });

    let provider = provider_with_base(
        "claude-sonnet-4-20250514",
        None,
        Some(&format!("http://127.0.0.1:{port}")),
    );
    let completion = provider
        .complete(
            CompletionRequest::new("", &[Message::user("hello")], &[]),
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .expect("the folded stream is the completion");
    let body: serde_json::Value =
        serde_json::from_str(&body_seen.await.expect("the request reached the endpoint"))
            .expect("a JSON body");
    assert_eq!(body["stream"], true, "one request shape: {body}");
    assert_eq!(completion.message.text_content(), "hi");
    assert_eq!(
        completion.stop.reason,
        crate::provider::StopReason::MaxTokens
    );
    assert_eq!(completion.usage.input_tokens, 7);
    assert_eq!(completion.usage.output_tokens, 1);
}

/// Serve one answer with `status` and no frames, and stream a main-thread request at it.
async fn main_thread_after(status: &'static str) -> crate::provider::MainThreadResponses {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind an ephemeral port");
    let port = listener.local_addr().expect("the bound address").port();
    tokio::spawn(async move {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let mut chunk = [0u8; 65536];
        if socket.read(&mut chunk).await.is_err() {
            return;
        }
        let body = if status.starts_with("200") {
            String::new()
        } else {
            r#"{"type":"error","error":{"type":"invalid_request_error","message":"too long"}}"#
                .to_string()
        };
        let content_type = if status.starts_with("200") {
            "text/event-stream"
        } else {
            "application/json"
        };
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\
                 Connection: close\r\n\r\n{body}",
            body.len()
        );
        if socket.write_all(response.as_bytes()).await.is_err() {
            return;
        }
        if socket.shutdown().await.is_err() {
            tracing::debug!("mock endpoint failed to shut its socket down cleanly");
        }
    });

    let provider = provider_with_base(
        "claude-sonnet-4-20250514",
        None,
        Some(&format!("http://127.0.0.1:{port}")),
    );
    let main_thread = crate::provider::MainThreadResponses::default();
    let (sender, _receiver) = tokio::sync::mpsc::channel(64);
    let outcome = provider
        .stream(
            CompletionRequest::new("", &[Message::user("hello")], &[]).attributed(
                crate::provider::Attribution {
                    main_thread: Some(main_thread.clone()),
                    turn_position: Some(meka_base::stats::TurnPosition {
                        prompt_index: 1,
                        turn_index: 2,
                    }),
                    ..Default::default()
                },
            ),
            sender,
            tokio_util::sync::CancellationToken::new(),
        )
        .await;
    assert!(outcome.is_err(), "neither answer ends with a stop reason");
    main_thread
}

/// On the main thread a response is the last one received once it is answered with a success,
/// with no message id while none opened, as Claude Code records it whatever becomes of the
/// stream; a refusal is not one, as Claude Code holds no request id for it.
#[tokio::test]
async fn a_successful_answer_is_the_main_thread_s_last_and_a_refusal_is_not() {
    let answered = main_thread_after("200 OK").await;
    assert_eq!(
        *meka_base::sync::lock(&answered.last),
        Some(crate::provider::MainResponse {
            message_id: None,
            turn_position: Some(meka_base::stats::TurnPosition {
                prompt_index: 1,
                turn_index: 2,
            }),
        })
    );
    let refused = main_thread_after("400 Bad Request").await;
    assert_eq!(*meka_base::sync::lock(&refused.last), None);
}
