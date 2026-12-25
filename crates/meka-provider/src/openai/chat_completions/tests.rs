use meka_base::conversation::ToolResultContent;

use super::*;

/// A reply is recorded as the wire returned it: a refusal is the model's words in a block of
/// its own that classes the stop, a call's and a message's fields beyond those Meka reads are
/// kept with them and not sent back, a `content` the spec does not define is kept verbatim and
/// never sent, and a null `reasoning_content` does not hide the `reasoning` beside it.
#[test]
fn a_whole_reply_is_recorded_as_returned_and_sends_back_only_what_its_wire_defines() {
    let provider = provider_for_test();
    let response = serde_json::json!({
        "model": "gpt-test",
        "choices": [{
            "index": 0,
            "finish_reason": "stop",
            "message": {
                "role": "assistant",
                "content": "Some words.",
                "refusal": "I cannot help with that.",
                "reasoning_content": null,
                "reasoning": "thought it over",
                "reasoning_details": [{"type": "reasoning.text", "text": "thought it over"}],
                "tool_calls": [{
                    "id": "call_1",
                    "type": "function",
                    "function": {"name": "file_read", "arguments": "{}"},
                    "extra_content": {"google": {"thought_signature": "SIG"}},
                }],
            },
        }],
    });
    let (message, stop, _) = provider
        .parse_non_streaming_response(&response)
        .expect("parses");
    assert_eq!(stop.reason, StopReason::Refusal, "{stop:?}");
    assert_eq!(stop.word.as_deref(), Some("stop"));
    assert!(
        matches!(&message.content[0], ContentBlock::Thinking { parts, .. }
            if meka_base::conversation::reasoning_text(parts) == "thought it over"),
        "{:?}",
        message.content
    );
    let fields = message
        .provider_fields
        .as_ref()
        .expect("the message's own fields");
    assert!(fields.contains_key("reasoning_details"), "{fields:?}");
    assert!(
        !fields.contains_key("reasoning"),
        "the reasoning Meka read is the block's: {fields:?}"
    );
    assert!(matches!(&message.content[1], ContentBlock::Text {
        provider_fields: None,
        ..
    }));
    assert!(
        matches!(&message.content[2], ContentBlock::Refusal { text, .. } if text == "I cannot help with that.")
    );
    let ContentBlock::ToolUse {
        provider_fields: Some(call_fields),
        ..
    } = &message.content[3]
    else {
        panic!("{:?}", message.content);
    };
    assert!(call_fields.contains_key("extra_content"), "{call_fields:?}");

    let body = provider.build_request_body("", &[Message::user("hi"), message], &[], false);
    let sent = &body["messages"][1];
    assert_eq!(sent["refusal"], "I cannot help with that.", "{sent}");
    assert!(sent.get("reasoning_details").is_none(), "{sent}");
    assert!(
        sent["tool_calls"][0].get("extra_content").is_none(),
        "{sent}"
    );

    let unread = serde_json::json!({
        "choices": [{
            "index": 0,
            "finish_reason": "stop",
            "message": {"role": "assistant", "content": [{"type": "text", "text": "parts"}]},
        }],
    });
    let (message, ..) = provider
        .parse_non_streaming_response(&unread)
        .expect("parses");
    assert!(
        matches!(&message.content[..], [ContentBlock::Unrecognized { parts }]
            if parts[0][0]["text"] == "parts"),
        "{:?}",
        message.content
    );
    let body = provider.build_request_body("", &[Message::user("hi"), message], &[], false);
    assert_eq!(body["messages"][1]["content"], "", "{body}");
}

/// A frame that is not JSON fails the attempt as a stream error, which is retried like any
/// other, rather than being skipped while the reply commits with a hole in it.
#[tokio::test]
async fn a_frame_that_does_not_parse_fails_the_attempt() {
    let (sender, _receiver) = mpsc::channel::<StreamEvent>(8);
    let mut protocol = ChatCompletionsStream::default();
    let frame = eventsource_stream::Event {
        event: "message".to_string(),
        data: "{\"choices\": [".to_string(),
        id: String::new(),
        retry: None,
    };
    let outcome = crate::sse::Protocol::frame(&mut protocol, frame, &sender).await;
    assert!(matches!(outcome, Err(MekaError::StreamError(_))));
}

/// Every stop word is classed, and the word is kept beside the class: `content_filter` is a
/// stop of its own, not a failure, and a word Meka has no class for is `unknown`.
#[test]
fn each_finish_reason_is_classed_and_its_word_kept() {
    for (word, class) in [
        ("stop", StopReason::EndTurn),
        ("tool_calls", StopReason::ToolUse),
        ("length", StopReason::MaxTokens),
        ("content_filter", StopReason::ContentFilter),
        ("something_new", StopReason::Unknown),
    ] {
        let stop = chat_stop(&serde_json::json!({"native_finish_reason": "SAFETY"}), word);
        assert_eq!(stop.reason, class, "{word}");
        assert_eq!(stop.word.as_deref(), Some(word));
        assert_eq!(
            stop.details
                .as_ref()
                .and_then(|details| details.get("native_finish_reason")),
            Some(&serde_json::json!("SAFETY"))
        );
    }
}

/// Reasoning returned in the clear goes back in `reasoning_content` as it streamed, with
/// nothing written between two blocks of it.
#[test]
fn reasoning_in_the_clear_goes_back_as_it_streamed() {
    let provider = provider_for_test();
    let reply = Message {
        role: Role::Assistant,
        content: vec![
            ContentBlock::reasoning("first", Some(OpaqueReasoning::Verbatim)),
            ContentBlock::Text {
                text: "answer".to_string(),
                provider_fields: None,
            },
            ContentBlock::reasoning(" then more", Some(OpaqueReasoning::Verbatim)),
        ],
        provider_fields: None,
    };
    let body = provider.build_request_body("", &[Message::user("hi"), reply], &[], false);
    assert_eq!(body["messages"][1]["reasoning_content"], "first then more");
}

/// A message's own fields are kept on the message whether or not it has text, and a streamed
/// reply keeps them as the reference client folds them, so it is recorded as the same reply
/// sent whole would be; the completion's own fields are the record's, stated once, with the raw
/// usage, and without the model or the followed choice's message and stop, which the reply
/// holds.
#[tokio::test]
async fn every_field_a_reply_returns_has_a_home_streamed_or_whole() {
    let provider = provider_for_test();
    let whole = serde_json::json!({
        "id": "gen-1",
        "object": "chat.completion",
        "model": "a-model",
        "provider": "Anthropic",
        "choices": [{
            "index": 0,
            "finish_reason": "tool_calls",
            "native_finish_reason": "tool_use",
            "message": {
                "role": "assistant",
                "content": null,
                "reasoning": "Think",
                "reasoning_details": [
                    {"index": 0, "type": "reasoning.text", "text": "Think", "signature": "S"},
                ],
                "tool_calls": [{
                    "id": "call_1",
                    "type": "function",
                    "function": {"name": "file_read", "arguments": "{}"},
                }],
            },
        }],
        "usage": {"prompt_tokens": 9, "completion_tokens": 4,
            "completion_tokens_details": {"reasoning_tokens": 3}},
    });
    let (message, ..) = provider
        .parse_non_streaming_response(&whole)
        .expect("parses");
    let expected_message_fields = serde_json::json!({"reasoning_details": [
        {"index": 0, "type": "reasoning.text", "text": "Think", "signature": "S"},
    ]});
    assert_eq!(
        message
            .provider_fields
            .clone()
            .map(serde_json::Value::Object),
        Some(expected_message_fields.clone()),
        "a reply with no text keeps its message's own fields"
    );
    let record = response_remainder(whole.as_object().expect("an object"), Some(0))
        .expect("the response's own fields");
    assert_eq!(record["id"], "gen-1");
    assert_eq!(record["provider"], "Anthropic");
    assert_eq!(
        record["usage"]["completion_tokens_details"]["reasoning_tokens"],
        3
    );
    assert!(!record.contains_key("model"));
    assert_eq!(record["choices"], serde_json::json!([{"index": 0}]));

    let chunk = |choice: serde_json::Value| {
        serde_json::json!({"id": "gen-1", "object": "chat.completion.chunk",
            "model": "a-model", "provider": "Anthropic", "choices": [choice]})
    };
    let (sender, mut receiver) = mpsc::channel::<StreamEvent>(64);
    let mut stream = ChatCompletionsStream::default();
    for data in [
        chunk(
            serde_json::json!({"index": 0, "delta": {"role": "assistant", "reasoning": "Th",
            "reasoning_details": [{"index": 0, "type": "reasoning.text", "text": "Th"}]}}),
        ),
        chunk(serde_json::json!({"index": 0, "delta": {"reasoning": "ink",
            "reasoning_details": [{"index": 0, "text": "ink", "signature": "S"}]}})),
        chunk(
            serde_json::json!({"index": 0, "delta": {"tool_calls": [{"index": 0,
            "id": "call_1", "type": "function",
            "function": {"name": "file_read", "arguments": "{}"}}]}}),
        ),
        chunk(serde_json::json!({"index": 0, "delta": {},
            "finish_reason": "tool_calls", "native_finish_reason": "tool_use"})),
    ] {
        handle_stream_chunk(&data, &mut stream, &sender).await;
    }
    conclude_stream(End::Finished, stream, &sender)
        .await
        .expect("a whole stream");
    drop(sender);
    let mut accumulator = crate::MessageAccumulator::new();
    while let Some(event) = receiver.recv().await {
        accumulator.push(event);
    }
    let completion = accumulator.finish();
    assert_eq!(
        completion
            .message
            .provider_fields
            .map(serde_json::Value::Object),
        Some(expected_message_fields),
        "streamed, the message's own fields fold to what the whole reply carries"
    );
    let record = completion
        .response_fields
        .expect("the response's own fields");
    assert_eq!(record["id"], "gen-1", "stated once, not run together");
    assert_eq!(record["provider"], "Anthropic");
    assert_eq!(record["choices"], serde_json::json!([{"index": 0}]));
}

/// OpenRouter says beside its reasoning what kind it is, and a part keeps its kind: reasoning
/// whose `reasoning_details` entry is a `reasoning.summary` is recorded as a summary, streamed
/// or whole, so a Responses endpoint gets it as one, and the details stay the message's.
#[tokio::test]
async fn reasoning_openrouter_calls_a_summary_is_recorded_as_one() {
    let summary = |text: &str| {
        serde_json::json!({"type": "reasoning.summary", "summary": text,
            "format": "azure-openai-responses-v1", "index": 0})
    };
    let sealed = serde_json::json!({"type": "reasoning.encrypted", "data": "SEALED", "index": 1});
    let thinking = |message: &Message| match message.content.first() {
        Some(ContentBlock::Thinking { parts, .. }) => parts.clone(),
        _ => panic!("{:?}", message.content),
    };

    let whole = serde_json::json!({"choices": [{"index": 0, "finish_reason": "stop",
        "message": {"role": "assistant", "content": "Done.", "reasoning": "Plan.",
            "reasoning_details": [summary("Plan."), sealed]}}]});
    let (message, ..) = provider_for_test()
        .parse_non_streaming_response(&whole)
        .expect("parses");
    assert_eq!(thinking(&message), [
        meka_base::conversation::ReasoningPart::summary("Plan.")
    ]);
    assert!(
        message
            .provider_fields
            .as_ref()
            .is_some_and(|fields| fields.contains_key("reasoning_details")),
        "{:?}",
        message.provider_fields
    );

    let chunk = |delta: serde_json::Value| {
        serde_json::json!({"choices": [{"index": 0, "delta": delta,
            "finish_reason": null}]})
    };
    let (sender, mut receiver) = mpsc::channel::<StreamEvent>(64);
    let mut stream = ChatCompletionsStream::default();
    for data in [
        chunk(serde_json::json!({"role": "assistant", "content": "",
            "reasoning": "**Plan**\n\nThe",
            "reasoning_details": [summary("**Plan**\n\nThe")]})),
        chunk(serde_json::json!({"content": "", "reasoning": " plan.",
            "reasoning_details": [summary(" plan.")]})),
        chunk(serde_json::json!({"content": "", "reasoning": null,
            "reasoning_details": [sealed]})),
        chunk(serde_json::json!({"content": "Done."})),
        serde_json::json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]}),
    ] {
        handle_stream_chunk(&data, &mut stream, &sender).await;
    }
    conclude_stream(End::Finished, stream, &sender)
        .await
        .expect("a whole stream");
    drop(sender);
    let mut accumulator = crate::MessageAccumulator::new();
    while let Some(event) = receiver.recv().await {
        accumulator.push(event);
    }
    let message = accumulator.finish().message;
    assert_eq!(thinking(&message), [
        meka_base::conversation::ReasoningPart::summary("**Plan**\n\nThe plan.")
    ]);
    assert!(
        message
            .provider_fields
            .as_ref()
            .is_some_and(|fields| fields.contains_key("reasoning_details")),
        "{:?}",
        message.provider_fields
    );
}

/// A reply recorded with nothing in it goes back as the wire's own empty message.
#[test]
fn an_empty_reply_goes_out_as_an_empty_message() {
    let messages = [
        Message::user("hi"),
        meka_base::conversation::Message {
            role: meka_base::conversation::Role::Assistant,
            content: Vec::new(),
            provider_fields: None,
        },
        Message::user("again"),
    ];
    let body = provider_for_test().build_request_body("", &messages, &[], false);
    assert_eq!(
        body["messages"][1],
        serde_json::json!({"role": "assistant", "content": ""})
    );
    assert_eq!(body["messages"][2]["role"], "user");
}

/// A provider against the default endpoint with nothing set on the profile.
fn provider_for_test() -> OpenAiChatCompletionsProvider {
    let api_key: String = "test-key".to_string();
    OpenAiChatCompletionsProvider::from_settings(
        api_key.clone(),
        crate::ProviderBuilder::new(
            meka_base::config::Backend::OpenAiChatCompletions,
            meka_store::AuthCredential::ApiKey(api_key),
            "gpt-4o".to_string(),
        )
        .base_url(None)
        .effort(None)
        .max_output_tokens(None),
    )
    .expect("build test provider")
}

/// What Meka writes into a conversation reaches this wire rendered: the summary, a note behind
/// Meka's label, a call's arguments as the model sent them, which the spec defines as a
/// string, and a result's note, caption and large output's reference in its one string.
#[test]
fn what_meka_wrote_reaches_the_wire_rendered() {
    let body =
        provider_for_test().build_request_body("", &Message::typed_content_for_test(), &[], true);
    let sent = body["messages"].to_string();
    for needle in [
        "the summary",
        "[Meka harness] the note",
        r#""arguments":"{\"path\": ""#,
        "the output\\n\\n[Meka harness] the schema note[Image: a.png]<large-output",
    ] {
        assert!(sent.contains(needle), "{needle} is not sent: {sent}");
    }
}

/// An invocation and an attached resource are text on this wire, in the order the message
/// holds them, so the model reads the skill's body and the file among the words.
#[test]
fn an_invocation_and_a_resource_are_read_in_place() {
    let messages = [Message::invoked_with_a_resource_for_test()];
    let body = provider_for_test().build_request_body("", &messages, &[], true);
    let sent = body["messages"].to_string();
    let at = |needle: &str| {
        sent.find(needle)
            .unwrap_or_else(|| panic!("{needle} is not sent: {sent}"))
    };
    assert!(at("the skill's body") < at("compare "), "{sent}");
    assert!(at("compare ") < at("fn a() {}"), "{sent}");
    assert!(at("fn a() {}") < at(" with the old one"), "{sent}");
}

/// A streamed request asks for its usage unless the account says its endpoint rejects the
/// field, and an unstreamed one never asks.
#[test]
fn a_streamed_request_asks_for_its_usage_unless_the_account_turns_it_off() {
    let messages = [Message::user("hi")];
    let body = provider_for_test().build_request_body("", &messages, &[], true);
    assert_eq!(body["stream_options"]["include_usage"], true, "{body}");
    let body = provider_for_test().build_request_body("", &messages, &[], false);
    assert!(body.get("stream_options").is_none(), "{body}");
    let mut off = provider_for_test();
    off.stream_usage = false;
    let body = off.build_request_body("", &messages, &[], true);
    assert!(body.get("stream_options").is_none(), "{body}");
}

/// Drives [`handle_stream_chunk`] over a sequence of chunks, mirroring what the read loop in
/// `stream_completion` does with a live SSE stream: everything it produced, and the stream as the
/// chunks left it.
async fn drive_stream(chunks: &[serde_json::Value]) -> (Vec<StreamEvent>, ChatCompletionsStream) {
    let (sender, mut receiver) = mpsc::channel::<StreamEvent>(64);
    let mut stream = ChatCompletionsStream::default();

    for chunk in chunks {
        handle_stream_chunk(chunk, &mut stream, &sender).await;
    }
    drop(sender);

    let mut events = Vec::new();
    while let Some(event) = receiver.recv().await {
        events.push(event);
    }
    (events, stream)
}

/// [`drive_stream`], for a test that reads the calls and the stop the chunks left.
async fn drive_chunks(
    chunks: &[serde_json::Value],
) -> (
    Vec<StreamEvent>,
    std::collections::HashMap<u64, ToolCallAccumulator>,
    Option<Stop>,
) {
    let (events, stream) = drive_stream(chunks).await;
    (events, stream.tool_call_accumulators, stream.final_stop)
}

/// One streaming chunk whose `delta` holds the given fields.
fn delta_chunk(fields: &[(&str, serde_json::Value)]) -> serde_json::Value {
    let delta: serde_json::Map<String, serde_json::Value> = fields
        .iter()
        .map(|(key, value)| ((*key).to_string(), value.clone()))
        .collect();
    serde_json::json!({"choices": [{"index": 0, "delta": delta}]})
}

/// A chunk states the usage whole, and `"usage": null` on a later chunk states nothing, so the
/// reply keeps the usage the stream stated.
#[tokio::test]
async fn a_null_usage_on_a_later_chunk_keeps_the_stated_one() {
    let (events, ..) = drive_chunks(&[
        delta_chunk(&[("content", serde_json::json!("hi"))]),
        serde_json::json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]}),
        serde_json::json!({"choices": [],
            "usage": {"prompt_tokens": 9, "completion_tokens": 4}}),
        serde_json::json!({"choices": [], "usage": null}),
    ])
    .await;
    let mut accumulator = crate::MessageAccumulator::new();
    for event in events {
        accumulator.push(event);
    }
    let usage = accumulator.finish().usage;
    assert_eq!((usage.input_tokens, usage.output_tokens), (9, 4));
    // The response's record reads the null the same way.
    let mut completion = serde_json::Map::new();
    for chunk in [
        serde_json::json!({"choices": [], "usage": {"prompt_tokens": 9, "completion_tokens": 4}}),
        serde_json::json!({"choices": [], "usage": null}),
    ] {
        fold_chunk(&mut completion, &chunk);
    }
    assert_eq!(completion["usage"]["prompt_tokens"], 9);
}

/// A call is the one its first chunk states: a type, an id or a name restated by a later chunk
/// does not change it.
#[tokio::test]
async fn a_call_keeps_the_type_the_id_and_the_name_its_first_chunk_states() {
    let call = |call_type: &str, id: &str, name: &str, arguments: &str| {
        delta_chunk(&[(
            "tool_calls",
            serde_json::json!([{"index": 0, "id": id, "type": call_type,
                "function": {"name": name, "arguments": arguments}}]),
        )])
    };
    let (_, accumulators, _) = drive_chunks(&[
        call("function", "call_1", "file_read", "{\"path\":"),
        call("custom", "call_2", "file_write", "\"a\"}"),
    ])
    .await;
    let call = accumulators.get(&0).expect("the call");
    assert_eq!(call.call_type.as_deref(), Some("function"));
    assert_eq!(call.id.as_deref(), Some("call_1"));
    assert_eq!(call.name.as_deref(), Some("file_read"));
    assert_eq!(call.arguments, "{\"path\":\"a\"}");
}

/// One streamed call fragment, with the id and the name it carries; one that names the function
/// states the call's type, as the fragment that opens a call does.
fn call_fragment(
    index: u64,
    id: Option<&str>,
    name: Option<&str>,
    arguments: &str,
) -> serde_json::Value {
    let mut call = serde_json::json!({"index": index, "function": {"arguments": arguments}});
    if let Some(id) = id {
        call["id"] = serde_json::json!(id);
    }
    if let Some(name) = name {
        call["type"] = serde_json::json!("function");
        call["function"]["name"] = serde_json::json!(name);
    }
    delta_chunk(&[("tool_calls", serde_json::json!([call]))])
}

/// What `events` say of the calls: each place, start and handed-over call, briefly.
fn calls_said(events: &[StreamEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match event {
            StreamEvent::Place(place) => Some(format!("place {place}")),
            StreamEvent::ToolUseStart { id, name } => Some(format!("start {id} {name}")),
            StreamEvent::ToolUseEnd { id, .. } => Some(format!("end {id}")),
            _ => None,
        })
        .collect()
}

/// What `stream` hands over of the calls it holds once its terminal frame has arrived.
async fn handed_over(mut stream: ChatCompletionsStream) -> Vec<StreamEvent> {
    let (sender, mut receiver) = mpsc::channel::<StreamEvent>(16);
    stream.saw_done = true;
    assert!(stream.finalize_tool_calls(&sender).await);
    drop(sender);
    let mut events = Vec::new();
    while let Some(event) = receiver.recv().await {
        events.push(event);
    }
    events
}

/// A call is announced when a fragment first leaves it with the type, the id and the name the spec
/// requires of one, while its arguments still stream, at its own place and once: no later fragment
/// announces it again, and the stream's end hands it over without another start. A call a fragment
/// names before its id arrives is announced when the id does, and one whose type arrives last when
/// the type does.
#[tokio::test]
async fn a_call_is_announced_once_it_states_what_the_spec_requires_of_one() {
    let untyped = serde_json::json!({"index": 2, "id": "call_3",
        "function": {"name": "file_find", "arguments": "{}"}});
    let (streamed, stream) = drive_stream(&[
        call_fragment(0, Some("call_1"), Some("file_write"), ""),
        call_fragment(0, Some("call_1"), Some("file_write"), "{\"path\":"),
        call_fragment(1, None, Some("file_read"), "{\"path\":\"b\"}"),
        call_fragment(0, None, None, "\"a\"}"),
        call_fragment(1, Some("call_2"), None, ""),
        delta_chunk(&[("tool_calls", serde_json::json!([untyped]))]),
        delta_chunk(&[("content", serde_json::json!("Reading."))]),
        delta_chunk(&[(
            "tool_calls",
            serde_json::json!([{"index": 2, "type": "function"}]),
        )]),
    ])
    .await;
    assert_eq!(streamed.len(), 8, "{streamed:?}");
    assert_eq!(calls_said(&streamed), [
        "place 1",
        "start call_1 file_write",
        "place 2",
        "start call_2 file_read",
        "place 0",
        "place 3",
        "start call_3 file_find"
    ]);
    assert_eq!(calls_said(&handed_over(stream).await), [
        "place 1",
        "end call_1",
        "place 2",
        "end call_2",
        "place 3",
        "end call_3"
    ]);
}

/// A tool call with unparseable JSON arguments must be refused via
/// [`StreamEvent::ToolCallRefused`] rather than replayed with an empty input object (which would
/// run the tool on whatever defaults it happens to tolerate).
#[tokio::test]
async fn a_call_whose_arguments_are_not_json_is_refused_with_what_was_sent() {
    let (_, stream) = drive_stream(&[call_fragment(
        0,
        Some("call-1"),
        Some("file_read"),
        "{not json",
    )])
    .await;
    let events = handed_over(stream).await;
    let [
        StreamEvent::ToolCallRefused {
            id, name, unparsed, ..
        },
    ] = events.as_slice()
    else {
        panic!("expected the call's refusal alone, got {events:?}");
    };
    assert_eq!(id, "call-1");
    assert_eq!(name, "file_read");
    assert!(unparsed.error.starts_with("invalid JSON arguments"));
    assert_eq!(
        unparsed.text.as_deref(),
        Some("{not json"),
        "what was sent is kept"
    );
}

#[tokio::test]
async fn a_call_whose_arguments_are_json_is_handed_over_parsed() {
    let fragment = call_fragment(
        0,
        Some("call-2"),
        Some("file_read"),
        r#"{"path": "/tmp/x"}"#,
    );
    let (_, stream) = drive_stream(&[fragment]).await;
    let events = handed_over(stream).await;
    let [StreamEvent::ToolUseEnd { input, .. }] = events.as_slice() else {
        panic!("expected the call's end alone, got {events:?}");
    };
    assert_eq!(input["path"], "/tmp/x");
}

/// The message holds its words as one `content`, so words that arrive after a call's first
/// fragment, or between two calls, are recorded with the words before them and ahead of every call,
/// as a whole reply's are.
#[tokio::test]
async fn words_that_arrive_while_a_call_is_written_are_recorded_ahead_of_it() {
    let (sender, mut receiver) = mpsc::channel::<StreamEvent>(64);
    let mut protocol = ChatCompletionsStream::default();
    for chunk in [
        delta_chunk(&[("content", serde_json::json!("Let me "))]),
        call_fragment(0, Some("call_1"), Some("file_read"), "{\"path\":"),
        delta_chunk(&[("content", serde_json::json!("check"))]),
        call_fragment(1, Some("call_2"), Some("file_read"), "{\"path\":\"b\"}"),
        delta_chunk(&[("content", serde_json::json!("."))]),
        call_fragment(0, None, None, "\"a\"}"),
        serde_json::json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]}),
    ] {
        handle_stream_chunk(&chunk, &mut protocol, &sender).await;
    }
    conclude_stream(End::Finished, protocol, &sender)
        .await
        .expect("the stream ended whole");
    drop(sender);
    let mut accumulator = crate::MessageAccumulator::new();
    while let Some(event) = receiver.recv().await {
        accumulator.push(event);
    }
    let recorded: Vec<String> = accumulator
        .finish()
        .message
        .content
        .iter()
        .map(|block| match block {
            ContentBlock::Text { text, .. } => format!("text {text}"),
            ContentBlock::ToolUse { id, input, .. } => format!("call {id} {input}"),
            other => format!("{other:?}"),
        })
        .collect();
    assert_eq!(recorded, [
        "text Let me check.",
        "call call_1 {\"path\":\"a\"}",
        "call call_2 {\"path\":\"b\"}",
    ]);
}

/// The reasoning an endpoint streams ahead of its answer, under either spelling of the field,
/// becomes one thinking block that carries its own text for replay and closes when the answer
/// begins, so the block lands ahead of the text. Its first words say the model has begun to
/// think, once.
#[tokio::test]
async fn streamed_reasoning_is_a_verbatim_thinking_block_ahead_of_the_text() {
    for field in ["reasoning_content", "reasoning"] {
        let (events, _, final_stop) = drive_chunks(&[
            delta_chunk(&[
                ("role", serde_json::json!("assistant")),
                (field, serde_json::json!("let me")),
                ("content", serde_json::Value::Null),
            ]),
            delta_chunk(&[(field, serde_json::json!(" think"))]),
            delta_chunk(&[
                (field, serde_json::json!("")),
                ("content", serde_json::json!("The answer")),
            ]),
            serde_json::json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]}),
        ])
        .await;
        let shape: Vec<String> = events
            .iter()
            .map(|event| match event {
                StreamEvent::ThinkingProgress {
                    estimated_tokens: None,
                } => "begins".to_string(),
                StreamEvent::ThinkingDelta(text) => format!("thinking:{text}"),
                StreamEvent::ThinkingComplete { opaque, .. } => format!("complete:{opaque:?}"),
                StreamEvent::TextDelta(text) => format!("text:{text}"),
                other => format!("{other:?}"),
            })
            .collect();
        assert_eq!(
            shape,
            vec![
                "begins",
                "thinking:let me",
                "thinking: think",
                "complete:Some(Verbatim)",
                "text:The answer",
            ],
            "{field}"
        );
        assert_eq!(
            final_stop.map(|stop| stop.reason),
            Some(StopReason::EndTurn),
            "{field}"
        );
    }
}

/// A tool call ends the reasoning the same way text does: the block closes before the call's
/// fragments are taken, so the thinking block precedes the call in the recorded message and the
/// call is announced after it. Reasoning that resumes while the call is written is a block of its
/// own at the words' place, ahead of the call.
#[tokio::test]
async fn a_tool_call_delta_closes_the_open_reasoning_block() {
    let (events, accumulators, _) = drive_chunks(&[
        delta_chunk(&[("reasoning_content", serde_json::json!("which file?"))]),
        delta_chunk(&[(
            "tool_calls",
            serde_json::json!([{
                "index": 0,
                "id": "call_1",
                "type": "function",
                "function": {"name": "file_read", "arguments": "{\"path\":\"a\"}"}
            }]),
        )]),
        delta_chunk(&[("reasoning_content", serde_json::json!("and then?"))]),
    ])
    .await;
    assert!(
        matches!(
            events.as_slice(),
            [
                StreamEvent::ThinkingProgress { .. },
                StreamEvent::ThinkingDelta(text),
                StreamEvent::ThinkingComplete {
                    opaque: Some(OpaqueReasoning::Verbatim), .. },
                StreamEvent::Place(1),
                StreamEvent::ToolUseStart { .. },
                StreamEvent::Place(0),
                StreamEvent::ThinkingProgress { .. },
                StreamEvent::ThinkingDelta(resumed),
            ] if text == "which file?" && resumed == "and then?"
        ),
        "{events:?}"
    );
    assert_eq!(
        accumulators.get(&0).and_then(|call| call.name.as_deref()),
        Some("file_read")
    );
}

/// Reasoning that nothing followed, a turn cut by `length` mid-thought, still becomes a block
/// when the stream ends: the wire marks no end of reasoning, so the end of the stream is it.
#[tokio::test]
async fn the_end_of_the_stream_closes_reasoning_that_nothing_followed() {
    let (sender, mut receiver) = mpsc::channel::<StreamEvent>(8);
    let protocol = ChatCompletionsStream {
        final_stop: Some(Stop::of(StopReason::MaxTokens)),
        reasoning_open: true,
        ..Default::default()
    };
    conclude_stream(End::Finished, protocol, &sender)
        .await
        .expect("a stream that said how it stopped");
    drop(sender);
    let mut events = Vec::new();
    while let Some(event) = receiver.recv().await {
        events.push(event);
    }
    assert!(
        matches!(events.as_slice(), [
            StreamEvent::ThinkingComplete {
                opaque: Some(OpaqueReasoning::Verbatim),
                ..
            },
            StreamEvent::MessageEnd {
                stop: crate::Stop {
                    reason: StopReason::MaxTokens,
                    ..
                },
            }
        ]),
        "{events:?}"
    );
}

/// A non-streaming reply's reasoning takes the same block, ahead of the text, under either
/// spelling, so a `complete` and a streamed turn record the same message.
#[test]
fn a_non_streaming_reply_keeps_its_reasoning_as_a_verbatim_thinking_block() {
    let provider = provider_for_test();
    for field in ["reasoning_content", "reasoning"] {
        let response = serde_json::json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "Hello there!",
                    field: "a greeting is expected",
                },
                "finish_reason": "stop"
            }]
        });
        let (message, ..) = provider
            .parse_non_streaming_response(&response)
            .expect("should parse");
        assert!(
            matches!(
                message.content.as_slice(),
                [
                    ContentBlock::Thinking {
                        parts,
                        opaque: Some(OpaqueReasoning::Verbatim), .. },
                    ContentBlock::Text { text, .. }
                ] if meka_base::conversation::reasoning_text(parts) == "a greeting is expected"
                    && text == "Hello there!"
            ),
            "{field}: {:?}",
            message.content
        );
    }
}

/// Readable reasoning goes back as the assistant message's `reasoning_content` whichever
/// endpoint returned it, with and without tool calls, because DeepSeek's thinking mode rejects
/// a request with tools that omits an earlier turn's reasoning; a Claude signature or a sealed
/// Responses blob is nothing this endpoint can read and never reaches the wire.
#[test]
fn readable_reasoning_from_any_endpoint_is_replayed_as_reasoning_content() {
    let provider = provider_for_test();
    let thinking = |opaque: Option<OpaqueReasoning>| ContentBlock::Thinking {
        parts: vec![meka_base::conversation::ReasoningPart::reasoning(
            "the reasoning",
        )],
        opaque,
        provider_fields: None,
    };
    let call = ContentBlock::ToolUse {
        id: "call_1".to_string(),
        name: "file_read".to_string(),
        input: serde_json::json!({"path": "a"}),
        unparsed: None,
        provider_fields: None,
    };
    let text = ContentBlock::Text {
        text: "answer".to_string(),
        provider_fields: None,
    };

    for content in [
        vec![thinking(Some(OpaqueReasoning::Verbatim)), text.clone()],
        vec![thinking(Some(OpaqueReasoning::Verbatim)), call.clone()],
    ] {
        let body = provider.build_request_body(
            "",
            &[Message::user("hi"), Message {
                role: Role::Assistant,
                content,
                provider_fields: None,
            }],
            &[],
            false,
        );
        assert_eq!(
            body["messages"][1]["reasoning_content"], "the reasoning",
            "{body}"
        );
    }

    for opaque in [
        Some(OpaqueReasoning::Signed {
            signature: "MAC".to_string(),
        }),
        Some(OpaqueReasoning::Sealed {
            encrypted_content: "SEALED".to_string(),
            id: None,
            origin: Some("https://chatgpt.com".to_string()),
        }),
        None,
    ] {
        let body = provider.build_request_body(
            "",
            &[Message::user("hi"), Message {
                role: Role::Assistant,
                content: vec![thinking(opaque.clone()), text.clone()],
                provider_fields: None,
            }],
            &[],
            false,
        );
        let serialized = serde_json::to_string(&body).expect("serialize");
        assert_eq!(
            body["messages"][1]["reasoning_content"], "the reasoning",
            "{opaque:?}: {serialized}"
        );
        assert!(
            !serialized.contains("MAC") && !serialized.contains("SEALED"),
            "{opaque:?}: {serialized}"
        );
    }
}

/// A streamed call whose `arguments` is not the string the spec defines is refused with what
/// came, never run without it; and a reply that made calls without naming a `finish_reason`
/// stopped for them, streamed or whole alike.
#[tokio::test]
async fn a_call_s_arguments_and_an_unstated_stop_read_one_way_streamed_or_whole() {
    let (sender, mut receiver) = mpsc::channel::<StreamEvent>(64);
    let mut protocol = ChatCompletionsStream::default();
    let chunk = serde_json::json!({"choices": [{"index": 0, "delta": {"tool_calls": [{
        "index": 0, "id": "call_1", "type": "function",
        "function": {"name": "file_read", "arguments": {"path": "a"}}}]}}]});
    handle_stream_chunk(&chunk, &mut protocol, &sender).await;
    conclude_stream(End::Finished, protocol, &sender)
        .await
        .expect("the stream finished");
    drop(sender);
    let mut accumulator = crate::MessageAccumulator::new();
    while let Some(event) = receiver.recv().await {
        accumulator.push(event);
    }
    let streamed = accumulator.finish();
    let [
        ContentBlock::ToolUse {
            unparsed: Some(unparsed),
            ..
        },
    ] = streamed.message.content.as_slice()
    else {
        panic!("{:?}", streamed.message.content);
    };
    assert_eq!(unparsed.text.as_deref(), Some("{\"path\":\"a\"}"));
    assert_eq!(streamed.stop.reason, StopReason::ToolUse);

    let (_, whole, _) = provider_for_test()
        .parse_non_streaming_response(&serde_json::json!({"choices": [{"message": {
            "role": "assistant", "content": null, "tool_calls": [{"id": "call_1",
            "type": "function", "function": {"name": "file_read", "arguments": "{}"}}]}}]}))
        .expect("parses");
    assert_eq!(whole.reason, StopReason::ToolUse);
}

/// A stream read to its end with no `finish_reason` is truncated: the failure is said ahead of
/// the calls it hands over. This wire ends a call only where the reply ends, so no call of a
/// truncated stream is known to be whole: each is refused as one the reply ended inside of, with
/// the arguments it had been sent, whether those are none yet, a whole object, part of one, or
/// something a fragment stated in place of the string. A call the stream had announced was shown
/// being written, as on a wire that marks a call's start, and no more.
#[tokio::test]
async fn a_truncated_stream_says_it_failed_and_refuses_the_calls_it_held_as_unfinished() {
    for (arguments, kept) in [
        (serde_json::json!(""), ""),
        (serde_json::json!("{}"), "{}"),
        (serde_json::json!("{\"path\":"), "{\"path\":"),
        (serde_json::json!({"path": "a"}), "{\"path\":\"a\"}"),
    ] {
        let (sender, mut receiver) = mpsc::channel::<StreamEvent>(64);
        let mut protocol = ChatCompletionsStream::default();
        let chunk = serde_json::json!({"choices": [{"index": 0, "delta": {"tool_calls": [{
            "index": 0, "id": "call_1", "type": "function",
            "function": {"name": "file_read", "arguments": arguments}}]}}]});
        handle_stream_chunk(&chunk, &mut protocol, &sender).await;
        let ended = conclude_stream(End::Ended, protocol, &sender).await;
        assert!(ended.is_err(), "a truncated stream fails");
        drop(sender);
        let mut kinds = Vec::new();
        while let Some(event) = receiver.recv().await {
            kinds.extend(match event {
                StreamEvent::Error(_) => Some("error".to_string()),
                StreamEvent::ToolUseStart { .. } => Some("start".to_string()),
                StreamEvent::ToolUseEnd { .. } => Some("end".to_string()),
                StreamEvent::ToolCallRefused { unparsed, .. } => {
                    Some(format!("refused {unparsed:?}"))
                }
                _ => None,
            });
        }
        assert_eq!(kinds, [
            "start".to_string(),
            "error".to_string(),
            format!("refused {:?}", crate::unfinished_call(kept.to_string())),
        ]);
    }
}

/// A streamed call is read as the whole reply's call is: one no fragment states an id or a type
/// for is kept as its fragments came and not run, one no fragment carries arguments for is refused
/// for it, and an empty id names nothing, so the fragment that names the call fills it in.
#[tokio::test]
async fn a_streamed_call_is_read_as_a_whole_reply_s_call_is() {
    let (sender, mut receiver) = mpsc::channel::<StreamEvent>(64);
    let mut protocol = ChatCompletionsStream::default();
    let unnamed = serde_json::json!({"index": 0, "type": "function",
        "function": {"name": "file_read", "arguments": "{}"}});
    let bare = serde_json::json!({"index": 1, "id": "", "type": "function",
        "function": {"name": "file_read"}});
    let named_later = serde_json::json!({"index": 1, "id": "call_2"});
    let untyped = serde_json::json!({"index": 2, "id": "call_3",
        "function": {"name": "file_read", "arguments": "{}"}});
    for call in [&unnamed, &bare, &named_later, &untyped] {
        let chunk = serde_json::json!({"choices": [{"index": 0, "delta": {"tool_calls": [call]}}]});
        handle_stream_chunk(&chunk, &mut protocol, &sender).await;
    }
    conclude_stream(End::Finished, protocol, &sender)
        .await
        .expect("the stream finished");
    drop(sender);
    let mut accumulator = crate::MessageAccumulator::new();
    while let Some(event) = receiver.recv().await {
        accumulator.push(event);
    }
    let completion = accumulator.finish();
    let [
        ContentBlock::Unrecognized { parts },
        ContentBlock::ToolUse {
            id,
            unparsed: Some(unparsed),
            ..
        },
        ContentBlock::Unrecognized { parts: kept },
    ] = completion.message.content.as_slice()
    else {
        panic!("{:?}", completion.message.content);
    };
    assert_eq!(parts, std::slice::from_ref(&unnamed));
    assert_eq!(id, "call_2");
    assert_eq!(unparsed.text, None, "refused for carrying no arguments");
    assert_eq!(kept, std::slice::from_ref(&untyped));
}

/// A provider on a local endpoint that records the body of each request it accepts and answers
/// it with the raw HTTP response `answer` makes of that body.
async fn provider_on_endpoint(
    answer: impl Fn(&serde_json::Value) -> String + Send + 'static,
) -> (
    OpenAiChatCompletionsProvider,
    std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
) {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind an ephemeral port");
    let port = listener.local_addr().expect("the bound address").port();
    let bodies = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    tokio::spawn({
        let bodies = std::sync::Arc::clone(&bodies);
        async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut request = Vec::new();
                let mut chunk = [0u8; 4096];
                let body_start = loop {
                    let read = match socket.read(&mut chunk).await {
                        Ok(0) | Err(_) => return,
                        Ok(read) => read,
                    };
                    request.extend_from_slice(&chunk[..read]);
                    let Some(head_end) =
                        request.windows(4).position(|window| window == b"\r\n\r\n")
                    else {
                        continue;
                    };
                    let length: usize = String::from_utf8_lossy(&request[..head_end])
                        .split("\r\n")
                        .filter_map(|line| line.split_once(':'))
                        .find(|(name, _)| name.trim().eq_ignore_ascii_case("content-length"))
                        .and_then(|(_, value)| value.trim().parse().ok())
                        .unwrap_or(0);
                    if request.len() >= head_end + 4 + length {
                        break head_end + 4;
                    }
                };
                let body: serde_json::Value =
                    serde_json::from_slice(&request[body_start..]).expect("a JSON body");
                let response = answer(&body);
                meka_base::sync::lock(&bodies).push(body);
                if socket.write_all(response.as_bytes()).await.is_err() {
                    return;
                }
                if socket.shutdown().await.is_err() {
                    tracing::debug!("mock endpoint failed to shut its socket down cleanly");
                }
            }
        }
    });
    let provider = OpenAiChatCompletionsProvider::from_settings(
        "test-key".to_string(),
        crate::ProviderBuilder::new(
            meka_base::config::Backend::OpenAiChatCompletions,
            meka_store::AuthCredential::ApiKey("test-key".to_string()),
            "gpt-4o".to_string(),
        )
        .base_url(Some(format!("http://127.0.0.1:{port}")))
        .effort(None)
        .max_output_tokens(None),
    )
    .expect("build test provider");
    (provider, bodies)
}

/// A raw HTTP response of `status` with `body` as `content_type`, closing the connection.
fn http_response(status: &str, content_type: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\
             Connection: close\r\n\r\n{body}",
        body.len()
    )
}

/// `complete` asks for a stream and folds it when the request says the session streams, and
/// for a whole reply otherwise, so an endpoint that answers only a stream serves the one and
/// refuses the other.
#[tokio::test]
async fn complete_asks_for_a_stream_when_the_request_says_so() {
    let (provider, bodies) = provider_on_endpoint(|body| {
        if body["stream"] == true {
            http_response(
                "200 OK",
                "text/event-stream",
                concat!(
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Streamed.\"}}]}\n\n",
                    "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                    "data: [DONE]\n\n",
                ),
            )
        } else {
            http_response(
                "400 Bad Request",
                "application/json",
                r#"{"error":{"message":"only stream mode","type":"invalid_request_error"}}"#,
            )
        }
    })
    .await;
    let messages = [Message::user("hello")];
    let completion = provider
        .complete(
            crate::CompletionRequest::new("", &messages, &[]).streaming(true),
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .expect("the stream is folded");
    assert_eq!(completion.message.text_content(), "Streamed.");
    assert_eq!(completion.stop.reason, StopReason::EndTurn);
    let error = provider
        .complete(
            crate::CompletionRequest::new("", &messages, &[]),
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .expect_err("the endpoint refuses a whole reply");
    assert!(matches!(error, MekaError::InvalidRequest(_)), "{error}");
    let asked: Vec<serde_json::Value> = meka_base::sync::lock(&bodies)
        .iter()
        .map(|body| body["stream"].clone())
        .collect();
    assert_eq!(asked, [serde_json::json!(true), serde_json::json!(false)]);
}

/// A whole reply that is not a completion, an error object under a 200 or a page that is not
/// JSON, fails with what the endpoint sent, and not as a failure a retry would answer.
#[tokio::test]
async fn a_whole_reply_that_is_not_a_completion_fails_with_what_the_endpoint_sent() {
    for (body, sent) in [
        (
            r#"{"error":{"message":"Provider returned error","code":429,"metadata":{"raw":"upstream busy"}}}"#,
            r#""raw":"upstream busy""#,
        ),
        ("<html>Bad gateway</html>\n", "<html>Bad gateway</html>"),
    ] {
        let (provider, _) =
            provider_on_endpoint(move |_| http_response("200 OK", "application/json", body)).await;
        let error = provider
            .complete(
                crate::CompletionRequest::new("", &[Message::user("hello")], &[]),
                tokio_util::sync::CancellationToken::new(),
            )
            .await
            .expect_err("not a completion");
        assert!(
            matches!(&error, MekaError::Provider(message) if message.contains(sent)),
            "{error}"
        );
    }
}

/// A whole reply that is not a completion and runs past the bound is cut in the message, and
/// goes to the log whole, as the cut says.
#[test]
fn a_reply_that_is_not_a_completion_goes_to_the_log_whole() {
    let logs = meka_base::streams::capture::capture_logs(tracing::Level::DEBUG);
    let cause = "c".repeat(meka_base::error::RELAYED_BODY_BYTES);
    let error = provider_for_test()
        .parse_non_streaming_response(&serde_json::json!({"error": {"message": cause}}))
        .expect_err("not a completion");
    assert!(
        matches!(&error, MekaError::Provider(message)
            if message.ends_with(meka_base::error::TRUNCATION_MARKER)),
        "{error:?}"
    );
    assert!(
        logs.logged().contains(&cause),
        "the log holds what the message cut"
    );
}

/// A stream that breaks off still delivers what arrived before the break, so a failed reply is
/// recorded with it: a call it held is recorded as one the reply ended inside of, with the
/// arguments that had streamed. The attempt fails all the same.
#[tokio::test]
async fn a_stream_that_breaks_off_delivers_the_calls_that_arrived_as_unfinished() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind an ephemeral port");
    let port = listener.local_addr().expect("the bound address").port();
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
                break;
            }
        }
        let frames = concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,",
            "\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"file_read\",",
            "\"arguments\":\"{\\\"path\\\":\\\"a\\\"}\"}}]}}]}\n\n",
            "data: {not json\n\n",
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

    let provider = OpenAiChatCompletionsProvider::from_settings(
        "test-key".to_string(),
        crate::ProviderBuilder::new(
            meka_base::config::Backend::OpenAiChatCompletions,
            meka_store::AuthCredential::ApiKey("test-key".to_string()),
            "gpt-4o".to_string(),
        )
        .base_url(Some(format!("http://127.0.0.1:{port}")))
        .effort(None)
        .max_output_tokens(None),
    )
    .expect("build test provider");
    let (sender, mut receiver) = mpsc::channel::<StreamEvent>(64);
    let ended = provider
        .stream(
            crate::CompletionRequest::new("", &[Message::user("hello")], &[]),
            sender,
            tokio_util::sync::CancellationToken::new(),
        )
        .await;
    assert!(ended.is_err(), "the attempt fails");
    let mut accumulator = crate::MessageAccumulator::new();
    let mut said_failed = false;
    while let Some(event) = receiver.recv().await {
        if matches!(event, StreamEvent::ToolCallRefused { .. }) {
            assert!(
                said_failed,
                "the failure is said ahead of what the stream held"
            );
        }
        said_failed |= matches!(event, StreamEvent::Error(_));
        accumulator.push(event);
    }
    let partial = accumulator.partial().expect("what arrived");
    let [
        ContentBlock::ToolUse {
            id,
            unparsed: Some(unparsed),
            ..
        },
    ] = partial.message.content.as_slice()
    else {
        panic!("{:?}", partial.message.content);
    };
    assert_eq!(id, "call_1");
    assert_eq!(
        unparsed,
        &crate::unfinished_call("{\"path\":\"a\"}".to_string())
    );
}

/// A gateway that ends the response after the final `finish_reason` chunk and never writes
/// `[DONE]` has delivered a complete message, the call it made whole; failing it would drop every
/// tool call of the turn. A close with no `finish_reason` seen is still the truncation the check
/// exists for.
#[tokio::test]
async fn a_close_after_finish_reason_completes_the_message() {
    let (sender, mut receiver) = mpsc::channel::<StreamEvent>(8);
    let mut protocol = ChatCompletionsStream::default();
    for chunk in [
        call_fragment(0, Some("call_1"), Some("file_read"), "{\"path\":\"a\"}"),
        serde_json::json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]}),
    ] {
        handle_stream_chunk(&chunk, &mut protocol, &sender).await;
    }
    conclude_stream(End::Ended, protocol, &sender)
        .await
        .expect("the stop reason was seen, so the message is whole");
    drop(sender);
    let mut events = Vec::new();
    while let Some(event) = receiver.recv().await {
        events.push(event);
    }
    assert!(
        matches!(events.as_slice(), [
            StreamEvent::Place(1),
            StreamEvent::ToolUseStart { .. },
            StreamEvent::ToolUseEnd { input, .. },
            ..,
            StreamEvent::MessageEnd {
                stop: crate::Stop {
                    reason: StopReason::ToolUse,
                    ..
                },
            },
        ] if input["path"] == "a"),
        "{events:?}"
    );

    let (sender, _receiver) = mpsc::channel::<StreamEvent>(8);
    let error = conclude_stream(End::Ended, ChatCompletionsStream::default(), &sender)
        .await
        .expect_err("no stop reason and no terminal frame is a truncated stream");
    assert!(matches!(error, MekaError::StreamError(_)), "{error:?}");
}

/// A profile that sends `n` gets its answers interleaved, one choice per chunk under its own
/// `index`; the first is the answer, and the others are not mixed into it.
#[tokio::test]
async fn a_second_answer_streamed_under_n_is_left_out() {
    let (events, _, final_stop) = drive_chunks(&[
        serde_json::json!({"choices": [{"index": 0, "delta": {"content": "first"}}]}),
        serde_json::json!({"choices": [{"index": 1, "delta": {"content": "second"}}]}),
        serde_json::json!({"choices": [{"index": 1, "delta": {}, "finish_reason": "length"}]}),
        serde_json::json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]}),
    ])
    .await;
    let text: String = events
        .iter()
        .filter_map(|event| match event {
            StreamEvent::TextDelta(text) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(text, "first");
    assert_eq!(
        final_stop.map(|stop| stop.reason),
        Some(StopReason::EndTurn)
    );

    // A server that numbers its only choice otherwise is still followed, an empty first chunk
    // fixing nothing.
    let (events, ..) = drive_chunks(&[
        serde_json::json!({"choices": []}),
        serde_json::json!({"choices": [{"index": 1, "delta": {"content": "only"}}]}),
    ])
    .await;
    assert!(
        matches!(events.as_slice(), [StreamEvent::TextDelta(text)] if text == "only"),
        "{events:?}"
    );
}

/// Every field this builder writes, streamed or whole, is one a profile's `parameters` may not
/// name, and the parameters go out on both.
#[test]
fn the_reserved_fields_are_what_the_builder_writes() {
    let provider = OpenAiChatCompletionsProvider::from_settings(
        "test-key".to_string(),
        crate::ProviderBuilder::new(
            meka_base::config::Backend::OpenAiChatCompletions,
            meka_store::AuthCredential::ApiKey("test-key".to_string()),
            "gpt-4o".to_string(),
        )
        .effort(Some("high".to_string()))
        .max_output_tokens(Some(4096))
        .parameters(crate::parameters_for_test()),
    )
    .expect("build test provider");
    let tools = [ToolDefinition::new(
        "read",
        "reads",
        serde_json::json!({"type": "object"}),
    )];
    let streamed = provider.build_request_body("s", &[Message::user("hi")], &tools, true);
    crate::assert_writes_its_reserved_fields(
        meka_base::config::Backend::OpenAiChatCompletions,
        &streamed,
    );
    let whole = provider.build_request_body("s", &[Message::user("hi")], &tools, false);
    let reserved = meka_base::config::Backend::OpenAiChatCompletions.reserved_request_fields();
    for field in whole.as_object().expect("an object").keys() {
        assert!(
            reserved.iter().any(|reserved| reserved.field == field)
                || crate::parameters_for_test().contains_key(field),
            "a whole request writes `{field}`, which is not reserved"
        );
    }
    assert_eq!(whole["temperature"], 0.3);
}

/// `"error": null` rides on every chunk from some servers and is not a failure.
#[tokio::test]
async fn a_null_error_field_is_not_an_error() {
    let (events, _, final_stop) = drive_chunks(&[serde_json::json!({
        "error": null,
        "choices": [{"delta": {"content": "hi"}, "finish_reason": "stop"}]
    })])
    .await;
    assert!(
        matches!(
            events.as_slice(),
            [StreamEvent::ResponseFields(_), StreamEvent::TextDelta(text)] if text == "hi"
        ),
        "{events:?}"
    );
    assert_eq!(
        final_stop.map(|stop| stop.reason),
        Some(StopReason::EndTurn)
    );
}

/// vLLM-backed endpoints coalesce the final tool-call delta into the same chunk as
/// `finish_reason`, rather than sending `finish_reason` alone with an empty delta the way
/// OpenAI does. The chunk below is a real capture. Skipping the delta on a chunk that carries a
/// `finish_reason` drops the tool call outright, leaving `StopReason::ToolUse` with no tool-use
/// block: an empty reply in place of the call.
#[tokio::test]
async fn stream_chunk_keeps_tool_call_coalesced_with_finish_reason() {
    let chunk = serde_json::json!({
        "choices": [{
            "index": 0,
            "delta": {
                "content": null,
                "tool_calls": [{
                    "id": "chatcmpl-tool-a445012e51c3a83d",
                    "type": "function",
                    "index": 0,
                    "function": {
                        "name": "mcp__exa__web_search_exa",
                        "arguments": "{\"numResults\": 8, \"query\": \"top global news\"}"
                    }
                }]
            },
            "finish_reason": "tool_calls"
        }]
    });

    let (_, accumulators, final_stop) = drive_chunks(&[chunk]).await;

    assert_eq!(
        final_stop.map(|stop| stop.reason),
        Some(StopReason::ToolUse)
    );
    let accumulator = accumulators
        .get(&0)
        .expect("tool call in a finish_reason chunk must still be accumulated");
    assert_eq!(
        accumulator.id.as_deref(),
        Some("chatcmpl-tool-a445012e51c3a83d")
    );
    assert_eq!(
        accumulator.name.as_deref(),
        Some("mcp__exa__web_search_exa")
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&accumulator.arguments).expect("arguments parse")
            ["query"],
        "top global news"
    );
}

/// The same coalescing applies to plain text: the tail of a response must not be swallowed
/// because it shared a chunk with `finish_reason: "stop"`.
#[tokio::test]
async fn stream_chunk_keeps_text_coalesced_with_finish_reason() {
    let chunk = serde_json::json!({
        "choices": [{
            "index": 0,
            "delta": {"content": " final words"},
            "finish_reason": "stop"
        }]
    });

    let (events, _, final_stop) = drive_chunks(&[chunk]).await;

    assert_eq!(
        final_stop.map(|stop| stop.reason),
        Some(StopReason::EndTurn)
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, StreamEvent::TextDelta(text) if text == " final words")),
        "text sharing a chunk with finish_reason must still stream, got {events:?}"
    );
}

/// The canonical OpenAI shape - tool call streamed across chunks, then `finish_reason` alone
/// with an empty delta - must keep working. The same endpoint emits this shape too; which of
/// the two arrives is a timing race.
#[tokio::test]
async fn stream_chunk_handles_finish_reason_in_its_own_chunk() {
    let chunks = [
        serde_json::json!({
            "choices": [{
                "index": 0,
                "delta": {
                    "tool_calls": [{
                        "id": "call_abc",
                        "index": 0,
                        "type": "function",
                        "function": {"name": "shell_execute", "arguments": "{\"command\":"}
                    }]
                },
                "finish_reason": null
            }]
        }),
        serde_json::json!({
            "choices": [{
                "index": 0,
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "function": {"arguments": " \"pwd\"}"}
                    }]
                },
                "finish_reason": null
            }]
        }),
        serde_json::json!({
            "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]
        }),
    ];

    let (_, accumulators, final_stop) = drive_chunks(&chunks).await;

    assert_eq!(
        final_stop.map(|stop| stop.reason),
        Some(StopReason::ToolUse)
    );
    let accumulator = accumulators.get(&0).expect("accumulated tool call");
    assert_eq!(accumulator.id.as_deref(), Some("call_abc"));
    assert_eq!(accumulator.name.as_deref(), Some("shell_execute"));
    assert_eq!(accumulator.arguments, "{\"command\": \"pwd\"}");
}

#[test]
fn an_openai_base_url_is_normalized_at_construction() {
    let provider = {
        let api_key: String = "test-key".to_string();
        OpenAiChatCompletionsProvider::from_settings(
            api_key.clone(),
            crate::ProviderBuilder::new(
                meka_base::config::Backend::OpenAiChatCompletions,
                meka_store::AuthCredential::ApiKey(api_key),
                "gpt-4o".to_string(),
            )
            .base_url(Some("https://openrouter.ai/api/v1/".to_string()))
            .effort(None)
            .max_output_tokens(None),
        )
    }
    .expect("build test provider");
    // Without this the request path would carry a doubled separator, since the endpoint is
    // appended as `{base}/chat/completions`.
    assert_eq!(provider.base_url, "https://openrouter.ai/api/v1");

    // The version segment belongs in an OpenAI-family base and must survive.
    let default = {
        let api_key: String = "test-key".to_string();
        OpenAiChatCompletionsProvider::from_settings(
            api_key.clone(),
            crate::ProviderBuilder::new(
                meka_base::config::Backend::OpenAiChatCompletions,
                meka_store::AuthCredential::ApiKey(api_key),
                "gpt-4o".to_string(),
            )
            .base_url(None)
            .effort(None)
            .max_output_tokens(None),
        )
    }
    .expect("build test provider");
    assert_eq!(default.base_url, "https://api.openai.com/v1");
}

/// The context block and the words are one `content` string with a blank line between, the
/// context first: this wire has no typed blocks to keep them apart.
#[test]
fn the_context_block_precedes_the_words() {
    let provider = {
        let api_key: String = "test-key".to_string();
        OpenAiChatCompletionsProvider::from_settings(
            api_key.clone(),
            crate::ProviderBuilder::new(
                meka_base::config::Backend::OpenAiChatCompletions,
                meka_store::AuthCredential::ApiKey(api_key),
                "gpt-4o".to_string(),
            )
            .base_url(None)
            .effort(None)
            .max_output_tokens(None),
        )
    }
    .expect("build test provider");
    let messages = vec![Message::user_turn("ctx", "hello", Vec::new())];
    let body = provider.build_request_body("", &messages, &[], false);
    assert_eq!(body["messages"][0]["content"], "ctx\n\nhello");
}

#[test]
fn openai_request_body_simple() {
    let provider = {
        let api_key: String = "test-key".to_string();
        OpenAiChatCompletionsProvider::from_settings(
            api_key.clone(),
            crate::ProviderBuilder::new(
                meka_base::config::Backend::OpenAiChatCompletions,
                meka_store::AuthCredential::ApiKey(api_key),
                "gpt-4o".to_string(),
            )
            .base_url(None)
            .effort(None)
            .max_output_tokens(None),
        )
    }
    .expect("build test provider");

    let messages = vec![Message::user("hello")];
    let body = provider.build_request_body("system prompt", &messages, &[], false);

    assert_eq!(body["model"], "gpt-4o");
    assert_eq!(body["stream"], false);

    let openai_messages = body["messages"]
        .as_array()
        .expect("messages should be array");
    assert_eq!(openai_messages.len(), 2);
    assert_eq!(openai_messages[0]["role"], "system");
    assert_eq!(openai_messages[0]["content"], "system prompt");
    assert_eq!(openai_messages[1]["role"], "user");
    assert_eq!(openai_messages[1]["content"], "hello");
}

#[test]
fn openai_request_body_user_image_uses_content_array() {
    let provider = {
        let api_key: String = "test-key".to_string();
        OpenAiChatCompletionsProvider::from_settings(
            api_key.clone(),
            crate::ProviderBuilder::new(
                meka_base::config::Backend::OpenAiChatCompletions,
                meka_store::AuthCredential::ApiKey(api_key),
                "gpt-4o".to_string(),
            )
            .base_url(None)
            .effort(None)
            .max_output_tokens(None),
        )
    }
    .expect("build test provider");
    let message = Message::user_with_images("what is this", vec![
        meka_base::image::ImageSource::Base64 {
            media_type: "image/png".to_string(),
            data: "QUJD".to_string(),
        },
    ]);
    let body = provider.build_request_body("", &[message], &[], false);
    let user = &body["messages"].as_array().expect("messages")[0];
    assert_eq!(user["role"], "user");
    let parts = user["content"].as_array().expect("content array");
    assert_eq!(parts[0]["type"], "text");
    assert_eq!(parts[0]["text"], "what is this");
    assert_eq!(parts[1]["type"], "image_url");
    assert_eq!(parts[1]["image_url"]["url"], "data:image/png;base64,QUJD");
}

/// A profile that states `max_request_bytes` is held to it here too. This backend renders a
/// tool-result image as the text `[Image]`, so there is nothing for the redaction to remove;
/// what the ceiling still buys is the refusal: a body the endpoint would reject is refused
/// before the send as `InvalidRequest`, which the turn answers by degrading its own
/// attachments instead of failing every later turn against the same body. Without a ceiling
/// the body is sent as built.
#[test]
fn a_stated_ceiling_refuses_an_oversize_body_here_too() {
    let with_ceiling = |max_request_bytes: Option<usize>| {
        let api_key: String = "test-key".to_string();
        OpenAiChatCompletionsProvider::from_settings(
            api_key.clone(),
            crate::ProviderBuilder::new(
                meka_base::config::Backend::OpenAiChatCompletions,
                meka_store::AuthCredential::ApiKey(api_key),
                "gpt-4o".to_string(),
            )
            .base_url(None)
            .effort(None)
            .max_output_tokens(None)
            .max_request_bytes(max_request_bytes),
        )
        .expect("build test provider")
    };
    let image = "A".repeat(8_000);
    let messages = vec![Message::user_with_images("what is this", vec![
        meka_base::image::ImageSource::Base64 {
            media_type: "image/png".to_string(),
            data: image.clone(),
        },
    ])];

    let refused = with_ceiling(Some(4_000))
        .request_body_within_budget("", &messages, &[], false)
        .expect_err("the newest message's image cannot be redacted, so the ceiling refuses");
    // Meka's own ceiling, so `RequestTooLarge` rather than the provider's `InvalidRequest`;
    // both arm the degrade-and-retry, and only one of them claims an upstream judged this.
    assert!(
        matches!(refused, MekaError::RequestTooLarge(_)),
        "the refusal arms the degrade-and-retry: {refused:?}"
    );

    let (body, notice) = with_ceiling(None)
        .request_body_within_budget("", &messages, &[], false)
        .expect("no ceiling, no refusal");
    assert!(body.contains(&image), "sent as built without a ceiling");
    assert!(notice.is_none());
}

#[test]
fn openai_request_body_max_output_tokens_override_without_effort() {
    // No reasoning_effort, but an explicit cap: `max_completion_tokens` is set.
    let provider = {
        let api_key: String = "test-key".to_string();
        OpenAiChatCompletionsProvider::from_settings(
            api_key.clone(),
            crate::ProviderBuilder::new(
                meka_base::config::Backend::OpenAiChatCompletions,
                meka_store::AuthCredential::ApiKey(api_key),
                "gpt-4o".to_string(),
            )
            .base_url(None)
            .effort(None)
            .max_output_tokens(Some(8_000)),
        )
    }
    .expect("build test provider");
    let body = provider.build_request_body("", &[Message::user("hi")], &[], false);
    assert_eq!(body["max_completion_tokens"], 8_000);
}

/// `effort` alone sends no output cap: the endpoint's default is its own fact, and a guessed
/// 32k floor would be refused by every model with a smaller cap.
#[test]
fn openai_request_body_effort_alone_sends_no_output_cap() {
    let provider = {
        let api_key: String = "test-key".to_string();
        OpenAiChatCompletionsProvider::from_settings(
            api_key.clone(),
            crate::ProviderBuilder::new(
                meka_base::config::Backend::OpenAiChatCompletions,
                meka_store::AuthCredential::ApiKey(api_key),
                "gpt-5".to_string(),
            )
            .base_url(None)
            .effort(Some("high".to_string()))
            .max_output_tokens(None),
        )
    }
    .expect("build test provider");
    let body = provider.build_request_body("", &[Message::user("hi")], &[], false);
    assert_eq!(body["reasoning_effort"], "high");
    assert!(body.get("max_completion_tokens").is_none(), "{body}");
}

#[test]
fn openai_request_body_max_output_tokens_override_wins_over_effort_default() {
    // With effort and a profile cap, the cap is sent alongside.
    let provider = {
        let api_key: String = "test-key".to_string();
        OpenAiChatCompletionsProvider::from_settings(
            api_key.clone(),
            crate::ProviderBuilder::new(
                meka_base::config::Backend::OpenAiChatCompletions,
                meka_store::AuthCredential::ApiKey(api_key),
                "gpt-5".to_string(),
            )
            .base_url(None)
            .effort(Some("high".to_string()))
            .max_output_tokens(Some(120_000)),
        )
    }
    .expect("build test provider");
    let body = provider.build_request_body("", &[Message::user("hi")], &[], false);
    assert_eq!(body["max_completion_tokens"], 120_000);
    assert_eq!(body["reasoning_effort"], "high");
}

#[test]
fn openai_request_body_no_cap_without_effort_or_override() {
    let provider = {
        let api_key: String = "test-key".to_string();
        OpenAiChatCompletionsProvider::from_settings(
            api_key.clone(),
            crate::ProviderBuilder::new(
                meka_base::config::Backend::OpenAiChatCompletions,
                meka_store::AuthCredential::ApiKey(api_key),
                "gpt-4o".to_string(),
            )
            .base_url(None)
            .effort(None)
            .max_output_tokens(None),
        )
    }
    .expect("build test provider");
    let body = provider.build_request_body("", &[Message::user("hi")], &[], false);
    assert!(body.get("max_completion_tokens").is_none());
}

#[test]
fn an_unconfigured_profile_sends_no_reasoning_effort_whatever_the_model() {
    // Recognized reasoning model or local weights, the answer is the same: OpenAI owns the
    // default and Meka asks for it by omitting the field.
    for model in ["gpt-6-astra", "o3", "llama3.1"] {
        let provider = {
            let api_key: String = "test-key".to_string();
            OpenAiChatCompletionsProvider::from_settings(
                api_key.clone(),
                crate::ProviderBuilder::new(
                    meka_base::config::Backend::OpenAiChatCompletions,
                    meka_store::AuthCredential::ApiKey(api_key),
                    model.to_string(),
                )
                .base_url(None)
                .effort(None)
                .max_output_tokens(None),
            )
        }
        .expect("build test provider");
        let body = provider.build_request_body("", &[Message::user("hi")], &[], false);
        assert!(body.get("reasoning_effort").is_none(), "{model}");
    }
    // A configured value is absolute, including on a model Meka does not recognize.
    let configured = {
        let api_key: String = "test-key".to_string();
        OpenAiChatCompletionsProvider::from_settings(
            api_key.clone(),
            crate::ProviderBuilder::new(
                meka_base::config::Backend::OpenAiChatCompletions,
                meka_store::AuthCredential::ApiKey(api_key),
                "llama3.1".to_string(),
            )
            .base_url(None)
            .effort(Some("low".to_string()))
            .max_output_tokens(None),
        )
    }
    .expect("build test provider");
    let body = configured.build_request_body("", &[Message::user("hi")], &[], false);
    assert_eq!(body["reasoning_effort"], "low");
}

#[test]
fn openai_request_body_with_tools() {
    let provider = {
        let api_key: String = "test-key".to_string();
        OpenAiChatCompletionsProvider::from_settings(
            api_key.clone(),
            crate::ProviderBuilder::new(
                meka_base::config::Backend::OpenAiChatCompletions,
                meka_store::AuthCredential::ApiKey(api_key),
                "gpt-4o".to_string(),
            )
            .base_url(None)
            .effort(None)
            .max_output_tokens(None),
        )
    }
    .expect("build test provider");

    let tools = vec![ToolDefinition::new(
        "file_read".to_string(),
        "Read a file".to_string(),
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": { "type": "string" }
            },
            "required": ["path"]
        }),
    )];

    let body = provider.build_request_body("", &[], &tools, false);
    let openai_tools = body["tools"].as_array().expect("tools should be array");
    assert_eq!(openai_tools.len(), 1);
    assert_eq!(openai_tools[0]["type"], "function");
    assert_eq!(openai_tools[0]["function"]["name"], "file_read");
}

#[test]
fn openai_request_body_with_tool_calls() {
    let provider = {
        let api_key: String = "test-key".to_string();
        OpenAiChatCompletionsProvider::from_settings(
            api_key.clone(),
            crate::ProviderBuilder::new(
                meka_base::config::Backend::OpenAiChatCompletions,
                meka_store::AuthCredential::ApiKey(api_key),
                "gpt-4o".to_string(),
            )
            .base_url(None)
            .effort(None)
            .max_output_tokens(None),
        )
    }
    .expect("build test provider");

    let messages = vec![
        Message::user("read /tmp/test.txt"),
        Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: "call_1".to_string(),
                name: "file_read".to_string(),
                input: serde_json::json!({"path": "/tmp/test.txt"}),
                unparsed: None,
                provider_fields: None,
            }],
            provider_fields: None,
        },
        Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: "call_1".to_string(),
                content: vec![ToolResultContent::Text {
                    text: "file contents here".to_string(),
                }],
                is_error: false,
                display: None,
            }],
            provider_fields: None,
        },
    ];

    let body = provider.build_request_body("", &messages, &[], false);
    let openai_messages = body["messages"]
        .as_array()
        .expect("messages should be array");

    assert_eq!(openai_messages[0]["role"], "user");
    assert_eq!(openai_messages[1]["role"], "assistant");
    assert!(openai_messages[1].get("tool_calls").is_some());
    assert_eq!(openai_messages[2]["role"], "tool");
    assert_eq!(openai_messages[2]["tool_call_id"], "call_1");
}

/// An inbox item read at a round boundary is text beside the round's tool results. This wire
/// has no room for it inside a `tool` message, so it follows them as a `user` message.
#[test]
fn text_beside_tool_results_follows_the_tool_messages_as_a_user_message() {
    let provider = {
        let api_key: String = "test-key".to_string();
        OpenAiChatCompletionsProvider::from_settings(
            api_key.clone(),
            crate::ProviderBuilder::new(
                meka_base::config::Backend::OpenAiChatCompletions,
                meka_store::AuthCredential::ApiKey(api_key),
                "gpt-4o".to_string(),
            )
            .base_url(None)
            .effort(None)
            .max_output_tokens(None),
        )
    }
    .expect("build test provider");
    let messages = vec![
        Message::user("read /tmp/test.txt"),
        Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: "call_1".to_string(),
                name: "file_read".to_string(),
                input: serde_json::json!({"path": "/tmp/test.txt"}),
                unparsed: None,
                provider_fields: None,
            }],
            provider_fields: None,
        },
        Message {
            role: Role::User,
            content: vec![
                ContentBlock::ToolResult {
                    tool_use_id: "call_1".to_string(),
                    content: vec![ToolResultContent::Text {
                        text: "file contents here".to_string(),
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
        },
    ];

    let body = provider.build_request_body("", &messages, &[], false);
    let openai_messages = body["messages"]
        .as_array()
        .expect("messages should be array");

    assert_eq!(openai_messages[2]["role"], "tool");
    assert_eq!(openai_messages[2]["tool_call_id"], "call_1");
    assert_eq!(openai_messages[3]["role"], "user");
    assert_eq!(
        openai_messages[3]["content"],
        "[Message from test, arrived now]\nalso, what is 17*3?"
    );
    assert_eq!(
        openai_messages.len(),
        4,
        "tool results alone add no user message"
    );
}

#[test]
fn openai_parse_non_streaming_text() {
    let provider = {
        let api_key: String = "test-key".to_string();
        OpenAiChatCompletionsProvider::from_settings(
            api_key.clone(),
            crate::ProviderBuilder::new(
                meka_base::config::Backend::OpenAiChatCompletions,
                meka_store::AuthCredential::ApiKey(api_key),
                "gpt-4o".to_string(),
            )
            .base_url(None)
            .effort(None)
            .max_output_tokens(None),
        )
    }
    .expect("build test provider");

    let response = serde_json::json!({
        "choices": [{
            "message": {
                "role": "assistant",
                "content": "Hello there!"
            },
            "finish_reason": "stop"
        }]
    });

    let (message, stop, _) = provider
        .parse_non_streaming_response(&response)
        .expect("should parse");

    assert_eq!(message.text_content(), "Hello there!");
    assert_eq!(stop.reason, StopReason::EndTurn);
}

#[test]
fn openai_parse_non_streaming_tool_call() {
    let provider = {
        let api_key: String = "test-key".to_string();
        OpenAiChatCompletionsProvider::from_settings(
            api_key.clone(),
            crate::ProviderBuilder::new(
                meka_base::config::Backend::OpenAiChatCompletions,
                meka_store::AuthCredential::ApiKey(api_key),
                "gpt-4o".to_string(),
            )
            .base_url(None)
            .effort(None)
            .max_output_tokens(None),
        )
    }
    .expect("build test provider");

    let response = serde_json::json!({
        "choices": [{
            "message": {
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": "call_abc",
                    "type": "function",
                    "function": {
                        "name": "file_read",
                        "arguments": "{\"path\":\"/tmp/test.txt\"}"
                    }
                }]
            },
            "finish_reason": "tool_calls"
        }]
    });

    let (message, stop, _) = provider
        .parse_non_streaming_response(&response)
        .expect("should parse");

    assert_eq!(stop.reason, StopReason::ToolUse);
    let tool_uses = message.tool_uses();
    assert_eq!(tool_uses.len(), 1);

    if let ContentBlock::ToolUse {
        id, name, input, ..
    } = &tool_uses[0]
    {
        assert_eq!(id, "call_abc");
        assert_eq!(name, "file_read");
        assert_eq!(input["path"], "/tmp/test.txt");
    } else {
        panic!("expected ToolUse block");
    }
}

#[test]
fn openai_parse_non_streaming_malformed_tool_args() {
    let provider = {
        let api_key: String = "test-key".to_string();
        OpenAiChatCompletionsProvider::from_settings(
            api_key.clone(),
            crate::ProviderBuilder::new(
                meka_base::config::Backend::OpenAiChatCompletions,
                meka_store::AuthCredential::ApiKey(api_key),
                "gpt-4o".to_string(),
            )
            .base_url(None)
            .effort(None)
            .max_output_tokens(None),
        )
    }
    .expect("build test provider");

    let response = serde_json::json!({
        "choices": [{
            "message": {
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": "call_bad",
                    "type": "function",
                    "function": {
                        "name": "file_read",
                        "arguments": "{not valid json"
                    }
                }]
            },
            "finish_reason": "tool_calls"
        }]
    });

    let (message, ..) = provider
        .parse_non_streaming_response(&response)
        .expect("envelope should parse even with bad tool args");

    let tool_uses = message.tool_uses();
    assert_eq!(tool_uses.len(), 1);
    if let ContentBlock::ToolUse {
        input, unparsed, ..
    } = &tool_uses[0]
    {
        assert_eq!(input, &serde_json::json!({}));
        let unparsed = unparsed.as_ref().expect("malformed arguments are refused");
        assert_eq!(unparsed.text.as_deref(), Some("{not valid json"));
        assert!(unparsed.error.starts_with("invalid JSON arguments"));
    } else {
        panic!("expected ToolUse block");
    }
}

#[test]
fn openai_parse_missing_message_in_choice() {
    let provider = {
        let api_key: String = "test-key".to_string();
        OpenAiChatCompletionsProvider::from_settings(
            api_key.clone(),
            crate::ProviderBuilder::new(
                meka_base::config::Backend::OpenAiChatCompletions,
                meka_store::AuthCredential::ApiKey(api_key),
                "gpt-4o".to_string(),
            )
            .base_url(None)
            .effort(None)
            .max_output_tokens(None),
        )
    }
    .expect("build test provider");

    let response = serde_json::json!({
        "choices": [{
            "finish_reason": "stop"
        }]
    });

    let result = provider.parse_non_streaming_response(&response);
    assert!(result.is_err());
}

/// A call the spec does not allow, without its `id`, its `function.name` or its `type`, of a type
/// Meka declares no tool of, or with the name and arguments beside `function` rather than in it, is
/// kept as it came and never run, and the reply still parses.
#[test]
fn a_whole_call_the_spec_does_not_allow_is_kept_and_not_run() {
    let provider = provider_for_test();
    for call in [
        serde_json::json!({"type": "function", "function": {"name": "file_read", "arguments": "{}"}}),
        serde_json::json!({"id": "call_abc", "type": "function", "function": {"arguments": "{}"}}),
        serde_json::json!({"id": "call_abc", "function": {"name": "file_read", "arguments": "{}"}}),
        serde_json::json!({"id": "call_abc", "type": "custom",
            "function": {"name": "file_read", "arguments": "{}"}}),
        serde_json::json!({"id": "call_abc", "type": "function", "name": "file_read",
            "arguments": "{\"path\":\"/tmp/test.txt\"}"}),
        serde_json::json!({"id": "call_abc", "type": "function", "arguments": "{}"}),
    ] {
        let response = serde_json::json!({
            "choices": [{
                "message": {"role": "assistant", "content": null, "tool_calls": [call.clone()]},
                "finish_reason": "tool_calls"
            }]
        });
        let (message, stop, _) = provider
            .parse_non_streaming_response(&response)
            .expect("parses");
        assert!(message.tool_uses().is_empty(), "{call}");
        assert!(
            matches!(&message.content[..], [ContentBlock::Unrecognized { parts }] if parts == std::slice::from_ref(&call)),
            "{call}: {:?}",
            message.content
        );
        assert_eq!(stop.reason, StopReason::ToolUse, "{call}");
    }
}

#[test]
fn openai_tool_definitions_use_standard_chat_completions_format() {
    let provider = {
        let api_key: String = "test-key".to_string();
        OpenAiChatCompletionsProvider::from_settings(
            api_key.clone(),
            crate::ProviderBuilder::new(
                meka_base::config::Backend::OpenAiChatCompletions,
                meka_store::AuthCredential::ApiKey(api_key),
                "gpt-4o".to_string(),
            )
            .base_url(None)
            .effort(None)
            .max_output_tokens(None),
        )
    }
    .expect("build test provider");

    let tools = vec![ToolDefinition::new(
        "file_write".to_string(),
        "Create or overwrite a file".to_string(),
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": { "type": "string" },
                "content": { "type": "string" }
            },
            "required": ["path", "content"]
        }),
    )];

    let body = provider.build_request_body("", &[], &tools, false);
    let openai_tools = body["tools"].as_array().expect("tools should be array");

    assert_eq!(openai_tools[0]["type"], "function");
    assert_eq!(openai_tools[0]["function"]["name"], "file_write");
    assert_eq!(
        openai_tools[0]["function"]["description"],
        "Create or overwrite a file"
    );
    assert!(openai_tools[0]["function"].get("parameters").is_some());

    // Top-level name/description/parameters must NOT be present to avoid triggering Responses
    // API strict validation on OpenAI/OpenRouter
    assert!(openai_tools[0].get("name").is_none());
    assert!(openai_tools[0].get("description").is_none());
    assert!(openai_tools[0].get("parameters").is_none());
}

/// An error object in a 200 stream ends the turn as a failure. Read past, it would leave the
/// partial answer committed as complete with no error and no retry. The read loop announces the
/// failure on the channel; this asserts the classification it hands back.
#[tokio::test]
async fn an_error_object_mid_stream_fails_the_turn() {
    let (sender, _receiver) = mpsc::channel::<StreamEvent>(8);
    let outcome = handle_stream_chunk(
        &serde_json::json!({"error": {"message": "upstream capacity", "type": "server_error"}}),
        &mut ChatCompletionsStream::default(),
        &sender,
    )
    .await;
    assert!(
        matches!(
            outcome,
            ChunkOutcome::Fail(MekaError::RetryableProvider { .. })
        ),
        "a server_error is the transient kind: {outcome:?}"
    );
}

/// An error frame past the bound is cut in the message, and goes to the log whole, as the cut
/// says.
#[tokio::test]
async fn an_error_frame_goes_to_the_log_whole() {
    let logs = meka_base::streams::capture::capture_logs(tracing::Level::DEBUG);
    let cause = "c".repeat(meka_base::error::RELAYED_BODY_BYTES);
    let (sender, _receiver) = mpsc::channel::<StreamEvent>(8);
    let outcome = handle_stream_chunk(
        &serde_json::json!({"error": {"message": "Provider returned error", "code": 400,
            "metadata": {"raw": cause}}}),
        &mut ChatCompletionsStream::default(),
        &sender,
    )
    .await;
    assert!(
        matches!(&outcome, ChunkOutcome::Fail(MekaError::Provider(message))
            if message.ends_with(meka_base::error::TRUNCATION_MARKER)),
        "{outcome:?}"
    );
    assert!(
        logs.logged().contains(&cause),
        "the log holds what the message cut"
    );
}

/// A tool call whose id arrives after its first arguments, or never, is still one call.
#[tokio::test]
async fn a_tool_call_is_accumulated_before_its_id_arrives() {
    let (_events, accumulators, _) = drive_chunks(&[
        serde_json::json!({"choices": [{"index": 0, "delta": {"tool_calls": [{
            "index": 0, "type": "function",
            "function": {"name": "file_read", "arguments": "{\"path\":"}
        }]}}]}),
        serde_json::json!({"choices": [{"index": 0, "delta": {"tool_calls": [{
            "index": 0, "id": "call_1", "function": {"arguments": " \"a.txt\"}"}
        }]}}]}),
    ])
    .await;
    let accumulator = accumulators.get(&0).expect("one call accumulated");
    assert_eq!(accumulator.id.as_deref(), Some("call_1"));
    assert_eq!(accumulator.name.as_deref(), Some("file_read"));
    assert_eq!(accumulator.arguments, "{\"path\": \"a.txt\"}");
}

/// A call fragment without the `index` the spec places it by, or with one that is no index of a
/// list, is kept as it came, each one whole, and opens no call to run.
#[tokio::test]
async fn a_call_fragment_with_no_usable_index_is_kept_and_not_run() {
    let fragments = [
        serde_json::json!({"id": "call_a", "type": "function",
            "function": {"name": "file_read", "arguments": "{\"a\":1}"}}),
        serde_json::json!({"id": "call_b", "type": "function",
            "function": {"name": "file_read", "arguments": "{\"b\":2}"}}),
        serde_json::json!({"index": -1, "id": "call_c", "type": "function",
            "function": {"name": "file_read", "arguments": "{\"c\":3}"}}),
    ];
    let (events, accumulators, _) = drive_chunks(
        &fragments
            .iter()
            .map(|fragment| {
                serde_json::json!({"choices": [{"index": 0, "delta": {"tool_calls": [fragment]}}]})
            })
            .collect::<Vec<_>>(),
    )
    .await;
    assert!(accumulators.is_empty(), "no call opened");
    let kept: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            StreamEvent::Unrecognized(value) => Some(value.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(kept, fragments);
}

/// The `tool` message has no `is_error` field in this API; a strict endpoint rejects the
/// request for one, and only on the turns where a tool failed.
#[test]
fn a_failed_tool_result_carries_no_is_error_key() {
    let provider = {
        let api_key: String = "key".to_string();
        OpenAiChatCompletionsProvider::from_settings(
            api_key.clone(),
            crate::ProviderBuilder::new(
                meka_base::config::Backend::OpenAiChatCompletions,
                meka_store::AuthCredential::ApiKey(api_key),
                "gpt-4o".to_string(),
            )
            .base_url(None)
            .effort(None)
            .max_output_tokens(None),
        )
    }
    .expect("provider");
    let messages = vec![
        Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: "call_1".to_string(),
                name: "file_read".to_string(),
                input: serde_json::json!({"path": "x"}),
                unparsed: None,
                provider_fields: None,
            }],
            provider_fields: None,
        },
        Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: "call_1".to_string(),
                content: vec![ToolResultContent::Text {
                    text: "Error: no such file".to_string(),
                }],
                is_error: true,
                display: None,
            }],
            provider_fields: None,
        },
    ];
    let body = provider.build_request_body("system", &messages, &[], false);
    let tool_message = body["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .find(|message| message["role"] == "tool")
        .expect("the tool message");
    assert!(tool_message.get("is_error").is_none(), "{tool_message}");
    assert_eq!(tool_message["content"], "Error: no such file");
}
