use super::*;

fn provider(effort: Option<&str>, base_url: Option<&str>) -> OpenAiResponsesProvider {
    {
        let api_key: String = "test-key".to_string();
        OpenAiResponsesProvider::from_settings(
            api_key.clone(),
            crate::provider::ProviderBuilder::new(
                meka_base::config::Backend::OpenAiResponses,
                crate::store::AuthCredential::ApiKey(api_key),
                "gpt-6-astra".to_string(),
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
/// The sibling of the pair in `provider::anthropic::messages`, and here for the same reason:
/// this backend has its own `.send()` site, so it is its own wiring into
/// [`meka_base::error::provider_transport_error`] and its own chance to go back to a bare
/// `MekaError::Provider` that the agent loop discards.
#[tokio::test]
async fn a_stream_that_could_not_start_reports_a_retryable_failure() {
    // Bound and dropped, so the port is refused rather than answered or hung.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind an ephemeral port");
    let port = listener.local_addr().expect("the bound address").port();
    drop(listener);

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
        matches!(error, meka_base::error::MekaError::RetryableProvider { .. }),
        "a stream that never started must be retryable, got: {error}"
    );
}

/// The endpoint is composed the same way Chat Completions composes its own.
///
/// `{base}/responses` has to work verbatim for the published base URL of every server that
/// serves this protocol, which is why it reuses `normalize_base_url` rather than inventing a
/// second rule.
#[test]
fn the_url_composes_against_every_published_base() {
    for (base, expected) in [
        (None, "https://api.openai.com/v1/responses"),
        (
            Some("https://api.openai.com/v1"),
            "https://api.openai.com/v1/responses",
        ),
        (
            Some("http://127.0.0.1:11434/v1"),
            "http://127.0.0.1:11434/v1/responses",
        ),
        (
            Some("https://openrouter.ai/api/v1"),
            "https://openrouter.ai/api/v1/responses",
        ),
        // A trailing slash must not double up.
        (
            Some("http://127.0.0.1:11434/v1/"),
            "http://127.0.0.1:11434/v1/responses",
        ),
    ] {
        assert_eq!(provider(None, base).responses_url(), expected, "{base:?}");
    }
}

/// OpenAI's own fields go out by default, as `chatgpt-subscription` sends them: the sealed
/// reasoning asked for, its summary, and the conversation's cache key.
#[test]
fn openai_s_fields_go_out_by_default() {
    let session = uuid::Uuid::new_v4();
    let attribution = crate::provider::Attribution {
        session_id: Some(session),
        ..Default::default()
    };
    let body = provider(None, None).build_body("s", &[Message::user("hi")], &[], &[], &attribution);
    assert_eq!(body["include"][0], "reasoning.encrypted_content", "{body}");
    assert_eq!(body["reasoning"]["summary"], "auto", "{body}");
    assert_eq!(body["prompt_cache_key"], session.to_string(), "{body}");
    // And the protocol-level fields every implementation understands are still there.
    assert_eq!(body["store"], false);
    assert_eq!(body["stream"], true);
    assert_eq!(body["instructions"], "s");
}

/// Every field this builder writes is one a profile's `parameters` may not name, and the
/// parameters go out beside them.
#[test]
fn the_reserved_fields_are_what_the_builder_writes() {
    let provider = OpenAiResponsesProvider::from_settings(
        "test-key".to_string(),
        crate::provider::ProviderBuilder::new(
            meka_base::config::Backend::OpenAiResponses,
            crate::store::AuthCredential::ApiKey("test-key".to_string()),
            "gpt-6-astra".to_string(),
        )
        .effort(Some("high".to_string()))
        .max_output_tokens(Some(4096))
        .parameters(crate::provider::parameters_for_test()),
    )
    .expect("build test provider");
    let attribution = crate::provider::Attribution {
        session_id: Some(uuid::Uuid::new_v4()),
        ..Default::default()
    };
    let tools = [crate::provider::ToolDefinition::new(
        "read",
        "reads",
        serde_json::json!({"type": "object"}),
    )];
    let body = provider.build_body("s", &[Message::user("hi")], &tools, &[], &attribution);
    crate::provider::assert_writes_its_reserved_fields(
        meka_base::config::Backend::OpenAiResponses,
        &body,
    );
}

/// Each field has its own switch, for the endpoint or the model that refuses it, and a switch
/// turned off leaves its field out and the others as they were.
#[test]
fn each_of_openai_s_fields_has_its_own_switch() {
    let attribution = crate::provider::Attribution {
        session_id: Some(uuid::Uuid::new_v4()),
        ..Default::default()
    };
    let build = |encrypted_reasoning, reasoning_summary, prompt_cache_key| {
        let mut provider = provider(None, None);
        provider.encrypted_reasoning = encrypted_reasoning;
        provider.reasoning_summary = reasoning_summary;
        provider.prompt_cache_key = prompt_cache_key;
        provider.build_body("", &[Message::user("hi")], &[], &[], &attribution)
    };
    let body = build(false, true, true);
    assert!(body.get("include").is_none(), "{body}");
    assert_eq!(body["reasoning"]["summary"], "auto", "{body}");
    let body = build(true, false, true);
    assert!(body.get("reasoning").is_none(), "{body}");
    assert_eq!(body["include"][0], "reasoning.encrypted_content", "{body}");
    let body = build(true, true, false);
    assert!(body.get("prompt_cache_key").is_none(), "{body}");
}

/// Sealed reasoning goes back sealed only to the host that sealed it: a session resumed here
/// after a `chatgpt-subscription` turn holds ChatGPT's blobs, which this endpoint cannot open.
/// The host's own blob goes back even on a profile that does not ask for sealed reasoning,
/// since that setting decides only what the reply returns. Its readable parts go back either
/// way.
#[test]
fn sealed_reasoning_goes_back_only_to_the_endpoint_that_sealed_it() {
    let history = |origin: &str| {
        vec![
            Message::user("hi"),
            Message {
                role: meka_base::conversation::Role::Assistant,
                content: vec![
                    meka_base::conversation::ContentBlock::Thinking {
                        parts: vec![meka_base::conversation::ReasoningPart::reasoning("summary")],
                        opaque: Some(meka_base::conversation::OpaqueReasoning::Sealed {
                            encrypted_content: "SEALED".to_string(),
                            id: Some("rs_1".to_string()),
                            origin: Some(origin.to_string()),
                        }),
                        provider_fields: None,
                    },
                    meka_base::conversation::ContentBlock::Text {
                        text: "answer".to_string(),
                        provider_fields: None,
                    },
                ],
                provider_fields: None,
            },
            Message::user("go on"),
        ]
    };
    let reasoning = |body: &serde_json::Value| {
        body["input"]
            .as_array()
            .expect("input")
            .iter()
            .find(|item| item["type"] == "reasoning")
            .cloned()
            .unwrap_or_else(|| panic!("{body}"))
    };
    let replayed = |body: &serde_json::Value| {
        let reasoning = reasoning(body);
        assert_eq!(
            reasoning["content"],
            serde_json::json!([{"type": "reasoning_text", "text": "summary"}]),
            "{body}"
        );
        reasoning.get("encrypted_content").is_some()
    };
    let attribution = crate::provider::Attribution::default();
    let own = provider(None, None).build_body(
        "s",
        &history("https://api.openai.com"),
        &[],
        &[],
        &attribution,
    );
    assert!(replayed(&own), "{own}");
    let foreign = provider(None, None).build_body(
        "s",
        &history("https://chatgpt.com"),
        &[],
        &[],
        &attribution,
    );
    assert!(!replayed(&foreign), "{foreign}");
    assert!(
        serde_json::to_string(&foreign)
            .expect("serialize")
            .contains("answer"),
        "the turn the reasoning belonged to is still there"
    );
    let mut off = provider(None, None);
    off.encrypted_reasoning = false;
    let off = off.build_body(
        "s",
        &history("https://api.openai.com"),
        &[],
        &[],
        &attribution,
    );
    assert!(replayed(&off), "{off}");
}

/// Effort is sent only when the profile asks, and with the summary off nothing pulls a
/// `reasoning` block in.
#[test]
fn an_unconfigured_effort_omits_the_effort() {
    let mut provider = provider(None, None);
    provider.reasoning_summary = false;
    let body = provider.build_body(
        "",
        &[Message::user("hi")],
        &[],
        &[],
        &crate::provider::Attribution::default(),
    );
    assert!(body.get("reasoning").is_none(), "{body}");
    // An empty system prompt sends no `instructions` rather than an empty one.
    assert!(body.get("instructions").is_none(), "{body}");
}
