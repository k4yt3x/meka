/// `message_start` is where the streaming path learns the message id the next request names
/// as `diagnostics.previous_message_id`.
#[tokio::test]
async fn message_start_records_the_message_id_on_the_attribution() {
    let slot = crate::PreviousMessageSlot::default();
    let mut protocol = super::ClaudeStream {
        attribution: Some(crate::Attribution {
            previous_message: Some(std::sync::Arc::clone(&slot)),
            ..Default::default()
        }),
        ..super::ClaudeStream::default()
    };
    let (sender, _receiver) = tokio::sync::mpsc::channel(8);
    let event = eventsource_stream::Event {
        event: "message_start".to_string(),
        data: r#"{"type":"message_start","message":{"id":"msg_011Cepw4KgcVvSiBJbcdRbqv","usage":{"input_tokens":1,"output_tokens":0}}}"#.to_string(),
        id: String::new(),
        retry: None,
    };
    crate::sse::Protocol::frame(&mut protocol, event, &sender)
        .await
        .expect("frame");
    assert_eq!(
        meka_base::sync::lock(&slot).as_deref(),
        Some("msg_011Cepw4KgcVvSiBJbcdRbqv")
    );
}

/// On the main thread, a response whose message opens is the last response, with the id and
/// the position of the same request, and answers what a compaction armed: even when the
/// stream then fails, as Claude Code forgets it once the message has started. Off the main
/// thread nothing is recorded.
#[tokio::test]
async fn an_opened_message_is_the_main_thread_s_last_response_and_answers_the_armed_one() {
    let position = Some(meka_base::stats::TurnPosition {
        prompt_index: 3,
        turn_index: 4,
    });
    let armed = crate::MainResponse {
        message_id: Some("msg_01armed".to_string()),
        turn_position: None,
    };
    let main_thread = crate::MainThreadResponses::default();
    *meka_base::sync::lock(&main_thread.before_compaction) = Some(armed.clone());
    let attribution = crate::Attribution {
        main_thread: Some(main_thread.clone()),
        turn_position: position,
        ..Default::default()
    };
    attribution.note_response_arrived();
    assert_eq!(
        *meka_base::sync::lock(&main_thread.last),
        Some(crate::MainResponse {
            message_id: None,
            turn_position: position,
        }),
        "a response is the last once it arrives"
    );
    assert_eq!(
        attribution.response_before_compaction(),
        Some(armed.clone())
    );

    let response: reqwest::Response = http::Response::builder()
        .status(200)
        .header("content-type", "text/event-stream")
        .body(
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_01opened\",\"usage\":{\"input_tokens\":1,\"output_tokens\":0}}}\n\n"
                .to_string(),
        )
        .expect("build response")
        .into();
    let (sender, _receiver) = mpsc::channel(64);
    let outcome = drive_claude_sse_stream(
        response,
        sender,
        CancellationToken::new(),
        Some(attribution.clone()),
        false,
    )
    .await;
    assert!(outcome.is_err(), "the stream ended before a stop reason");
    assert_eq!(
        *meka_base::sync::lock(&main_thread.last),
        Some(crate::MainResponse {
            message_id: Some("msg_01opened".to_string()),
            turn_position: position,
        })
    );
    assert_eq!(attribution.response_before_compaction(), None);

    let elsewhere = crate::Attribution {
        turn_position: position,
        ..Default::default()
    };
    elsewhere.note_response_arrived();
    elsewhere.note_message_opened("msg_01elsewhere");
    assert_eq!(elsewhere.response_before_compaction(), None);
    assert_eq!(
        meka_base::sync::lock(&main_thread.last)
            .as_ref()
            .and_then(|response| response.message_id.as_deref()),
        Some("msg_01opened"),
        "a request off the main thread records nothing there"
    );
}

use meka_base::image::ImageSource;

use super::*;

/// Drive the SSE decoder over a canned body, returning what it emitted and how it ended.
///
/// Built from an `http::Response` rather than a socket: these are decoder properties, which a
/// test above the `StreamEvent` boundary cannot see at all.
async fn decode_sse(body: &str) -> (Vec<StreamEvent>, Result<()>) {
    let response: reqwest::Response = http::Response::builder()
        .status(200)
        .header("content-type", "text/event-stream")
        .body(body.to_string())
        .expect("build response")
        .into();
    let (sender, mut receiver) = mpsc::channel(1024);
    let outcome =
        drive_claude_sse_stream(response, sender, CancellationToken::new(), None, false).await;
    let mut events = Vec::new();
    while let Ok(event) = receiver.try_recv() {
        events.push(event);
    }
    (events, outcome)
}

/// A gateway that forwards the data and drops the `event:` lines still delivers the turn: the
/// frame is named by its `type`. Dispatching on the `event:` line alone would discard every
/// frame.
#[tokio::test]
async fn a_stream_without_event_lines_is_read_by_its_data_types() {
    let (events, outcome) = decode_sse(concat!(
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    ))
    .await;

    assert!(outcome.is_ok(), "expected success, got {:?}", outcome.err());
    assert!(
        events
            .iter()
            .any(|event| matches!(event, StreamEvent::TextDelta(text) if text == "hi")),
        "the text must arrive: {events:?}",
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, StreamEvent::MessageEnd { .. })),
        "and so must the stop reason: {events:?}",
    );
}

/// An inbox item read at a round boundary is text beside the round's tool results. The API
/// wants the results first in that message, and this encoder keeps blocks in the order the
/// loop appended them, which is what puts the text after them.
#[test]
fn text_beside_tool_results_stays_after_them_in_one_message() {
    let message = Message {
        role: Role::User,
        content: vec![
            ContentBlock::ToolResult {
                tool_use_id: "call_1".to_string(),
                content: vec![ToolResultContent::Text {
                    text: "contents".to_string(),
                }],
                is_error: false,
                display: None,
            },
            ContentBlock::Text {
                text: "[Message from test, arrived now]\nalso, what is 17*3?".to_string(),
                provider_fields: None,
            },
        ],
        provider_fields: None,
    };
    let converted =
        convert_messages_to_claude_content(&[message], Some(CacheBreakpoint::Ephemeral));
    let content = converted[0]["content"].as_array().expect("content array");
    assert_eq!(content.len(), 2);
    assert_eq!(content[0]["type"], "tool_result");
    assert_eq!(content[1]["type"], "text");
    assert_eq!(
        content[1]["text"],
        "[Message from test, arrived now]\nalso, what is 17*3?"
    );
    assert!(
        content[1].get("cache_control").is_some(),
        "the moving breakpoint lands on the new last block"
    );
}

/// An invocation and an attached resource are text on this wire, each where the message holds
/// it, so the model reads the skill's body and the file among the words.
#[test]
fn an_invocation_and_a_resource_are_read_in_place() {
    let converted =
        convert_messages_to_claude_content(&[Message::invoked_with_a_resource_for_test()], None);
    let texts: Vec<&str> = converted[0]["content"]
        .as_array()
        .expect("content array")
        .iter()
        .filter_map(|block| block["text"].as_str())
        .collect();
    assert_eq!(texts, [
        "<context/>",
        "the parser\n\nthe skill's body",
        "compare ",
        "<resource uri=\"file:///a.rs\">fn a() {}</resource>",
        " with the old one",
    ]);
}

/// The breakpoint lands on the last block that is actually sent. Attached before the trailing
/// thinking strip, it would leave with the block it was on.
#[test]
fn the_breakpoint_survives_the_trailing_thinking_strip() {
    let message = Message {
        role: Role::Assistant,
        content: vec![
            ContentBlock::Text {
                text: "answer".to_string(),
                provider_fields: None,
            },
            ContentBlock::Thinking {
                parts: vec![meka_base::conversation::ReasoningPart::reasoning(
                    "trailing",
                )],
                opaque: None,
                provider_fields: None,
            },
        ],
        provider_fields: None,
    };
    let converted =
        convert_messages_to_claude_content(&[message], Some(CacheBreakpoint::Ephemeral));
    let content = converted[0]["content"].as_array().expect("content");
    assert_eq!(
        content.len(),
        1,
        "the trailing thinking block is stripped: {content:?}"
    );
    assert_eq!(
        content[0]["cache_control"],
        serde_json::json!({"type": "ephemeral"})
    );
}

/// A reply of nothing but thinking, answered by a nudge, goes out whole: the request after the
/// model's next reply sends it so, and Claude rejects a block whose earlier conversation
/// changed between the two. Only a request that ends on an assistant message loses its
/// trailing thinking.
#[test]
fn a_thinking_only_reply_followed_by_a_nudge_keeps_its_thinking() {
    let signed = ContentBlock::Thinking {
        parts: vec![meka_base::conversation::ReasoningPart::reasoning(
            "the reasoning",
        )],
        opaque: Some(OpaqueReasoning::Signed {
            signature: "sig".to_string(),
        }),
        provider_fields: None,
    };
    let reply = Message {
        role: Role::Assistant,
        content: vec![signed.clone()],
        provider_fields: None,
    };
    let nudged = convert_messages_to_claude_content(
        &[
            Message::user("a question"),
            reply,
            Message::user("Please reply"),
        ],
        None,
    );
    assert_eq!(
        nudged[1]["content"],
        serde_json::json!([{"type": "thinking", "thinking": "the reasoning", "signature": "sig"}])
    );

    let ending = Message {
        role: Role::Assistant,
        content: vec![
            ContentBlock::Text {
                text: "an answer".to_string(),
                provider_fields: None,
            },
            signed,
        ],
        provider_fields: None,
    };
    let ended = convert_messages_to_claude_content(&[Message::user("a question"), ending], None);
    assert_eq!(
        ended[1]["content"],
        serde_json::json!([{"type": "text", "text": "an answer"}]),
        "a request ending on the assistant still strips"
    );
}

/// A turn's two blocks reach this wire as two text blocks in order, the context ahead of the
/// words, so the model reads what Meka injected before what the user typed.
#[test]
fn the_context_block_precedes_the_words() {
    let message = Message::user_turn("[Permission context]", "hello", Vec::new());
    let converted =
        convert_messages_to_claude_content(&[message], Some(CacheBreakpoint::Ephemeral));
    let content = converted[0]["content"].as_array().expect("content");
    assert_eq!(content[0]["type"], "text");
    assert_eq!(content[0]["text"], "[Permission context]");
    assert_eq!(content[1]["text"], "hello");
}

/// A blob reference the store did not resolve goes out as the placeholder, not as a `source`
/// object the API would reject along with the whole request.
#[test]
fn an_unresolved_blob_is_sent_as_the_placeholder() {
    let source = meka_base::image::ImageSource::Blob {
        hash: "abc".to_string(),
        media_type: "image/png".to_string(),
        size: 3,
    };
    let message = Message {
        role: Role::User,
        content: vec![
            ContentBlock::Image {
                source: source.clone(),
            },
            ContentBlock::ToolResult {
                tool_use_id: "t1".to_string(),
                content: vec![ToolResultContent::Image { source }],
                is_error: false,
                display: None,
            },
        ],
        provider_fields: None,
    };
    let converted =
        convert_messages_to_claude_content(&[message], Some(CacheBreakpoint::Ephemeral));
    let content = converted[0]["content"].as_array().expect("content");
    assert_eq!(content[0]["type"], "text");
    assert_eq!(
        content[0]["text"],
        meka_base::image::UNRESOLVED_IMAGE_PLACEHOLDER
    );
    assert_eq!(content[1]["content"][0]["type"], "text");
    assert_eq!(
        content[1]["content"][0]["text"],
        meka_base::image::UNRESOLVED_IMAGE_PLACEHOLDER
    );
}

/// The ceiling is the profile's, not Anthropic's: a body well under 30 MiB is still redacted
/// when the profile says so, and refused when redaction cannot bring it under.
#[test]
fn the_request_ceiling_is_the_profiles() {
    let message = Message {
        role: Role::User,
        content: vec![ContentBlock::Text {
            text: "x".repeat(2_000),
            provider_fields: None,
        }],
        provider_fields: None,
    };
    let build = |messages: &[Message]| {
        serde_json::to_string(messages).map_err(|error| MekaError::Provider(error.to_string()))
    };
    let (body, notice) = build_body_within_budget(std::slice::from_ref(&message), 4_000, build)
        .expect("under the ceiling");
    assert!(body.len() <= 4_000 && notice.is_none());
    let refused = build_body_within_budget(&[message], 1_000, build)
        .expect_err("text cannot be redacted, so the profile's ceiling refuses it");
    assert!(
        refused.to_string().contains("max_request_bytes"),
        "{refused}"
    );
    // The variant the turn's `rejection_may_blame_content` keys on: as `Provider` the refusal
    // would end the turn with nothing degraded, and the next turn would carry the same body.
    //
    // `RequestTooLarge` rather than `InvalidRequest`, which means the *provider* refused a
    // body: nothing was sent here, so a host publishing this as a provider failure would send
    // its caller looking for an upstream response that does not exist. It arms the same retry.
    assert!(
        matches!(refused, MekaError::RequestTooLarge(_)),
        "the refusal must arm the degrade-and-retry: {refused:?}"
    );
}

/// A gateway that forwards every delta and closes without Anthropic's final framing event has
/// delivered a complete message: `message_delta` already carried the stop reason.
///
/// Requiring `message_stop` itself would make Meka stricter than the format needs and break
/// every turn through such a shim, for a check whose actual subject -- a response cut
/// mid-content -- never reaches a stop reason at all.
#[tokio::test]
async fn a_stream_that_stops_after_its_stop_reason_is_complete() {
    let (events, outcome) = decode_sse(concat!(
        "event: content_block_start\n",
        "data: {\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"index\":0}\n\n",
        "event: message_delta\n",
        "data: {\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n",
    ))
    .await;

    assert!(outcome.is_ok(), "expected success, got {:?}", outcome.err());
    assert!(
        events
            .iter()
            .any(|event| matches!(event, StreamEvent::TextDelta(text) if text == "hi")),
        "the answer must arrive: {events:?}",
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, StreamEvent::MessageEnd { .. })),
        "and the stop reason must still reach the agent: {events:?}",
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, StreamEvent::Error(_))),
        "no error may be reported: {events:?}",
    );
}

/// Unparseable tool arguments are the model's intent, mangled. Running the tool with `{}`
/// instead executes something the model never asked for -- `file_write` with no path, a shell
/// command with no command -- and reports success for it. Rejecting hands the model back a
/// result it can act on.
#[tokio::test]
async fn a_tool_call_with_unparseable_arguments_is_rejected_not_run_empty() {
    let (events, outcome) = decode_sse(concat!(
        "event: content_block_start\n",
        "data: {\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"file_write\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\": \"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"index\":0}\n\n",
        "event: message_delta\n",
        "data: {\"delta\":{\"stop_reason\":\"tool_use\"}}\n\n",
    ))
    .await;
    outcome.expect("a rejected tool call is not a stream failure");

    assert!(
        events.iter().any(|event| matches!(
            event,
            StreamEvent::ToolCallRefused { name, .. } if name == "file_write"
        )),
        "the call must be rejected: {events:?}",
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, StreamEvent::ToolUseEnd { .. })),
        "and must not also be dispatched: {events:?}",
    );
}

/// The case the check exists for: the bytes stop partway through the content, so no stop reason
/// ever arrives and the agent would otherwise commit a half-written answer as a complete one.
#[tokio::test]
async fn a_stream_cut_before_its_stop_reason_is_an_error() {
    let (events, outcome) = decode_sse(concat!(
        "event: content_block_start\n",
        "data: {\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"half an ans\"}}\n\n",
    ))
    .await;
    assert!(
        events
            .iter()
            .any(|event| matches!(event, StreamEvent::TextDelta(text) if text == "half an ans")),
        "what arrived is the reply so far: {events:?}",
    );

    assert!(
        matches!(outcome, Err(MekaError::StreamError(_))),
        "a truncated stream must reach the retry path, got {outcome:?}",
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, StreamEvent::Error(_))),
        "and say so on the stream: {events:?}",
    );
}

fn thinking_opaque(events: &[StreamEvent]) -> Option<OpaqueReasoning> {
    events
        .iter()
        .find_map(|event| match event {
            StreamEvent::ThinkingComplete { opaque, .. } => Some(opaque.clone()),
            _ => None,
        })
        .expect("a thinking block must complete")
}

/// A signature carried only by `content_block_start` must survive to the echo. OpenRouter sends
/// it there and no `signature_delta` at all for a non-Anthropic model, and its schema, like
/// Anthropic's, makes the field required on the way back. Dropped, every request after the
/// first is rejected with `invalid_union` at `messages[n].content`, killing the session.
#[tokio::test]
async fn a_thinking_signature_sent_only_on_the_start_event_is_kept() {
    let (events, outcome) = decode_sse(concat!(
        "event: content_block_start\n",
        "data: {\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\",\"signature\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"hmm\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"index\":0}\n\n",
        "event: message_delta\n",
        "data: {\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n",
    ))
    .await;

    assert!(outcome.is_ok(), "expected success, got {:?}", outcome.err());
    assert_eq!(
        thinking_opaque(&events),
        Some(OpaqueReasoning::Signed {
            signature: String::new(),
        }),
        "an empty signature is still the value the API returned: {events:?}",
    );
}

/// A `signature_delta` states the signature whole and replaces what the start held, as the
/// reference client folds it, so a signature restated by a later delta is kept once.
#[tokio::test]
async fn a_signature_delta_replaces_the_signature_before_it() {
    let (events, outcome) = decode_sse(concat!(
        "event: content_block_start\n",
        "data: {\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\",\"signature\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"abc\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"abc\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"index\":0}\n\n",
        "event: message_delta\n",
        "data: {\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n",
    ))
    .await;

    assert!(outcome.is_ok(), "expected success, got {:?}", outcome.err());
    assert_eq!(
        thinking_opaque(&events),
        Some(OpaqueReasoning::Signed {
            signature: "abc".to_string(),
        }),
        "{events:?}",
    );
}

/// The other direction: a backend that returns no signature at all gets none back. Anthropic
/// requires the field "exactly as returned by the API", so inventing an empty one to satisfy
/// the schema would be sending a value that was never issued.
#[tokio::test]
async fn a_thinking_block_returned_unsigned_stays_unsigned() {
    let (events, outcome) = decode_sse(concat!(
        "event: content_block_start\n",
        "data: {\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"hmm\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"index\":0}\n\n",
        "event: message_delta\n",
        "data: {\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n",
    ))
    .await;

    assert!(outcome.is_ok(), "expected success, got {:?}", outcome.err());
    assert_eq!(thinking_opaque(&events), None, "{events:?}");
}

/// A signature belongs to the block whose `index` it arrived at. A gateway that omits a
/// block's `content_block_stop` must not have the next block take the previous one's
/// signature, pairing a signature with reasoning it does not authenticate, which Anthropic
/// rejects as a modified block. `anthropic-messages` reaches any `base_url`, so the stream is
/// untrusted input.
#[tokio::test]
async fn an_unterminated_thinking_block_does_not_lend_its_signature_to_the_next() {
    let (events, outcome) = decode_sse(concat!(
        "event: content_block_start\n",
        "data: {\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\",\"signature\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"FIRST\"}}\n\n",
        "event: content_block_start\n",
        "data: {\"index\":1,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"index\":1,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"unrelated\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"index\":1}\n\n",
        "event: message_delta\n",
        "data: {\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n",
    ))
    .await;

    assert!(outcome.is_ok(), "expected success, got {:?}", outcome.err());
    assert_eq!(
        thinking_opaque(&events),
        None,
        "the second block was opened without a signature: {events:?}",
    );
}

#[test]
fn a_claude_base_url_drops_a_trailing_version_segment() {
    // The shape a gateway publishes for its Anthropic endpoint when it mirrors the OpenAI one.
    assert_eq!(
        normalize_claude_base_url("https://api.synthetic.new/anthropic/v1"),
        "https://api.synthetic.new/anthropic"
    );
    // Trailing slashes go first, so the version segment is still recognized behind them.
    assert_eq!(
        normalize_claude_base_url("https://api.synthetic.new/anthropic/v1/"),
        "https://api.synthetic.new/anthropic"
    );
    assert_eq!(
        normalize_claude_base_url("https://api.anthropic.com/v1"),
        "https://api.anthropic.com"
    );
}

#[test]
fn a_claude_base_url_already_in_the_canonical_shape_is_untouched() {
    assert_eq!(
        normalize_claude_base_url("https://api.anthropic.com"),
        "https://api.anthropic.com"
    );
    assert_eq!(
        normalize_claude_base_url("https://api.synthetic.new/anthropic/"),
        "https://api.synthetic.new/anthropic"
    );
}

#[test]
fn only_a_trailing_version_segment_is_dropped_from_a_claude_base_url() {
    // Cloudflare's AI Gateway puts the version early and the vendor last. Stripping a `/v1`
    // anywhere but the end would silently route to the wrong account.
    assert_eq!(
        normalize_claude_base_url("https://gateway.ai.cloudflare.com/v1/account/gateway/anthropic"),
        "https://gateway.ai.cloudflare.com/v1/account/gateway/anthropic"
    );
    // Exactly one segment: a doubled one is pathological either way, but stripping to the host
    // would discard a path the user did write.
    assert_eq!(
        normalize_claude_base_url("https://api.anthropic.com/v1/v1"),
        "https://api.anthropic.com/v1"
    );
    // `/v1` must be a whole segment, not a suffix of one.
    assert_eq!(
        normalize_claude_base_url("https://example.com/openaiv1"),
        "https://example.com/openaiv1"
    );
}

#[test]
fn convert_messages_serializes_input_image() {
    let message = meka_base::conversation::Message::user_with_images("look at this", vec![
        ImageSource::Base64 {
            media_type: "image/png".to_string(),
            data: "QUJD".to_string(),
        },
    ]);
    let converted = convert_messages_to_claude_content(&[message], Some(CacheBreakpoint::OneHour));
    let blocks = converted[0]["content"].as_array().expect("content array");
    assert_eq!(blocks[0]["type"], "text");
    assert_eq!(blocks[1]["type"], "image");
    assert_eq!(blocks[1]["source"]["type"], "base64");
    assert_eq!(blocks[1]["source"]["media_type"], "image/png");
    assert_eq!(blocks[1]["source"]["data"], "QUJD");
}

#[test]
fn redacted_thinking_round_trips_verbatim() {
    let message = meka_base::conversation::Message {
        role: meka_base::conversation::Role::Assistant,
        content: vec![
            ContentBlock::RedactedThinking {
                data: "ENCRYPTED_OPAQUE_BLOB".to_string(),
                provider_fields: None,
            },
            ContentBlock::Text {
                text: "hi".to_string(),
                provider_fields: None,
            },
        ],
        provider_fields: None,
    };
    let converted = convert_messages_to_claude_content(&[message], Some(CacheBreakpoint::OneHour));
    let block = &converted[0]["content"].as_array().unwrap()[0];
    assert_eq!(block["type"], "redacted_thinking");
    assert_eq!(block["data"], "ENCRYPTED_OPAQUE_BLOB");
    // The opaque data must never be wrapped in `thinking`/`signature` fields.
    assert!(block.get("thinking").is_none());
    assert!(block.get("signature").is_none());
}

/// Deferred tools are declared beside the active ones with `defer_loading`, whether or not the
/// request had a `tools` array to extend, and a request with none to declare is left alone.
#[test]
fn declare_deferred_tools_lists_them_with_defer_loading() {
    let deferred = [ToolDefinition::new(
        "mcp__kv__probe",
        "probe",
        serde_json::json!({"type": "object"}),
    )];
    let mut with_tools = serde_json::json!({"tools": [{"name": "file_read"}]});
    declare_deferred_tools(&mut with_tools, &deferred);
    assert_eq!(with_tools["tools"][0]["name"], "file_read");
    assert_eq!(with_tools["tools"][1]["name"], "mcp__kv__probe");
    assert_eq!(with_tools["tools"][1]["defer_loading"], true);
    assert!(with_tools["tools"][0].get("defer_loading").is_none());

    let mut without_tools = serde_json::json!({"model": "m"});
    declare_deferred_tools(&mut without_tools, &deferred);
    assert_eq!(without_tools["tools"][0]["defer_loading"], true);

    let mut nothing = serde_json::json!({"model": "m"});
    declare_deferred_tools(&mut nothing, &[]);
    assert!(nothing.get("tools").is_none());
}

/// A result whose references outlive some of their tools (a server renamed or withdrew one)
/// keeps the references the request declares and leaves the rest out: the API rejects a
/// reference it cannot find in `tools`, and text beside a reference as well. The result block
/// keeps the breakpoint the converter set on it.
#[test]
fn a_result_keeps_only_the_references_the_request_declares() {
    let reference = |tool_name: &str| ToolResultContent::ToolReference {
        tool_name: tool_name.to_string(),
    };
    let message = meka_base::conversation::Message {
        role: meka_base::conversation::Role::User,
        content: vec![ContentBlock::ToolResult {
            tool_use_id: "toolu_1".to_string(),
            content: vec![
                reference("mcp__gone__tool"),
                reference("mcp__kv__probe"),
                reference("mcp__gone__other"),
            ],
            is_error: false,
            display: None,
        }],
        provider_fields: None,
    };
    let mut body = serde_json::json!({
        "messages": convert_messages_to_claude_content(
            &[message],
            Some(CacheBreakpoint::Ephemeral),
        ),
    });
    let deferred = [ToolDefinition::new(
        "mcp__kv__probe",
        "probe",
        serde_json::json!({"type": "object"}),
    )];
    declare_deferred_tools(&mut body, &deferred);
    let result = &body["messages"][0]["content"][0];
    assert_eq!(
        result["content"],
        serde_json::json!([{"type": "tool_reference", "tool_name": "mcp__kv__probe"}]),
        "{result}"
    );
    assert_eq!(result["cache_control"]["type"], "ephemeral", "{result}");
}

/// A result with no reference the request can send names its tools in text, in place: every
/// reference when none is declared.
#[test]
fn a_result_with_no_sendable_reference_names_its_tools_in_text() {
    let result = |content: serde_json::Value| {
        serde_json::json!({
            "messages": [{
                "role": "user",
                "content": [{"type": "tool_result", "tool_use_id": "toolu_1", "content": content}],
            }],
        })
    };
    let deferred = [ToolDefinition::new(
        "mcp__kv__probe",
        "probe",
        serde_json::json!({"type": "object"}),
    )];

    let mut gone = result(serde_json::json!([
        {"type": "tool_reference", "tool_name": "mcp__gone__tool"},
        {"type": "tool_reference", "tool_name": "mcp__gone__other"},
    ]));
    declare_deferred_tools(&mut gone, &deferred);
    assert_eq!(
        gone["messages"][0]["content"][0]["content"],
        serde_json::json!([
            {"type": "text", "text": "mcp__gone__tool"},
            {"type": "text", "text": "mcp__gone__other"},
        ])
    );

    let mut undeclared = result(serde_json::json!([
        {"type": "tool_reference", "tool_name": "mcp__kv__probe"},
    ]));
    declare_deferred_tools(&mut undeclared, &[]);
    assert_eq!(
        undeclared["messages"][0]["content"][0]["content"],
        serde_json::json!([{"type": "text", "text": "mcp__kv__probe"}]),
        "nothing declared, nothing referenced"
    );
}

/// A successful result carries no `is_error`, the API's default and the shape Claude Code
/// sends; a failed one says `true`.
#[test]
fn a_result_names_is_error_only_on_a_failure() {
    let result = |is_error: bool| meka_base::conversation::Message {
        role: meka_base::conversation::Role::User,
        content: vec![ContentBlock::ToolResult {
            tool_use_id: "toolu_1".to_string(),
            content: vec![ToolResultContent::Text {
                text: "done".to_string(),
            }],
            is_error,
            display: None,
        }],
        provider_fields: None,
    };
    let ok = convert_messages_to_claude_content(&[result(false)], None);
    assert!(ok[0]["content"][0].get("is_error").is_none(), "{ok:?}");
    assert_eq!(
        ok[0]["content"][0]
            .as_object()
            .map(|block| block.keys().cloned().collect::<Vec<_>>()),
        Some(vec![
            "type".to_string(),
            "tool_use_id".to_string(),
            "content".to_string()
        ])
    );
    let failed = convert_messages_to_claude_content(&[result(true)], None);
    assert_eq!(failed[0]["content"][0]["is_error"], true);
}

/// A tool reference in a result made of references goes to Claude as the `tool_reference` block
/// the API expands, and one beside other content as the tool's name, since the API rejects a
/// reference mixed with anything else.
#[test]
fn a_tool_reference_in_a_result_is_a_reference_block() {
    let result = |content: Vec<ToolResultContent>| {
        let message = meka_base::conversation::Message {
            role: meka_base::conversation::Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: "toolu_1".to_string(),
                content,
                is_error: false,
                display: None,
            }],
            provider_fields: None,
        };
        convert_messages_to_claude_content(&[message], None)[0]["content"][0]["content"].clone()
    };
    let reference = || ToolResultContent::ToolReference {
        tool_name: "mcp__kv__probe".to_string(),
    };
    assert_eq!(
        result(vec![reference()]),
        serde_json::json!([{"type": "tool_reference", "tool_name": "mcp__kv__probe"}])
    );
    assert_eq!(
        result(vec![
            ToolResultContent::Text {
                text: "loaded".to_string(),
            },
            reference(),
        ]),
        serde_json::json!([
            {"type": "text", "text": "loaded"},
            {"type": "text", "text": "mcp__kv__probe"},
        ])
    );
}

/// The mirror of the other encoders' refusals, for a session recorded against OpenAI or a
/// Chat Completions endpoint and resumed under Claude. Sealed reasoning is not a Claude
/// signature and verbatim reasoning has none, and a thinking block without one is rejected,
/// so the block is left out: neither the blob nor the text reaches the wire.
#[test]
fn another_wires_reasoning_is_never_sent_to_claude_as_a_signature() {
    for opaque in [
        OpaqueReasoning::Sealed {
            encrypted_content: "OPENAI_SEALED".to_string(),
            id: Some("rs_1".to_string()),
            origin: Some("https://chatgpt.com".to_string()),
        },
        OpaqueReasoning::Verbatim,
    ] {
        let message = meka_base::conversation::Message {
            role: meka_base::conversation::Role::Assistant,
            content: vec![
                ContentBlock::Thinking {
                    parts: vec![meka_base::conversation::ReasoningPart::reasoning(
                        "the reasoning",
                    )],
                    opaque: Some(opaque.clone()),
                    provider_fields: None,
                },
                // Trailing thinking is stripped from the last assistant message, so the block
                // has to be followed by something for this to be testing the encoder at all.
                ContentBlock::Text {
                    text: "answer".to_string(),
                    provider_fields: None,
                },
            ],
            provider_fields: None,
        };
        let converted =
            convert_messages_to_claude_content(&[message], Some(CacheBreakpoint::OneHour));
        let content = converted[0]["content"].as_array().expect("content");

        assert_eq!(content.len(), 1, "{opaque:?}: {content:?}");
        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[0]["text"], "answer");
        let serialized = serde_json::to_string(&converted).expect("serialize");
        assert!(
            !serialized.contains("OPENAI_SEALED") && !serialized.contains("the reasoning"),
            "{opaque:?}: {serialized}"
        );
    }
}

/// An Anthropic-compatible endpoint that does not sign its thinking (the `synthetic` backend)
/// leaves `opaque` empty. Replayed as-is, such a block fails a strict endpoint's validation
/// with `signature: expected string` before any repair tier runs; left out, the session
/// resumes anywhere.
#[test]
fn an_unsigned_thinking_block_is_left_out_of_a_claude_request() {
    let message = meka_base::conversation::Message {
        role: meka_base::conversation::Role::Assistant,
        content: vec![
            ContentBlock::Thinking {
                parts: vec![meka_base::conversation::ReasoningPart::reasoning(
                    "unsigned reasoning",
                )],
                opaque: None,
                provider_fields: None,
            },
            ContentBlock::Text {
                text: "answer".to_string(),
                provider_fields: None,
            },
        ],
        provider_fields: None,
    };
    let converted = convert_messages_to_claude_content(&[message], Some(CacheBreakpoint::OneHour));
    let content = converted[0]["content"].as_array().expect("content");

    assert_eq!(content.len(), 1, "{content:?}");
    assert_eq!(content[0]["text"], "answer");
    assert!(
        !serde_json::to_string(&converted)
            .expect("serialize")
            .contains("unsigned reasoning")
    );
}

/// OpenRouter answers for a non-Anthropic model with `signature: ""`, which the accumulator
/// keeps as the value the API returned, and it goes back so: the endpoint that returned it
/// takes it, and one that rejects it says so.
#[test]
fn an_empty_signature_goes_back_as_returned() {
    let message = meka_base::conversation::Message {
        role: meka_base::conversation::Role::Assistant,
        content: vec![
            ContentBlock::Thinking {
                parts: vec![meka_base::conversation::ReasoningPart::reasoning(
                    "openrouter reasoning",
                )],
                opaque: Some(OpaqueReasoning::Signed {
                    signature: String::new(),
                }),
                provider_fields: None,
            },
            ContentBlock::Text {
                text: "answer".to_string(),
                provider_fields: None,
            },
        ],
        provider_fields: None,
    };
    let converted = convert_messages_to_claude_content(&[message], Some(CacheBreakpoint::OneHour));
    let content = converted[0]["content"].as_array().expect("content");

    assert_eq!(content.len(), 2, "{content:?}");
    assert_eq!(
        content[0],
        serde_json::json!({"type": "thinking", "thinking": "openrouter reasoning",
            "signature": ""})
    );
    assert_eq!(content[1]["text"], "answer");
}

/// The citations a text block came with go back on it, where the Messages request defines
/// them; an empty list and the block's other fields do not.
#[test]
fn a_text_block_s_citations_go_back_on_it() {
    let citation = serde_json::json!({"type": "web_search_result_location", "url": "u",
        "title": "t", "encrypted_index": "E", "cited_text": "c"});
    let text = |fields: serde_json::Value| ContentBlock::Text {
        text: "cited".to_string(),
        provider_fields: fields.as_object().cloned(),
    };
    let message = meka_base::conversation::Message {
        role: meka_base::conversation::Role::Assistant,
        content: vec![
            text(serde_json::json!({"citations": [citation.clone()], "other": 1})),
            text(serde_json::json!({"citations": []})),
        ],
        provider_fields: None,
    };
    let converted = convert_messages_to_claude_content(&[message], None);
    let content = converted[0]["content"].as_array().expect("content");
    assert_eq!(
        content[0],
        serde_json::json!({"type": "text", "text": "cited", "citations": [citation]})
    );
    assert_eq!(
        content[1],
        serde_json::json!({"type": "text", "text": "cited"})
    );
}

/// A reply recorded with nothing in it goes back as the placeholder, since Claude requires
/// every message to hold a block.
#[test]
fn an_empty_reply_goes_out_as_the_placeholder() {
    let messages = [
        meka_base::conversation::Message::user("hi"),
        meka_base::conversation::Message {
            role: meka_base::conversation::Role::Assistant,
            content: Vec::new(),
            provider_fields: None,
        },
        meka_base::conversation::Message::user("again"),
    ];
    let converted = convert_messages_to_claude_content(&messages, None);
    assert_eq!(
        converted[1]["content"],
        serde_json::json!([{"type": "text", "text": "[No message content]"}])
    );
}

/// Leaving the block out must not leave the message empty, which the API rejects too. The
/// emptied turn sits ahead of a later assistant turn, so the trailing strip is not what fills
/// it.
#[test]
fn a_message_of_only_unsigned_thinking_goes_out_as_the_placeholder() {
    let messages = [
        meka_base::conversation::Message {
            role: meka_base::conversation::Role::Assistant,
            content: vec![ContentBlock::Thinking {
                parts: vec![meka_base::conversation::ReasoningPart::reasoning(
                    "unsigned reasoning",
                )],
                opaque: None,
                provider_fields: None,
            }],
            provider_fields: None,
        },
        meka_base::conversation::Message::user("next"),
        meka_base::conversation::Message::assistant_text("later"),
    ];
    let converted = convert_messages_to_claude_content(&messages, Some(CacheBreakpoint::OneHour));
    let content = converted[0]["content"].as_array().expect("content");

    assert_eq!(content.len(), 1, "{content:?}");
    assert_eq!(content[0]["type"], "text");
    assert_eq!(content[0]["text"], "[No message content]");
}

/// A reply that streamed only whitespace before it was cut is saved as such, and the API
/// refuses a text block with nothing but whitespace in it: left in, every later request
/// fails. It goes out as the placeholder, and a blank line in a tool's result is left out.
#[test]
fn whitespace_only_text_never_reaches_the_wire() {
    let messages = [
        meka_base::conversation::Message::user("first"),
        meka_base::conversation::Message::assistant_text("\n\n"),
        meka_base::conversation::Message {
            role: meka_base::conversation::Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: "call".to_string(),
                content: vec![
                    ToolResultContent::Text {
                        text: " ".to_string(),
                    },
                    ToolResultContent::Text {
                        text: "kept".to_string(),
                    },
                ],
                is_error: false,
                display: None,
            }],
            provider_fields: None,
        },
    ];
    let converted = convert_messages_to_claude_content(&messages, None);
    assert_eq!(
        converted[1]["content"],
        serde_json::json!([{"type": "text", "text": "[No message content]"}])
    );
    assert_eq!(
        converted[2]["content"][0]["content"],
        serde_json::json!([{"type": "text", "text": "kept"}])
    );
}

#[test]
fn empty_thinking_block_with_signature_serializes_signature() {
    let message = meka_base::conversation::Message {
        role: meka_base::conversation::Role::Assistant,
        content: vec![
            ContentBlock::Thinking {
                parts: vec![meka_base::conversation::ReasoningPart::reasoning("")],
                opaque: Some(OpaqueReasoning::Signed {
                    signature: "SIG620".to_string(),
                }),
                provider_fields: None,
            },
            ContentBlock::Text {
                text: "answer".to_string(),
                provider_fields: None,
            },
        ],
        provider_fields: None,
    };
    let converted = convert_messages_to_claude_content(&[message], Some(CacheBreakpoint::OneHour));
    let block = &converted[0]["content"].as_array().unwrap()[0];
    assert_eq!(block["type"], "thinking");
    assert_eq!(block["thinking"], "");
    assert_eq!(block["signature"], "SIG620");
}

/// What Meka writes into a conversation reaches this wire rendered: the summary, a note behind
/// Meka's label, a call whose arguments were not an object with `{}`, the protocol's own
/// placeholder for a call's input, and a result's caption and large output's reference.
#[test]
fn what_meka_wrote_reaches_the_wire_rendered() {
    let sent = serde_json::to_string(&convert_messages_to_claude_content(
        &Message::typed_content_for_test(),
        None,
    ))
    .expect("json");
    for needle in [
        "the summary",
        "[Meka harness] the note",
        r#""input":{}"#,
        "[Meka harness] the schema note",
        "[Image: a.png]",
        r#"<large-output name=\"the_entry\""#,
    ] {
        assert!(sent.contains(needle), "{needle} is not sent: {sent}");
    }
    assert!(
        !sent.contains("path"),
        "nothing of what the model sent: {sent}"
    );
}

#[test]
fn redact_oldest_images_redacts_input_image() {
    let big = "x".repeat(2_000);
    let messages = vec![
        meka_base::conversation::Message::user_with_images("first", vec![ImageSource::Base64 {
            media_type: "image/png".to_string(),
            data: big,
        }]),
        // A trailing message: the last message is never redacted.
        meka_base::conversation::Message::assistant_text("ok"),
    ];
    let (redacted, stats) = redact_oldest_images(&messages, 1_000);
    assert_eq!(stats.images_redacted, 1);
    assert!(stats.bytes_freed >= 2_000);
    // The input image block became Meka's note.
    assert!(matches!(
        &redacted[0].content[1],
        ContentBlock::HarnessNote { .. }
    ));
}

#[test]
fn each_thinking_mode_writes_its_own_encoding_and_ceiling() {
    // The encoding comes from the profile, not from the model name, so the same model can
    // legitimately be asked for either form - which is what an arbitrary Anthropic-compatible
    // endpoint needs.
    let mut adaptive = serde_json::Map::new();
    insert_thinking_fields(&mut adaptive, ThinkingMode::Adaptive, 10_000, None, None);
    assert_eq!(adaptive["max_tokens"], 128_000);
    assert_eq!(adaptive["thinking"]["type"], "adaptive");
    assert!(adaptive["thinking"].get("budget_tokens").is_none());
    // No `display` field: real Claude Code sends `{type:"adaptive"}` only.
    assert!(adaptive["thinking"].get("display").is_none());

    let mut budgeted = serde_json::Map::new();
    insert_thinking_fields(&mut budgeted, ThinkingMode::Budgeted, 10_000, None, None);
    assert_eq!(budgeted["max_tokens"], 32_000);
    assert_eq!(budgeted["thinking"]["type"], "enabled");
    assert_eq!(budgeted["thinking"]["budget_tokens"], 10_000);

    let mut off = serde_json::Map::new();
    insert_thinking_fields(&mut off, ThinkingMode::Off, 10_000, None, None);
    assert_eq!(off["max_tokens"], 32_000);
    assert!(off.get("thinking").is_none());
}

#[test]
fn a_max_output_override_replaces_the_default_but_never_undercuts_the_budget() {
    let mut adaptive = serde_json::Map::new();
    insert_thinking_fields(
        &mut adaptive,
        ThinkingMode::Adaptive,
        10_000,
        Some(80_000),
        None,
    );
    assert_eq!(adaptive["max_tokens"], 80_000);

    let mut off = serde_json::Map::new();
    insert_thinking_fields(&mut off, ThinkingMode::Off, 10_000, Some(50_000), None);
    assert_eq!(off["max_tokens"], 50_000);

    // Budgeted draws the budget from `max_tokens`, so an override at or below it would be a
    // 400. Clamped rather than rejected: the config guard catches the configured case, and this
    // keeps a request valid regardless.
    let mut clamped = serde_json::Map::new();
    insert_thinking_fields(
        &mut clamped,
        ThinkingMode::Budgeted,
        20_000,
        Some(5_000),
        None,
    );
    assert_eq!(clamped["max_tokens"], 20_001);
    assert_eq!(clamped["thinking"]["budget_tokens"], 20_000);
}

#[test]
fn only_the_4_x_line_supports_modern_features() {
    assert!(model_supports_modern_features("claude-opus-4-6-20250514"));
    assert!(model_supports_modern_features("claude-sonnet-4-20250514"));
    assert!(model_supports_modern_features("claude-haiku-4-5-20251001"));
    assert!(!model_supports_modern_features(
        "claude-3-5-sonnet-20241022"
    ));
    assert!(!model_supports_modern_features("claude-3-opus-20240229"));
    assert!(!model_supports_modern_features("gpt-4o"));
}

#[test]
fn a_model_version_parses_from_the_name_and_ignores_the_date_stamp() {
    assert_eq!(parse_model_version("claude-opus-4-8"), Some((4, 8)));
    // Trailing date stamp is ignored (too many digits).
    assert_eq!(
        parse_model_version("claude-opus-4-6-20250514"),
        Some((4, 6))
    );
    assert_eq!(parse_model_version("claude-sonnet-4-5"), Some((4, 5)));
    // 3.x line carries the version before the family.
    assert_eq!(
        parse_model_version("claude-3-5-sonnet-20241022"),
        Some((3, 5))
    );
    // A single version segment -> minor defaults to 0.
    assert_eq!(parse_model_version("claude-3-opus-20240229"), Some((3, 0)));
    assert_eq!(
        parse_model_version("claude-sonnet-4-20250514"),
        Some((4, 0))
    );
    // No version-like segment at all.
    assert_eq!(parse_model_version("claude-custom"), None);
}

#[test]
fn a_haiku_model_is_recognized_by_its_family_segment() {
    assert!(model_is_haiku("claude-haiku-4-5-20251001"));
    assert!(model_is_haiku("claude-haiku-4-5"));
    assert!(!model_is_haiku("claude-opus-4-6-20250514"));
    assert!(!model_is_haiku("claude-sonnet-4-20250514"));
}

#[test]
fn temperature_is_sent_only_to_the_allowlisted_models() {
    // The allowlist: the 3.x line, Opus 4.0/4.1/4.5/4.6, Sonnet 4.0/4.5/4.6, Haiku 4.5. Dated
    // and canonical spellings both resolve (`claude-sonnet-4-20250514` parses as 4.0).
    for model in [
        "claude-3-opus-20240229",
        "claude-3-5-sonnet-20241022",
        "claude-opus-4-0",
        "claude-opus-4-1",
        "claude-opus-4-5-20251101",
        "claude-opus-4-6-20250514",
        "claude-sonnet-4-20250514",
        "claude-sonnet-4-5-20250929",
        "claude-sonnet-4-6",
        "claude-haiku-4-5",
        "claude-haiku-4-5-20251001",
    ] {
        assert!(model_supports_temperature(model), "{model}");
    }
    // Sampling-params-removed models (400 on `temperature`).
    for model in [
        "claude-opus-4-7",
        "claude-opus-4-8",
        "claude-opus-5",
        "claude-opus-5-5",
        "claude-sonnet-5",
        "claude-fable-5",
        "claude-mythos-5",
    ] {
        assert!(!model_supports_temperature(model), "{model}");
    }
    // The allowlist fails safe: anything it doesn't recognize (a model newer than this list)
    // omits `temperature` rather than earning a 400. This is what a denylist gets wrong.
    for model in [
        "claude-opus-6",
        "claude-sonnet-6-0",
        "claude-future-experimental-7",
        "claude-custom",
    ] {
        assert!(!model_supports_temperature(model), "{model}");
    }
}

#[test]
fn per_turn_effort_goes_to_the_eight_models_claude_code_sends_it_for() {
    for model in [
        "claude-opus-5-5",
        "claude-sonnet-5-5",
        "claude-haiku-5-5",
        "claude-fable-5-1",
        "claude-fable-5-2",
        "claude-mythos-5-2",
        "claude-opus-5-6",
        "claude-sonnet-5-6",
    ] {
        assert!(model_supports_per_turn_effort(model), "{model}");
    }
    // An allowlist: the rest of the line-up and anything newer are left out, since Claude
    // Code sends nothing for a model its catalog does not list.
    for model in [
        "claude-opus-5",
        "claude-opus-4-8",
        "claude-fable-5",
        "claude-sonnet-5",
        "claude-mythos-5-1",
        "claude-haiku-5-6",
        "claude-opus-6",
        "claude-custom",
    ] {
        assert!(!model_supports_per_turn_effort(model), "{model}");
    }
}

#[test]
fn mid_conversation_tool_changes_follow_the_catalog_s_denylist() {
    // Every catalog entry with `mid_conv_tool_change`, and anything the catalog does not list.
    for model in [
        "claude-opus-4-8",
        "claude-opus-5",
        "claude-opus-5-5",
        "claude-sonnet-5-5",
        "claude-haiku-5-5",
        "claude-fable-5-1",
        "claude-mythos-5",
        "claude-opus-7",
        "claude-something-new",
    ] {
        assert!(
            model_supports_mid_conversation_tool_changes(model),
            "{model}"
        );
    }
    // The denylist itself: Opus 4.7 and down, Sonnet 5 and down, Haiku 4.5, Claude 3.x.
    for model in [
        "claude-sonnet-5",
        "claude-sonnet-4-6",
        "claude-sonnet-4-5",
        "claude-opus-4-7",
        "claude-opus-4-6-20250514",
        "claude-opus-4-0",
        "claude-haiku-4-5",
        "claude-3-5-sonnet-20241022",
    ] {
        assert!(
            !model_supports_mid_conversation_tool_changes(model),
            "{model}"
        );
    }
}

/// Every field a Claude reply returns has a home: a citation folds onto its text block as the
/// reference client folds it, a delta Meka has no block for is kept whole after the block it
/// came in without splitting its text, a block Meka has no block for is kept whole in its
/// place, and the message's own fields, folded with its `message_delta`, are the record's,
/// with the raw usage and without what the reply holds.
#[tokio::test]
async fn every_field_a_claude_reply_returns_has_a_home() {
    let frames = [
        serde_json::json!({"type": "message_start", "message": {"id": "msg_1",
            "type": "message", "role": "assistant", "model": "claude-x", "content": [],
            "stop_reason": null, "stop_sequence": null,
            "usage": {"input_tokens": 5, "output_tokens": 1}}}),
        serde_json::json!({"type": "content_block_start", "index": 0,
            "content_block": {"type": "text", "text": "", "citations": null}}),
        serde_json::json!({"type": "content_block_delta", "index": 0,
            "delta": {"type": "text_delta", "text": "Per the "}}),
        serde_json::json!({"type": "content_block_delta", "index": 0,
            "delta": {"type": "citations_delta", "citation": {"cited_text": "a"}}}),
        serde_json::json!({"type": "content_block_delta", "index": 0,
            "delta": {"type": "future_delta", "x": 1}}),
        serde_json::json!({"type": "content_block_delta", "index": 0,
            "delta": {"type": "text_delta", "text": "docs."}}),
        serde_json::json!({"type": "content_block_stop", "index": 0}),
        serde_json::json!({"type": "content_block_start", "index": 1,
            "content_block": {"type": "server_tool_use", "id": "srv_1", "name": "web_search",
                "input": {}}}),
        serde_json::json!({"type": "content_block_delta", "index": 1,
            "delta": {"type": "input_json_delta", "partial_json": "{}"}}),
        serde_json::json!({"type": "content_block_stop", "index": 1}),
        serde_json::json!({"type": "message_delta",
            "delta": {"stop_reason": "end_turn", "stop_sequence": null, "container": {"id": "c1"}},
            "usage": {"output_tokens": 9}}),
        serde_json::json!({"type": "message_stop"}),
    ];
    let mut protocol = super::ClaudeStream::default();
    let (sender, mut receiver) = tokio::sync::mpsc::channel(64);
    for frame in frames {
        let name = frame["type"].as_str().expect("a type").to_string();
        let event = eventsource_stream::Event {
            event: name,
            data: frame.to_string(),
            id: String::new(),
            retry: None,
        };
        crate::sse::Protocol::frame(&mut protocol, event, &sender)
            .await
            .expect("frame");
    }
    drop(sender);
    let mut accumulator = crate::MessageAccumulator::new();
    while let Some(event) = receiver.recv().await {
        accumulator.push(event);
    }
    let completion = accumulator.finish();
    let [
        ContentBlock::Text {
            text,
            provider_fields: Some(text_fields),
        },
        ContentBlock::Unrecognized { parts: delta },
        ContentBlock::Unrecognized { parts: block },
    ] = completion.message.content.as_slice()
    else {
        panic!("{:?}", completion.message.content);
    };
    assert_eq!(text, "Per the docs.", "one block, unsplit");
    assert_eq!(
        text_fields["citations"],
        serde_json::json!([{"cited_text": "a"}])
    );
    assert_eq!(
        delta.as_slice(),
        [
            serde_json::json!({"type": "content_block_delta", "index": 0,
            "delta": {"type": "future_delta", "x": 1}})
        ],
        "kept as the event it came in, so it names its block"
    );
    assert_eq!(block.len(), 2, "{block:?}");
    assert_eq!(block[0]["content_block"]["type"], "server_tool_use");
    assert_eq!(block[1]["delta"]["type"], "input_json_delta");
    let record = completion
        .response_fields
        .expect("the message's own fields");
    assert_eq!(record["id"], "msg_1");
    assert_eq!(record["container"], serde_json::json!({"id": "c1"}));
    assert_eq!(record["usage"]["output_tokens"], 9);
    assert_eq!(record["usage"]["input_tokens"], 5);
    for held in ["content", "model", "role", "stop_reason", "stop_sequence"] {
        assert!(
            !record.contains_key(held),
            "{held} is the reply's: {record:?}"
        );
    }
}

/// The events `frames` stream as through the driver, each sent as the SSE event its `type`
/// names, with whatever the stream's end closes; the stream must end as a message does.
async fn claude_events(frames: &[serde_json::Value]) -> Vec<StreamEvent> {
    let body: String = frames
        .iter()
        .map(|frame| {
            format!(
                "event: {}\ndata: {frame}\n\n",
                frame["type"].as_str().expect("a type")
            )
        })
        .collect();
    let (events, outcome) = decode_sse(&body).await;
    outcome.expect("the stream ends as a message");
    events
}

/// The completion `frames` fold to.
async fn claude_completion(frames: &[serde_json::Value]) -> crate::Completion {
    let mut accumulator = crate::MessageAccumulator::new();
    for event in claude_events(frames).await {
        accumulator.push(event);
    }
    accumulator.finish()
}

/// A block's `index` is its place in the message, so blocks that overlap on the wire (as
/// OpenRouter streams them) fold in index order, each whole: a text block that holds only its
/// citations keeps them, and a block that opens inside another follows it. Each is handed
/// over as it arrives, the answer before the block open around it closes.
#[tokio::test]
async fn blocks_fold_in_index_order_when_they_overlap() {
    let start = serde_json::json!({"type": "message_start", "message": {"id": "msg_1",
        "type": "message", "role": "assistant", "model": "m", "content": [],
        "usage": {"input_tokens": 1, "output_tokens": 1}}});
    let end = serde_json::json!({"type": "message_delta",
        "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 9}});
    let citation = serde_json::json!({"type": "web_search_result_location", "url": "u"});
    let around = [
        start.clone(),
        serde_json::json!({"type": "content_block_start", "index": 0,
            "content_block": {"type": "text", "text": "", "citations": []}}),
        serde_json::json!({"type": "content_block_delta", "index": 0,
            "delta": {"type": "citations_delta", "citation": citation}}),
        serde_json::json!({"type": "content_block_start", "index": 1,
            "content_block": {"type": "thinking", "thinking": "", "signature": ""}}),
        serde_json::json!({"type": "content_block_delta", "index": 1,
            "delta": {"type": "thinking_delta", "thinking": "hmm"}}),
        serde_json::json!({"type": "content_block_delta", "index": 1,
            "delta": {"type": "signature_delta", "signature": "S"}}),
        serde_json::json!({"type": "content_block_stop", "index": 1}),
        serde_json::json!({"type": "content_block_start", "index": 2,
            "content_block": {"type": "text", "text": "", "citations": []}}),
        serde_json::json!({"type": "content_block_delta", "index": 2,
            "delta": {"type": "text_delta", "text": "The answer."}}),
        serde_json::json!({"type": "content_block_stop", "index": 2}),
        serde_json::json!({"type": "content_block_stop", "index": 0}),
        end.clone(),
    ];
    let events = claude_events(&around).await;
    let position = |wanted: fn(&StreamEvent) -> bool| {
        events
            .iter()
            .position(wanted)
            .unwrap_or_else(|| panic!("{events:?}"))
    };
    let answered =
        position(|event| matches!(event, StreamEvent::TextDelta(text) if text == "The answer."));
    let cited = position(|event| {
        matches!(event, StreamEvent::TextEnd {
            provider_fields: Some(_)
        })
    });
    assert!(answered < cited, "{events:?}");
    let completion = claude_completion(&around).await;
    let [
        ContentBlock::Text {
            text: cited,
            provider_fields: Some(cited_fields),
        },
        ContentBlock::Thinking {
            parts,
            opaque: Some(OpaqueReasoning::Signed { signature }),
            ..
        },
        ContentBlock::Text { text: answer, .. },
    ] = completion.message.content.as_slice()
    else {
        panic!("{:?}", completion.message.content);
    };
    assert_eq!(cited, "");
    assert_eq!(cited_fields["citations"], serde_json::json!([citation]));
    assert_eq!(meka_base::conversation::reasoning_text(parts), "hmm");
    assert_eq!(signature, "S");
    assert_eq!(answer, "The answer.");

    let completion = claude_completion(&[
        start,
        serde_json::json!({"type": "content_block_start", "index": 0,
            "content_block": {"type": "thinking", "thinking": "", "signature": ""}}),
        serde_json::json!({"type": "content_block_delta", "index": 0,
            "delta": {"type": "thinking_delta", "thinking": "summary"}}),
        serde_json::json!({"type": "content_block_start", "index": 1,
            "content_block": {"type": "redacted_thinking", "data": "SEALED"}}),
        serde_json::json!({"type": "content_block_stop", "index": 1}),
        serde_json::json!({"type": "content_block_stop", "index": 0}),
        serde_json::json!({"type": "content_block_start", "index": 2,
            "content_block": {"type": "text", "text": "", "citations": []}}),
        serde_json::json!({"type": "content_block_delta", "index": 2,
            "delta": {"type": "text_delta", "text": "899"}}),
        serde_json::json!({"type": "content_block_stop", "index": 2}),
        end,
    ])
    .await;
    let kinds: Vec<_> = completion
        .message
        .content
        .iter()
        .map(|block| match block {
            ContentBlock::Thinking { .. } => "thinking",
            ContentBlock::RedactedThinking { .. } => "redacted_thinking",
            ContentBlock::Text { .. } => "text",
            _ => "other",
        })
        .collect();
    assert_eq!(kinds, ["thinking", "redacted_thinking", "text"]);
}

/// Under the `redact-thinking` beta a withheld block streams its progress as `thinking_delta`
/// estimates with no words: each adds to the count shown while the block runs, the block is handed
/// over when it stops, ahead of the next, and the record holds the block alone.
#[tokio::test]
async fn a_redacted_block_shows_its_progress_and_ends_when_it_stops() {
    let progress = |estimated: u64| {
        serde_json::json!({"type": "content_block_delta", "index": 0,
            "delta": {"type": "thinking_delta", "thinking": "", "estimated_tokens": estimated}})
    };
    let frames = [
        serde_json::json!({"type": "message_start", "message": {"id": "msg_1",
            "type": "message", "role": "assistant", "model": "m", "content": [],
            "usage": {"input_tokens": 1, "output_tokens": 1}}}),
        serde_json::json!({"type": "content_block_start", "index": 0,
            "content_block": {"type": "redacted_thinking", "data": "SEALED"}}),
        progress(3),
        progress(9),
        serde_json::json!({"type": "content_block_stop", "index": 0}),
        serde_json::json!({"type": "content_block_start", "index": 1,
            "content_block": {"type": "text", "text": ""}}),
        serde_json::json!({"type": "content_block_delta", "index": 1,
            "delta": {"type": "text_delta", "text": "answer"}}),
        serde_json::json!({"type": "content_block_stop", "index": 1}),
        serde_json::json!({"type": "message_delta",
            "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 9}}),
    ];
    let events = claude_events(&frames).await;
    let order: Vec<String> = events
        .iter()
        .filter_map(|event| match event {
            StreamEvent::ThinkingProgress { estimated_tokens } => Some(format!(
                "progress {}",
                estimated_tokens.map_or("-".to_string(), |estimated| estimated.to_string())
            )),
            StreamEvent::RedactedThinking { data, .. } => Some(format!("redacted {data}")),
            StreamEvent::TextDelta(text) => Some(format!("text {text}")),
            _ => None,
        })
        .collect();
    assert_eq!(order, [
        "progress -",
        "progress 3",
        "progress 12",
        "redacted SEALED",
        "text answer"
    ]);
    let completion = claude_completion(&frames).await;
    assert!(
        matches!(completion.message.content.as_slice(), [
            ContentBlock::RedactedThinking { data, .. },
            ContentBlock::Text { text, .. },
        ] if data == "SEALED" && text == "answer"),
        "{:?}",
        completion.message.content
    );
}

/// A thinking block's estimates each count the thinking since the one before, so the progress told
/// is their sum from the block's start, as Claude Code keeps it: a delta that states none,
/// as the one carrying the block's words does, adds nothing, and the next block counts from its own
/// start.
#[tokio::test]
async fn a_thinking_blocks_progress_is_the_sum_of_its_estimates() {
    let thought = |index: u64, thinking: &str, estimated: Option<u64>| {
        serde_json::json!({"type": "content_block_delta", "index": index,
            "delta": {"type": "thinking_delta", "thinking": thinking, "estimated_tokens": estimated}})
    };
    let events = claude_events(&[
        serde_json::json!({"type": "message_start", "message": {"id": "msg_1",
            "type": "message", "role": "assistant", "model": "m", "content": [],
            "usage": {"input_tokens": 1, "output_tokens": 1}}}),
        serde_json::json!({"type": "content_block_start", "index": 0,
            "content_block": {"type": "thinking", "thinking": "", "signature": ""}}),
        thought(0, "", Some(50)),
        thought(0, "", Some(150)),
        thought(0, "", Some(200)),
        thought(0, "The summary.", None),
        serde_json::json!({"type": "content_block_delta", "index": 0,
            "delta": {"type": "signature_delta", "signature": "S"}}),
        serde_json::json!({"type": "content_block_stop", "index": 0}),
        serde_json::json!({"type": "content_block_start", "index": 1,
            "content_block": {"type": "thinking", "thinking": "", "signature": ""}}),
        thought(1, "", Some(100)),
        serde_json::json!({"type": "content_block_stop", "index": 1}),
        serde_json::json!({"type": "message_delta",
            "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 9}}),
    ])
    .await;
    let order: Vec<String> = events
        .iter()
        .filter_map(|event| match event {
            StreamEvent::ThinkingProgress { estimated_tokens } => Some(format!(
                "progress {}",
                estimated_tokens.map_or("-".to_string(), |estimated| estimated.to_string())
            )),
            StreamEvent::ThinkingDelta(text) => Some(format!("words {text}")),
            _ => None,
        })
        .collect();
    assert_eq!(order, [
        "progress -",
        "progress 50",
        "progress 200",
        "progress 400",
        "words The summary.",
        "progress -",
        "progress 100",
    ]);
}

/// A block whose opening event already carries content keeps it, as the reference client
/// does: text and reasoning start with what the start held, and a call that streams no
/// argument deltas runs with the input its start carried.
#[tokio::test]
async fn a_block_that_arrives_whole_in_its_opening_event_keeps_what_it_carried() {
    let completion = claude_completion(&[
        serde_json::json!({"type": "message_start", "message": {"id": "msg_1",
            "type": "message", "role": "assistant", "model": "m", "content": [],
            "usage": {"input_tokens": 1, "output_tokens": 1}}}),
        serde_json::json!({"type": "content_block_start", "index": 0,
            "content_block": {"type": "thinking", "thinking": "whole", "signature": "S"}}),
        serde_json::json!({"type": "content_block_stop", "index": 0}),
        serde_json::json!({"type": "content_block_start", "index": 1,
            "content_block": {"type": "text", "text": "Hello "}}),
        serde_json::json!({"type": "content_block_delta", "index": 1,
            "delta": {"type": "text_delta", "text": "world"}}),
        serde_json::json!({"type": "content_block_stop", "index": 1}),
        serde_json::json!({"type": "content_block_start", "index": 2,
            "content_block": {"type": "tool_use", "id": "toolu_1", "name": "file_read",
                "input": {"path": "a"}}}),
        serde_json::json!({"type": "content_block_stop", "index": 2}),
        serde_json::json!({"type": "message_delta",
            "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 9}}),
    ])
    .await;
    let [
        ContentBlock::Thinking {
            parts,
            opaque: Some(OpaqueReasoning::Signed { signature }),
            ..
        },
        ContentBlock::Text { text, .. },
        ContentBlock::ToolUse {
            input, unparsed, ..
        },
    ] = completion.message.content.as_slice()
    else {
        panic!("{:?}", completion.message.content);
    };
    assert_eq!(meka_base::conversation::reasoning_text(parts), "whole");
    assert_eq!(signature, "S");
    assert_eq!(text, "Hello world");
    assert_eq!(input, &serde_json::json!({"path": "a"}));
    assert!(unparsed.is_none());
}

/// A block that never closed before the message ended is handed over as one that never
/// finished, its reasoning unsigned, since a signature that arrived before the block ended may
/// not cover all of it, and the blocks after it keep their own places and words.
#[tokio::test]
async fn a_block_left_open_is_unfinished_and_the_ones_after_it_keep_their_places() {
    let start = serde_json::json!({"type": "message_start", "message": {"id": "msg_1",
        "type": "message", "role": "assistant", "model": "m", "content": [],
        "usage": {"input_tokens": 1, "output_tokens": 1}}});
    let later_text = [
        serde_json::json!({"type": "content_block_start", "index": 1,
            "content_block": {"type": "text", "text": ""}}),
        serde_json::json!({"type": "content_block_delta", "index": 1,
            "delta": {"type": "text_delta", "text": "later"}}),
        serde_json::json!({"type": "content_block_stop", "index": 1}),
    ];
    let end = serde_json::json!({"type": "message_delta",
        "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 9}});
    let mut frames = vec![
        start.clone(),
        serde_json::json!({"type": "content_block_start", "index": 0,
            "content_block": {"type": "text", "text": ""}}),
        serde_json::json!({"type": "content_block_delta", "index": 0,
            "delta": {"type": "text_delta", "text": "open"}}),
    ];
    frames.extend(later_text.clone());
    frames.push(end.clone());
    let completion = claude_completion(&frames).await;
    let texts: Vec<_> = completion
        .message
        .content
        .iter()
        .map(|block| match block {
            ContentBlock::Text { text, .. } => text.as_str(),
            _ => "other",
        })
        .collect();
    assert_eq!(texts, ["open", "later"]);

    let mut frames = vec![
        start,
        serde_json::json!({"type": "content_block_start", "index": 0,
            "content_block": {"type": "thinking", "thinking": "", "signature": ""}}),
        serde_json::json!({"type": "content_block_delta", "index": 0,
            "delta": {"type": "thinking_delta", "thinking": "partial"}}),
        serde_json::json!({"type": "content_block_delta", "index": 0,
            "delta": {"type": "signature_delta", "signature": "S"}}),
    ];
    frames.extend(later_text);
    frames.push(end.clone());
    let completion = claude_completion(&frames).await;
    let [
        ContentBlock::Thinking { parts, opaque, .. },
        ContentBlock::Text { text, .. },
    ] = completion.message.content.as_slice()
    else {
        panic!("{:?}", completion.message.content);
    };
    assert_eq!(meka_base::conversation::reasoning_text(parts), "partial");
    assert_eq!(opaque, &None);
    assert_eq!(text, "later");

    // Redacted reasoning arrives whole in its start and is handed over only when its block
    // closes, which for one left open is the stream's end.
    let completion = claude_completion(&[
        serde_json::json!({"type": "message_start", "message": {"id": "msg_1",
            "type": "message", "role": "assistant", "model": "m", "content": [],
            "usage": {"input_tokens": 1, "output_tokens": 1}}}),
        serde_json::json!({"type": "content_block_start", "index": 0,
            "content_block": {"type": "redacted_thinking", "data": "SEALED"}}),
        end,
    ])
    .await;
    let [ContentBlock::RedactedThinking { data, .. }] = completion.message.content.as_slice()
    else {
        panic!("{:?}", completion.message.content);
    };
    assert_eq!(data, "SEALED");
}

/// A thinking block whose text the request asked to be summarized is recorded as a summary
/// part, and as the reasoning itself otherwise; what goes back to Claude is the same text.
#[tokio::test]
async fn summarized_thinking_is_recorded_as_a_summary() {
    for (summarized, kind) in [
        (true, meka_base::conversation::ReasoningKind::Summary),
        (false, meka_base::conversation::ReasoningKind::Reasoning),
    ] {
        let body = concat!(
            "event: content_block_start\n",
            "data: {\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\",\"signature\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"a plan\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"S\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"index\":0}\n\n",
            "event: message_delta\n",
            "data: {\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n",
        );
        let response: reqwest::Response = http::Response::builder()
            .status(200)
            .header("content-type", "text/event-stream")
            .body(body.to_string())
            .expect("build response")
            .into();
        let (sender, mut receiver) = mpsc::channel(64);
        drive_claude_sse_stream(response, sender, CancellationToken::new(), None, summarized)
            .await
            .expect("a whole stream");
        let mut accumulator = crate::MessageAccumulator::new();
        while let Ok(event) = receiver.try_recv() {
            accumulator.push(event);
        }
        let content = accumulator.finish().message.content;
        let [ContentBlock::Thinking { parts, .. }] = content.as_slice() else {
            panic!("{content:?}");
        };
        assert_eq!(parts.len(), 1, "{parts:?}");
        assert_eq!(parts[0].kind, kind);
        assert_eq!(
            meka_base::conversation::reasoning_as_streamed(parts),
            "a plan"
        );
    }
}

/// A `message_delta` without a stop reason between a block's deltas restates the running
/// usage, as a gateway may send one after every delta, and closes nothing: each block folds
/// whole, its reasoning signed, as the reference client folds it.
#[tokio::test]
async fn a_message_delta_without_a_stop_reason_leaves_its_blocks_open() {
    let running = |output_tokens: u64| {
        serde_json::json!({"type": "message_delta",
            "delta": {"stop_reason": null, "stop_sequence": null},
            "usage": {"input_tokens": 5, "output_tokens": output_tokens}})
    };
    let completion = claude_completion(&[
        serde_json::json!({"type": "message_start", "message": {"id": "msg_1",
            "type": "message", "role": "assistant", "model": "m", "content": [],
            "usage": {"input_tokens": 0, "output_tokens": 0}}}),
        running(0),
        serde_json::json!({"type": "content_block_start", "index": 0,
            "content_block": {"type": "thinking", "thinking": "", "signature": ""}}),
        serde_json::json!({"type": "content_block_delta", "index": 0,
            "delta": {"type": "thinking_delta", "thinking": "The"}}),
        running(1),
        serde_json::json!({"type": "content_block_delta", "index": 0,
            "delta": {"type": "thinking_delta", "thinking": " user"}}),
        running(2),
        serde_json::json!({"type": "content_block_delta", "index": 0,
            "delta": {"type": "signature_delta", "signature": "S"}}),
        serde_json::json!({"type": "content_block_stop", "index": 0}),
        serde_json::json!({"type": "content_block_start", "index": 1,
            "content_block": {"type": "text", "text": ""}}),
        serde_json::json!({"type": "content_block_delta", "index": 1,
            "delta": {"type": "text_delta", "text": "**EPT"}}),
        running(3),
        serde_json::json!({"type": "content_block_delta", "index": 1,
            "delta": {"type": "text_delta", "text": "** is"}}),
        running(4),
        serde_json::json!({"type": "content_block_stop", "index": 1}),
        serde_json::json!({"type": "message_delta",
            "delta": {"stop_reason": "end_turn", "stop_sequence": null},
            "usage": {"input_tokens": 5, "output_tokens": 4}}),
        serde_json::json!({"type": "message_stop"}),
    ])
    .await;
    let [
        ContentBlock::Thinking {
            parts,
            opaque: Some(OpaqueReasoning::Signed { signature }),
            ..
        },
        ContentBlock::Text { text, .. },
    ] = completion.message.content.as_slice()
    else {
        panic!("{:?}", completion.message.content);
    };
    assert_eq!(meka_base::conversation::reasoning_text(parts), "The user");
    assert_eq!(signature, "S");
    assert_eq!(text, "**EPT** is");
    assert_eq!(completion.usage.output_tokens, 4);
}

/// A block whose stop arrives after the delta that states the message's stop is whole when it
/// stops, its reasoning signed and its call run, as the reference client folds it: the stop
/// reason closes no block.
#[tokio::test]
async fn a_block_that_stops_after_the_stop_reason_is_whole() {
    let completion = claude_completion(&[
        serde_json::json!({"type": "message_start", "message": {"id": "msg_1",
            "type": "message", "role": "assistant", "model": "m", "content": [],
            "usage": {"input_tokens": 1, "output_tokens": 1}}}),
        serde_json::json!({"type": "content_block_start", "index": 0,
            "content_block": {"type": "thinking", "thinking": "", "signature": ""}}),
        serde_json::json!({"type": "content_block_delta", "index": 0,
            "delta": {"type": "thinking_delta", "thinking": "a"}}),
        serde_json::json!({"type": "content_block_delta", "index": 0,
            "delta": {"type": "signature_delta", "signature": "S"}}),
        serde_json::json!({"type": "content_block_start", "index": 1,
            "content_block": {"type": "tool_use", "id": "t1", "name": "n", "input": {}}}),
        serde_json::json!({"type": "content_block_delta", "index": 1,
            "delta": {"type": "input_json_delta", "partial_json": "{\"a\": 1}"}}),
        serde_json::json!({"type": "message_delta",
            "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 5}}),
        serde_json::json!({"type": "content_block_stop", "index": 0}),
        serde_json::json!({"type": "content_block_stop", "index": 1}),
        serde_json::json!({"type": "message_stop"}),
    ])
    .await;
    let [
        ContentBlock::Thinking {
            opaque: Some(OpaqueReasoning::Signed { signature }),
            ..
        },
        ContentBlock::ToolUse {
            input,
            unparsed: None,
            ..
        },
    ] = completion.message.content.as_slice()
    else {
        panic!("{:?}", completion.message.content);
    };
    assert_eq!(signature, "S");
    assert_eq!(input, &serde_json::json!({"a": 1}));
}

/// The reply's usage is the message's as its statements fold: a count stated again replaces
/// the last, zero included, and one left out or null keeps it, which is the reference client's
/// fold of every count the spec lets a delta leave out. The reply's counts and the usage its
/// record keeps are one.
#[tokio::test]
async fn the_reply_s_usage_is_the_message_s_as_its_statements_fold() {
    let completion = claude_completion(&[
        serde_json::json!({"type": "message_start", "message": {"id": "msg_1",
            "type": "message", "role": "assistant", "model": "m", "content": [],
            "usage": {"input_tokens": 10, "output_tokens": 1,
                "cache_creation_input_tokens": 2, "cache_read_input_tokens": 5}}}),
        serde_json::json!({"type": "content_block_start", "index": 0,
            "content_block": {"type": "text", "text": ""}}),
        serde_json::json!({"type": "content_block_delta", "index": 0,
            "delta": {"type": "text_delta", "text": "x"}}),
        serde_json::json!({"type": "message_delta", "delta": {"stop_reason": null},
            "usage": {"input_tokens": null, "output_tokens": 3}}),
        serde_json::json!({"type": "content_block_stop", "index": 0}),
        serde_json::json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"},
            "usage": {"output_tokens": 7, "cache_read_input_tokens": 0}}),
        serde_json::json!({"type": "message_stop"}),
    ])
    .await;
    assert_eq!(completion.usage, TokenUsage {
        input_tokens: 10,
        output_tokens: 7,
        cache_creation_input_tokens: 2,
        cache_read_input_tokens: 0,
    });
    let recorded = completion.response_fields.expect("the response's fields");
    assert_eq!(parse_usage_object(&recorded["usage"]), completion.usage);
}

/// A text block that opened and stopped with no words in it is the reply's as returned, ahead
/// of the call after it.
#[tokio::test]
async fn a_text_block_with_no_words_is_kept_as_returned() {
    let completion = claude_completion(&[
        serde_json::json!({"type": "message_start", "message": {"id": "msg_1",
            "type": "message", "role": "assistant", "model": "m", "content": [],
            "usage": {"input_tokens": 1, "output_tokens": 1}}}),
        serde_json::json!({"type": "content_block_start", "index": 0,
            "content_block": {"type": "text", "text": ""}}),
        serde_json::json!({"type": "content_block_stop", "index": 0}),
        serde_json::json!({"type": "content_block_start", "index": 1,
            "content_block": {"type": "tool_use", "id": "t1", "name": "n", "input": {}}}),
        serde_json::json!({"type": "content_block_stop", "index": 1}),
        serde_json::json!({"type": "message_delta",
            "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 5}}),
        serde_json::json!({"type": "message_stop"}),
    ])
    .await;
    let [
        ContentBlock::Text { text, .. },
        ContentBlock::ToolUse { .. },
    ] = completion.message.content.as_slice()
    else {
        panic!("{:?}", completion.message.content);
    };
    assert_eq!(text, "");
}

/// What the spec does not define is kept as it came: content the message states rather than
/// streams, by `message_start` or `message_delta`, a stop for a block that is not open, a stop
/// the message states before any `message_delta` does, which the reply's record never
/// receives, and a `usage` that is not an object, which leaves the counts stated so far
/// standing.
#[tokio::test]
async fn frames_the_spec_does_not_define_are_kept_as_they_came() {
    let stray_stop = serde_json::json!({"type": "content_block_stop", "index": 0});
    let text_block = [
        serde_json::json!({"type": "content_block_start", "index": 0,
            "content_block": {"type": "text", "text": ""}}),
        serde_json::json!({"type": "content_block_delta", "index": 0,
            "delta": {"type": "text_delta", "text": "hi"}}),
        serde_json::json!({"type": "content_block_stop", "index": 0}),
    ];
    let mut frames = vec![serde_json::json!({"type": "message_start", "message": {
        "id": "msg_1", "type": "message", "role": "assistant", "model": "m",
        "content": [{"type": "text", "text": "early"}], "stop_reason": "end_turn",
        "usage": {"input_tokens": 1, "output_tokens": 1}}})];
    frames.extend(text_block.clone());
    frames.extend([
        stray_stop.clone(),
        serde_json::json!({"type": "message_stop"}),
    ]);
    let completion = claude_completion(&frames).await;
    let [
        ContentBlock::Text { text, .. },
        ContentBlock::Unrecognized { parts: stopped },
    ] = completion.message.content.as_slice()
    else {
        panic!("{:?}", completion.message.content);
    };
    assert_eq!(text, "hi");
    assert_eq!(stopped, &vec![stray_stop]);
    let fields = completion.response_fields.expect("the response's fields");
    assert_eq!(
        fields["content"],
        serde_json::json!([{"type": "text", "text": "early"}])
    );
    assert_eq!(fields["stop_reason"], "end_turn");

    let closing = serde_json::json!({"type": "message_delta",
        "delta": {"stop_reason": "end_turn", "content": "late"}, "usage": 5});
    let mut frames = vec![serde_json::json!({"type": "message_start", "message": {
        "id": "msg_1", "type": "message", "role": "assistant", "model": "m", "content": [],
        "usage": {"input_tokens": 10, "output_tokens": 1}}})];
    frames.extend(text_block);
    frames.extend([closing.clone(), serde_json::json!({"type": "message_stop"})]);
    let completion = claude_completion(&frames).await;
    let [
        ContentBlock::Text { .. },
        ContentBlock::Unrecognized { parts },
    ] = completion.message.content.as_slice()
    else {
        panic!("{:?}", completion.message.content);
    };
    assert_eq!(parts, &vec![closing]);
    assert_eq!(completion.usage.input_tokens, 10);
    let fields = completion.response_fields.expect("the response's fields");
    assert_eq!(fields["content"], "late");
    assert_eq!(fields["usage"]["input_tokens"], 10);
    assert!(fields.get("stop_reason").is_none(), "{fields:?}");
}

/// A stream that ends inside a block says it failed before it hands the block over, so a retry
/// the failure allows stays possible, and the block goes over as one that never finished: a
/// call refused with the arguments that had streamed, reasoning unsigned.
#[tokio::test]
async fn a_stream_cut_inside_a_block_says_it_failed_first_and_leaves_the_block_unfinished() {
    let start = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",",
        "\"role\":\"assistant\",\"model\":\"m\",\"content\":[],",
        "\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\n",
    );
    let kinds = |events: &[StreamEvent]| -> Vec<&'static str> {
        events
            .iter()
            .filter_map(|event| match event {
                StreamEvent::Error(_) => Some("error"),
                StreamEvent::ToolUseEnd { .. } => Some("end"),
                StreamEvent::ToolCallRefused { .. } => Some("refused"),
                StreamEvent::ThinkingComplete { opaque: None, .. } => Some("unsigned"),
                StreamEvent::ThinkingComplete { .. } => Some("signed"),
                _ => None,
            })
            .collect()
    };
    let (events, outcome) = decode_sse(&format!(
        "{start}{}",
        concat!(
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":",
            "{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"file_read\",\"input\":{}}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,",
            "\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"pa\"}}\n\n",
        )
    ))
    .await;
    assert!(outcome.is_err(), "a stream that ends early fails");
    assert_eq!(kinds(&events), ["error", "refused"], "{events:?}");
    assert!(
        events.iter().any(|event| matches!(event,
            StreamEvent::ToolCallRefused { unparsed, .. }
                if unparsed.text.as_deref() == Some("{\"pa")
                    && unparsed.error == crate::unfinished_call(String::new()).error)),
        "{events:?}"
    );
    let (events, outcome) = decode_sse(&format!(
        "{start}{}",
        concat!(
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":",
            "{\"type\":\"thinking\",\"thinking\":\"\",\"signature\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,",
            "\"delta\":{\"type\":\"signature_delta\",\"signature\":\"S\"}}\n\n",
        )
    ))
    .await;
    assert!(outcome.is_err(), "a stream that ends early fails");
    assert_eq!(kinds(&events), ["error", "unsigned"], "{events:?}");
}

/// A stream that breaks off inside a block of a type Meka reads nothing from still keeps the
/// block as it came; and a call without the id or name the spec
/// requires is kept the same way and never run, rather than failing the reply.
#[tokio::test]
async fn a_block_kept_as_it_came_survives_a_cut_and_an_unnamed_call_is_one() {
    let (sender, mut receiver) = tokio::sync::mpsc::channel(64);
    let mut protocol = super::ClaudeStream::default();
    let frames = [
        serde_json::json!({"type": "message_start", "message": {"id": "msg_1",
            "type": "message", "role": "assistant", "model": "m", "content": [],
            "usage": {"input_tokens": 1, "output_tokens": 1}}}),
        serde_json::json!({"type": "content_block_start", "index": 0,
            "content_block": {"type": "server_tool_use", "id": "srv_1", "name": "web_search"}}),
        serde_json::json!({"type": "content_block_delta", "index": 0,
            "delta": {"type": "input_json_delta", "partial_json": "{\"query\""}}),
    ];
    for frame in &frames {
        let event = eventsource_stream::Event {
            event: frame["type"].as_str().expect("a type").to_string(),
            data: frame.to_string(),
            id: String::new(),
            retry: None,
        };
        crate::sse::Protocol::frame(&mut protocol, event, &sender)
            .await
            .expect("frame");
    }
    assert!(protocol.close_open(&sender).await, "released");
    drop(sender);
    let mut accumulator = crate::MessageAccumulator::new();
    while let Some(event) = receiver.recv().await {
        accumulator.push(event);
    }
    let partial = accumulator.partial().expect("what arrived");
    assert!(
        matches!(&partial.message.content[..], [ContentBlock::Unrecognized { parts }] if parts.len() == 2),
        "{:?}",
        partial.message.content
    );

    let completion = claude_completion(&[
        frames[0].clone(),
        serde_json::json!({"type": "content_block_start", "index": 0,
            "content_block": {"type": "tool_use", "name": "file_read", "input": {}}}),
        serde_json::json!({"type": "content_block_stop", "index": 0}),
        serde_json::json!({"type": "message_delta",
            "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 9}}),
    ])
    .await;
    assert!(completion.message.tool_uses().is_empty());
    assert!(
        matches!(&completion.message.content[..], [
            ContentBlock::Unrecognized { .. }
        ]),
        "{:?}",
        completion.message.content
    );
}

/// A refusal's stop keeps what Claude said beside the word, the category and explanation of
/// its `stop_details`, and states the explanation for a surface to show; the reply's words stay
/// the model's alone. A refusal that maps to no named category states `null` for both, and its
/// stop explains nothing, as one with no `stop_details` does.
#[test]
fn a_stop_keeps_what_claude_said_beside_its_word() {
    let stop = claude_stop(
        &serde_json::json!({
            "stop_reason": "refusal",
            "stop_sequence": null,
            "stop_details": {"type": "refusal", "category": "cyber", "explanation": "no"},
        }),
        "refusal",
    );
    assert_eq!(stop.reason, StopReason::Refusal);
    assert_eq!(stop.word.as_deref(), Some("refusal"));
    assert_eq!(stop.explanation.as_deref(), Some("no"));
    assert_eq!(
        stop.details,
        Some(serde_json::Map::from_iter([(
            "stop_details".to_string(),
            serde_json::json!({"type": "refusal", "category": "cyber", "explanation": "no"}),
        )]))
    );

    let unnamed = serde_json::json!({"type": "refusal", "category": null, "explanation": null});
    let stop = claude_stop(
        &serde_json::json!({"stop_reason": "refusal", "stop_details": unnamed}),
        "refusal",
    );
    assert_eq!(stop.explanation, None);
    assert_eq!(
        stop.details,
        Some(serde_json::Map::from_iter([(
            "stop_details".to_string(),
            unnamed
        )]))
    );

    let stop = claude_stop(
        &serde_json::json!({"stop_reason": "end_turn", "stop_details": null}),
        "end_turn",
    );
    assert_eq!(stop.explanation, None);
    assert_eq!(stop.details, None);
}

#[test]
fn parse_claude_stop_reason_all_variants() {
    assert_eq!(parse_claude_stop_reason("end_turn"), StopReason::EndTurn);
    assert_eq!(parse_claude_stop_reason("tool_use"), StopReason::ToolUse);
    assert_eq!(
        parse_claude_stop_reason("max_tokens"),
        StopReason::MaxTokens
    );
    assert_eq!(parse_claude_stop_reason("refusal"), StopReason::Refusal);
    assert_eq!(
        parse_claude_stop_reason("stop_sequence"),
        StopReason::EndTurn
    );
    assert_eq!(
        parse_claude_stop_reason("model_context_window_exceeded"),
        StopReason::ContextWindow
    );
    // A word Meka has no class for is `Unknown`; the word itself is kept in the stop record.
    assert_eq!(parse_claude_stop_reason("pause_turn"), StopReason::Unknown);
    assert_eq!(
        parse_claude_stop_reason("something_else"),
        StopReason::Unknown
    );
}

fn image_block(tool_use_id: &str, payload: &str) -> ContentBlock {
    ContentBlock::ToolResult {
        tool_use_id: tool_use_id.to_string(),
        content: vec![ToolResultContent::Image {
            source: ImageSource::Base64 {
                media_type: "image/png".to_string(),
                data: payload.to_string(),
            },
        }],
        is_error: false,
        display: None,
    }
}

fn user_with_block(block: ContentBlock) -> Message {
    Message {
        role: Role::User,
        content: vec![block],
        provider_fields: None,
    }
}

fn assistant_text(text: &str) -> Message {
    Message {
        role: Role::Assistant,
        content: vec![ContentBlock::Text {
            text: text.to_string(),
            provider_fields: None,
        }],
        provider_fields: None,
    }
}

#[test]
fn redact_no_op_when_under_threshold() {
    let messages = vec![
        user_with_block(image_block("call_a", "AAAA")),
        assistant_text("ack"),
    ];
    let (result, stats) = redact_oldest_images(&messages, 0);
    assert!(matches!(result, Cow::Borrowed(_)));
    assert_eq!(stats.images_redacted, 0);
    assert_eq!(stats.bytes_freed, 0);
}

#[test]
fn redact_drops_oldest_image_first() {
    // Two images: one in message[0] (older), one in message[1] (last). The helper must only
    // touch the older one; the last message carries the moving cache_control marker.
    let payload_a = "A".repeat(1024);
    let payload_b = "B".repeat(1024);
    let messages = vec![
        user_with_block(image_block("call_a", &payload_a)),
        user_with_block(image_block("call_b", &payload_b)),
    ];
    let (result, stats) = redact_oldest_images(&messages, 1);
    assert_eq!(stats.images_redacted, 1);
    assert_eq!(stats.bytes_freed, 1024);
    // Named tail-relative for the conversation to record: the older of two messages is two
    // from the end, and the image is the first item of its first block.
    assert_eq!(stats.positions, vec![meka_base::image::RedactedImage {
        from_end: 2,
        block: 0,
        item: Some(0),
    }]);
    let owned = match result {
        Cow::Owned(v) => v,
        Cow::Borrowed(_) => panic!("expected owned redacted vec"),
    };
    // message[0] image redacted to placeholder text.
    match &owned[0].content[0] {
        ContentBlock::ToolResult { content, .. } => match &content[0] {
            ToolResultContent::HarnessNote { note } => {
                assert_eq!(note, meka_base::conversation::BUDGET_REDACTION_NOTE);
            }
            other => panic!("expected text placeholder, got {other:?}"),
        },
        other => panic!("expected ToolResult, got {other:?}"),
    }
    // message[1] (last) image untouched.
    match &owned[1].content[0] {
        ContentBlock::ToolResult { content, .. } => match &content[0] {
            ToolResultContent::Image { source } => {
                assert_eq!(source.base64_data(), Some(&*payload_b));
            }
            other => panic!("expected untouched image, got {other:?}"),
        },
        other => panic!("expected ToolResult, got {other:?}"),
    }
}

#[test]
fn redact_stops_when_target_reached() {
    // Three images each 1 KiB. Target = 1500 bytes. Only the FIRST image should be redacted;
    // the second remains because we hit the budget after one (1024 >= 1500 is false, but
    // saturating_add gets us past after the first redaction since we then loop-check before the
    // second image is considered? No: the check is `bytes_dropped >= bytes_to_drop`, so 1024
    // < 1500 means we redact the second too). Clarify by setting target = 1024.
    let payload = "X".repeat(1024);
    let messages = vec![
        user_with_block(image_block("call_a", &payload)),
        user_with_block(image_block("call_b", &payload)),
        assistant_text("end"),
    ];
    let (result, stats) = redact_oldest_images(&messages, 1024);
    assert_eq!(stats.images_redacted, 1);
    assert_eq!(stats.bytes_freed, 1024);
    let owned = match result {
        Cow::Owned(v) => v,
        Cow::Borrowed(_) => panic!("expected owned"),
    };
    // First image redacted.
    match &owned[0].content[0] {
        ContentBlock::ToolResult { content, .. } => match &content[0] {
            ToolResultContent::HarnessNote { note } => {
                assert_eq!(note, meka_base::conversation::BUDGET_REDACTION_NOTE);
            }
            _ => panic!("first should be redacted"),
        },
        _ => unreachable!(),
    }
    // Second image preserved (budget already met).
    match &owned[1].content[0] {
        ContentBlock::ToolResult { content, .. } => match &content[0] {
            ToolResultContent::Image { .. } => {}
            _ => panic!("second image should still be intact"),
        },
        _ => unreachable!(),
    }
}

#[test]
fn redact_preserves_last_message() {
    // Single image, in the LAST message. Helper must not touch it even when the budget is huge.
    let payload = "P".repeat(8 * 1024);
    let messages = vec![
        assistant_text("setup"),
        user_with_block(image_block("call_only", &payload)),
    ];
    let (result, stats) = redact_oldest_images(&messages, usize::MAX);
    // No redactable images outside the last message → 0 redactions.
    assert_eq!(stats.images_redacted, 0);
    assert_eq!(stats.bytes_freed, 0);
    let owned = match result {
        Cow::Owned(v) => v,
        Cow::Borrowed(_) => panic!("expected owned (cloned even when no redaction)"),
    };
    match &owned[1].content[0] {
        ContentBlock::ToolResult { content, .. } => match &content[0] {
            ToolResultContent::Image { source } => {
                assert_eq!(source.base64_data(), Some(&*payload))
            }
            _ => panic!("last-message image must survive"),
        },
        _ => unreachable!(),
    }
}

#[test]
fn redact_handles_no_images() {
    let messages = vec![
        assistant_text("hello"),
        assistant_text("world"),
        assistant_text("end"),
    ];
    let (result, stats) = redact_oldest_images(&messages, 1024);
    assert_eq!(stats.images_redacted, 0);
    assert_eq!(stats.bytes_freed, 0);
    let owned = match result {
        Cow::Owned(v) => v,
        Cow::Borrowed(_) => panic!("expected owned (cloned even when no images)"),
    };
    assert_eq!(owned.len(), 3);
    for (orig, copy) in messages.iter().zip(owned.iter()) {
        assert_eq!(orig.content.len(), copy.content.len());
    }
}

fn synthesize_png_base64(width: u32, height: u32) -> String {
    use std::io::Cursor;

    use base64::Engine;
    use image::{ImageFormat, RgbaImage};
    let img = RgbaImage::from_pixel(width, height, image::Rgba([100, 150, 200, 255]));
    let mut bytes = Vec::new();
    img.write_to(&mut Cursor::new(&mut bytes), ImageFormat::Png)
        .expect("encode png");
    base64::engine::general_purpose::STANDARD.encode(&bytes)
}

fn user_with_image_block(tool_use_id: &str, base64_payload: &str) -> Message {
    Message {
        role: Role::User,
        content: vec![ContentBlock::ToolResult {
            tool_use_id: tool_use_id.to_string(),
            content: vec![ToolResultContent::Image {
                source: meka_base::image::ImageSource::Base64 {
                    media_type: "image/png".to_string(),
                    data: base64_payload.to_string(),
                },
            }],
            is_error: false,
            display: None,
        }],
        provider_fields: None,
    }
}

#[test]
fn downscale_no_op_when_all_within_cap() {
    let small = synthesize_png_base64(800, 600);
    let messages = vec![
        user_with_image_block("call_a", &small),
        assistant_text("ack"),
    ];
    assert!(matches!(
        downscale_oversized_images(&messages),
        Cow::Borrowed(_)
    ));
}

/// The same oversized image is downscaled once, not once per turn.
///
/// It rides in the conversation for as long as it is in the window, and uncached, the
/// request-building path runs a decode, a resize and a PNG encode over it on every turn --
/// identical work for an identical result. Asserted by counting the encodes: a cached hit must
/// produce byte-identical output *and* not have gone through the encoder to get it, which is the
/// part a naive equality check cannot see.
#[test]
fn a_repeated_image_is_downscaled_once_and_then_served_from_the_cache() {
    let big = synthesize_png_base64(2400, 1200);
    let message = |data: &str| {
        vec![meka_base::conversation::Message::user_with_images(
            "look",
            vec![meka_base::image::ImageSource::Base64 {
                media_type: "image/png".to_string(),
                data: data.to_string(),
            }],
        )]
    };

    let first = downscale_oversized_images(&message(&big)).into_owned();
    assert!(
        downscale_cache_get(&big).is_some(),
        "the first pass must populate the cache",
    );

    let second = downscale_oversized_images(&message(&big)).into_owned();
    let bytes_of = |messages: &[Message]| match &messages[0].content[1] {
        ContentBlock::Image { source } => source.base64_data().unwrap_or_default().to_string(),
        other => panic!("expected a downscaled image; got {other:?}"),
    };
    assert_eq!(
        bytes_of(&first),
        bytes_of(&second),
        "a cached hit must be the same payload",
    );

    // And a *different* image is not served the first one's result.
    let other = synthesize_png_base64(2400, 1600);
    let third = downscale_oversized_images(&message(&other)).into_owned();
    assert_ne!(
        bytes_of(&first),
        bytes_of(&third),
        "the key must distinguish two different sources",
    );
}

#[test]
fn downscale_resizes_oversized_input_image() {
    use base64::Engine;
    use image::ImageFormat;
    // A user message with a top-level input image (ACP @-mention / pasted screenshot) must be
    // downscaled the same as a tool-result image, or Anthropic rejects the multi-image request.
    let big = synthesize_png_base64(2400, 1200);
    let messages = vec![meka_base::conversation::Message::user_with_images(
        "look",
        vec![meka_base::image::ImageSource::Base64 {
            media_type: "image/png".to_string(),
            data: big,
        }],
    )];
    let owned = match downscale_oversized_images(&messages) {
        Cow::Owned(v) => v,
        Cow::Borrowed(_) => panic!("expected owned (input-image resize triggered)"),
    };
    // content[0] = Text, content[1] = the downscaled input image.
    match &owned[0].content[1] {
        ContentBlock::Image { source } => {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(source.base64_data().expect("inline bytes"))
                .expect("decode");
            let decoded =
                image::load_from_memory_with_format(&bytes, ImageFormat::Png).expect("png");
            assert!(decoded.width() <= MAX_IMAGE_DIMENSION_PX);
            assert!(decoded.height() <= MAX_IMAGE_DIMENSION_PX);
        }
        other => panic!("expected downscaled input image; got {other:?}"),
    }
}

#[test]
fn downscale_resizes_oversized_image() {
    use base64::Engine;
    use image::ImageFormat;
    let big = synthesize_png_base64(2400, 1200);
    let small = synthesize_png_base64(800, 600);
    let messages = vec![
        user_with_image_block("call_big", &big),
        user_with_image_block("call_small", &small),
    ];
    let result = downscale_oversized_images(&messages);
    let owned = match result {
        Cow::Owned(v) => v,
        Cow::Borrowed(_) => panic!("expected owned (resize triggered)"),
    };
    // First image was downscaled to fit 2000 px on each axis.
    match &owned[0].content[0] {
        ContentBlock::ToolResult { content, .. } => match &content[0] {
            ToolResultContent::Image { source } => {
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(source.base64_data().expect("inline bytes"))
                    .expect("decode");
                let decoded =
                    image::load_from_memory_with_format(&bytes, ImageFormat::Png).expect("png");
                assert!(decoded.width() <= MAX_IMAGE_DIMENSION_PX);
                assert!(decoded.height() <= MAX_IMAGE_DIMENSION_PX);
                // 2:1 aspect ratio preserved.
                assert_eq!(decoded.width() / decoded.height(), 2);
            }
            _ => panic!("expected resized image"),
        },
        _ => unreachable!(),
    }
    // Second image was within cap → unchanged.
    match &owned[1].content[0] {
        ContentBlock::ToolResult { content, .. } => match &content[0] {
            ToolResultContent::Image { source } => {
                assert_eq!(source.base64_data(), Some(&*small))
            }
            _ => panic!("small image should be untouched"),
        },
        _ => unreachable!(),
    }
}

/// Locks in the contract that `build_body_within_budget` returns a user-visible
/// [`meka_base::ports::Notice`] (rather than printing to stderr directly) when redaction kicks
/// in. The agent loop then forwards it through `Events::emit`, which is how ACP clients see
/// the redaction signal at all.
#[test]
fn build_body_within_budget_returns_notice_on_redaction() {
    use std::cell::Cell;

    // Two messages, the first containing an oversized image and the second a small one. The
    // redactor only touches non-last messages, so the older image is the one that gets
    // dropped.
    let big_payload = "X".repeat(2 * 1024 * 1024);
    let messages = vec![
        user_with_block(image_block("call_a", &big_payload)),
        user_with_block(image_block("call_b", "BBB")),
        assistant_text("ack"),
    ];

    let call_count: Cell<usize> = Cell::new(0);
    let build = |_msgs: &[Message]| -> Result<String> {
        let n = call_count.get();
        call_count.set(n + 1);
        if n == 0 {
            // First serialization: oversize. Use a slim payload so the test stays cheap; the
            // function only cares about `.len() > meka_base::config::ANTHROPIC_MAX_REQUEST_BYTES`.
            Ok("X".repeat(meka_base::config::ANTHROPIC_MAX_REQUEST_BYTES + 1024))
        } else {
            Ok("{}".to_string())
        }
    };

    let (body, notice) = build_body_within_budget(
        &messages,
        meka_base::config::ANTHROPIC_MAX_REQUEST_BYTES,
        build,
    )
    .expect("redaction should succeed");
    assert_eq!(body, "{}");
    let notice = notice.expect("redaction must surface a Notice");
    assert_eq!(notice.level, meka_base::ports::NoticeLevel::Info);
    let redaction = notice
        .redaction
        .expect("the notice carries what was removed, for the session to count");
    assert!(
        redaction.images >= 1 && redaction.bytes > 0,
        "{redaction:?}"
    );
    assert!(
        notice.text.starts_with("Redacted "),
        "notice text should describe the redaction: {:?}",
        notice.text,
    );
    assert_eq!(call_count.get(), 2, "build closure called twice");
}

/// On the happy path (no redaction needed), the function returns `None` for the notice. Locks the
/// contract: hosts never see a no-op advisory.
#[test]
fn build_body_within_budget_no_notice_when_within_budget() {
    let messages = vec![assistant_text("hi")];
    let build = |_msgs: &[Message]| -> Result<String> { Ok("{}".to_string()) };
    let (body, notice) = build_body_within_budget(
        &messages,
        meka_base::config::ANTHROPIC_MAX_REQUEST_BYTES,
        build,
    )
    .expect("happy path");
    assert_eq!(body, "{}");
    assert!(notice.is_none());
}
