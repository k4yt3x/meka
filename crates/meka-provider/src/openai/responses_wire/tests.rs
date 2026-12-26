use meka_base::{conversation::ToolResultContent, error::MekaError};

use super::*;
use crate::LOAD_TOOL_NAME;

/// The origin every sealed block these tests write records, as ChatGPT's would.
const CHATGPT_ORIGIN: &str = "https://chatgpt.com";

/// An appending request with nothing deferred, which is what most of these tests build.
fn build_request_body(
    model: &str,
    system_prompt: &str,
    messages: &[Message],
    tools: &[ToolDefinition],
    reasoning_effort: Option<&str>,
    max_output_tokens: Option<u64>,
    stream: bool,
) -> serde_json::Value {
    build_request_body_for(
        DeferredToolDelivery::Appended,
        &[],
        model,
        system_prompt,
        messages,
        tools,
        reasoning_effort,
        max_output_tokens,
        stream,
        Some(CHATGPT_ORIGIN),
    )
}

/// What Meka writes into a conversation reaches this wire rendered: the summary, a note behind
/// Meka's label, a call's arguments as the model sent them, which the spec defines as a
/// string, and a result's caption and large output's reference.
#[test]
fn what_meka_wrote_reaches_the_wire_rendered() {
    let body = build_request_body(
        "gpt-5",
        "",
        &Message::typed_content_for_test(),
        &[],
        None,
        None,
        true,
    );
    let sent = body["input"].to_string();
    for needle in [
        "the summary",
        "[Meka harness] the note",
        r#""arguments":"{\"path\": ""#,
        "[Meka harness] the schema note",
        "[Image: a.png]",
        "<large-output name=\\\"the_entry\\\"",
    ] {
        assert!(sent.contains(needle), "{needle} is not sent: {sent}");
    }
}

/// An invocation and an attached resource are text on this wire, in the order the message
/// holds them, so the model reads the skill's body and the file among the words.
#[test]
fn an_invocation_and_a_resource_are_read_in_place() {
    let body = build_request_body(
        "gpt-5",
        "",
        &[Message::invoked_with_a_resource_for_test()],
        &[],
        None,
        None,
        true,
    );
    let sent = body["input"].to_string();
    let at = |needle: &str| {
        sent.find(needle)
            .unwrap_or_else(|| panic!("{needle} is not sent: {sent}"))
    };
    assert!(at("the skill's body") < at("compare "), "{sent}");
    assert!(at("compare ") < at("fn a() {}"), "{sent}");
    assert!(at("fn a() {}") < at(" with the old one"), "{sent}");
}

#[test]
fn a_minimal_request_body_states_only_the_defaults() {
    let body = build_request_body("gpt-5", "", &[Message::user("hi")], &[], None, None, true);
    assert_eq!(body["model"], "gpt-5");
    assert_eq!(body["stream"], true);
    assert_eq!(body["tool_choice"], "auto");
    assert!(body.get("parallel_tool_calls").is_none());
    assert_eq!(body["store"], false);
    assert!(body.get("instructions").is_none());
    assert!(body.get("tools").is_none());
    assert!(body.get("reasoning").is_none());
}

/// The context block and the words are two `input_text` parts in order, the context first.
#[test]
fn the_context_block_precedes_the_words() {
    let body = build_request_body(
        "gpt-5",
        "",
        &[Message::user_turn("ctx", "hello", Vec::new())],
        &[],
        None,
        None,
        true,
    );
    let parts = body["input"][0]["content"]
        .as_array()
        .expect("content parts");
    assert_eq!(parts.len(), 2, "{parts:?}");
    assert_eq!(
        parts[0],
        serde_json::json!({"type": "input_text", "text": "ctx"})
    );
    assert_eq!(
        parts[1],
        serde_json::json!({"type": "input_text", "text": "hello"})
    );
}

#[test]
fn request_body_includes_instructions_when_system_prompt_set() {
    let body = build_request_body(
        "gpt-5",
        "be helpful",
        &[Message::user("hi")],
        &[],
        None,
        None,
        true,
    );
    assert_eq!(body["instructions"], "be helpful");
}

#[test]
fn request_body_user_message_uses_input_text() {
    let body = build_request_body(
        "gpt-5",
        "",
        &[Message::user("hello")],
        &[],
        None,
        None,
        true,
    );
    let input = body["input"].as_array().expect("input array");
    assert_eq!(input.len(), 1);
    assert_eq!(input[0]["type"], "message");
    assert_eq!(input[0]["role"], "user");
    assert_eq!(input[0]["content"][0]["type"], "input_text");
    assert_eq!(input[0]["content"][0]["text"], "hello");
}

#[test]
fn request_body_assistant_text_uses_output_text() {
    let messages = vec![
        Message::user("a"),
        Message::assistant_text("b"),
        Message::user("c"),
    ];
    let body = build_request_body("gpt-5", "", &messages, &[], None, None, true);
    let input = body["input"].as_array().expect("input array");
    assert_eq!(input.len(), 3);
    assert_eq!(input[1]["role"], "assistant");
    assert_eq!(input[1]["content"][0]["type"], "output_text");
    assert_eq!(input[1]["content"][0]["text"], "b");
}

/// An inbox item read at a round boundary is text beside the round's tool results: every
/// `function_call_output` first, then one user item, in that order, or the API complains that
/// a call has no output.
#[test]
fn text_beside_tool_results_becomes_a_user_item_after_the_outputs() {
    let messages = vec![
        Message::user("read /tmp/x"),
        Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: "call_abc".to_string(),
                name: "file_read".to_string(),
                input: serde_json::json!({"path": "/tmp/x"}),
                unparsed: None,
                provider_fields: None,
            }],
            provider_fields: None,
        },
        Message {
            role: Role::User,
            content: vec![
                ContentBlock::ToolResult {
                    tool_use_id: "call_abc".to_string(),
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
        },
    ];

    let body = build_request_body("gpt-5", "", &messages, &[], None, None, true);
    let input = body["input"].as_array().expect("input array");

    assert_eq!(input[2]["type"], "function_call_output");
    assert_eq!(input[2]["call_id"], "call_abc");
    assert_eq!(input[3]["type"], "message");
    assert_eq!(input[3]["role"], "user");
    assert_eq!(
        input[3]["content"][0]["text"],
        "[Message from test, arrived now]\nalso, what is 17*3?"
    );
    assert_eq!(input.len(), 4);
}

#[test]
fn request_body_tool_use_emits_function_call_item() {
    let messages = vec![
        Message::user("read /tmp/x"),
        Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: "call_abc".to_string(),
                name: "file_read".to_string(),
                input: serde_json::json!({"path": "/tmp/x"}),
                unparsed: None,
                provider_fields: None,
            }],
            provider_fields: None,
        },
        Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: "call_abc".to_string(),
                content: vec![ToolResultContent::Text {
                    text: "contents".to_string(),
                }],
                is_error: false,
                display: None,
            }],
            provider_fields: None,
        },
    ];

    let body = build_request_body("gpt-5", "", &messages, &[], None, None, true);
    let input = body["input"].as_array().expect("input array");

    // [0] user message, [1] function_call, [2] function_call_output
    assert_eq!(input[1]["type"], "function_call");
    assert_eq!(input[1]["name"], "file_read");
    assert_eq!(input[1]["call_id"], "call_abc");
    // arguments must be a JSON string, not a parsed object
    assert!(input[1]["arguments"].is_string());

    assert_eq!(input[2]["type"], "function_call_output");
    assert_eq!(input[2]["call_id"], "call_abc");
    assert_eq!(input[2]["output"], "contents");
}

#[test]
fn request_body_tools_use_responses_api_flat_shape() {
    let tools = vec![ToolDefinition::new(
        "demo",
        "A demo tool",
        serde_json::json!({"type": "object", "properties": {}}),
    )];
    let body = build_request_body("gpt-5", "", &[], &tools, None, None, true);
    let tools_arr = body["tools"].as_array().expect("tools");
    assert_eq!(tools_arr[0]["type"], "function");
    // Top-level `name` / `description` / `parameters` (NOT wrapped under a `function` object
    // like Chat Completions). This is the Responses API shape.
    assert_eq!(tools_arr[0]["name"], "demo");
    assert_eq!(tools_arr[0]["description"], "A demo tool");
    assert!(tools_arr[0].get("parameters").is_some());
    assert!(tools_arr[0].get("function").is_none());
}

/// The shared body carries only what every Responses implementation understands.
///
/// `include` is an OpenAI extension, so it is not the protocol's to add: `openai-responses`
/// reaches servers where an unrecognized field is a rejected request. The subscription backend
/// opts in explicitly, and its half of this split is asserted alongside.
#[test]
fn the_shared_body_asks_for_reasoning_but_never_for_an_openai_extension() {
    let mut body = build_request_body(
        "gpt-5",
        "",
        &[Message::user("think hard")],
        &[],
        Some("high"),
        None,
        true,
    );
    assert_eq!(body["reasoning"]["effort"], "high");
    assert!(body.get("include").is_none(), "{body}");

    // The subscription backend adds it, so reasoning survives a stateless round trip against
    // ChatGPT, whose support for it is a fact rather than a guess.
    include_encrypted_reasoning(&mut body);
    let include = body["include"].as_array().expect("include");
    assert!(
        include
            .iter()
            .any(|value| value == "reasoning.encrypted_content")
    );
}

#[test]
fn request_body_user_image_emits_input_image() {
    let message =
        Message::user_with_images("describe", vec![meka_base::image::ImageSource::Base64 {
            media_type: "image/png".to_string(),
            data: "QUJD".to_string(),
        }]);
    let body = build_request_body("gpt-5", "", &[message], &[], None, None, true);
    let input = body["input"].as_array().expect("input array");
    let content = input[0]["content"].as_array().expect("content array");
    assert_eq!(content[0]["type"], "input_text");
    assert_eq!(content[0]["text"], "describe");
    assert_eq!(content[1]["type"], "input_image");
    assert_eq!(content[1]["image_url"], "data:image/png;base64,QUJD");
}

#[test]
fn request_body_sets_max_output_tokens_when_overridden() {
    let body = build_request_body(
        "gpt-5",
        "",
        &[Message::user("hi")],
        &[],
        None,
        Some(40_000),
        true,
    );
    assert_eq!(body["max_output_tokens"], 40_000);
}

#[test]
fn request_body_omits_max_output_tokens_when_unset() {
    let body = build_request_body("gpt-5", "", &[Message::user("hi")], &[], None, None, true);
    assert!(body.get("max_output_tokens").is_none());
}

#[test]
fn request_body_omits_reasoning_when_effort_unset() {
    let body = build_request_body("gpt-5", "", &[Message::user("hi")], &[], None, None, true);
    assert!(body.get("reasoning").is_none());
    assert!(body.get("include").is_none());
}

#[test]
fn request_body_user_message_with_tool_result_only_no_text_block() {
    // A user turn that's *only* a tool_result must produce only a function_call_output input
    // item, no empty user message.
    let messages = vec![Message {
        role: Role::User,
        content: vec![ContentBlock::ToolResult {
            tool_use_id: "call_1".to_string(),
            content: vec![ToolResultContent::Text {
                text: "result".to_string(),
            }],
            is_error: false,
            display: None,
        }],
        provider_fields: None,
    }];
    let body = build_request_body("gpt-5", "", &messages, &[], None, None, true);
    let input = body["input"].as_array().expect("input array");
    assert_eq!(input.len(), 1);
    assert_eq!(input[0]["type"], "function_call_output");
}

fn run_events(
    events: &[(&str, serde_json::Value)],
) -> (Vec<StreamEvent>, std::result::Result<(), MekaError>) {
    let mut state = SseState::default();
    let mut emitted = Vec::new();
    let mut outcome = Ok(());
    for (name, data) in events {
        match process_event(name, data, &mut state) {
            Ok(events) => emitted.extend(events),
            Err(error) => {
                // process_event still yields a StreamEvent::Error before
                // returning. Draining it via re-running with a fresh state
                // would be wrong; instead we capture both outcomes by
                // running once and then preserving the events that were
                // emitted before the error. For the error path the caller
                // populates `out` *and* returns Err, so the events the
                // caller would forward are already in `out` for the call
                // that errored. Re-process with a side-channel:
                if let Some(message) = error.to_string().strip_prefix("Provider error: ") {
                    emitted.push(StreamEvent::Error(message.to_string()));
                }
                outcome = Err(error);
                break;
            }
        }
        if state.finished {
            break;
        }
    }
    (emitted, outcome)
}

/// A frame is named by its payload, not by the SSE `event:` line.
///
/// OpenRouter sends bare `data:` frames. That is valid SSE and the Responses spec's own
/// discriminator is the payload's `type`; the `event:` line is an optional convenience, which
/// ChatGPT and OpenAI send beside it and an endpoint an API-key backend points at need not.
/// Keyed off the event name alone, every frame of such an endpoint looks unhandled, so a turn
/// that streams perfectly well dies with "stream ended before a terminal response event".
///
/// Both orderings are asserted, because reading only the payload would break the endpoints
/// that name the event and send a payload without one.
#[test]
fn a_frame_is_identified_by_its_payload_type_not_the_sse_event_name() {
    // How OpenRouter streams: bare `data:`, no event name, type in the payload.
    let bare = serde_json::json!({"type": "response.output_text.delta", "delta": "hi"});
    assert_eq!(frame_name(&bare, ""), "response.output_text.delta");

    // How ChatGPT streams: the event named and the payload agreeing.
    assert_eq!(
        frame_name(&bare, "response.output_text.delta"),
        "response.output_text.delta"
    );

    // A payload with no `type` still falls back to the event name, so an endpoint that names
    // the event and omits the field keeps working.
    let untyped = serde_json::json!({"delta": "hi"});
    assert_eq!(
        frame_name(&untyped, "response.output_text.delta"),
        "response.output_text.delta"
    );

    // And the name that comes out actually drives the decoder.
    let (emitted, _) = run_events(&[
        (
            "response.output_item.added",
            serde_json::json!({"output_index": 0, "item": {"type": "message"}}),
        ),
        (
            frame_name(&bare, ""),
            serde_json::json!({"output_index": 0, "content_index": 0, "delta": "hi"}),
        ),
    ]);
    assert!(
        matches!(emitted.as_slice(),
            [StreamEvent::ContentPart(0), StreamEvent::TextDelta(text)] if text == "hi"),
        "{emitted:?}"
    );
}

/// The message `events` fold to, as the turn folds them.
fn folded(events: Vec<StreamEvent>) -> Message {
    let mut accumulator = crate::MessageAccumulator::new();
    for event in events {
        accumulator.push(event);
    }
    accumulator.finish().message
}

/// Items that stream at once fold by their `output_index`, as the reference client folds
/// them: each call keeps its own id, name and arguments, and the reply lays them out in index
/// order.
#[test]
fn calls_that_stream_at_once_fold_by_their_output_index() {
    let call = |index: u64, id: &str, name: &str| {
        serde_json::json!({"output_index": index,
            "item": {"type": "function_call", "call_id": id, "name": name}})
    };
    let arguments =
        |index: u64, delta: &str| serde_json::json!({"output_index": index, "delta": delta});
    let (events, outcome) = run_events(&[
        ("response.output_item.added", call(0, "c0", "file_read")),
        ("response.output_item.added", call(1, "c1", "shell_execute")),
        (
            "response.function_call_arguments.delta",
            arguments(1, "{\"command\":"),
        ),
        (
            "response.function_call_arguments.delta",
            arguments(0, "{\"path\":"),
        ),
        (
            "response.function_call_arguments.delta",
            arguments(1, "\"ls\"}"),
        ),
        (
            "response.function_call_arguments.delta",
            arguments(0, "\"a\"}"),
        ),
        ("response.output_item.done", call(1, "c1", "shell_execute")),
        ("response.output_item.done", call(0, "c0", "file_read")),
        (
            "response.completed",
            serde_json::json!({"response": {"status": "completed"}}),
        ),
    ]);
    outcome.expect("clean stream");
    let message = folded(events);
    let calls: Vec<(&str, &str, &serde_json::Value)> = message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolUse {
                id, name, input, ..
            } => Some((id.as_str(), name.as_str(), input)),
            _ => None,
        })
        .collect();
    assert_eq!(calls, [
        ("c0", "file_read", &serde_json::json!({"path": "a"})),
        ("c1", "shell_execute", &serde_json::json!({"command": "ls"})),
    ]);
}

/// A reasoning item and a message that stream at once each keep their own words, and the
/// reply lays them out in index order.
#[test]
fn reasoning_and_a_message_that_stream_at_once_keep_their_own_words() {
    let (events, outcome) = run_events(&[
        (
            "response.output_item.added",
            serde_json::json!({"output_index": 0, "item": {"type": "reasoning", "id": "rs_1"}}),
        ),
        (
            "response.output_item.added",
            serde_json::json!({"output_index": 1, "item": {"type": "message"}}),
        ),
        (
            "response.reasoning_summary_part.added",
            serde_json::json!({"output_index": 0, "summary_index": 0}),
        ),
        (
            "response.output_text.delta",
            serde_json::json!({"output_index": 1, "content_index": 0, "delta": "The "}),
        ),
        (
            "response.reasoning_summary_text.delta",
            serde_json::json!({"output_index": 0, "summary_index": 0, "delta": "Plan "}),
        ),
        (
            "response.output_text.delta",
            serde_json::json!({"output_index": 1, "content_index": 0, "delta": "answer."}),
        ),
        (
            "response.reasoning_summary_text.delta",
            serde_json::json!({"output_index": 0, "summary_index": 0, "delta": "first."}),
        ),
        (
            "response.output_item.done",
            serde_json::json!({"output_index": 1, "item": {"type": "message", "role": "assistant",
                "content": [{"type": "output_text", "text": "The answer."}]}}),
        ),
        (
            "response.output_item.done",
            serde_json::json!({"output_index": 0, "item": {"type": "reasoning", "id": "rs_1",
                "summary": [{"type": "summary_text", "text": "Plan first."}]}}),
        ),
        (
            "response.completed",
            serde_json::json!({"response": {"status": "completed"}}),
        ),
    ]);
    outcome.expect("clean stream");
    let message = folded(events);
    let [
        ContentBlock::Thinking { parts, .. },
        ContentBlock::Text { text, .. },
    ] = message.content.as_slice()
    else {
        panic!("{:?}", message.content);
    };
    assert_eq!(
        meka_base::conversation::reasoning_text(parts),
        "Plan first."
    );
    assert_eq!(text, "The answer.");
}

/// An item's parts fold in their index order, as the reference client addresses them: a
/// message's later part that streams while an earlier one is open follows it, and so does a
/// reasoning summary's.
#[test]
fn an_item_s_parts_fold_in_their_index_order() {
    let text = |part: u64, delta: &str| serde_json::json!({"output_index": 0, "content_index": part, "delta": delta});
    let content = |part: u64| serde_json::json!({"output_index": 0, "content_index": part});
    let (events, outcome) = run_events(&[
        (
            "response.output_item.added",
            serde_json::json!({"output_index": 0, "item": {"type": "message"}}),
        ),
        ("response.content_part.added", content(0)),
        ("response.content_part.added", content(1)),
        ("response.output_text.delta", text(1, "world")),
        ("response.output_text.delta", text(0, "Hello ")),
        ("response.content_part.done", content(0)),
        ("response.content_part.done", content(1)),
        (
            "response.output_item.done",
            serde_json::json!({"output_index": 0, "item": {"type": "message", "role": "assistant"}}),
        ),
        (
            "response.completed",
            serde_json::json!({"response": {"status": "completed"}}),
        ),
    ]);
    outcome.expect("clean stream");
    let deltas: Vec<&str> = events
        .iter()
        .filter_map(|event| match event {
            StreamEvent::TextDelta(delta) => Some(delta.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(deltas, ["Hello ", "world"]);

    let summary = |part: u64| serde_json::json!({"output_index": 0, "summary_index": part});
    let words = |part: u64, delta: &str| serde_json::json!({"output_index": 0, "summary_index": part, "delta": delta});
    let (events, outcome) = run_events(&[
        (
            "response.output_item.added",
            serde_json::json!({"output_index": 0, "item": {"type": "reasoning", "id": "rs_1"}}),
        ),
        ("response.reasoning_summary_part.added", summary(0)),
        ("response.reasoning_summary_part.added", summary(1)),
        ("response.reasoning_summary_text.delta", words(1, "Second")),
        ("response.reasoning_summary_text.delta", words(0, "First")),
        ("response.reasoning_summary_part.done", summary(0)),
        ("response.reasoning_summary_part.done", summary(1)),
        (
            "response.output_item.done",
            serde_json::json!({"output_index": 0, "item": {"type": "reasoning", "id": "rs_1",
                "encrypted_content": "E"}}),
        ),
        (
            "response.completed",
            serde_json::json!({"response": {"status": "completed"}}),
        ),
    ]);
    outcome.expect("clean stream");
    let message = folded(events);
    let [ContentBlock::Thinking { parts, .. }] = message.content.as_slice() else {
        panic!("{:?}", message.content);
    };
    let parts: Vec<&str> = parts.iter().map(|part| part.text.as_str()).collect();
    assert_eq!(parts, ["First", "Second"]);
}

/// A reasoning item's summary and raw reasoning that stream at once each keep their own
/// words: one part streams at a time, and the other follows when it ends.
#[test]
fn a_summary_and_raw_reasoning_that_stream_at_once_keep_their_own_words() {
    let (events, outcome) = run_events(&[
        (
            "response.output_item.added",
            serde_json::json!({"output_index": 0, "item": {"type": "reasoning", "id": "rs_1"}}),
        ),
        (
            "response.reasoning_summary_part.added",
            serde_json::json!({"output_index": 0, "summary_index": 0}),
        ),
        (
            "response.reasoning_text.delta",
            serde_json::json!({"output_index": 0, "content_index": 0, "delta": "raw"}),
        ),
        (
            "response.reasoning_summary_text.delta",
            serde_json::json!({"output_index": 0, "summary_index": 0, "delta": "summary"}),
        ),
        (
            "response.reasoning_summary_part.done",
            serde_json::json!({"output_index": 0, "summary_index": 0}),
        ),
        (
            "response.output_item.done",
            serde_json::json!({"output_index": 0, "item": {"type": "reasoning", "id": "rs_1",
                "encrypted_content": "E"}}),
        ),
        (
            "response.completed",
            serde_json::json!({"response": {"status": "completed"}}),
        ),
    ]);
    outcome.expect("clean stream");
    let message = folded(events);
    let [ContentBlock::Thinking { parts, .. }] = message.content.as_slice() else {
        panic!("{:?}", message.content);
    };
    let parts: Vec<(meka_base::conversation::ReasoningKind, &str)> = parts
        .iter()
        .map(|part| (part.kind, part.text.as_str()))
        .collect();
    assert_eq!(parts, [
        (meka_base::conversation::ReasoningKind::Summary, "summary"),
        (meka_base::conversation::ReasoningKind::Reasoning, "raw"),
    ]);
}

/// An event of a kind its item does not have, or one for a part already whole, is a shape
/// the spec does not allow: kept as it came after the item, never read into it.
#[test]
fn an_event_its_item_or_part_does_not_take_is_kept_as_it_came() {
    let misplaced = serde_json::json!({"output_index": 0, "content_index": 0, "delta": "thought"});
    let late = serde_json::json!({"output_index": 0, "content_index": 0, "delta": " late"});
    let (events, outcome) = run_events(&[
        (
            "response.output_item.added",
            serde_json::json!({"output_index": 0, "item": {"type": "message"}}),
        ),
        ("response.reasoning_text.delta", misplaced.clone()),
        (
            "response.output_text.delta",
            serde_json::json!({"output_index": 0, "content_index": 0, "delta": "words"}),
        ),
        (
            "response.content_part.done",
            serde_json::json!({"output_index": 0, "content_index": 0}),
        ),
        ("response.output_text.delta", late.clone()),
        (
            "response.output_item.done",
            serde_json::json!({"output_index": 0, "item": {"type": "message", "role": "assistant"}}),
        ),
        (
            "response.completed",
            serde_json::json!({"response": {"status": "completed"}}),
        ),
    ]);
    outcome.expect("clean stream");
    let message = folded(events);
    assert!(
        matches!(message.content.as_slice(), [
            ContentBlock::Text { text, .. },
            ContentBlock::Unrecognized { parts },
        ] if text == "words" && *parts == [misplaced.clone(), late.clone()]),
        "{:?}",
        message.content
    );
}

/// An item that streams none of its words states them whole in its done item, which the
/// reply takes as the reference client takes it: a message's text and refusal, and a
/// reasoning item's summary.
#[test]
fn an_item_that_arrives_whole_in_its_done_keeps_its_words() {
    let (events, outcome) = run_events(&[
        (
            "response.output_item.done",
            serde_json::json!({"output_index": 0, "item": {"type": "reasoning", "id": "rs_1",
                "summary": [{"type": "summary_text", "text": "Plan."}]}}),
        ),
        (
            "response.output_item.done",
            serde_json::json!({"output_index": 1, "item": {"type": "message", "role": "assistant",
                "content": [{"type": "output_text", "text": "Whole."}]}}),
        ),
        (
            "response.output_item.done",
            serde_json::json!({"output_index": 2, "item": {"type": "message", "role": "assistant",
                "content": [{"type": "refusal", "refusal": "Not that."}]}}),
        ),
        (
            "response.completed",
            serde_json::json!({"response": {"status": "completed"}}),
        ),
    ]);
    outcome.expect("clean stream");
    let message = folded(events);
    let [
        ContentBlock::Thinking { parts, .. },
        ContentBlock::Text { text, .. },
        ContentBlock::Refusal { text: refusal, .. },
    ] = message.content.as_slice()
    else {
        panic!("{:?}", message.content);
    };
    assert_eq!(meka_base::conversation::reasoning_text(parts), "Plan.");
    assert_eq!(text, "Whole.");
    assert_eq!(refusal, "Not that.");
}

/// An event for an item that was never opened, or one naming no item, is a shape the spec
/// does not allow: kept as it came, never read as the reply's words.
#[test]
fn an_event_for_no_open_item_is_kept_as_it_came() {
    let stray = serde_json::json!({"output_index": 3, "content_index": 0, "delta": "stray"});
    let unnamed = serde_json::json!({"content_index": 0, "delta": "unnamed"});
    let (events, outcome) = run_events(&[
        ("response.output_text.delta", stray.clone()),
        ("response.output_text.delta", unnamed.clone()),
        (
            "response.completed",
            serde_json::json!({"response": {"status": "completed"}}),
        ),
    ]);
    outcome.expect("clean stream");
    let message = folded(events);
    let mut kept = Vec::new();
    for block in &message.content {
        match block {
            ContentBlock::Unrecognized { parts } => kept.extend(parts.iter()),
            other => panic!("only what was kept: {other:?}"),
        }
    }
    assert_eq!(kept, [&unnamed, &stray]);
}

/// A second item opened at an index already open closes the first as one that never finished,
/// so each keeps what it streamed: a call refused with the arguments it had, then the item that
/// replaced it.
#[test]
fn a_repeated_output_index_closes_the_item_open_there() {
    let (events, outcome) = run_events(&[
        (
            "response.output_item.added",
            serde_json::json!({"output_index": 0,
                "item": {"type": "function_call", "call_id": "c0", "name": "file_read"}}),
        ),
        (
            "response.function_call_arguments.delta",
            serde_json::json!({"output_index": 0, "delta": "{\"pa"}),
        ),
        (
            "response.output_item.added",
            serde_json::json!({"output_index": 0, "item": {"type": "message"}}),
        ),
        (
            "response.output_text.delta",
            serde_json::json!({"output_index": 0, "content_index": 0, "delta": "words"}),
        ),
        (
            "response.output_item.done",
            serde_json::json!({"output_index": 0, "item": {"type": "message", "role": "assistant"}}),
        ),
        (
            "response.completed",
            serde_json::json!({"response": {"status": "completed"}}),
        ),
    ]);
    outcome.expect("clean stream");
    let message = folded(events);
    assert!(
        matches!(message.content.as_slice(), [
            ContentBlock::ToolUse { id, unparsed: Some(unparsed), .. },
            ContentBlock::Text { text, .. },
        ] if id == "c0" && unparsed.text.as_deref() == Some("{\"pa") && text == "words"),
        "{:?}",
        message.content
    );
}

/// What an item holds when the stream breaks off, a part that waited on an earlier one among
/// it, is handed over after the failure is said, so it reaches the attempt's partial reply
/// and leaves the retry the failure allows.
#[tokio::test]
async fn what_an_open_item_holds_is_handed_over_after_a_cut() {
    let (events, outcome) = decode_sse(concat!(
        "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\
             \"item\":{\"type\":\"message\"}}\n\n",
        "data: {\"type\":\"response.content_part.added\",\"output_index\":0,\
             \"content_index\":0}\n\n",
        "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\
             \"content_index\":1,\"delta\":\"later\"}\n\n",
    ))
    .await;
    assert!(outcome.is_err(), "a stream that ends early fails");
    let order: Vec<String> = events
        .iter()
        .filter_map(|event| match event {
            StreamEvent::Error(_) => Some("error".to_string()),
            StreamEvent::TextDelta(text) => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(order, ["error", "later"]);
}

#[test]
fn process_event_text_delta() {
    let mut state = SseState::default();
    process_event(
        "response.output_item.added",
        &serde_json::json!({"output_index": 0, "item": {"type": "message"}}),
        &mut state,
    )
    .expect("ok");
    let events = process_event(
        "response.output_text.delta",
        &serde_json::json!({"output_index": 0, "content_index": 0, "delta": "hello"}),
        &mut state,
    )
    .expect("ok");
    assert!(
        matches!(events.as_slice(),
            [StreamEvent::ContentPart(0), StreamEvent::TextDelta(t)] if t == "hello"),
        "{events:?}"
    );
}

#[test]
fn process_event_text_delta_empty_emits_nothing() {
    let mut state = SseState::default();
    process_event(
        "response.output_item.added",
        &serde_json::json!({"output_index": 0, "item": {"type": "message"}}),
        &mut state,
    )
    .expect("ok");
    let events = process_event(
        "response.output_text.delta",
        &serde_json::json!({"output_index": 0, "content_index": 0, "delta": ""}),
        &mut state,
    )
    .expect("ok");
    assert!(events.is_empty());
}

#[test]
fn process_event_reasoning_delta_emits_thinking() {
    let mut state = SseState::default();
    process_event(
        "response.output_item.added",
        &serde_json::json!({"output_index": 0, "item": {"type": "reasoning", "id": "rs_1"}}),
        &mut state,
    )
    .expect("ok");
    let events = process_event(
        "response.reasoning_text.delta",
        &serde_json::json!({"output_index": 0, "content_index": 0, "delta": "hmm"}),
        &mut state,
    )
    .expect("ok");
    assert!(
        matches!(
            events.as_slice(),
            [
                StreamEvent::ThinkingPart {
                    kind: meka_base::conversation::ReasoningKind::Reasoning,
                    number: Some(0),
                },
                StreamEvent::ThinkingDelta(text),
            ] if text == "hmm"
        ),
        "{events:?}"
    );
    assert!(matches!(
        state.items.get(&0),
        Some(OpenItem {
            kind: ItemKind::Reasoning { showed: true },
            ..
        })
    ));
}

#[test]
fn process_event_tool_call_full_lifecycle() {
    let (events, outcome) = run_events(&[
        (
            "response.output_item.added",
            serde_json::json!({
                "output_index": 0,
                "item": {
                    "type": "function_call",
                    "call_id": "c1",
                    "name": "file_read"
                }
            }),
        ),
        (
            "response.function_call_arguments.delta",
            serde_json::json!({"output_index": 0, "delta": "{\"path\":"}),
        ),
        (
            "response.function_call_arguments.delta",
            serde_json::json!({"output_index": 0, "delta": "\"/tmp/x\"}"}),
        ),
        (
            "response.output_item.done",
            serde_json::json!({
                "output_index": 0,
                "item": {
                    "type": "function_call",
                    "call_id": "c1",
                    "name": "file_read",
                    "arguments": "{\"path\":\"/tmp/x\"}"
                }
            }),
        ),
        (
            "response.completed",
            serde_json::json!({
                "response": {"id": "r1", "status": "completed"}
            }),
        ),
    ]);
    outcome.expect("clean stream");
    assert!(matches!(
        events[0],
        StreamEvent::ToolUseStart { ref id, ref name } if id == "c1" && name == "file_read"
    ));
    let deltas: Vec<&str> = events
        .iter()
        .filter_map(|event| match event {
            StreamEvent::ToolArgumentsDelta(delta) => Some(delta.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(deltas, ["{\"path\":", "\"/tmp/x\"}"]);
    match &events[3] {
        StreamEvent::ToolUseEnd { input, .. } => assert_eq!(input["path"], "/tmp/x"),
        other => panic!("expected ToolUseEnd, got {other:?}"),
    }
    // The Responses API reports `status: "completed"` even for tool-call turns; the presence of
    // the function call must still surface as `ToolUse`, not `EndTurn`.
    assert!(matches!(&events[4], StreamEvent::ResponseFields(fields) if fields["id"] == "r1"));
    assert!(matches!(events[5], StreamEvent::MessageEnd {
        stop: crate::Stop {
            reason: StopReason::ToolUse,
            ..
        },
    }));
}

/// The Responses stream closes one item before it opens the next, so one argument buffer is
/// enough: each call must reach the agent as its own start and end pair, in stream order.
#[test]
fn a_response_with_two_function_calls_yields_both_tool_uses_in_order() {
    let (events, outcome) = run_events(&[
        (
            "response.output_item.added",
            serde_json::json!({
                "output_index": 0,
                "item": {"type": "function_call", "call_id": "c1", "name": "file_read"}
            }),
        ),
        (
            "response.function_call_arguments.delta",
            serde_json::json!({"output_index": 0, "delta": "{\"path\":\"/tmp/a\"}"}),
        ),
        (
            "response.output_item.done",
            serde_json::json!({
                "output_index": 0,
                "item": {
                    "type": "function_call",
                    "call_id": "c1",
                    "name": "file_read",
                    "arguments": "{\"path\":\"/tmp/a\"}"
                }
            }),
        ),
        (
            "response.output_item.added",
            serde_json::json!({
                "output_index": 1,
                "item": {"type": "function_call", "call_id": "c2", "name": "file_read"}
            }),
        ),
        (
            "response.function_call_arguments.delta",
            serde_json::json!({"output_index": 1, "delta": "{\"path\":\"/tmp/b\"}"}),
        ),
        (
            "response.output_item.done",
            serde_json::json!({
                "output_index": 1,
                "item": {
                    "type": "function_call",
                    "call_id": "c2",
                    "name": "file_read",
                    "arguments": "{\"path\":\"/tmp/b\"}"
                }
            }),
        ),
        (
            "response.completed",
            serde_json::json!({
                "response": {"id": "r1", "status": "completed"}
            }),
        ),
    ]);
    outcome.expect("clean stream");
    let calls: Vec<(&str, &str)> = events
        .iter()
        .filter_map(|event| match event {
            StreamEvent::ToolUseStart { id, name } => Some((id.as_str(), name.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(calls, vec![("c1", "file_read"), ("c2", "file_read")]);
    let paths: Vec<&str> = events
        .iter()
        .filter_map(|event| match event {
            StreamEvent::ToolUseEnd { input, .. } => input["path"].as_str(),
            _ => None,
        })
        .collect();
    assert_eq!(paths, vec!["/tmp/a", "/tmp/b"]);
    assert!(matches!(
        events.last(),
        Some(StreamEvent::MessageEnd {
            stop: crate::Stop {
                reason: StopReason::ToolUse,
                ..
            },
        })
    ));
}

/// The events `frames` stream as through the driver, each named by its `type`.
async fn responses_events(frames: &[(&str, serde_json::Value)]) -> (Vec<StreamEvent>, Result<()>) {
    let body: String = frames
        .iter()
        .map(|(name, data)| {
            let mut data = data.clone();
            if let Some(object) = data.as_object_mut() {
                object.insert("type".to_string(), serde_json::json!(name));
            }
            format!("event: {name}\ndata: {data}\n\n")
        })
        .collect();
    decode_sse(&body).await
}

/// The completion `events` fold to.
fn completion_of(events: Vec<StreamEvent>) -> crate::Completion {
    let mut accumulator = crate::MessageAccumulator::new();
    for event in events {
        accumulator.push(event);
    }
    accumulator.finish()
}

/// A part that streams no words states them whole in its done, as the reference client takes
/// the part: a message's second part after a first that streamed, a block of its own, and a
/// summary part opened and ended with no deltas, which stays one part. The done item restating
/// them otherwise changes nothing.
#[tokio::test]
async fn a_part_that_streamed_no_words_takes_them_from_its_done() {
    let text = |text: &str| serde_json::json!({"type": "output_text", "text": text});
    let summary = |text: &str| serde_json::json!({"type": "summary_text", "text": text});
    let (events, outcome) = responses_events(&[
        (
            "response.output_item.added",
            serde_json::json!({"output_index": 0,
            "item": {"type": "reasoning", "id": "rs_1", "summary": []}}),
        ),
        (
            "response.reasoning_summary_part.added",
            serde_json::json!({"output_index": 0,
            "summary_index": 0, "part": summary("")}),
        ),
        (
            "response.reasoning_summary_part.done",
            serde_json::json!({"output_index": 0,
            "summary_index": 0, "part": summary("Whole summary")}),
        ),
        (
            "response.output_item.done",
            serde_json::json!({"output_index": 0,
            "item": {"type": "reasoning", "id": "rs_1",
                "summary": [summary("Summary, restated")], "encrypted_content": "SEALED"}}),
        ),
        (
            "response.output_item.added",
            serde_json::json!({"output_index": 1,
            "item": {"type": "message", "id": "m_1", "role": "assistant", "content": []}}),
        ),
        (
            "response.content_part.added",
            serde_json::json!({"output_index": 1,
            "content_index": 0, "part": text("")}),
        ),
        (
            "response.output_text.delta",
            serde_json::json!({"output_index": 1,
            "content_index": 0, "delta": "Alpha."}),
        ),
        (
            "response.content_part.done",
            serde_json::json!({"output_index": 1,
            "content_index": 0, "part": text("Alpha.")}),
        ),
        (
            "response.content_part.added",
            serde_json::json!({"output_index": 1,
            "content_index": 1, "part": text("")}),
        ),
        (
            "response.content_part.done",
            serde_json::json!({"output_index": 1,
            "content_index": 1, "part": text("Beta.")}),
        ),
        (
            "response.output_item.done",
            serde_json::json!({"output_index": 1,
            "item": {"type": "message", "id": "m_1", "role": "assistant",
                "content": [text("Alpha."), text("Beta, restated.")]}}),
        ),
        (
            "response.completed",
            serde_json::json!({"response": {"status": "completed"}}),
        ),
    ])
    .await;
    outcome.expect("clean stream");
    let content = completion_of(events).message.content;
    let [
        ContentBlock::Thinking { parts, .. },
        ContentBlock::Text { text: first, .. },
        ContentBlock::Text { text: second, .. },
    ] = content.as_slice()
    else {
        panic!("{content:?}");
    };
    assert_eq!(parts, &[meka_base::conversation::ReasoningPart::summary(
        "Whole summary"
    )]);
    assert_eq!((first.as_str(), second.as_str()), ("Alpha.", "Beta."));
}

/// A call the stream left open is finished as the terminal response's output states it, and
/// an item only the output lists is not added beside what the stream sent.
#[tokio::test]
async fn the_terminal_output_finishes_what_the_stream_left() {
    let (events, outcome) = responses_events(&[
        (
            "response.output_item.added",
            serde_json::json!({"output_index": 0,
            "item": {"type": "function_call", "call_id": "call_1", "name": "file_read",
                "arguments": ""}}),
        ),
        (
            "response.function_call_arguments.delta",
            serde_json::json!({"output_index": 0,
            "delta": "{\"path\":"}),
        ),
        (
            "response.completed",
            serde_json::json!({"response": {"status": "completed",
            "output": [
                {"type": "function_call", "call_id": "call_1", "name": "file_read",
                    "arguments": "{\"path\":\"a\"}"},
                {"type": "message", "id": "msg_1", "role": "assistant",
                    "content": [{"type": "output_text", "text": "Only in completed"}]},
            ]}}),
        ),
    ])
    .await;
    outcome.expect("clean stream");
    let completion = completion_of(events);
    let [
        ContentBlock::ToolUse {
            id,
            input,
            unparsed: None,
            ..
        },
    ] = completion.message.content.as_slice()
    else {
        panic!("{:?}", completion.message.content);
    };
    assert_eq!(id, "call_1");
    assert_eq!(input, &serde_json::json!({"path": "a"}));
    assert_eq!(completion.stop.reason, StopReason::ToolUse);

    // An item that names nothing is the reply's when the stream sent no item at all.
    let (events, outcome) = responses_events(&[(
        "response.completed",
        serde_json::json!({"response": {"status": "completed", "output": [
            {"type": "message", "role": "assistant",
                "content": [{"type": "output_text", "text": "Whole"}]},
        ]}}),
    )])
    .await;
    outcome.expect("clean stream");
    let content = completion_of(events).message.content;
    assert!(
        matches!(content.as_slice(), [ContentBlock::Text { text, .. }] if text == "Whole"),
        "{content:?}"
    );
}

/// A stream that sent no item at all takes the terminal response's output as its reply, as
/// the reference client takes the completed response: every item it lists, in its order,
/// whatever it names itself.
#[tokio::test]
async fn a_stream_that_sent_no_item_takes_the_terminal_output_as_its_reply() {
    let (events, outcome) = responses_events(&[(
        "response.completed",
        serde_json::json!({"response": {"status": "completed", "output": [
            {"type": "reasoning", "id": "rs_1",
                "summary": [{"type": "summary_text", "text": "First."}]},
            {"type": "message", "id": "msg_1", "role": "assistant",
                "content": [{"type": "output_text", "text": "A."}]},
            {"type": "web_search_call", "id": "ws_1"},
            {"type": "message", "role": "assistant",
                "content": [{"type": "output_text", "text": "B."}]},
            {"type": "function_call", "id": "fc_1", "call_id": "call_1",
                "name": "file_read", "arguments": "{}"},
        ]}}),
    )])
    .await;
    outcome.expect("clean stream");
    let completion = completion_of(events);
    let laid_out: Vec<String> = completion
        .message
        .content
        .iter()
        .map(|block| match block {
            ContentBlock::Thinking { parts, .. } => meka_base::conversation::reasoning_text(parts),
            ContentBlock::Text { text, .. } => text.clone(),
            ContentBlock::Unrecognized { parts } => parts
                .iter()
                .map(|part| part["id"].as_str().unwrap_or_default().to_string())
                .collect(),
            ContentBlock::ToolUse { id, .. } => id.clone(),
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(laid_out, ["First.", "A.", "ws_1", "B.", "call_1"]);
    assert_eq!(completion.stop.reason, StopReason::ToolUse);
}

/// The model a response names is told by whichever event names it: the terminal one when no
/// event before it did, so a reply taken from the terminal output is recorded with its model,
/// and what a failed response held with its.
#[tokio::test]
async fn a_model_only_the_terminal_event_names_is_the_reply_s() {
    let response = serde_json::json!({"response": {
        "model": "gpt-terminal",
        "error": {"code": "server_error", "message": "it broke"},
        "output": [{"type": "message", "role": "assistant",
            "content": [{"type": "output_text", "text": "A."}]}],
    }});
    for event in ["response.completed", "response.incomplete"] {
        let (events, outcome) = responses_events(&[(event, response.clone())]).await;
        outcome.expect("a stop");
        assert_eq!(
            completion_of(events).model.as_deref(),
            Some("gpt-terminal"),
            "{event}"
        );
    }
    let (events, outcome) = responses_events(&[("response.failed", response)]).await;
    outcome.expect_err("a failed response");
    let mut accumulator = crate::MessageAccumulator::new();
    events.into_iter().for_each(|event| accumulator.push(event));
    let partial = accumulator.partial().expect("what the response held");
    assert_eq!(partial.model.as_deref(), Some("gpt-terminal"));
}

/// What the stream sent is the reply, so an item it sent is recorded once however it
/// numbered it: from one rather than zero, or at an index a finished item used before. An item
/// the output lists and the stream left out is not added beside what it sent. A part that
/// streamed and states its words again at its end is recorded once too.
#[tokio::test]
async fn the_terminal_output_records_each_streamed_item_once() {
    let call = serde_json::json!({"type": "function_call", "id": "fc_1", "call_id": "call_1",
        "name": "file_read", "arguments": "{}"});
    let message = serde_json::json!({"type": "message", "id": "msg_1", "role": "assistant",
        "content": [{"type": "output_text", "text": "Hello."}]});
    let reasoning = serde_json::json!({"type": "reasoning", "id": "rs_1",
        "summary": [{"type": "summary_text", "text": "Plan."}]});
    let unnamed = serde_json::json!({"type": "message", "role": "assistant",
        "content": [{"type": "output_text", "text": "Hello."}]});
    let streamed = |index: u64, item: &serde_json::Value| {
        vec![
            (
                "response.output_item.added",
                serde_json::json!({"output_index": index,
                "item": item}),
            ),
            (
                "response.output_item.done",
                serde_json::json!({"output_index": index,
                "item": item}),
            ),
        ]
    };
    let completed = |output: serde_json::Value| {
        (
            "response.completed",
            serde_json::json!({"response": {"status": "completed",
            "output": output}}),
        )
    };
    // Each shape with the calls, texts and reasoning it must come to, no more and no fewer.
    let shapes = [
        // Numbered from one.
        (
            [streamed(1, &call), vec![completed(serde_json::json!([
                call
            ]))]]
            .concat(),
            (1, 0, 0),
        ),
        // A finished message's index reused by the call after it.
        (
            [streamed(0, &message), streamed(0, &call), vec![completed(
                serde_json::json!([message, call]),
            )]]
            .concat(),
            (1, 1, 0),
        ),
        // A message that names nothing, streamed and listed again.
        (
            [streamed(0, &unnamed), vec![completed(serde_json::json!([
                unnamed
            ]))]]
            .concat(),
            (0, 1, 0),
        ),
        // The output lists reasoning the stream left out, ahead of what it sent.
        (
            [streamed(0, &message), vec![completed(serde_json::json!([
                reasoning, message
            ]))]]
            .concat(),
            (0, 1, 0),
        ),
    ];
    for (frames, expected) in shapes {
        let (events, outcome) = responses_events(&frames).await;
        outcome.expect("clean stream");
        let content = completion_of(events).message.content;
        let count = |wanted: fn(&ContentBlock) -> bool| {
            content.iter().filter(|block| wanted(block)).count()
        };
        assert_eq!(
            (
                count(|block| matches!(block, ContentBlock::ToolUse { .. })),
                count(|block| matches!(block, ContentBlock::Text { .. })),
                count(|block| matches!(block, ContentBlock::Thinking { .. })),
            ),
            expected,
            "{content:?}"
        );
    }

    let (events, outcome) = responses_events(&[
        (
            "response.output_item.added",
            serde_json::json!({"output_index": 0,
            "item": {"type": "reasoning", "id": "rs_1", "summary": []}}),
        ),
        (
            "response.reasoning_summary_part.added",
            serde_json::json!({"output_index": 0,
            "summary_index": 0, "part": {"type": "summary_text", "text": ""}}),
        ),
        (
            "response.reasoning_summary_text.delta",
            serde_json::json!({"output_index": 0,
            "summary_index": 0, "delta": "Plan."}),
        ),
        (
            "response.reasoning_summary_part.done",
            serde_json::json!({"output_index": 0,
            "summary_index": 0, "part": {"type": "summary_text", "text": "Plan."}}),
        ),
        (
            "response.output_item.done",
            serde_json::json!({"output_index": 0,
            "item": reasoning}),
        ),
        (
            "response.output_item.added",
            serde_json::json!({"output_index": 1,
            "item": {"type": "message", "id": "msg_1", "role": "assistant", "content": []}}),
        ),
        (
            "response.output_text.delta",
            serde_json::json!({"output_index": 1,
            "content_index": 0, "delta": "Hello."}),
        ),
        (
            "response.output_item.done",
            serde_json::json!({"output_index": 1,
            "item": message}),
        ),
        completed(serde_json::json!([reasoning, message])),
    ])
    .await;
    outcome.expect("clean stream");
    let content = completion_of(events).message.content;
    let [
        ContentBlock::Thinking { parts, .. },
        ContentBlock::Text { text, .. },
    ] = content.as_slice()
    else {
        panic!("{content:?}");
    };
    assert_eq!(parts, &[meka_base::conversation::ReasoningPart::summary(
        "Plan."
    )]);
    assert_eq!(text, "Hello.");
}

/// A server that restates what it streamed under new names, as vLLM's did, gets each item
/// once: the stream's, with the call the stream named, so the call runs once.
#[tokio::test]
async fn a_terminal_output_that_renames_the_streamed_items_adds_none_of_them() {
    let reasoning = |id: &str| {
        serde_json::json!({"type": "reasoning", "id": id,
            "summary": [{"type": "summary_text", "text": "Plan."}]})
    };
    let message = |id: &str| {
        serde_json::json!({"type": "message", "id": id, "role": "assistant",
            "content": [{"type": "output_text", "text": "Reading it."}]})
    };
    let call = |id: &str, call_id: &str| {
        serde_json::json!({"type": "function_call", "id": id, "call_id": call_id,
            "name": "file_read", "arguments": "{\"path\":\"a\"}"})
    };
    let streamed = [reasoning("rs_a"), message("msg_a"), call("fc_a", "call_a")];
    let mut frames: Vec<(&str, serde_json::Value)> = (0_u64..)
        .zip(&streamed)
        .flat_map(|(index, item)| {
            [
                (
                    "response.output_item.added",
                    serde_json::json!({"output_index": index, "item": item}),
                ),
                (
                    "response.output_item.done",
                    serde_json::json!({"output_index": index, "item": item}),
                ),
            ]
        })
        .collect();
    frames.push((
        "response.completed",
        serde_json::json!({"response": {"status": "completed", "output": [
            reasoning("rs_b"), message("msg_b"), call("fc_b", "call_b"),
        ]}}),
    ));
    let (events, outcome) = responses_events(&frames).await;
    outcome.expect("clean stream");
    let completion = completion_of(events);
    let [
        ContentBlock::Thinking { .. },
        ContentBlock::Text { text, .. },
        ContentBlock::ToolUse { id, .. },
    ] = completion.message.content.as_slice()
    else {
        panic!("{:?}", completion.message.content);
    };
    assert_eq!(text, "Reading it.");
    assert_eq!(id, "call_a");
    assert_eq!(completion.stop.reason, StopReason::ToolUse);
}

/// A call is found in the terminal output by its `call_id` alone, and any other item by its
/// `id` alone, since an endpoint may give reasoning an `id` equal to a call's `call_id`, as
/// OpenRouter's Gemini route does. A call left open is finished as the output states it, not
/// as the reasoning sharing its name; a call only the output lists is not added beside what
/// the stream sent.
#[tokio::test]
async fn a_call_and_an_item_sharing_a_name_are_never_taken_for_each_other() {
    let reasoning = serde_json::json!({"type": "reasoning", "id": "call_7",
        "summary": [], "encrypted_content": "SEALED"});
    let call = serde_json::json!({"type": "function_call", "id": "fc_tmp", "call_id": "call_7",
        "name": "file_read", "arguments": "{\"path\":\"note.txt\"}"});
    let reasoning_streamed = [
        (
            "response.output_item.added",
            serde_json::json!({"output_index": 0,
            "item": {"type": "reasoning", "id": "call_7", "summary": []}}),
        ),
        (
            "response.output_item.done",
            serde_json::json!({"output_index": 0, "item": reasoning}),
        ),
    ];

    let mut frames = reasoning_streamed.to_vec();
    frames.extend([
        (
            "response.output_item.added",
            serde_json::json!({"output_index": 1,
            "item": {"type": "function_call", "id": "fc_tmp", "call_id": "call_7",
                "name": "file_read", "arguments": ""}}),
        ),
        (
            "response.function_call_arguments.delta",
            serde_json::json!({"output_index": 1, "delta": "{\"path\":"}),
        ),
        (
            "response.completed",
            serde_json::json!({"response": {"status": "completed",
            "output": [reasoning, call]}}),
        ),
    ]);
    let (events, outcome) = responses_events(&frames).await;
    outcome.expect("clean stream");
    let completion = completion_of(events);
    let [
        ContentBlock::Thinking { .. },
        ContentBlock::ToolUse {
            id,
            input,
            unparsed: None,
            ..
        },
    ] = completion.message.content.as_slice()
    else {
        panic!("{:?}", completion.message.content);
    };
    assert_eq!(id, "call_7");
    assert_eq!(input, &serde_json::json!({"path": "note.txt"}));
    assert_eq!(completion.stop.reason, StopReason::ToolUse);

    let mut frames = reasoning_streamed.to_vec();
    frames.push((
        "response.completed",
        serde_json::json!({"response": {"status": "completed",
        "output": [reasoning, call]}}),
    ));
    let (events, outcome) = responses_events(&frames).await;
    outcome.expect("clean stream");
    let completion = completion_of(events);
    assert!(
        matches!(completion.message.content.as_slice(), [
            ContentBlock::Thinking { .. }
        ]),
        "{:?}",
        completion.message.content
    );
    assert_eq!(completion.stop.reason, StopReason::EndTurn);
}

/// Every terminal response finishes the reply from its output, not the completed one alone:
/// an incomplete response's output is the reply of a stream that sent no item, and an item
/// left open takes the sealed reasoning its output entry states, on an incomplete response and
/// in the partial reply of a failed one.
#[tokio::test]
async fn an_incomplete_or_failed_response_finishes_the_reply_from_its_output() {
    let (events, outcome) = responses_events(&[(
        "response.incomplete",
        serde_json::json!({"response": {"status": "incomplete",
            "incomplete_details": {"reason": "max_output_tokens"},
            "output": [{"type": "message", "id": "msg_1", "role": "assistant",
                "content": [{"type": "output_text", "text": "Partial answer"}]}]}}),
    )])
    .await;
    outcome.expect("a stop, not a failure");
    let completion = completion_of(events);
    assert!(
        matches!(completion.message.content.as_slice(),
            [ContentBlock::Text { text, .. }] if text == "Partial answer"),
        "{:?}",
        completion.message.content
    );
    assert_eq!(completion.stop.reason, StopReason::MaxTokens);

    let open_reasoning = [
        (
            "response.output_item.added",
            serde_json::json!({"output_index": 0,
            "item": {"type": "reasoning", "id": "rs_1", "summary": []}}),
        ),
        (
            "response.reasoning_summary_text.delta",
            serde_json::json!({"output_index": 0, "summary_index": 0, "delta": "Plan."}),
        ),
    ];
    let sealed = serde_json::json!([{"type": "reasoning", "id": "rs_1",
        "summary": [{"type": "summary_text", "text": "Plan."}],
        "encrypted_content": "SEALED"}]);
    let is_sealed = |content: &[ContentBlock]| {
        matches!(content, [ContentBlock::Thinking {
            opaque: Some(OpaqueReasoning::Sealed { encrypted_content, id, .. }),
            ..
        }] if encrypted_content == "SEALED" && id.as_deref() == Some("rs_1"))
    };

    let mut frames = open_reasoning.to_vec();
    frames.push((
        "response.incomplete",
        serde_json::json!({"response": {"status": "incomplete",
            "incomplete_details": {"reason": "max_output_tokens"}, "output": sealed}}),
    ));
    let (events, outcome) = responses_events(&frames).await;
    outcome.expect("a stop, not a failure");
    let content = completion_of(events).message.content;
    assert!(is_sealed(&content), "{content:?}");

    let mut frames = open_reasoning.to_vec();
    frames.push((
        "response.failed",
        serde_json::json!({"response": {"status": "failed",
            "error": {"code": "server_error", "message": "boom"}, "output": sealed}}),
    ));
    let (events, outcome) = responses_events(&frames).await;
    assert!(outcome.is_err(), "{outcome:?}");
    let mut accumulator = crate::MessageAccumulator::new();
    for event in events {
        accumulator.push(event);
    }
    let partial = accumulator.partial().expect("what arrived");
    assert!(
        is_sealed(&partial.message.content),
        "{:?}",
        partial.message.content
    );
}

/// A name the stream gave two items finishes neither from the terminal output, whose entries
/// under that name cannot be told apart: each keeps what it streamed, rather than the one left
/// open taking the first entry's words.
#[tokio::test]
async fn a_name_two_items_share_finishes_neither_from_the_output() {
    let first = serde_json::json!({"type": "message", "id": "msg_same", "role": "assistant",
        "phase": "commentary", "content": [{"type": "output_text", "text": "First"}]});
    let second = serde_json::json!({"type": "message", "id": "msg_same", "role": "assistant",
        "phase": "final_answer", "content": [{"type": "output_text", "text": "Second"}]});
    let (events, outcome) = responses_events(&[
        (
            "response.output_item.added",
            serde_json::json!({"output_index": 0, "item": first}),
        ),
        (
            "response.output_item.done",
            serde_json::json!({"output_index": 0, "item": first}),
        ),
        (
            "response.output_item.added",
            serde_json::json!({"output_index": 1, "item": {"type": "message",
                "id": "msg_same", "role": "assistant", "content": []}}),
        ),
        (
            "response.output_text.delta",
            serde_json::json!({"output_index": 1, "content_index": 0, "delta": "Second"}),
        ),
        (
            "response.completed",
            serde_json::json!({"response": {"status": "completed",
                "output": [first, second]}}),
        ),
    ])
    .await;
    outcome.expect("clean stream");
    let content = completion_of(events).message.content;
    let texts: Vec<(&str, Option<&serde_json::Value>)> = content
        .iter()
        .map(|block| match block {
            ContentBlock::Text {
                text,
                provider_fields,
            } => (
                text.as_str(),
                provider_fields
                    .as_ref()
                    .and_then(|fields| fields.get("phase")),
            ),
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(texts, [
        ("First", Some(&serde_json::json!("commentary"))),
        ("Second", None)
    ]);
}

/// Parts keep their order when one arrives whole at its end before the next one streams, and
/// a reasoning part only the done item states is kept after the parts that streamed.
#[tokio::test]
async fn parts_arriving_whole_keep_their_order_and_their_words() {
    let text = |text: &str| serde_json::json!({"type": "output_text", "text": text});
    let summary = |text: &str| serde_json::json!({"type": "summary_text", "text": text});
    let (events, outcome) = responses_events(&[
        (
            "response.output_item.added",
            serde_json::json!({"output_index": 0,
            "item": {"type": "reasoning", "id": "rs_1", "summary": []}}),
        ),
        (
            "response.reasoning_summary_part.added",
            serde_json::json!({"output_index": 0,
            "summary_index": 0, "part": summary("")}),
        ),
        (
            "response.reasoning_summary_text.delta",
            serde_json::json!({"output_index": 0,
            "summary_index": 0, "delta": "First."}),
        ),
        (
            "response.reasoning_summary_part.done",
            serde_json::json!({"output_index": 0,
            "summary_index": 0, "part": summary("First.")}),
        ),
        (
            "response.output_item.done",
            serde_json::json!({"output_index": 0,
            "item": {"type": "reasoning", "id": "rs_1",
                "summary": [summary("First."), summary("Second.")]}}),
        ),
        (
            "response.output_item.added",
            serde_json::json!({"output_index": 1,
            "item": {"type": "message", "id": "m_1", "role": "assistant", "content": []}}),
        ),
        (
            "response.content_part.added",
            serde_json::json!({"output_index": 1,
            "content_index": 0, "part": text("")}),
        ),
        (
            "response.content_part.done",
            serde_json::json!({"output_index": 1,
            "content_index": 0, "part": text("Alpha.")}),
        ),
        (
            "response.content_part.added",
            serde_json::json!({"output_index": 1,
            "content_index": 1, "part": text("")}),
        ),
        (
            "response.output_text.delta",
            serde_json::json!({"output_index": 1,
            "content_index": 1, "delta": "Beta."}),
        ),
        (
            "response.content_part.done",
            serde_json::json!({"output_index": 1,
            "content_index": 1, "part": text("Beta.")}),
        ),
        (
            "response.output_item.done",
            serde_json::json!({"output_index": 1,
            "item": {"type": "message", "id": "m_1", "role": "assistant",
                "content": [text("Alpha."), text("Beta.")]}}),
        ),
        (
            "response.completed",
            serde_json::json!({"response": {"status": "completed"}}),
        ),
    ])
    .await;
    outcome.expect("clean stream");
    let content = completion_of(events).message.content;
    let [
        ContentBlock::Thinking { parts, .. },
        ContentBlock::Text { text: first, .. },
        ContentBlock::Text { text: second, .. },
    ] = content.as_slice()
    else {
        panic!("{content:?}");
    };
    assert_eq!(parts, &[
        meka_base::conversation::ReasoningPart::summary("First."),
        meka_base::conversation::ReasoningPart::summary("Second."),
    ]);
    assert_eq!((first.as_str(), second.as_str()), ("Alpha.", "Beta."));
}

/// Several events of the response itself of one type are all kept, as a list, in the order
/// they came.
#[test]
fn repeated_response_events_are_all_kept() {
    let mut state = SseState::default();
    let first = serde_json::json!({"type": "response.metadata", "metadata": {"n": 1}});
    let second = serde_json::json!({"type": "response.metadata", "metadata": {"n": 2}});
    process_event("response.metadata", &first, &mut state).expect("ok");
    let events = process_event("response.metadata", &second, &mut state).expect("ok");
    assert!(
        matches!(events.as_slice(), [StreamEvent::ResponseFields(fields)]
            if fields.get("response.metadata") == Some(&serde_json::json!([first, second]))),
        "{events:?}"
    );
}

/// A part the stream never mentioned is stated whole by its item's done, in its place among
/// the parts that received words, whether they streamed or arrived whole at their own end,
/// which keep those words whatever the done item restates.
#[tokio::test]
async fn a_part_only_the_done_item_states_is_kept() {
    let text = |text: &str| serde_json::json!({"type": "output_text", "text": text});
    let (events, outcome) = responses_events(&[
        (
            "response.output_item.added",
            serde_json::json!({"output_index": 0,
            "item": {"type": "message", "id": "msg_1", "role": "assistant", "content": []}}),
        ),
        (
            "response.content_part.added",
            serde_json::json!({"output_index": 0,
            "content_index": 0, "part": text("")}),
        ),
        (
            "response.output_text.delta",
            serde_json::json!({"output_index": 0,
            "content_index": 0, "delta": "One."}),
        ),
        (
            "response.content_part.done",
            serde_json::json!({"output_index": 0,
            "content_index": 0, "part": text("One.")}),
        ),
        (
            "response.content_part.added",
            serde_json::json!({"output_index": 0,
            "content_index": 1, "part": text("")}),
        ),
        (
            "response.content_part.done",
            serde_json::json!({"output_index": 0,
            "content_index": 1, "part": text("Two.")}),
        ),
        (
            "response.output_item.done",
            serde_json::json!({"output_index": 0,
            "item": {"type": "message", "id": "msg_1", "role": "assistant",
                "content": [text("One, restated."), text("Two, restated."), text("Three.")]}}),
        ),
        (
            "response.completed",
            serde_json::json!({"response": {"status": "completed"}}),
        ),
    ])
    .await;
    outcome.expect("clean stream");
    let content = completion_of(events).message.content;
    let texts: Vec<&str> = content
        .iter()
        .map(|block| match block {
            ContentBlock::Text { text, .. } => text.as_str(),
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(texts, ["One.", "Two.", "Three."]);
}

/// A call is the one the item that finishes it names, as the reference client records the
/// done item.
#[tokio::test]
async fn a_call_is_the_one_its_done_item_names() {
    let (events, outcome) = responses_events(&[
        (
            "response.output_item.added",
            serde_json::json!({"output_index": 0,
            "item": {"type": "function_call", "call_id": "call_a", "name": "file_read",
                "arguments": ""}}),
        ),
        (
            "response.output_item.done",
            serde_json::json!({"output_index": 0,
            "item": {"type": "function_call", "call_id": "call_b", "name": "file_find",
                "arguments": "{\"x\":1}"}}),
        ),
        (
            "response.completed",
            serde_json::json!({"response": {"status": "completed"}}),
        ),
    ])
    .await;
    outcome.expect("clean stream");
    let content = completion_of(events).message.content;
    let [
        ContentBlock::ToolUse {
            id, name, input, ..
        },
    ] = content.as_slice()
    else {
        panic!("{content:?}");
    };
    assert_eq!((id.as_str(), name.as_str()), ("call_b", "file_find"));
    assert_eq!(input, &serde_json::json!({"x": 1}));
}

/// A failed response states its usage and fields, which the partial reply keeps.
#[tokio::test]
async fn a_failed_response_keeps_its_usage_and_fields() {
    let (events, outcome) = responses_events(&[
        (
            "response.created",
            serde_json::json!({"response": {"id": "resp_1",
            "usage": null}}),
        ),
        (
            "response.output_item.added",
            serde_json::json!({"output_index": 0,
            "item": {"type": "message", "role": "assistant", "content": []}}),
        ),
        (
            "response.output_text.delta",
            serde_json::json!({"output_index": 0,
            "content_index": 0, "delta": "partial"}),
        ),
        (
            "response.failed",
            serde_json::json!({"response": {"id": "resp_1",
            "status": "failed", "error": {"code": "server_error", "message": "boom"},
            "usage": {"input_tokens": 10, "output_tokens": 2,
                "input_tokens_details": {"cached_tokens": 4}}}}),
        ),
    ])
    .await;
    assert!(outcome.is_err(), "{outcome:?}");
    let mut accumulator = crate::MessageAccumulator::new();
    for event in events {
        accumulator.push(event);
    }
    let partial = accumulator.partial().expect("what arrived");
    assert_eq!(
        (
            partial.usage.input_tokens,
            partial.usage.cache_read_input_tokens,
            partial.usage.output_tokens
        ),
        (6, 4, 2)
    );
    let fields = partial.response_fields.expect("the response's fields");
    assert_eq!(fields["usage"]["input_tokens"], 10);
}

/// A message item of several parts is a block per part, each holding its own part's fields
/// beside its item's, and goes back as the one item it was, its parts in it as they came:
/// each text part with its own annotations, the refusal as a refusal, under the item's phase.
#[tokio::test]
async fn a_message_of_several_parts_is_a_block_per_part_and_goes_back_as_one_item() {
    let cited = |text: &str, url: &str| {
        serde_json::json!({"type": "output_text", "text": text,
            "annotations": [{"type": "url_citation", "url": url}]})
    };
    let item = serde_json::json!({"type": "message", "id": "msg_1", "role": "assistant",
    "phase": "final_answer", "content": [
        cited("First.", "https://a.example"),
        cited("Second.", "https://b.example"),
        {"type": "refusal", "refusal": "Not that."},
    ]});
    let (events, outcome) = responses_events(&[
        (
            "response.output_item.added",
            serde_json::json!({"output_index": 0, "item": {"type": "message", "id": "msg_1",
                "role": "assistant", "phase": "final_answer", "content": []}}),
        ),
        (
            "response.output_text.delta",
            serde_json::json!({"output_index": 0, "content_index": 0, "delta": "First."}),
        ),
        (
            "response.output_text.delta",
            serde_json::json!({"output_index": 0, "content_index": 1, "delta": "Second."}),
        ),
        (
            "response.refusal.delta",
            serde_json::json!({"output_index": 0, "content_index": 2, "delta": "Not that."}),
        ),
        (
            "response.output_item.done",
            serde_json::json!({"output_index": 0, "item": item}),
        ),
        (
            "response.completed",
            serde_json::json!({"response": {"status": "completed"}}),
        ),
    ])
    .await;
    outcome.expect("clean stream");
    let content = completion_of(events).message.content;
    let urls: Vec<(&str, Option<&serde_json::Value>)> = content
        .iter()
        .map(|block| match block {
            ContentBlock::Text {
                text,
                provider_fields,
            }
            | ContentBlock::Refusal {
                text,
                provider_fields,
            } => {
                let fields = provider_fields.as_ref().expect("the item's fields");
                assert_eq!(fields["phase"], "final_answer", "{text}");
                (
                    text.as_str(),
                    fields
                        .get("content")
                        .and_then(|parts| parts.get(0))
                        .and_then(|part| part.get("annotations"))
                        .and_then(|annotations| annotations.get(0))
                        .and_then(|annotation| annotation.get("url")),
                )
            }
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(urls, [
        ("First.", Some(&serde_json::json!("https://a.example"))),
        ("Second.", Some(&serde_json::json!("https://b.example"))),
        ("Not that.", None),
    ]);

    let input = input_of(&[Message::user("hi"), assistant(content)]);
    let replayed: Vec<&serde_json::Value> = input
        .iter()
        .filter(|item| item["type"] == "message" && item["role"] == "assistant")
        .collect();
    let [replayed] = replayed.as_slice() else {
        panic!("one item: {input:?}");
    };
    assert_eq!(replayed["phase"], "final_answer");
    assert_eq!(
        replayed["content"],
        serde_json::json!([
            cited("First.", "https://a.example"),
            cited("Second.", "https://b.example"),
            {"type": "refusal", "refusal": "Not that."},
        ])
    );
}

/// An item's parts are kept in the order their numbers give them, as its done item lists
/// them, when one only the done item states comes before one that streamed: a message's,
/// which goes back in that order, and a reasoning summary's.
#[tokio::test]
async fn parts_keep_the_order_of_their_numbers_however_they_arrive() {
    let text = |text: &str| serde_json::json!({"type": "output_text", "text": text});
    let summary = |text: &str| serde_json::json!({"type": "summary_text", "text": text});
    let (events, outcome) = responses_events(&[
        (
            "response.output_item.added",
            serde_json::json!({"output_index": 0,
            "item": {"type": "reasoning", "id": "rs_1", "summary": []}}),
        ),
        (
            "response.reasoning_summary_text.delta",
            serde_json::json!({"output_index": 0, "summary_index": 1, "delta": "Second."}),
        ),
        (
            "response.output_item.done",
            serde_json::json!({"output_index": 0, "item": {"type": "reasoning", "id": "rs_1",
                "summary": [summary("First."), summary("Second.")]}}),
        ),
        (
            "response.output_item.added",
            serde_json::json!({"output_index": 1, "item": {"type": "message", "id": "m_1",
                "role": "assistant", "content": []}}),
        ),
        (
            "response.output_text.delta",
            serde_json::json!({"output_index": 1, "content_index": 1, "delta": "B."}),
        ),
        (
            "response.output_item.done",
            serde_json::json!({"output_index": 1, "item": {"type": "message", "id": "m_1",
                "role": "assistant", "content": [text("A."), text("B.")]}}),
        ),
        (
            "response.completed",
            serde_json::json!({"response": {"status": "completed"}}),
        ),
    ])
    .await;
    outcome.expect("clean stream");
    let content = completion_of(events).message.content;
    let [
        ContentBlock::Thinking { parts, .. },
        ContentBlock::Text { text: first, .. },
        ContentBlock::Text { text: second, .. },
    ] = content.as_slice()
    else {
        panic!("{content:?}");
    };
    assert_eq!(parts, &[
        meka_base::conversation::ReasoningPart::summary("First."),
        meka_base::conversation::ReasoningPart::summary("Second."),
    ]);
    assert_eq!((first.as_str(), second.as_str()), ("A.", "B."));
    let input = input_of(&[Message::user("hi"), assistant(content.clone())]);
    let replayed = input
        .iter()
        .find(|item| item["type"] == "message" && item["role"] == "assistant")
        .unwrap_or_else(|| panic!("{input:?}"));
    assert_eq!(
        replayed["content"],
        serde_json::json!([
            {"type": "output_text", "text": "A."},
            {"type": "output_text", "text": "B."},
        ])
    );
}

/// An item of one part keeps its fields as it returned them, an empty `content` list
/// included; in an item of several, a part with no words is a block of its own, which keeps
/// its own part's fields, between the parts around it.
#[tokio::test]
async fn every_part_keeps_its_own_fields() {
    let added = |index: u64| {
        (
            "response.output_item.added",
            serde_json::json!({"output_index": index, "item": {"type": "message",
                "id": format!("m_{index}"), "role": "assistant", "content": []}}),
        )
    };
    let delta = |index: u64, words: &str| {
        (
            "response.output_text.delta",
            serde_json::json!({"output_index": index, "content_index": 0, "delta": words}),
        )
    };
    let (events, outcome) = responses_events(&[
        added(0),
        delta(0, "Hi."),
        (
            "response.output_item.done",
            serde_json::json!({"output_index": 0, "item": {"type": "message", "id": "m_0",
                "role": "assistant", "status": "completed", "content": []}}),
        ),
        added(1),
        delta(1, "A."),
        (
            "response.output_item.done",
            serde_json::json!({"output_index": 1, "item": {"type": "message", "id": "m_1",
            "role": "assistant", "content": [
                {"type": "output_text", "text": "A."},
                {"type": "output_text", "text": "",
                    "annotations": [{"type": "url_citation", "url": "https://b.example"}]},
                {"type": "output_text", "text": "C."},
            ]}}),
        ),
        (
            "response.completed",
            serde_json::json!({"response": {"status": "completed"}}),
        ),
    ])
    .await;
    outcome.expect("clean stream");
    let content = completion_of(events).message.content;
    let fields: Vec<(&str, Option<serde_json::Value>)> = content
        .iter()
        .map(|block| match block {
            ContentBlock::Text {
                text,
                provider_fields,
            } => (
                text.as_str(),
                provider_fields
                    .as_ref()
                    .and_then(|fields| fields.get("content").cloned()),
            ),
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(fields, [
        ("Hi.", Some(serde_json::json!([]))),
        ("A.", Some(serde_json::json!([{}]))),
        (
            "",
            Some(serde_json::json!([{
                "annotations": [{"type": "url_citation", "url": "https://b.example"}]
            }]))
        ),
        ("C.", Some(serde_json::json!([{}]))),
    ]);
}

/// A message part of a type the spec does not define is kept as it came, after its item's
/// parts, and a refusal part with no words is still a refusal.
#[tokio::test]
async fn a_part_of_no_known_type_is_kept_and_an_empty_refusal_stays_one() {
    let audio = serde_json::json!({"type": "output_audio", "transcript": "x", "data": "zzz"});
    let (events, outcome) = responses_events(&[
        (
            "response.output_item.added",
            serde_json::json!({"output_index": 0, "item": {"type": "message", "id": "m_1",
                "role": "assistant", "content": []}}),
        ),
        (
            "response.output_text.delta",
            serde_json::json!({"output_index": 0, "content_index": 0, "delta": "A."}),
        ),
        (
            "response.output_text.delta",
            serde_json::json!({"output_index": 0, "content_index": 2, "delta": "B."}),
        ),
        (
            "response.output_item.done",
            serde_json::json!({"output_index": 0, "item": {"type": "message", "id": "m_1",
            "role": "assistant", "content": [
                {"type": "output_text", "text": "A."},
                audio,
                {"type": "output_text", "text": "B."},
                {"type": "refusal", "refusal": ""},
            ]}}),
        ),
        (
            "response.completed",
            serde_json::json!({"response": {"status": "completed"}}),
        ),
    ])
    .await;
    outcome.expect("clean stream");
    let content = completion_of(events).message.content;
    let [
        ContentBlock::Text { text: first, .. },
        ContentBlock::Text { text: second, .. },
        ContentBlock::Refusal { text: refused, .. },
        ContentBlock::Unrecognized { parts },
    ] = content.as_slice()
    else {
        panic!("{content:?}");
    };
    assert_eq!((first.as_str(), second.as_str()), ("A.", "B."));
    assert!(refused.is_empty());
    assert_eq!(parts, &[audio]);
}

/// A thinking block is shown whole in the order it is recorded in, its parts by their
/// numbers, however they arrived.
#[tokio::test]
async fn a_thinking_block_is_shown_in_the_order_it_is_recorded() {
    let summary = |text: &str| serde_json::json!({"type": "summary_text", "text": text});
    let (events, outcome) = responses_events(&[
        (
            "response.output_item.added",
            serde_json::json!({"output_index": 0,
            "item": {"type": "reasoning", "id": "rs_1", "summary": []}}),
        ),
        (
            "response.reasoning_summary_part.added",
            serde_json::json!({"output_index": 0, "summary_index": 0, "part": summary("")}),
        ),
        (
            "response.reasoning_summary_part.done",
            serde_json::json!({"output_index": 0, "summary_index": 0, "part": summary("")}),
        ),
        (
            "response.reasoning_summary_text.delta",
            serde_json::json!({"output_index": 0, "summary_index": 1, "delta": "Second."}),
        ),
        (
            "response.output_item.done",
            serde_json::json!({"output_index": 0, "item": {"type": "reasoning", "id": "rs_1",
                "summary": [summary("First."), summary("Second.")]}}),
        ),
        (
            "response.completed",
            serde_json::json!({"response": {"status": "completed"}}),
        ),
    ])
    .await;
    outcome.expect("clean stream");
    let mut accumulator = crate::MessageAccumulator::new();
    let mut shown = None;
    for event in events {
        if matches!(event, StreamEvent::ThinkingComplete { .. }) {
            shown = Some(accumulator.pending_thinking());
        }
        accumulator.push(event);
    }
    let content = accumulator.finish().message.content;
    let [ContentBlock::Thinking { parts, .. }] = content.as_slice() else {
        panic!("{content:?}");
    };
    assert_eq!(parts, &[
        meka_base::conversation::ReasoningPart::summary("First."),
        meka_base::conversation::ReasoningPart::summary("Second."),
    ]);
    assert_eq!(shown, Some(meka_base::conversation::reasoning_text(parts)));
}

/// A refusal goes back with the `phase` its message item carried, as text does.
#[test]
fn a_refusal_goes_back_with_its_phase() {
    let input = input_of(&[
        Message::user("hi"),
        assistant(vec![ContentBlock::Refusal {
            text: "no".to_string(),
            provider_fields: Some(serde_json::Map::from_iter([(
                "phase".to_string(),
                serde_json::json!("final_answer"),
            )])),
        }]),
    ]);
    let refusal = input
        .iter()
        .find(|item| item["type"] == "message" && item["role"] == "assistant")
        .unwrap_or_else(|| panic!("{input:?}"));
    assert_eq!(refusal["phase"], "final_answer");
    assert_eq!(refusal["content"][0]["refusal"], "no");
}

/// `run_events` drives `process_event` directly, so it can never reach the fall-through at the
/// bottom of `drive_responses_sse_stream` -- the code that decides what a stream ending with
/// no terminal event means. Drive the real loop instead, the way the Claude decoder's
/// counterpart test does.
async fn decode_sse(body: &str) -> (Vec<StreamEvent>, Result<()>) {
    let response: reqwest::Response = http::Response::builder()
        .status(200)
        .header("content-type", "text/event-stream")
        .body(body.to_string())
        .expect("build response")
        .into();
    let (sender, mut receiver) = mpsc::channel(1024);
    let outcome = drive_responses_sse_stream(
        response,
        Some(CHATGPT_ORIGIN.to_string()),
        Vec::new(),
        sender,
        CancellationToken::new(),
    )
    .await;
    let mut events = Vec::new();
    while let Ok(event) = receiver.try_recv() {
        events.push(event);
    }
    (events, outcome)
}

/// A stream of bare `data:` frames decodes, end to end, through the real driver.
///
/// This is how OpenRouter streams: valid SSE with no `event:` line, the frame named only by the
/// payload's `type`. It has to be asserted here rather than against [`frame_name`] alone,
/// because the *call site* is what can be wrong -- the helper can be perfect while the driver
/// still passes it the wrong string. Every other case in this harness carries an `event:` line
/// and a payload without a `type`, so they exercise only the fallback branch and would stay
/// green while every OpenRouter turn dies with "stream ended before a terminal response event".
#[tokio::test]
async fn a_stream_of_bare_data_frames_decodes_end_to_end() {
    let (events, outcome) = decode_sse(concat!(
        "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\
             \"item\":{\"type\":\"message\"}}\n\n",
        "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\
             \"content_index\":0,\"delta\":\"PO\"}\n\n",
        "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\
             \"content_index\":0,\"delta\":\"NG\"}\n\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\
             \"usage\":{\"input_tokens\":1,\"output_tokens\":2}}}\n\n",
    ))
    .await;
    assert!(outcome.is_ok(), "{outcome:?}");
    let text: String = events
        .iter()
        .filter_map(|event| match event {
            StreamEvent::TextDelta(delta) => Some(delta.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(text, "PONG", "{events:?}");
    assert!(
        events
            .iter()
            .any(|event| matches!(event, StreamEvent::MessageEnd { .. })),
        "the terminal frame must be recognized too: {events:?}"
    );
}

/// A connection cut partway through the answer never sends `response.completed`. Committing
/// that as a finished turn hands the agent half a response and never consults the retry path,
/// which is the one case that path exists for.
#[tokio::test]
async fn a_stream_cut_before_its_terminal_event_is_an_error() {
    let (events, outcome) = decode_sse(concat!(
        "event: response.output_text.delta\n",
        "data: {\"delta\":\"half an ans\"}\n\n",
    ))
    .await;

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

/// The other half of the same boundary: a stream that did reach `response.completed` is
/// finished, and must not be turned into a spurious retry by the check above.
#[tokio::test]
async fn a_stream_that_reaches_its_terminal_event_is_complete() {
    let (_events, outcome) = decode_sse(concat!(
        "event: response.output_text.delta\n",
        "data: {\"delta\":\"a whole answer\"}\n\n",
        "event: response.completed\n",
        "data: {\"response\": {\"id\": \"r1\", \"status\": \"completed\"}}\n\n",
    ))
    .await;

    outcome.expect("a stream with a terminal event is complete");
}

/// The Responses half of the same boundary the Anthropic decoder has: arguments that do not
/// parse are the model's intent, mangled, and running the tool with `{}` executes something
/// it never asked for while reporting success.
#[test]
fn a_tool_call_with_unparseable_arguments_is_rejected_not_run_empty() {
    let (events, outcome) = run_events(&[
        (
            "response.output_item.added",
            serde_json::json!({
                "output_index": 0,
                "item": {"type": "function_call", "call_id": "c1", "name": "file_write"}
            }),
        ),
        (
            "response.function_call_arguments.delta",
            serde_json::json!({"output_index": 0, "delta": "{\"path\": "}),
        ),
        (
            "response.output_item.done",
            serde_json::json!({
                "output_index": 0,
                "item": {
                    "type": "function_call",
                    "call_id": "c1",
                    "name": "file_write",
                    "arguments": "{\"path\": "
                }
            }),
        ),
    ]);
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

#[test]
fn process_event_completed_without_tool_call_is_end_turn() {
    let (events, outcome) = run_events(&[
        (
            "response.output_text.delta",
            serde_json::json!({"delta": "final answer"}),
        ),
        (
            "response.completed",
            serde_json::json!({"response": {"id": "r1", "status": "completed"}}),
        ),
    ]);
    outcome.expect("clean stream");
    assert!(matches!(
        events.last(),
        Some(StreamEvent::MessageEnd {
            stop: crate::Stop {
                reason: StopReason::EndTurn,
                ..
            },
        })
    ));
}

#[test]
fn process_event_tool_call_recovers_arguments_from_done_only() {
    // Server elides per-delta events and sends arguments only on `done`.
    let (events, outcome) = run_events(&[
        (
            "response.output_item.added",
            serde_json::json!({
                "output_index": 0,
                "item": {"type": "function_call", "call_id": "c1", "name": "x"}
            }),
        ),
        (
            "response.output_item.done",
            serde_json::json!({
                "output_index": 0,
                "item": {
                    "type": "function_call",
                    "call_id": "c1",
                    "name": "x",
                    "arguments": "{\"k\":1}"
                }
            }),
        ),
        (
            "response.completed",
            serde_json::json!({"response": {"id": "r1", "status": "completed"}}),
        ),
    ]);
    outcome.expect("clean stream");
    let input = events
        .iter()
        .find_map(|event| match event {
            StreamEvent::ToolUseEnd { input, .. } => Some(input),
            _ => None,
        })
        .expect("ToolUseEnd present");
    assert_eq!(input["k"], 1);
}

#[test]
fn process_event_completed_emits_token_usage() {
    let mut state = SseState::default();
    let events = process_event(
        "response.completed",
        &serde_json::json!({
            "response": {
                "id": "r1",
                "status": "completed",
                "usage": {"input_tokens": 42, "output_tokens": 7}
            }
        }),
        &mut state,
    )
    .expect("ok");
    let usage = events
        .iter()
        .find_map(|event| match event {
            StreamEvent::Usage(usage) => Some(usage),
            _ => None,
        })
        .expect("Usage event");
    assert_eq!(usage.input_tokens, 42);
    assert_eq!(usage.output_tokens, 7);
    assert!(state.finished);
}

#[test]
fn process_event_failed_yields_error_and_propagates() {
    let mut state = SseState::default();
    let result = process_event(
        "response.failed",
        &serde_json::json!({
            "response": {"error": {"message": "too many tokens"}}
        }),
        &mut state,
    );
    assert!(state.finished);
    assert!(
        matches!(result, Err(MekaError::Provider(ref message)) if message.contains("too many tokens"))
    );
}

/// A failed response's error past the bound is cut in the message, and goes to the log whole,
/// as the cut says.
#[test]
fn a_failed_response_s_error_goes_to_the_log_whole() {
    let logs = meka_base::streams::capture::capture_logs(tracing::Level::DEBUG);
    let cause = "c".repeat(meka_base::error::RELAYED_BODY_BYTES);
    let result = process_event(
        "response.failed",
        &serde_json::json!({"response": {"error": {"message": cause}}}),
        &mut SseState::default(),
    );
    assert!(
        matches!(&result, Err(MekaError::Provider(message))
            if message.ends_with(meka_base::error::TRUNCATION_MARKER)),
        "{result:?}"
    );
    assert!(
        logs.logged().contains(&cause),
        "the log holds what the message cut"
    );
}

#[test]
fn process_event_failed_with_server_error_code_is_retryable() {
    let mut state = SseState::default();
    let result = process_event(
        "response.failed",
        &serde_json::json!({
            "response": {"error": {"code": "server_error", "message": "internal error"}}
        }),
        &mut state,
    );
    assert!(matches!(result, Err(MekaError::RetryableProvider { .. })));
}

/// The stream's own error frame names its cause whether the fields sit at the top level or
/// under `error`, and a numeric or server code in either place is retried.
#[test]
fn an_error_frame_names_its_cause_from_either_shape() {
    let mut state = SseState::default();
    let flat = process_event(
        "error",
        &serde_json::json!({"type": "error", "code": "invalid_request", "message": "flat cause"}),
        &mut state,
    );
    assert!(state.finished);
    assert!(
        matches!(flat, Err(MekaError::Provider(ref message)) if message.contains("flat cause")),
        "{flat:?}"
    );
    let mut state = SseState::default();
    // The ChatGPT backend's overload frame as captured on 2026-10-16: nested, and transient.
    let nested = process_event(
        "error",
        &serde_json::json!({"type": "error", "sequence_number": 3, "error": {
            "message": "Our servers are currently overloaded. Please try again later.",
            "type": "service_unavailable_error", "param": null, "code": "server_is_overloaded",
        }}),
        &mut state,
    );
    assert!(
        matches!(nested, Err(MekaError::RetryableProvider { ref message, .. }) if message.contains("Our servers")),
        "{nested:?}"
    );
}

#[test]
fn process_event_failed_without_code_stays_permanent() {
    // No `code`/`type` field at all: the default is not-retryable.
    let mut state = SseState::default();
    let result = process_event(
        "response.failed",
        &serde_json::json!({
            "response": {"error": {"message": "bad request"}}
        }),
        &mut state,
    );
    assert!(matches!(result, Err(MekaError::Provider(_))));
}

/// The stream's top-level `error` frame is a failure with a reason, not an early end.
#[test]
fn the_streams_own_error_frame_ends_the_turn_with_its_reason() {
    let mut state = SseState::default();
    let result = process_event(
        "error",
        &serde_json::json!({"type": "error", "code": "server_error", "message": "try later"}),
        &mut state,
    );
    assert!(state.finished);
    assert!(
        matches!(result, Err(MekaError::RetryableProvider { ref message, .. }) if message.contains("try later")),
        "{result:?}"
    );
}

/// The Responses driver applies the profile's ceiling the same way, for both of its backends.
#[test]
fn a_stated_ceiling_redacts_old_images_on_responses() {
    let with_ceiling = |max_request_bytes: Option<usize>| {
        let api_key: String = "test-key".to_string();
        crate::openai::responses::OpenAiResponsesProvider::from_settings(
            api_key.clone(),
            crate::ProviderBuilder::new(
                meka_base::config::Backend::OpenAiResponses,
                meka_store::AuthCredential::ApiKey(api_key),
                "gpt-5".to_string(),
            )
            .base_url(None)
            .effort(None)
            .max_output_tokens(None)
            .max_request_bytes(max_request_bytes),
        )
        .expect("build test provider")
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

    let (body, notice) = body_within_budget(
        &with_ceiling(Some(4_000)),
        "",
        &messages,
        &[],
        &[],
        &Default::default(),
    )
    .expect("fits after redaction");
    assert!(
        body.contains(meka_base::conversation::BUDGET_REDACTION_NOTE),
        "the old image is redacted: {body}"
    );
    assert!(notice.is_some(), "the redaction is announced");

    let (body, notice) = body_within_budget(
        &with_ceiling(None),
        "",
        &messages,
        &[],
        &[],
        &Default::default(),
    )
    .expect("no ceiling, no refusal");
    assert!(body.contains(&image), "sent as built without a ceiling");
    assert!(notice.is_none());
}

/// The output cap ends the message as `MaxTokens`, with its usage, the way the Claude and Chat
/// Completions drivers report `max_tokens` and `length`: it is a stop, not a failure, so the
/// blocking path keeps the answer.
#[test]
fn process_event_incomplete_for_the_output_cap_ends_as_max_tokens() {
    let mut state = SseState::default();
    let events = process_event(
        "response.incomplete",
        &serde_json::json!({
            "response": {
                "incomplete_details": {"reason": "max_output_tokens"},
                "usage": {"input_tokens": 12, "output_tokens": 512}
            }
        }),
        &mut state,
    )
    .expect("a stop reason, not a failure");
    assert!(state.finished);
    assert!(
        matches!(
                        events.as_slice(),
                        [
                            StreamEvent::Usage(usage),
                            StreamEvent::ResponseFields(fields),
                            StreamEvent::MessageEnd {
         stop: crate::Stop { reason: StopReason::MaxTokens, .. },
        }
                        ] if usage.output_tokens == 512
                            && fields["usage"]["output_tokens"] == 512
                            && !fields.contains_key("incomplete_details")
                    ),
        "{events:?}"
    );
}

/// A content filter ends the reply where it stopped, as a stop of its own class with the
/// details recorded, rather than failing the turn.
#[test]
fn process_event_incomplete_for_a_content_filter_is_a_stop() {
    let mut state = SseState::default();
    let events = process_event(
        "response.incomplete",
        &serde_json::json!({
            "response": {
                "status": "incomplete",
                "incomplete_details": {"reason": "content_filter"}
            }
        }),
        &mut state,
    )
    .expect("a stop, not a failure");
    assert!(state.finished);
    let [StreamEvent::MessageEnd { stop }] = events.as_slice() else {
        panic!("{events:?}");
    };
    assert_eq!(stop.reason, StopReason::ContentFilter);
    assert_eq!(stop.word.as_deref(), Some("incomplete"));
    assert_eq!(
        stop.details,
        Some(serde_json::Map::from_iter([(
            "incomplete_details".to_string(),
            serde_json::json!({"reason": "content_filter"})
        )]))
    );
}

/// An incomplete response that gives no reason is one Meka cannot class, recorded with its
/// word rather than guessed to be the output cap.
#[test]
fn an_incomplete_status_without_a_reason_is_unknown() {
    let mut state = SseState::default();
    let events = process_event(
        "response.completed",
        &serde_json::json!({
            "response": {"id": "r1", "status": "incomplete"}
        }),
        &mut state,
    )
    .expect("ok");
    assert!(
        events
            .iter()
            .any(|event| matches!(event, StreamEvent::MessageEnd {
            stop: crate::Stop { reason: StopReason::Unknown, word: Some(word), .. },
        } if word == "incomplete")),
        "{events:?}"
    );
}

/// An event of the response itself that Meka reads nothing from, as ChatGPT's
/// `response.metadata` is, is kept as it came in the response's record under its type, and
/// stays there when the terminal response states the fields again; a `.done` that restates
/// what its item's done states whole adds nothing.
#[test]
fn an_event_meka_reads_nothing_from_is_kept_as_it_came() {
    let mut state = SseState::default();
    let frame = serde_json::json!({"type": "response.metadata", "metadata": {"a": 1}});
    let events = process_event("response.metadata", &frame, &mut state).expect("ok");
    assert!(
        matches!(events.as_slice(), [StreamEvent::ResponseFields(fields)]
            if fields.get("response.metadata") == Some(&frame)),
        "{events:?}"
    );
    assert!(!state.finished);
    let restated = process_event(
        "response.output_text.done",
        &serde_json::json!({"output_index": 0, "content_index": 0, "text": "whole"}),
        &mut state,
    )
    .expect("ok");
    assert!(restated.is_empty(), "{restated:?}");
    let completed = process_event(
        "response.completed",
        &serde_json::json!({"response": {"id": "resp_1", "status": "completed"}}),
        &mut state,
    )
    .expect("ok");
    assert!(
        completed
            .iter()
            .any(|event| matches!(event, StreamEvent::ResponseFields(fields)
            if fields.get("response.metadata") == Some(&frame) && fields.contains_key("id"))),
        "{completed:?}"
    );
}

#[test]
fn process_event_reasoning_done_emits_thinking_complete_with_signature() {
    let mut state = SseState::default();
    state.items.insert(0, OpenItem {
        kind: ItemKind::Reasoning { showed: true },
        ..OpenItem::default()
    });
    let events = process_event(
        "response.output_item.done",
        &serde_json::json!({
            "output_index": 0,
            "item": {
                "type": "reasoning",
                "id": "rs_123",
                "summary": [],
                "encrypted_content": "OPAQUE"
            }
        }),
        &mut state,
    )
    .expect("ok");
    assert_eq!(events.len(), 1);
    match &events[0] {
        StreamEvent::ThinkingComplete {
            opaque:
                Some(OpaqueReasoning::Sealed {
                    encrypted_content,
                    id,
                    ..
                }),
            ..
        } => {
            assert_eq!(encrypted_content, "OPAQUE");
            assert_eq!(id.as_deref(), Some("rs_123"));
        }
        other => panic!("expected ThinkingComplete, got {other:?}"),
    }
    assert!(state.items.is_empty());
}

/// A list of parts an item states empty, or a value it states where a list of parts goes,
/// is the item's own and kept as stated, since no block tells it from one never stated.
#[test]
fn an_item_s_empty_or_unlisted_parts_are_kept_as_stated() {
    let (events, outcome) = run_events(&[
        (
            "response.output_item.done",
            serde_json::json!({"output_index": 0, "item": {"type": "reasoning", "id": "rs_1",
                "summary": [], "content": [], "encrypted_content": "E"}}),
        ),
        (
            "response.output_item.done",
            serde_json::json!({"output_index": 1, "item": {"type": "message", "role": "assistant",
                "content": null}}),
        ),
        (
            "response.completed",
            serde_json::json!({"response": {"status": "completed"}}),
        ),
    ]);
    outcome.expect("clean stream");
    let message = folded(events);
    let [
        ContentBlock::Thinking {
            provider_fields: Some(reasoning),
            ..
        },
        ContentBlock::Text {
            provider_fields: Some(answer),
            ..
        },
    ] = message.content.as_slice()
    else {
        panic!("{:?}", message.content);
    };
    assert_eq!(reasoning["summary"], serde_json::json!([]));
    assert_eq!(reasoning["content"], serde_json::json!([]));
    assert_eq!(answer["content"], serde_json::Value::Null);
    assert!(answer.contains_key("content"), "{answer:?}");
}

/// A reasoning item's start says the model is reasoning, before any word of a summary and for an
/// item that never states one, and no other item's start does.
#[test]
fn a_reasoning_item_s_start_says_the_model_is_reasoning() {
    let (events, outcome) = run_events(&[
        (
            "response.output_item.added",
            serde_json::json!({"output_index": 0,
                "item": {"type": "reasoning", "id": "rs_1", "summary": []}}),
        ),
        (
            "response.output_item.done",
            serde_json::json!({"output_index": 0, "item": {"type": "reasoning", "id": "rs_1",
                "summary": [], "encrypted_content": "OPAQUE"}}),
        ),
        (
            "response.output_item.added",
            serde_json::json!({"output_index": 1, "item": {"type": "message", "id": "msg_1",
                "role": "assistant", "content": []}}),
        ),
    ]);
    outcome.expect("ok");
    assert!(
        matches!(events.as_slice(), [
            StreamEvent::ThinkingProgress {
                estimated_tokens: None
            },
            StreamEvent::ThinkingComplete { .. },
        ]),
        "{events:?}"
    );
}

/// `encrypted_content` arrives whether or not a summary was asked for, and gating its capture
/// on having seen a summary delta would throw the reasoning chain away for every request that
/// did not also ask for summaries.
#[test]
fn encrypted_reasoning_is_captured_without_a_summary_to_show_for_it() {
    let mut state = SseState::default();
    let events = process_event(
        "response.output_item.done",
        &serde_json::json!({
            "output_index": 0,
            "item": {
                "type": "reasoning",
                "id": "rs_silent",
                "summary": [],
                "encrypted_content": "OPAQUE"
            }
        }),
        &mut state,
    )
    .expect("ok");
    assert!(
        matches!(
            events.as_slice(),
            [StreamEvent::ThinkingComplete {
                opaque: Some(OpaqueReasoning::Sealed {
                    encrypted_content,
                    id,
                    ..
                }), .. }] if id.as_deref() == Some("rs_silent") && encrypted_content == "OPAQUE"
        ),
        "silent reasoning must still be captured, got {events:?}"
    );
}

/// A reasoning item with neither summary nor encrypted content has nothing to render and
/// nothing to replay, so no block stands for it, and it is kept as it came.
#[test]
fn an_empty_reasoning_item_is_kept_as_it_came() {
    let mut state = SseState::default();
    let item = serde_json::json!({ "type": "reasoning", "id": "rs_1", "summary": [] });
    let events = process_event(
        "response.output_item.done",
        &serde_json::json!({ "output_index": 0, "item": item }),
        &mut state,
    )
    .expect("ok");
    assert!(
        matches!(events.as_slice(), [StreamEvent::Unrecognized(kept)] if *kept == item),
        "got {events:?}"
    );
}

/// Two message items are two parts, each with the `phase` its item carried, and they go back
/// as two items with their phases; a refusal part is the model's words, classed a refusal, and
/// goes back as a refusal part.
#[test]
fn message_items_stay_apart_with_their_phase_and_a_refusal_is_its_own() {
    let (events, outcome) = run_events(&[
        (
            "response.output_item.added",
            serde_json::json!({"output_index": 0, "item": {"type": "message"}}),
        ),
        (
            "response.output_text.delta",
            serde_json::json!({"output_index": 0, "content_index": 0, "delta": "Looking."}),
        ),
        (
            "response.output_item.done",
            serde_json::json!({"output_index": 0, "item": {
                "type": "message", "role": "assistant", "phase": "commentary",
                "content": [{"type": "output_text", "text": "Looking."}],
            }}),
        ),
        (
            "response.output_item.added",
            serde_json::json!({"output_index": 1, "item": {"type": "message"}}),
        ),
        (
            "response.output_text.delta",
            serde_json::json!({"output_index": 1, "content_index": 0, "delta": "Done."}),
        ),
        (
            "response.output_item.done",
            serde_json::json!({"output_index": 1, "item": {
                "type": "message", "role": "assistant", "phase": "final_answer",
                "content": [{"type": "output_text", "text": "Done."}],
            }}),
        ),
        (
            "response.output_item.added",
            serde_json::json!({"output_index": 2, "item": {"type": "message"}}),
        ),
        (
            "response.refusal.delta",
            serde_json::json!({"output_index": 2, "content_index": 0, "delta": "Not that part."}),
        ),
        (
            "response.completed",
            serde_json::json!({"response": {"status": "completed"}}),
        ),
    ]);
    outcome.expect("clean stream");
    let mut accumulator = crate::MessageAccumulator::new();
    for event in events {
        accumulator.push(event);
    }
    let completion = accumulator.finish();
    assert_eq!(completion.stop.reason, StopReason::Refusal);
    let phases: Vec<(&str, Option<&serde_json::Value>)> = completion
        .message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text {
                text,
                provider_fields,
            } => Some((
                text.as_str(),
                provider_fields
                    .as_ref()
                    .and_then(|fields| fields.get("phase")),
            )),
            _ => None,
        })
        .collect();
    assert_eq!(phases, [
        ("Looking.", Some(&serde_json::json!("commentary"))),
        ("Done.", Some(&serde_json::json!("final_answer"))),
    ]);
    let input = input_of(&[Message::user("hi"), completion.message]);
    let sent: Vec<&serde_json::Value> = input
        .iter()
        .filter(|item| item["role"] == "assistant")
        .collect();
    assert_eq!(sent.len(), 3, "{input:?}");
    assert_eq!(sent[0]["phase"], "commentary");
    assert_eq!(sent[1]["phase"], "final_answer");
    assert_eq!(sent[2]["content"][0]["type"], "refusal");
    assert_eq!(sent[2]["content"][0]["refusal"], "Not that part.");
}

/// Every field a Responses reply returns has a home: a message item's own fields and each
/// content part's beyond its words ride its text, a reasoning item's own ride its thinking,
/// and the response object's are the record's, without what restates the request, save the
/// tier actually used.
#[test]
fn every_field_a_responses_reply_returns_has_a_home() {
    let mut state = SseState {
        restated: ["model", "instructions", "tools", "service_tier"]
            .map(str::to_string)
            .to_vec(),
        ..SseState::default()
    };
    let mut events = Vec::new();
    for (name, data) in [
        (
            "response.output_item.added",
            serde_json::json!({"output_index": 0, "item": {"type": "reasoning", "id": "rs_1"}}),
        ),
        (
            "response.reasoning_summary_part.added",
            serde_json::json!({"output_index": 0, "summary_index": 0}),
        ),
        (
            "response.reasoning_summary_text.delta",
            serde_json::json!({"output_index": 0, "summary_index": 0, "delta": "Plan"}),
        ),
        (
            "response.output_item.done",
            serde_json::json!({"output_index": 0, "item": {"type": "reasoning", "id": "rs_1", "status": "completed",
                "summary": [{"type": "summary_text", "text": "Plan"}],
                "encrypted_content": "E"}}),
        ),
        (
            "response.output_item.added",
            serde_json::json!({"output_index": 1, "item": {"type": "message", "id": "msg_1"}}),
        ),
        (
            "response.output_text.delta",
            serde_json::json!({"output_index": 1, "content_index": 0, "delta": "Done."}),
        ),
        (
            "response.output_item.done",
            serde_json::json!({"output_index": 1, "item": {"type": "message", "id": "msg_1", "role": "assistant",
                "status": "completed", "content": [{"type": "output_text", "text": "Done.",
                "annotations": [{"type": "url_citation", "url": "u"}]}]}}),
        ),
        (
            "response.completed",
            serde_json::json!({"response": {"id": "resp_1", "object": "response",
                "status": "completed", "model": "gpt-x", "instructions": "a long prompt",
                "tools": [{"type": "function", "name": "t"}], "service_tier": "default",
                "temperature": 1.0, "output": [], "usage": {"input_tokens": 3,
                "output_tokens": 2, "output_tokens_details": {"reasoning_tokens": 1}}}}),
        ),
    ] {
        events.extend(process_event(name, &data, &mut state).expect("a frame"));
    }
    let mut accumulator = crate::MessageAccumulator::new();
    for event in events {
        accumulator.push(event);
    }
    let completion = accumulator.finish();
    let [
        ContentBlock::Thinking {
            provider_fields: Some(thinking_fields),
            ..
        },
        ContentBlock::Text {
            provider_fields: Some(text_fields),
            ..
        },
    ] = completion.message.content.as_slice()
    else {
        panic!("{:?}", completion.message.content);
    };
    assert_eq!(
        serde_json::Value::Object(thinking_fields.clone()),
        serde_json::json!({"status": "completed"})
    );
    assert_eq!(
        serde_json::Value::Object(text_fields.clone()),
        serde_json::json!({"id": "msg_1", "status": "completed",
            "content": [{"annotations": [{"type": "url_citation", "url": "u"}]}]})
    );
    let record = completion
        .response_fields
        .expect("the response's own fields");
    assert_eq!(record["id"], "resp_1");
    assert_eq!(
        record["service_tier"], "default",
        "the tier used is the response's"
    );
    assert_eq!(
        record["temperature"], 1.0,
        "a default the request did not set is stated"
    );
    assert_eq!(
        record["usage"]["output_tokens_details"]["reasoning_tokens"],
        1
    );
    for held in ["instructions", "tools", "model", "status", "output"] {
        assert!(!record.contains_key(held), "{held}: {record:?}");
    }
}

/// A call is the one the item that opened it names, and one it did not name is named by the
/// item that finishes it; a call neither names is kept as it came and never run. Each way the
/// reply holds the call once.
#[test]
fn a_call_is_named_by_the_item_that_opens_or_finishes_it() {
    let blocks = |added: serde_json::Value, done: serde_json::Value| {
        let (events, outcome) = run_events(&[
            (
                "response.output_item.added",
                serde_json::json!({"output_index": 0, "item": added}),
            ),
            (
                "response.function_call_arguments.delta",
                serde_json::json!({"output_index": 0, "delta": "{}"}),
            ),
            (
                "response.output_item.done",
                serde_json::json!({"output_index": 0, "item": done}),
            ),
        ]);
        if let Err(error) = outcome {
            panic!("{error}");
        }
        let mut accumulator = crate::MessageAccumulator::new();
        for event in events {
            accumulator.push(event);
        }
        accumulator
            .finish()
            .message
            .content
            .iter()
            .map(|block| match block {
                ContentBlock::ToolUse {
                    id, name, unparsed, ..
                } => format!("call {id} {name} refused={}", unparsed.is_some()),
                ContentBlock::Unrecognized { .. } => "unrecognized".to_string(),
                other => format!("{other:?}"),
            })
            .collect::<Vec<_>>()
    };
    let named = serde_json::json!({"type": "function_call", "call_id": "c1",
        "name": "file_read", "arguments": "{}"});
    let unnamed = serde_json::json!({"type": "function_call", "arguments": "{}"});
    assert_eq!(blocks(named.clone(), unnamed.clone()), [
        "call c1 file_read refused=false"
    ]);
    assert_eq!(blocks(unnamed.clone(), named), [
        "call c1 file_read refused=false"
    ]);
    assert_eq!(blocks(unnamed.clone(), unnamed), ["unrecognized"]);
}

/// A finished call whose `arguments` is not the string the spec defines is refused with what
/// was there, never run with arguments it did not send; one that sends none reads what its
/// deltas carried.
#[test]
fn a_finished_call_s_arguments_are_read_as_the_spec_defines_them() {
    let call = |arguments: Option<serde_json::Value>| {
        let mut item = serde_json::json!({"type": "function_call", "call_id": "c1",
            "name": "file_read"});
        if let Some(arguments) = arguments {
            item["arguments"] = arguments;
        }
        let (events, outcome) = run_events(&[
            (
                "response.output_item.added",
                serde_json::json!({"output_index": 0, "item": {"type": "function_call",
                    "call_id": "c1", "name": "file_read"}}),
            ),
            (
                "response.function_call_arguments.delta",
                serde_json::json!({"output_index": 0, "delta": "{\"path\":\"a\"}"}),
            ),
            (
                "response.output_item.done",
                serde_json::json!({"output_index": 0, "item": item}),
            ),
        ]);
        if let Err(error) = outcome {
            panic!("{error}");
        }
        events
            .into_iter()
            .find_map(|event| match event {
                StreamEvent::ToolUseEnd { input, .. } => Some(Ok(input)),
                StreamEvent::ToolCallRefused { unparsed, .. } => Some(Err(unparsed)),
                _ => None,
            })
            .expect("the call ends")
    };
    assert_eq!(call(None), Ok(serde_json::json!({"path": "a"})));
    assert_eq!(
        call(Some(serde_json::Value::Null)),
        Ok(serde_json::json!({"path": "a"}))
    );
    let refused = call(Some(serde_json::json!({"path": "b"}))).expect_err("refused");
    assert_eq!(refused.text.as_deref(), Some("{\"path\":\"b\"}"));
}

/// The fields the spec defines on an `output_text` part, its `annotations` and `logprobs`, go
/// back on the part as it held them; its other fields do not.
#[test]
fn a_text_part_s_annotations_go_back_on_it() {
    let annotations = serde_json::json!([{"type": "url_citation", "url": "u"}]);
    let input = input_of(&[Message::user("hi"), Message {
        role: meka_base::conversation::Role::Assistant,
        content: vec![ContentBlock::Text {
            text: "Done.".to_string(),
            provider_fields: serde_json::json!({"id": "msg_1",
                    "content": [{"annotations": annotations, "logprobs": [], "other": 1}]})
            .as_object()
            .cloned(),
        }],
        provider_fields: None,
    }]);
    assert_eq!(
        input[1]["content"],
        serde_json::json!([{"type": "output_text", "text": "Done.",
            "annotations": annotations, "logprobs": []}])
    );
}

/// A reply recorded with nothing in it puts no item on the wire, which carries no empty output,
/// whether it holds no part or a `message` item that streamed no words.
#[test]
fn an_empty_reply_puts_no_item_on_the_wire() {
    let reply = |content| meka_base::conversation::Message {
        role: meka_base::conversation::Role::Assistant,
        content,
        provider_fields: None,
    };
    let input = input_of(&[
        Message::user("hi"),
        reply(Vec::new()),
        Message::user("again"),
        reply(vec![ContentBlock::Text {
            text: String::new(),
            provider_fields: Some(serde_json::Map::from_iter([(
                "phase".to_owned(),
                serde_json::json!("final_answer"),
            )])),
        }]),
        Message::user("once more"),
    ]);
    assert_eq!(input.len(), 3, "{input:?}");
    assert!(input.iter().all(|item| item["role"] == "user"), "{input:?}");
}

/// An output item of a type Meka reads nothing from is kept as it came, and never sent back.
#[test]
fn an_unknown_output_item_is_kept_and_never_sent() {
    let (events, outcome) = run_events(&[
        (
            "response.output_item.done",
            serde_json::json!({"output_index": 0, "item": {"type": "web_search_call", "id": "ws_1"}}),
        ),
        (
            "response.output_item.added",
            serde_json::json!({"output_index": 1, "item": {"type": "message"}}),
        ),
        (
            "response.output_text.delta",
            serde_json::json!({"output_index": 1, "content_index": 0, "delta": "Found it."}),
        ),
        (
            "response.completed",
            serde_json::json!({"response": {"status": "completed"}}),
        ),
    ]);
    outcome.expect("clean stream");
    let mut accumulator = crate::MessageAccumulator::new();
    for event in events {
        accumulator.push(event);
    }
    let message = accumulator.finish().message;
    assert!(
        matches!(&message.content[0], ContentBlock::Unrecognized { parts }
            if parts[0]["type"] == "web_search_call"),
        "{:?}",
        message.content
    );
    let input = input_of(&[Message::user("hi"), message]);
    assert!(
        !input.iter().any(|item| item["type"] == "web_search_call"),
        "{input:?}"
    );
}

/// Each summary part and each part of raw reasoning is recorded as the part it is, with
/// nothing Meka wrote between them, and goes back in the arrays it came in.
#[test]
fn reasoning_parts_are_kept_as_returned_and_go_back_as_returned() {
    let (events, outcome) = run_events(&[
        (
            "response.output_item.added",
            serde_json::json!({ "output_index": 0, "item": {"type": "reasoning", "id": "rs_1"} }),
        ),
        (
            "response.reasoning_summary_part.added",
            serde_json::json!({ "output_index": 0, "summary_index": 0 }),
        ),
        (
            "response.reasoning_summary_text.delta",
            serde_json::json!({ "output_index": 0, "summary_index": 0, "delta": "**First**\nthinking" }),
        ),
        (
            "response.reasoning_summary_part.done",
            serde_json::json!({ "output_index": 0, "summary_index": 0 }),
        ),
        (
            "response.reasoning_summary_part.added",
            serde_json::json!({ "output_index": 0, "summary_index": 1 }),
        ),
        (
            "response.reasoning_summary_text.delta",
            serde_json::json!({ "output_index": 0, "summary_index": 1, "delta": "**Second**" }),
        ),
        (
            "response.reasoning_summary_part.done",
            serde_json::json!({ "output_index": 0, "summary_index": 1 }),
        ),
        (
            "response.reasoning_text.delta",
            serde_json::json!({ "output_index": 0, "content_index": 0, "delta": "raw" }),
        ),
        (
            "response.output_item.done",
            serde_json::json!({ "output_index": 0, "item": {
                "type": "reasoning",
                "id": "rs_1",
                "encrypted_content": "SEALED",
            }}),
        ),
    ]);
    outcome.expect("clean stream");
    let mut accumulator = crate::MessageAccumulator::new();
    for event in events {
        accumulator.push(event);
    }
    let message = accumulator.finish().message;
    let [ContentBlock::Thinking { parts, .. }] = message.content.as_slice() else {
        panic!("{:?}", message.content);
    };
    assert_eq!(parts, &[
        meka_base::conversation::ReasoningPart::summary("**First**\nthinking"),
        meka_base::conversation::ReasoningPart::summary("**Second**"),
        meka_base::conversation::ReasoningPart::reasoning("raw"),
    ]);
    // Through the encoder, as the next request sends it: the block was sealed by no endpoint
    // this request reaches, so its readable parts go back without the seal.
    let mut reply = message.clone();
    reply.content.push(ContentBlock::Text {
        text: "The answer.".to_string(),
        provider_fields: None,
    });
    let body = build_request_body("m", "", &[Message::user("q"), reply], &[], None, None, true);
    let item = body["input"]
        .as_array()
        .and_then(|input| input.iter().find(|item| item["type"] == "reasoning"))
        .unwrap_or_else(|| panic!("{body}"));
    assert!(item.get("encrypted_content").is_none(), "{item}");
    assert!(item.get("id").is_none(), "{item}");
    assert_eq!(
        item["summary"],
        serde_json::json!([
            {"type": "summary_text", "text": "**First**\nthinking"},
            {"type": "summary_text", "text": "**Second**"},
        ])
    );
    assert_eq!(
        item["content"],
        serde_json::json!([{"type": "reasoning_text", "text": "raw"}])
    );
}

fn image_content(media_type: &str, data: &str) -> ToolResultContent {
    ToolResultContent::Image {
        source: meka_base::image::ImageSource::Base64 {
            media_type: media_type.to_string(),
            data: data.to_string(),
        },
    }
}

#[test]
fn build_tool_result_output_text_only_returns_string() {
    let content = vec![ToolResultContent::Text {
        text: "result".to_string(),
    }];
    let out = build_tool_result_output(&content);
    assert_eq!(out, serde_json::Value::String("result".to_string()));
}

#[test]
fn build_tool_result_output_with_image_returns_array() {
    let content = vec![
        ToolResultContent::Text {
            text: "before".to_string(),
        },
        image_content("image/png", "AAAA"),
        ToolResultContent::Text {
            text: "after".to_string(),
        },
    ];
    let out = build_tool_result_output(&content);
    let array = out.as_array().expect("should be array when image present");
    assert_eq!(array.len(), 3);
    assert_eq!(array[0]["type"], "input_text");
    assert_eq!(array[0]["text"], "before");
    assert_eq!(array[1]["type"], "input_image");
    assert_eq!(array[1]["image_url"], "data:image/png;base64,AAAA");
    assert_eq!(array[1]["detail"], "auto");
    assert_eq!(array[2]["type"], "input_text");
    assert_eq!(array[2]["text"], "after");
}

#[test]
fn build_tool_result_output_image_only_returns_array() {
    let content = vec![image_content("image/jpeg", "DEAD")];
    let out = build_tool_result_output(&content);
    let array = out.as_array().expect("should be array");
    assert_eq!(array.len(), 1);
    assert_eq!(array[0]["type"], "input_image");
    assert_eq!(array[0]["image_url"], "data:image/jpeg;base64,DEAD");
}

#[test]
fn function_call_output_carries_image_array_in_request_body() {
    // End-to-end: build_request_body wires build_tool_result_output via encode_user_message;
    // confirm the function_call_output's `output` field is the array form when an image is
    // present.
    let mut messages = vec![Message::user("look at this"), Message {
        role: Role::Assistant,
        content: vec![ContentBlock::ToolUse {
            id: "call_1".to_string(),
            name: "screenshot".to_string(),
            input: serde_json::json!({}),
            unparsed: None,
            provider_fields: None,
        }],
        provider_fields: None,
    }];
    messages.push(Message {
        role: Role::User,
        content: vec![ContentBlock::ToolResult {
            tool_use_id: "call_1".to_string(),
            content: vec![image_content("image/png", "QkFTRTY0")],
            is_error: false,
            display: None,
        }],
        provider_fields: None,
    });
    let body = build_request_body("gpt-5", "", &messages, &[], None, None, true);
    let input = body["input"].as_array().expect("input array");
    let output_item = input
        .iter()
        .find(|item| item["type"] == "function_call_output")
        .expect("function_call_output present");
    let output = output_item["output"]
        .as_array()
        .expect("output should be array (image present)");
    assert_eq!(output.len(), 1);
    assert_eq!(output[0]["type"], "input_image");
    assert_eq!(output[0]["image_url"], "data:image/png;base64,QkFTRTY0");
}

fn thinking(summary: &str, encrypted: Option<&str>, id: Option<&str>) -> ContentBlock {
    ContentBlock::Thinking {
        parts: (!summary.is_empty())
            .then(|| meka_base::conversation::ReasoningPart::summary(summary))
            .into_iter()
            .collect(),
        opaque: encrypted.map(|encrypted_content| OpaqueReasoning::Sealed {
            encrypted_content: encrypted_content.to_string(),
            id: id.map(str::to_string),
            origin: Some("https://chatgpt.com".to_string()),
        }),
        provider_fields: None,
    }
}

fn tool_call(id: &str) -> ContentBlock {
    ContentBlock::ToolUse {
        id: id.to_string(),
        name: "file_read".to_string(),
        input: serde_json::json!({}),
        unparsed: None,
        provider_fields: None,
    }
}

fn definition(name: &str) -> ToolDefinition {
    ToolDefinition::new(
        name,
        format!("{name} does a thing"),
        serde_json::json!({"type": "object"}),
    )
}

/// The `tool_search` a request is handed where the endpoint's own search item loads, as the
/// registry declares it there.
fn search_item() -> ToolDefinition {
    ToolDefinition::new(
        SEARCH_TOOL_NAME,
        "Find deferred tools by keyword, or load them by exact name.",
        serde_json::json!({
            "type": "object",
            "properties": {
                "query": {"type": "string"},
                "names": {"type": "array", "items": {"type": "string"}},
            },
        }),
    )
}

/// On a searched wire the `tool_search` the request was handed is declared as the endpoint's
/// own search item with client execution, under the tool's own description and parameters and in
/// its place in the array, and every deferred tool rides behind with `defer_loading`. An
/// appending wire sends the array as built.
#[test]
fn a_searched_wire_declares_the_tool_search_it_is_handed_as_the_endpoint_s_search_item() {
    let deferred = [definition("mcp__kv__probe")];
    let declared =
        |delivery: DeferredToolDelivery, tools: &[ToolDefinition], deferred: &[ToolDefinition]| {
            let body = build_request_body_for(
                delivery,
                deferred,
                "gpt-5",
                "",
                &[Message::user("hi")],
                tools,
                None,
                None,
                true,
                Some(CHATGPT_ORIGIN),
            );
            body["tools"].as_array().cloned().unwrap_or_default()
        };

    let item = search_item();
    let searched = declared(
        DeferredToolDelivery::Searched,
        &[definition("file_read"), item.clone()],
        &deferred,
    );
    assert_eq!(
        searched[1],
        serde_json::json!({
            "type": "tool_search",
            "execution": "client",
            "description": item.description,
            "parameters": item.parameters,
        }),
        "{searched:?}"
    );
    let functions: Vec<(&str, bool)> = [&searched[0], &searched[2]]
        .iter()
        .map(|tool| {
            (
                tool["name"].as_str().unwrap_or(""),
                tool["defer_loading"] == true,
            )
        })
        .collect();
    assert_eq!(functions, vec![
        ("file_read", false),
        ("mcp__kv__probe", true)
    ]);
    assert_eq!(searched.len(), 3, "{searched:?}");

    let discovery = [
        definition(LOAD_TOOL_NAME),
        definition(SEARCH_TOOL_NAME),
        definition("file_read"),
    ];
    let appended = declared(DeferredToolDelivery::Appended, &discovery, &[]);
    assert_eq!(appended.len(), 3);
    assert!(
        appended
            .iter()
            .all(|tool| tool.get("defer_loading").is_none())
    );
}

/// The search item is the `tool_search` the request was handed: with none among its tools, where
/// a filter or a scope withholds it or nothing is deferred, the wire declares no item and no
/// `defer_loading` entry, which only the item's output could load, and a search the conversation
/// holds goes back as the function call and output it reads as, its references the names they
/// are.
#[test]
fn a_request_handed_no_tool_search_declares_no_search_item() {
    let history = [
        Message::user("hi"),
        assistant(vec![ContentBlock::ToolUse {
            id: "call_1".to_string(),
            name: SEARCH_TOOL_NAME.to_string(),
            input: serde_json::json!({"names": ["mcp__kv__probe"]}),
            unparsed: None,
            provider_fields: None,
        }]),
        Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: "call_1".to_string(),
                content: vec![ToolResultContent::ToolReference {
                    tool_name: "mcp__kv__probe".to_string(),
                }],
                is_error: false,
                display: None,
            }],
            provider_fields: None,
        },
    ];
    let body = |tools: &[ToolDefinition], deferred: &[ToolDefinition]| {
        build_request_body_for(
            DeferredToolDelivery::Searched,
            deferred,
            "gpt-5",
            "",
            &history,
            tools,
            None,
            None,
            true,
            Some(CHATGPT_ORIGIN),
        )
    };
    let deferred = [definition("mcp__kv__probe")];

    let withheld = body(&[definition("file_read")], &deferred);
    let tools = withheld["tools"].as_array().cloned().unwrap_or_default();
    assert_eq!(tools.len(), 1, "{tools:?}");
    assert_eq!(tools[0]["type"], "function", "{tools:?}");
    assert_eq!(tools[0]["name"], "file_read", "{tools:?}");
    assert_eq!(withheld["input"][1]["type"], "function_call", "{withheld}");
    assert_eq!(withheld["input"][1]["name"], "tool_search", "{withheld}");
    assert_eq!(withheld["input"][2]["type"], "function_call_output");
    assert_eq!(withheld["input"][2]["output"], "mcp__kv__probe");

    // A request that carries no tool at all, as a summary's does, replays the search the same
    // way and declares nothing.
    let summary = body(&[], &[]);
    assert!(summary.get("tools").is_none(), "{summary}");
    assert_eq!(summary["input"][1]["type"], "function_call", "{summary}");

    // Handed the tool, the same history replays as the item's own, its output carrying what the
    // request still declares.
    let held = body(&[search_item(), definition("file_read")], &[]);
    assert_eq!(held["tools"][0]["type"], "tool_search", "{held}");
    assert_eq!(held["input"][1]["type"], "tool_search_call", "{held}");
    assert_eq!(held["input"][2]["type"], "tool_search_output", "{held}");
    assert_eq!(
        held["input"][2]["tools"].as_array().map(Vec::len),
        Some(0),
        "nothing declared to deliver"
    );
}

/// A recorded `tool_search` call replays as the endpoint's own items on a searched wire, its
/// result as a `tool_search_output` carrying the definitions it referenced; on any other
/// delivery the same history is a function call whose output reads the reference as text.
#[test]
fn a_recorded_search_replays_as_the_endpoint_s_items_on_a_searched_wire() {
    let history = [
        Message::user("hi"),
        assistant(vec![ContentBlock::ToolUse {
            id: "call_1".to_string(),
            name: SEARCH_TOOL_NAME.to_string(),
            input: serde_json::json!({"names": ["mcp__kv__probe"]}),
            unparsed: None,
            provider_fields: None,
        }]),
        Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: "call_1".to_string(),
                content: vec![
                    ToolResultContent::Text {
                        text: "loaded".to_string(),
                    },
                    ToolResultContent::ToolReference {
                        tool_name: "mcp__kv__probe".to_string(),
                    },
                ],
                is_error: false,
                display: None,
            }],
            provider_fields: None,
        },
    ];
    let deferred = [definition("mcp__kv__probe")];
    let tools = [search_item()];
    let input = |delivery: DeferredToolDelivery| {
        build_request_body_for(
            delivery,
            &deferred,
            "gpt-5",
            "",
            &history,
            &tools,
            None,
            None,
            true,
            Some(CHATGPT_ORIGIN),
        )["input"]
            .as_array()
            .cloned()
            .expect("input array")
    };

    let searched = input(DeferredToolDelivery::Searched);
    assert_eq!(searched[1]["type"], "tool_search_call", "{searched:?}");
    assert_eq!(searched[1]["call_id"], "call_1");
    assert_eq!(searched[1]["arguments"]["names"][0], "mcp__kv__probe");
    assert_eq!(searched[1]["execution"], "client");
    assert_eq!(searched[2]["type"], "tool_search_output");
    assert_eq!(searched[2]["call_id"], "call_1");
    assert_eq!(searched[2]["tools"][0]["name"], "mcp__kv__probe");
    assert!(searched[2]["tools"][0].get("defer_loading").is_none());
    // The words of the result follow the item, which has no place for them.
    assert_eq!(searched[3]["type"], "message", "{searched:?}");
    assert_eq!(searched[3]["content"][0]["text"], "loaded");
    assert_eq!(searched.len(), 4);

    let appended = input(DeferredToolDelivery::Appended);
    assert_eq!(appended[1]["type"], "function_call", "{appended:?}");
    assert_eq!(appended[2]["type"], "function_call_output");
    let output = appended[2]["output"].as_str().expect("text output");
    assert!(
        output.contains("loaded") && output.contains("mcp__kv__probe"),
        "{output}"
    );
}

/// The endpoint's search item arrives whole on its done frame and dispatches as Meka's search
/// tool, which answers both a query and a list of names.
#[test]
fn a_tool_search_call_item_dispatches_as_the_search_tool() {
    let (events, outcome) = run_events(&[
        (
            "response.output_item.added",
            serde_json::json!({"output_index": 0, "item": {"type": "tool_search_call", "call_id": "call_1", "execution": "client", "arguments": {}, "status": "in_progress"}}),
        ),
        (
            "response.output_item.done",
            serde_json::json!({"output_index": 0, "item": {"type": "tool_search_call", "call_id": "call_1", "execution": "client", "arguments": {"names": ["mcp__kv__probe"]}, "status": "completed"}}),
        ),
        (
            "response.completed",
            serde_json::json!({"response": {"id": "r1", "status": "completed"}}),
        ),
    ]);
    outcome.expect("clean stream");
    assert!(
        matches!(
                        events.as_slice(),
                        [
                            StreamEvent::ToolUseStart { id, name },
                            StreamEvent::ToolUseEnd { input, .. },
                            StreamEvent::ResponseFields(_),
                            StreamEvent::MessageEnd {
         stop: crate::Stop { reason: StopReason::ToolUse, .. },
        },
                        ] if id == "call_1" && name == SEARCH_TOOL_NAME && input["names"][0] == "mcp__kv__probe"
                    ),
        "{events:?}"
    );
}

fn assistant(content: Vec<ContentBlock>) -> Message {
    Message {
        role: Role::Assistant,
        content,
        provider_fields: None,
    }
}

fn input_of(messages: &[Message]) -> Vec<serde_json::Value> {
    build_request_body("gpt-5", "", messages, &[], Some("high"), None, true)["input"]
        .as_array()
        .expect("input array")
        .clone()
}

/// The whole point of the `include`: reasoning Meka asked the server to encrypt has to go back
/// out on the next request, or the model restarts its chain of thought at every tool call.
#[test]
fn encrypted_reasoning_is_replayed_on_the_next_request() {
    let input = input_of(&[
        Message::user("hi"),
        assistant(vec![
            thinking("weighing it up", Some("OPAQUE"), Some("rs_1")),
            tool_call("call_1"),
        ]),
    ]);

    let reasoning = input
        .iter()
        .find(|item| item["type"] == "reasoning")
        .expect("the reasoning item must survive the round trip");
    assert_eq!(reasoning["id"], "rs_1");
    assert_eq!(reasoning["encrypted_content"], "OPAQUE");
    assert_eq!(reasoning["summary"][0]["type"], "summary_text");
    assert_eq!(reasoning["summary"][0]["text"], "weighing it up");
}

/// The API pairs a reasoning item with the output it produced and rejects one left dangling
/// ("was provided without its required following item"). `without_tool_use` reaches that shape
/// on any interrupted turn, so the encoder has to refuse it rather than the server.
#[test]
fn reasoning_with_nothing_after_it_is_not_sent() {
    let interrupted = assistant(vec![
        thinking("weighing it up", Some("OPAQUE"), Some("rs_1")),
        tool_call("call_1"),
    ])
    .without_tool_use();
    let input = input_of(&[Message::user("hi"), interrupted]);

    assert!(
        !input.iter().any(|item| item["type"] == "reasoning"),
        "a dangling reasoning item would be rejected: {input:?}"
    );
}

/// What the API wants after a reasoning item is the output that reasoning produced. Another
/// reasoning item is not that, so a turn cut down to nothing but thinking sends none of it --
/// otherwise the last one still dangles and takes the whole request down with it.
#[test]
fn reasoning_does_not_count_as_another_reasoning_item_s_follower() {
    let input = input_of(&[
        Message::user("hi"),
        assistant(vec![
            thinking("first", Some("ONE"), Some("rs_1")),
            thinking("second", Some("TWO"), Some("rs_2")),
        ]),
    ]);

    assert!(
        !input.iter().any(|item| item["type"] == "reasoning"),
        "got {input:?}"
    );
}

/// Reasoning has to precede the output it produced, so the encoder cannot emit every text block
/// first and every call after: a turn that thought twice would come back in an order the API
/// rejects.
#[test]
fn reasoning_precedes_the_output_it_produced_across_two_thinking_rounds() {
    let input = input_of(&[
        Message::user("hi"),
        assistant(vec![
            ContentBlock::Text {
                text: "let me look".to_string(),
                provider_fields: None,
            },
            thinking("first", Some("ONE"), Some("rs_1")),
            tool_call("call_1"),
            thinking("second", Some("TWO"), Some("rs_2")),
            ContentBlock::Text {
                text: "done".to_string(),
                provider_fields: None,
            },
        ]),
    ]);

    let shape: Vec<&str> = input
        .iter()
        .filter_map(|item| item["type"].as_str())
        .collect();
    assert_eq!(shape, [
        // The user turn, then text the model wrote before it thought, then each round of
        // reasoning immediately ahead of what that reasoning produced.
        "message",
        "message",
        "reasoning",
        "function_call",
        "reasoning",
        "message"
    ]);
    assert_eq!(input[2]["encrypted_content"], "ONE");
    assert_eq!(input[4]["encrypted_content"], "TWO");
}

/// A session is not bound to the provider that recorded it: `meka -r --profile other` resumes one
/// under anything. Reasoning another wire recorded goes back here as the reasoning it reads as,
/// and what only its own endpoint can open stays behind: a Claude signature is a MAC from
/// another cryptosystem, never sent as `encrypted_content`.
#[test]
fn another_wires_reasoning_goes_back_as_it_reads_without_its_seal() {
    for opaque in [
        OpaqueReasoning::Signed {
            signature: "CLAUDE_MAC".to_string(),
        },
        OpaqueReasoning::Verbatim,
    ] {
        let foreign_turn = assistant(vec![
            ContentBlock::Thinking {
                parts: vec![meka_base::conversation::ReasoningPart::reasoning(
                    "the full reasoning",
                )],
                opaque: Some(opaque.clone()),
                provider_fields: None,
            },
            ContentBlock::Text {
                text: "answer".to_string(),
                provider_fields: None,
            },
        ]);
        let serialized = serde_json::to_string(&serde_json::Value::Array(input_of(&[
            Message::user("hi"),
            foreign_turn.clone(),
        ])))
        .expect("serialize");

        assert!(
            !serialized.contains("CLAUDE_MAC"),
            "{opaque:?}: {serialized}"
        );
        assert!(
            !serialized.contains("encrypted_content"),
            "{opaque:?}: {serialized}"
        );
        let input = input_of(&[Message::user("hi"), foreign_turn]);
        let reasoning = input
            .iter()
            .find(|item| item["type"] == "reasoning")
            .unwrap_or_else(|| panic!("{opaque:?}: {serialized}"));
        assert_eq!(
            reasoning["content"],
            serde_json::json!([{"type": "reasoning_text", "text": "the full reasoning"}]),
            "{opaque:?}"
        );
    }
}

/// Reasoning nothing sealed goes back as the parts it holds, since the wire has a slot for
/// them, with no seal and no id.
#[test]
fn a_summary_without_encrypted_content_goes_back_as_it_reads() {
    let input = input_of(&[
        Message::user("hi"),
        assistant(vec![thinking("visible only", None, None), tool_call("c1")]),
    ]);

    let reasoning = input
        .iter()
        .find(|item| item["type"] == "reasoning")
        .unwrap_or_else(|| panic!("{input:?}"));
    assert_eq!(
        reasoning["summary"],
        serde_json::json!([{"type": "summary_text", "text": "visible only"}])
    );
    assert!(reasoning.get("encrypted_content").is_none(), "{reasoning}");
    assert!(reasoning.get("id").is_none(), "{reasoning}");
}

/// A sealed reasoning item that never carried an id is still replayed to its sealer, as Codex
/// replays one (`Option<ResponseItemId>`, skipped when absent).
#[test]
fn a_reasoning_item_without_an_id_is_still_replayed() {
    let input = input_of(&[
        Message::user("hi"),
        assistant(vec![thinking("", Some("OPAQUE"), None), tool_call("c1")]),
    ]);

    let reasoning = input
        .iter()
        .find(|item| item["type"] == "reasoning")
        .expect("present");
    assert!(reasoning.get("id").is_none(), "got {reasoning:?}");
    assert_eq!(reasoning["summary"], serde_json::json!([]));
}

/// Without this the model still reasons and the user sees nothing, which reads as a hang.
/// Codex asks for `auto`; so does Meka, on the one backend whose endpoint is always OpenAI.
#[test]
fn the_two_asks_compose_into_a_reasoning_block_even_with_no_effort_set() {
    let mut body = build_request_body("gpt-5", "", &[], &[], None, None, true);
    assert!(body.get("reasoning").is_none(), "no effort, no reasoning");

    request_reasoning_summary(&mut body);
    assert_eq!(body["reasoning"]["summary"], "auto");

    // And settling `reasoning` is what lets the `include` apply to a default profile, which
    // states no reasoning of its own.
    include_encrypted_reasoning(&mut body);
    assert_eq!(
        body["include"],
        serde_json::json!(["reasoning.encrypted_content"])
    );
}

/// The two halves composed: a real ChatGPT reasoning turn off the wire, folded into a message,
/// and handed straight back to the request builder.
///
/// Each half is pinned on its own above, but the thing that actually has to hold is that what
/// the parser produces is what the encoder can replay. A field renamed on one side and not the
/// other passes every unit test here and still loses the reasoning chain in production.
#[tokio::test]
async fn reasoning_survives_the_wire_and_goes_straight_back_out() {
    let (events, outcome) = decode_sse(concat!(
        "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\
             \"item\":{\"type\":\"reasoning\",\"id\":\"rs_live\"}}\n\n",
        "data: {\"type\":\"response.reasoning_summary_part.added\",\"output_index\":0,\
             \"summary_index\":0}\n\n",
        "data: {\"type\":\"response.reasoning_summary_text.delta\",\"output_index\":0,\
             \"summary_index\":0,\"delta\":\"**Plan**\"}\n\n",
        "data: {\"type\":\"response.reasoning_summary_part.done\",\"output_index\":0,\
             \"summary_index\":0}\n\n",
        "data: {\"type\":\"response.reasoning_summary_part.added\",\"output_index\":0,\
             \"summary_index\":1}\n\n",
        "data: {\"type\":\"response.reasoning_summary_text.delta\",\"output_index\":0,\
             \"summary_index\":1,\"delta\":\"**Act**\"}\n\n",
        "data: {\"type\":\"response.reasoning_summary_part.done\",\"output_index\":0,\
             \"summary_index\":1}\n\n",
        "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\
             \"item\":{\"type\":\"reasoning\",\"id\":\"rs_live\",\"summary\":[],\
             \"encrypted_content\":\"OPAQUE\"}}\n\n",
        "data: {\"type\":\"response.output_item.added\",\"output_index\":1,\
             \"item\":{\"type\":\"message\"}}\n\n",
        "data: {\"type\":\"response.output_text.delta\",\"output_index\":1,\
             \"content_index\":0,\"delta\":\"here you go\"}\n\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\
             \"usage\":{\"input_tokens\":1,\"output_tokens\":2}}}\n\n",
    ))
    .await;
    assert!(outcome.is_ok(), "{outcome:?}");

    let (sender, receiver) = tokio::sync::mpsc::channel(64);
    for event in events {
        sender.send(event).await.expect("buffered");
    }
    drop(sender);
    let message = crate::aggregate_stream(receiver).await.message;

    let input = input_of(&[Message::user("hi"), message]);
    let reasoning = input
        .iter()
        .find(|item| item["type"] == "reasoning")
        .expect("the turn's reasoning must reach the next request");
    assert_eq!(reasoning["id"], "rs_live");
    assert_eq!(reasoning["encrypted_content"], "OPAQUE");
    assert_eq!(
        reasoning["summary"],
        serde_json::json!([
            {"type": "summary_text", "text": "**Plan**"},
            {"type": "summary_text", "text": "**Act**"},
        ])
    );
    // And ahead of the answer it produced, which is what the API pairs it with.
    let shape: Vec<&str> = input
        .iter()
        .filter_map(|item| item["type"].as_str())
        .collect();
    assert_eq!(shape, ["message", "reasoning", "message"]);
}

/// The summary request must stay out of the shared body for the same reason the `include`
/// does: `openai-responses` reaches endpoints that never agreed to an OpenAI parameter.
#[test]
fn the_shared_body_never_asks_for_a_reasoning_summary() {
    let body = build_request_body("gpt-5", "", &[], &[], Some("high"), None, true);
    assert_eq!(body["reasoning"]["effort"], "high");
    assert!(
        body["reasoning"].get("summary").is_none(),
        "got {:?}",
        body["reasoning"]
    );
}
