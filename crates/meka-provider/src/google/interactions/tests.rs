use meka_base::{
    conversation::{ContentBlock, OpaqueReasoning, Role, ToolResultContent},
    error::MekaError,
};

use super::*;

fn provider(effort: Option<&str>, base_url: Option<&str>) -> GeminiInteractionsProvider {
    {
        let api_key: String = "test-key".to_string();
        GeminiInteractionsProvider::from_settings(
            api_key.clone(),
            crate::ProviderBuilder::new(
                meka_base::config::Backend::GeminiInteractions,
                meka_store::AuthCredential::ApiKey(api_key),
                "gemini-4-neon".to_string(),
            )
            .base_url(base_url.map(str::to_string))
            .effort(effort.map(str::to_string))
            .max_output_tokens(None),
        )
    }
    .expect("build test provider")
}

/// A stream that never started is retryable here too.
///
/// The sibling of the one in `openai::responses`, and here for the same reason: this backend has
/// its own `.send()` site, so it is its own wiring into
/// [`meka_base::error::provider_transport_error`] and its own chance to return a bare
/// `MekaError::Provider` that the agent loop discards.
#[tokio::test]
async fn a_stream_that_could_not_start_reports_a_retryable_failure() {
    // Held to the end of the test: a port bound and dropped can be handed to another test's
    // listener a moment later, and then it answers.
    let refused = meka_base::error::RefusedPort::for_test();
    let port = refused.port();

    let provider = provider(None, Some(&format!("http://127.0.0.1:{port}/v1")));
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

/// The endpoint is `{base}/interactions`: Google's stable version by default, its beta or a gateway
/// through `base_url`, and a trailing slash must not double up.
#[test]
fn the_url_composes_against_every_version_of_the_api() {
    for (base, expected) in [
        (
            None,
            "https://generativelanguage.googleapis.com/v1/interactions",
        ),
        (
            Some("https://generativelanguage.googleapis.com/v1beta"),
            "https://generativelanguage.googleapis.com/v1beta/interactions",
        ),
        (
            Some("http://127.0.0.1:8080/v1/"),
            "http://127.0.0.1:8080/v1/interactions",
        ),
    ] {
        assert_eq!(
            provider(None, base).interactions_url(),
            expected,
            "{base:?}"
        );
    }
}

/// The summary is asked for by default and the effort only when the profile states one, as the
/// endpoint spells it; with neither, and no output cap, the request carries no `generation_config`
/// at all.
#[test]
fn the_settings_go_inside_generation_config_each_only_when_it_has_a_value() {
    let body = provider(None, None).build_body("s", &[Message::user("hi")], &[]);
    assert_eq!(
        body["generation_config"],
        serde_json::json!({"thinking_summaries": "auto"}),
        "{body}"
    );
    assert_eq!(body["store"], false);
    assert_eq!(body["stream"], true);
    assert_eq!(body["system_instruction"], "s");

    let high = provider(Some(" High "), None);
    assert_eq!(high.resolved_effort().as_deref(), Some("high"));
    let body = high.build_body("", &[Message::user("hi")], &[]);
    assert_eq!(
        body["generation_config"]["thinking_level"], "high",
        "{body}"
    );

    let mut bare = provider(None, None);
    bare.reasoning_summary = false;
    let body = bare.build_body("", &[Message::user("hi")], &[]);
    assert!(body.get("generation_config").is_none(), "{body}");
    // An empty system prompt sends no `system_instruction` rather than an empty one.
    assert!(body.get("system_instruction").is_none(), "{body}");
}

/// Every field this builder writes is one a profile's `parameters` may not name, the three inside
/// `generation_config` by their keys, and the parameters go out beside them.
#[test]
fn the_reserved_fields_are_what_the_builder_writes() {
    let provider = GeminiInteractionsProvider::from_settings(
        "test-key".to_string(),
        crate::ProviderBuilder::new(
            meka_base::config::Backend::GeminiInteractions,
            meka_store::AuthCredential::ApiKey("test-key".to_string()),
            "gemini-4-neon".to_string(),
        )
        .effort(Some("high".to_string()))
        .max_output_tokens(Some(4096))
        .parameters(crate::parameters_for_test()),
    )
    .expect("build test provider");
    let tools = [crate::ToolDefinition::new(
        "read",
        "reads",
        serde_json::json!({"type": "object"}),
    )];
    let body = provider.build_body("s", &[Message::user("hi")], &tools);
    crate::assert_writes_its_reserved_fields(meka_base::config::Backend::GeminiInteractions, &body);
}

/// A profile's `generation_config` parameters join the keys Meka writes there, and state the object
/// whole when Meka writes none.
#[test]
fn generation_config_parameters_join_the_keys_meka_writes() {
    let sampling = serde_json::json!({
        "generation_config": {"temperature": 0.3, "stop_sequences": ["END"]},
    });
    let mut provider = provider(Some("low"), None);
    provider.parameters = sampling.as_object().cloned().expect("an object");
    let body = provider.build_body("", &[Message::user("hi")], &[]);
    assert_eq!(
        body["generation_config"],
        serde_json::json!({
            "thinking_level": "low",
            "thinking_summaries": "auto",
            "temperature": 0.3,
            "stop_sequences": ["END"],
        }),
        "{body}"
    );

    provider.resolved_effort = None;
    provider.reasoning_summary = false;
    let body = provider.build_body("", &[Message::user("hi")], &[]);
    assert_eq!(
        body["generation_config"], sampling["generation_config"],
        "{body}"
    );
}

/// A thought goes back signed to the endpoint the request goes to and to no other, by the origin of
/// this backend's own URL: a session that moved between two endpoints holds signatures of both, and
/// each can open only its own.
#[test]
fn a_thought_goes_back_signed_only_to_this_backend_s_endpoint() {
    let history = [
        Message::user("hi"),
        Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Thinking {
                    parts: Vec::new(),
                    opaque: Some(OpaqueReasoning::ThoughtSignature {
                        signature: "SIGNATURE".to_string(),
                        origin: Some("https://generativelanguage.googleapis.com".to_string()),
                    }),
                    provider_fields: None,
                },
                ContentBlock::Text {
                    text: "answer".to_string(),
                    provider_fields: None,
                },
            ],
            provider_fields: None,
        },
        Message::user("go on"),
    ];
    let signed = |base: Option<&str>| {
        let body = provider(None, base).build_body("", &history, &[]);
        assert!(body.to_string().contains("answer"), "{body}");
        body.to_string().contains("SIGNATURE")
    };
    assert!(signed(None));
    // The beta is the same endpoint under another path.
    assert!(signed(Some(
        "https://generativelanguage.googleapis.com/v1beta"
    )));
    assert!(!signed(Some("https://gateway.example/v1")));
}

/// The profile's ceiling is applied here as on the other wires: stated, the oldest images are
/// redacted to fit and the redaction is announced; unstated, the body goes as built.
#[test]
fn a_stated_ceiling_redacts_old_images() {
    let with_ceiling = |max_request_bytes: Option<usize>| {
        let mut provider = provider(None, None);
        provider.max_request_bytes = max_request_bytes;
        provider
    };
    let image = "A".repeat(8_000);
    let messages = vec![
        Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: "call-1".to_string(),
                content: vec![ToolResultContent::Image {
                    source: meka_base::image::ImageSource::Base64 {
                        media_type: "image/png".to_string(),
                        data: image.clone(),
                    },
                }],
                is_error: false,
                display: None,
            }],
            provider_fields: None,
        },
        Message::user("and now this"),
    ];

    let (body, notice) = with_ceiling(Some(4_000))
        .body_within_budget("", &messages, &[])
        .expect("fits after redaction");
    assert!(
        body.contains(meka_base::conversation::BUDGET_REDACTION_NOTE),
        "the old image is redacted: {body}"
    );
    assert!(notice.is_some(), "the redaction is announced");

    let (body, notice) = with_ceiling(None)
        .body_within_budget("", &messages, &[])
        .expect("no ceiling, no refusal");
    assert!(body.contains(&image), "sent as built without a ceiling");
    assert!(notice.is_none());
}

/// An endpoint on a local port that reads one request whole, answers it with `status` and `body`,
/// and hands the request back as it arrived.
async fn answer_once(
    status: &'static str,
    content_type: &'static str,
    body: String,
) -> (u16, tokio::sync::oneshot::Receiver<String>) {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind an ephemeral port");
    let port = listener.local_addr().expect("the bound address").port();
    let (received, request_receiver) = tokio::sync::oneshot::channel();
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
        if received
            .send(String::from_utf8_lossy(&request).into_owned())
            .is_err()
        {
            return;
        }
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
    (port, request_receiver)
}

/// One request, end to end: posted to `{base}/interactions` with the key in `x-goog-api-key`, as
/// JSON, asking for an event stream, and the stream it is answered with folded into the whole reply
/// a `complete` returns. The stream is the `text` capture's in outline: its thought, its words and
/// the status and totals of its terminal frame, whose interaction restates the request's
/// `system_instruction` and `store` as the endpoint does; what restates the request is not the
/// reply's to record.
#[tokio::test]
async fn a_request_is_posted_with_its_key_and_its_stream_folded() {
    let stream = concat!(
        "event: interaction.created\n",
        "data: {\"interaction\":{\"object\":\"interaction\",\"model\":\"gemini-4-hydrogen\"},\
         \"event_type\":\"interaction.created\"}\n\n",
        "event: step.start\n",
        "data: {\"index\":0,\"step\":{\"type\":\"thought\"},\"event_type\":\"step.start\"}\n\n",
        "event: step.delta\n",
        "data: {\"index\":0,\"delta\":{\"signature\":\"EtmF1QUS9Qh1pY0p+eao9ra8fE6Qz00tDZ\",\
         \"type\":\"thought_signature\"},\"event_type\":\"step.delta\"}\n\n",
        "event: step.stop\n",
        "data: {\"index\":0,\"event_type\":\"step.stop\"}\n\n",
        "event: step.start\n",
        "data: {\"index\":1,\"step\":{\"type\":\"model_output\"},\
         \"event_type\":\"step.start\"}\n\n",
        "event: step.delta\n",
        "data: {\"index\":1,\"delta\":{\"text\":\"Hello to you.\",\"type\":\"text\"},\
         \"event_type\":\"step.delta\"}\n\n",
        "event: step.stop\n",
        "data: {\"index\":1,\"event_type\":\"step.stop\"}\n\n",
        "event: interaction.completed\n",
        "data: {\"interaction\":{\"status\":\"completed\",\"usage\":{\"total_input_tokens\":61,\
         \"total_output_tokens\":5,\"total_thought_tokens\":55},\"model\":\"gemini-4-hydrogen\",\
         \"object\":\"interaction\",\"system_instruction\":\"be terse\",\"store\":false,\
         \"created\":\"2026-12-20T11:11:25Z\"},\"event_type\":\"interaction.completed\"}\n\n",
        "event: done\n",
        "data: [DONE]\n\n",
    );
    let (port, request) = answer_once("200 OK", "text/event-stream", stream.to_string()).await;

    let provider = provider(Some("low"), Some(&format!("http://127.0.0.1:{port}/v1")));
    let reply = provider
        .complete(
            CompletionRequest::new("be terse", &[Message::user("Say hello.")], &[]),
            CancellationToken::new(),
        )
        .await
        .expect("a whole reply");

    let request = request.await.expect("the request arrived");
    let (head, body) = request.split_once("\r\n\r\n").expect("a head and a body");
    let head = head.to_ascii_lowercase();
    assert!(
        head.starts_with("post /v1/interactions http/1.1\r\n"),
        "{head}"
    );
    for header in [
        "x-goog-api-key: test-key",
        "content-type: application/json",
        "accept: text/event-stream",
    ] {
        assert!(head.contains(header), "{header}: {head}");
    }
    assert!(!head.contains("authorization"), "{head}");
    let body: serde_json::Value = serde_json::from_str(body).expect("a JSON body");
    assert_eq!(
        body,
        provider.build_body("be terse", &[Message::user("Say hello.")], &[])
    );

    assert_eq!(reply.message.text_content(), "Hello to you.");
    assert!(
        matches!(&reply.message.content[0], ContentBlock::Thinking {
            opaque: Some(OpaqueReasoning::ThoughtSignature { signature, origin }),
            ..
        } if signature == "EtmF1QUS9Qh1pY0p+eao9ra8fE6Qz00tDZ"
            && origin.as_deref() == Some(format!("http://127.0.0.1:{port}").as_str())),
        "the thought records the endpoint that signed it: {:?}",
        reply.message.content
    );
    assert_eq!(reply.stop.reason, crate::StopReason::EndTurn);
    assert_eq!(reply.model.as_deref(), Some("gemini-4-hydrogen"));
    assert_eq!(
        (reply.usage.input_tokens, reply.usage.output_tokens),
        (61, 60)
    );
    assert_eq!(
        reply.response_fields.map(serde_json::Value::Object),
        Some(serde_json::json!({
            "object": "interaction",
            "created": "2026-12-20T11:11:25Z",
        }))
    );
}

/// A rejected request is classed by its status and shown as its body, whichever shape the body has:
/// the `empty-text` capture's Interactions error, and the `google.rpc.Status` array the gateway
/// answers an invalid key with, which is a 400 too.
#[tokio::test]
async fn a_rejected_request_is_shown_as_its_body() {
    for (body, shown) in [
        (
            concat!(
                r#"{"error":{"message":"Missing text in content of type text.","#,
                r#""code":"invalid_request"}}"#,
            ),
            "Missing text in content of type text.",
        ),
        (
            concat!(
                r#"[{"error":{"code":400,"#,
                r#""message":"API key not valid. Please pass a valid API key.","#,
                r#""status":"INVALID_ARGUMENT"}}]"#,
            ),
            "API key not valid. Please pass a valid API key.",
        ),
    ] {
        let (port, _request) =
            answer_once("400 Bad Request", "application/json", body.to_string()).await;
        let error = provider(None, Some(&format!("http://127.0.0.1:{port}/v1")))
            .complete(
                CompletionRequest::new("", &[Message::user("hello")], &[]),
                CancellationToken::new(),
            )
            .await
            .expect_err("a 400 is no reply");
        assert!(
            matches!(&error, MekaError::InvalidRequest(message) if message.contains(shown)),
            "{error:?}"
        );
    }
}
