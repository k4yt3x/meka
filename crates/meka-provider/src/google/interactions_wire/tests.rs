//! The decoder tests replay replies captured from `generativelanguage.googleapis.com`, each named
//! by its capture. Their frames are written as the endpoint sent them but for the signatures and a
//! continuation token, which are cut to their opening bytes: each is opaque here, and its length
//! says nothing.

use meka_base::{
    conversation::{ReasoningPart, UnparsedArguments},
    image::ImageSource,
};
use serde_json::json;

use super::*;
use crate::{LOAD_TOOL_NAME, SEARCH_TOOL_NAME};

/// The origin the thoughts these tests replay were signed at, as Google's endpoint is.
const GEMINI_ORIGIN: &str = "https://generativelanguage.googleapis.com";

fn user(content: Vec<ContentBlock>) -> Message {
    Message {
        role: Role::User,
        content,
        provider_fields: None,
    }
}

fn assistant(content: Vec<ContentBlock>) -> Message {
    Message {
        role: Role::Assistant,
        content,
        provider_fields: None,
    }
}

fn text(text: &str) -> ContentBlock {
    ContentBlock::Text {
        text: text.to_string(),
        provider_fields: None,
    }
}

fn call(id: &str, name: &str, input: serde_json::Value) -> ContentBlock {
    ContentBlock::ToolUse {
        id: id.to_string(),
        name: name.to_string(),
        input,
        unparsed: None,
        provider_fields: None,
    }
}

fn result(id: &str, content: Vec<ToolResultContent>, is_error: bool) -> ContentBlock {
    ContentBlock::ToolResult {
        tool_use_id: id.to_string(),
        content,
        is_error,
        display: None,
    }
}

fn result_text(text: &str) -> Vec<ToolResultContent> {
    vec![ToolResultContent::Text {
        text: text.to_string(),
    }]
}

fn thought(parts: Vec<ReasoningPart>, opaque: Option<OpaqueReasoning>) -> ContentBlock {
    ContentBlock::Thinking {
        parts,
        opaque,
        provider_fields: None,
    }
}

/// A thought signature `origin` issued.
fn signed_at(origin: Option<&str>) -> Option<OpaqueReasoning> {
    Some(OpaqueReasoning::ThoughtSignature {
        signature: "SIGNATURE".to_string(),
        origin: origin.map(str::to_string),
    })
}

fn png() -> ImageSource {
    ImageSource::Base64 {
        media_type: "image/png".to_string(),
        data: "iVBORw0KGgo=".to_string(),
    }
}

/// The steps `messages` go out as, to the endpoint at [`GEMINI_ORIGIN`].
fn steps_of(messages: &[Message]) -> Vec<serde_json::Value> {
    let body = build_request_body(
        DeferredToolDelivery::Appended,
        &[],
        "gemini-4-neon",
        "",
        messages,
        &[],
        None,
        false,
        None,
        Some(GEMINI_ORIGIN),
    );
    body["input"].as_array().expect("input").clone()
}

fn read_note_tool() -> ToolDefinition {
    ToolDefinition::new(
        "read_note",
        "Read a short note by name.",
        json!({
            "type": "object",
            "properties": {"name": {"type": "string", "description": "The note's name."}},
            "required": ["name"],
        }),
    )
}

/// The body is the one the `tool-call` capture was answered for: the conversation as steps, the
/// system prompt as one string, each tool flat, and the settings inside `generation_config`.
#[test]
fn the_body_is_the_shape_the_endpoint_was_captured_taking() {
    let body = build_request_body(
        DeferredToolDelivery::Appended,
        &[],
        "gemini-4-hydrogen",
        "You are a terse assistant. Use tools when asked to read a note.",
        &[Message::user(
            "Read the note named 'alpha' and tell me what it says.",
        )],
        &[read_note_tool()],
        Some("low"),
        true,
        None,
        Some(GEMINI_ORIGIN),
    );
    assert_eq!(
        body,
        json!({
            "model": "gemini-4-hydrogen",
            "store": false,
            "stream": true,
            "system_instruction": "You are a terse assistant. Use tools when asked to read a note.",
            "input": [{
                "type": "user_input",
                "content": [{
                    "type": "text",
                    "text": "Read the note named 'alpha' and tell me what it says.",
                }],
            }],
            "tools": [{
                "type": "function",
                "name": "read_note",
                "description": "Read a short note by name.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "name": {"type": "string", "description": "The note's name."},
                    },
                    "required": ["name"],
                },
            }],
            "generation_config": {"thinking_level": "low", "thinking_summaries": "auto"},
        })
    );
}

/// A request states only what has a value: no system prompt, no tools and no setting leave their
/// fields out, since omitting a field is how the endpoint's default is asked for.
#[test]
fn a_minimal_body_states_only_the_conversation() {
    let body = build_request_body(
        DeferredToolDelivery::Appended,
        &[],
        "gemini-4-neon",
        "",
        &[Message::user("hi")],
        &[],
        None,
        false,
        None,
        None,
    );
    assert_eq!(
        body,
        json!({
            "model": "gemini-4-neon",
            "input": [{"type": "user_input", "content": [{"type": "text", "text": "hi"}]}],
            "store": false,
            "stream": true,
        })
    );
    let capped = build_request_body(
        DeferredToolDelivery::Appended,
        &[],
        "m",
        "",
        &[],
        &[],
        None,
        false,
        Some(4096),
        None,
    );
    assert_eq!(
        capped["generation_config"],
        json!({"max_output_tokens": 4096})
    );
}

/// The second hop of the `tool-call` capture: the reply goes back as the thought the endpoint
/// signed and its call, and the result names the function its call named.
#[test]
fn a_tool_round_goes_back_as_the_reply_s_steps_and_a_named_result() {
    let steps = steps_of(&[
        Message::user("Read the note named 'alpha' and tell me what it says."),
        assistant(vec![
            thought(Vec::new(), signed_at(Some(GEMINI_ORIGIN))),
            call(
                "call_1510331747393092509",
                "read_note",
                json!({"name": "alpha"}),
            ),
        ]),
        user(vec![result(
            "call_1510331747393092509",
            result_text("alpha: the launch code is 4471."),
            false,
        )]),
    ]);
    assert_eq!(steps[1..], [
        json!({"type": "thought", "signature": "SIGNATURE"}),
        json!({
            "type": "function_call",
            "id": "call_1510331747393092509",
            "name": "read_note",
            "arguments": {"name": "alpha"},
        }),
        json!({
            "type": "function_result",
            "call_id": "call_1510331747393092509",
            "name": "read_note",
            "result": "alpha: the launch code is 4471.",
        }),
    ]);
}

/// A result finds its function's name by its call's id among the calls before it, whichever message
/// made them; one whose call the conversation does not hold goes without a name, since Meka has
/// none to give.
#[test]
fn a_result_names_the_function_its_call_named() {
    let steps = steps_of(&[
        assistant(vec![
            call("a", "read_note", json!({})),
            call("b", "write_note", json!({})),
        ]),
        user(vec![
            result("b", result_text("written"), false),
            result("a", result_text("read"), false),
            result("gone", result_text("orphan"), false),
        ]),
    ]);
    let results: Vec<&serde_json::Value> = steps
        .iter()
        .filter(|step| step["type"] == "function_result")
        .collect();
    assert_eq!(results[0]["name"], "write_note", "{steps:?}");
    assert_eq!(results[1]["name"], "read_note", "{steps:?}");
    assert_eq!(
        *results[2],
        json!({"type": "function_result", "call_id": "gone", "result": "orphan"})
    );
}

/// `is_error` is stated only for a result that is one.
#[test]
fn only_a_failed_result_says_it_is_an_error() {
    let steps = steps_of(&[
        assistant(vec![call("a", "t", json!({})), call("b", "t", json!({}))]),
        user(vec![
            result("a", result_text("ok"), false),
            result("b", result_text("boom"), true),
        ]),
    ]);
    assert!(steps[3].get("is_error").is_none(), "{steps:?}");
    assert_eq!(steps[4]["is_error"], true, "{steps:?}");
}

/// A thought goes back signed only to the endpoint that signed it. To any other, and from a block
/// that records no endpoint, its summary goes unsigned and its signature not at all; with no
/// summary to show, nothing goes.
#[test]
fn a_signed_thought_goes_back_only_to_the_endpoint_that_signed_it() {
    let history = |origin: Option<&str>, summary: &str| {
        vec![
            Message::user("hi"),
            assistant(vec![
                thought(vec![ReasoningPart::summary(summary)], signed_at(origin)),
                text("answer"),
            ]),
            Message::user("go on"),
        ]
    };
    assert_eq!(
        steps_of(&history(Some(GEMINI_ORIGIN), "plan"))[1],
        json!({
            "type": "thought",
            "signature": "SIGNATURE",
            "summary": [{"type": "text", "text": "plan"}],
        })
    );
    for origin in [Some("https://gateway.example"), None] {
        let steps = steps_of(&history(origin, "plan"));
        assert_eq!(
            steps[1],
            json!({"type": "thought", "summary": [{"type": "text", "text": "plan"}]}),
            "{origin:?}"
        );
        assert!(!json!(steps).to_string().contains("SIGNATURE"), "{steps:?}");
        let steps = steps_of(&history(origin, ""));
        assert_eq!(steps[1]["type"], "model_output", "{origin:?}: {steps:?}");
    }
    // The endpoint takes a thought with nothing after it, so one a cut reply left goes back too.
    let dangling = steps_of(&[
        Message::user("hi"),
        assistant(vec![thought(Vec::new(), signed_at(Some(GEMINI_ORIGIN)))]),
        Message::user("go on"),
    ]);
    assert_eq!(
        dangling[1],
        json!({"type": "thought", "signature": "SIGNATURE"})
    );
}

/// A call no thought of this endpoint's leads goes behind Google's placeholder signature, once for
/// all the calls of its message; a call behind a thought the endpoint signed needs none.
#[test]
fn a_call_without_a_signed_thought_goes_behind_the_placeholder() {
    let placeholder = json!({"type": "thought", "signature": "skip_thought_signature_validator"});
    let kinds = |steps: &[serde_json::Value]| -> Vec<String> {
        steps
            .iter()
            .map(|step| step["type"].as_str().expect("a type").to_string())
            .collect()
    };

    // Another provider's calls: one placeholder ahead of both.
    let foreign = steps_of(&[assistant(vec![
        call("a", "t", json!({})),
        call("b", "t", json!({})),
    ])]);
    assert_eq!(kinds(&foreign), [
        "thought",
        "function_call",
        "function_call"
    ]);
    assert_eq!(foreign[0], placeholder);

    // This endpoint's own reply: its thought leads, and nothing is added.
    let own = steps_of(&[assistant(vec![
        thought(Vec::new(), signed_at(Some(GEMINI_ORIGIN))),
        call("a", "t", json!({})),
        call("b", "t", json!({})),
    ])]);
    assert_eq!(kinds(&own), ["thought", "function_call", "function_call"]);
    assert_eq!(own[0]["signature"], "SIGNATURE");

    // A thought another endpoint signed goes as its summary and signs nothing, so the placeholder
    // still leads the call, after the text between them.
    let unsigned = steps_of(&[assistant(vec![
        thought(
            vec![ReasoningPart::summary("plan")],
            signed_at(Some("https://gateway.example")),
        ),
        text("Checking"),
        call("a", "t", json!({})),
    ])]);
    assert_eq!(kinds(&unsigned), [
        "thought",
        "model_output",
        "thought",
        "function_call"
    ]);
    assert!(unsigned[0].get("signature").is_none(), "{unsigned:?}");
    assert_eq!(unsigned[2], placeholder);
}

/// The placeholder is decided message by message, so what an earlier message goes out as never
/// changes as the conversation grows: each message with a call of its own gets one.
#[test]
fn the_placeholder_is_decided_by_message() {
    let first_round = vec![
        Message::user("go"),
        assistant(vec![call("a", "t", json!({}))]),
        user(vec![result("a", result_text("one"), false)]),
    ];
    let mut both_rounds = first_round.clone();
    both_rounds.extend([
        assistant(vec![call("b", "t", json!({}))]),
        user(vec![result("b", result_text("two"), false)]),
    ]);
    let before = steps_of(&first_round);
    let after = steps_of(&both_rounds);
    assert_eq!(after[..before.len()], before[..]);
    let placeholders = after
        .iter()
        .filter(|step| step["signature"] == SKIP_THOUGHT_SIGNATURE)
        .count();
    assert_eq!(placeholders, 2, "{after:?}");
}

/// Another provider's reasoning goes into the one slot this wire has for it: a summary as an
/// unsigned thought, raw reasoning not at all, and never what the other provider sealed or signed.
#[test]
fn another_provider_s_reasoning_goes_as_its_summary_alone() {
    let steps = steps_of(&[
        Message::user("hi"),
        assistant(vec![
            thought(
                vec![
                    ReasoningPart::summary("the summary"),
                    ReasoningPart::reasoning("raw beside it"),
                ],
                Some(OpaqueReasoning::Sealed {
                    encrypted_content: "SEALED".to_string(),
                    id: Some("rs_1".to_string()),
                    origin: Some("https://api.openai.com".to_string()),
                }),
            ),
            thought(
                vec![ReasoningPart::reasoning("raw alone")],
                Some(OpaqueReasoning::Signed {
                    signature: "CLAUDE".to_string(),
                }),
            ),
            ContentBlock::RedactedThinking {
                data: "REDACTED".to_string(),
                provider_fields: None,
            },
            ContentBlock::Unrecognized {
                parts: vec![json!({"type": "tool_search_call"})],
            },
            text("answer"),
        ]),
        Message::user("go on"),
    ]);
    assert_eq!(steps[1..3], [
        json!({"type": "thought", "summary": [{"type": "text", "text": "the summary"}]}),
        json!({"type": "model_output", "content": [{"type": "text", "text": "answer"}]}),
    ]);
    let sent = json!(steps).to_string();
    for withheld in [
        "raw",
        "SEALED",
        "rs_1",
        "CLAUDE",
        "REDACTED",
        "tool_search_call",
    ] {
        assert!(!sent.contains(withheld), "{withheld}: {sent}");
    }
}

/// An image goes as an `image` part in a prompt and inside a result, which then goes as a list of
/// parts in the order the result holds them; one whose bytes were never loaded goes as the sentence
/// that says so.
#[test]
fn an_image_goes_as_a_part_in_a_prompt_and_in_a_result() {
    let image = json!({"type": "image", "mime_type": "image/png", "data": "iVBORw0KGgo="});
    let steps = steps_of(&[
        Message::user_with_images("what is this?", vec![png()]),
        assistant(vec![call("a", "image_read", json!({}))]),
        user(vec![result(
            "a",
            vec![
                ToolResultContent::ImageCaption {
                    caption: "a.png".to_string(),
                },
                ToolResultContent::Image { source: png() },
                ToolResultContent::ToolReference {
                    tool_name: "image_read".to_string(),
                },
            ],
            false,
        )]),
        user(vec![ContentBlock::Image {
            source: ImageSource::Blob {
                hash: "h".to_string(),
                media_type: "image/png".to_string(),
                size: 1,
            },
        }]),
    ]);
    assert_eq!(
        steps[0]["content"],
        json!([{"type": "text", "text": "what is this?"}, image])
    );
    assert_eq!(
        steps[3]["result"],
        json!([
            {"type": "text", "text": "[a.png]"},
            image,
            {"type": "text", "text": "image_read"},
        ])
    );
    assert_eq!(
        steps[4]["content"],
        json!([{"type": "text", "text": meka_base::image::UNRESOLVED_IMAGE_PLACEHOLDER}])
    );
}

/// A text part with no words is never sent, since the endpoint rejects one: not in a prompt, not in
/// a reply, not in a summary and not in a result's list, and a step left with no part is not sent
/// either.
#[test]
fn a_text_part_with_no_words_is_never_sent() {
    let steps = steps_of(&[
        user(vec![text("")]),
        user(vec![text(""), ContentBlock::Image { source: png() }]),
        assistant(vec![
            thought(
                vec![ReasoningPart::summary(""), ReasoningPart::summary("kept")],
                None,
            ),
            text(""),
            ContentBlock::Refusal {
                text: String::new(),
                provider_fields: None,
            },
            call("a", "t", json!({})),
        ]),
        user(vec![result(
            "a",
            vec![
                ToolResultContent::Text {
                    text: String::new(),
                },
                ToolResultContent::Image { source: png() },
            ],
            false,
        )]),
    ]);
    let image = json!({"type": "image", "mime_type": "image/png", "data": "iVBORw0KGgo="});
    assert_eq!(steps, [
        json!({"type": "user_input", "content": [image]}),
        json!({"type": "thought", "summary": [{"type": "text", "text": "kept"}]}),
        json!({"type": "thought", "signature": SKIP_THOUGHT_SIGNATURE}),
        json!({"type": "function_call", "id": "a", "name": "t", "arguments": {}}),
        json!({"type": "function_result", "call_id": "a", "name": "t", "result": [image]}),
    ]);
}

/// What a message says beside its results is one `user_input` step after them, its parts in the
/// order the message holds them, and what Meka wrote into it goes rendered as text.
#[test]
fn what_a_message_says_follows_its_results_as_one_step() {
    let steps = steps_of(&[
        assistant(vec![call("a", "t", json!({}))]),
        user(vec![
            ContentBlock::TurnContext {
                text: "<context>now</context>".to_string(),
            },
            result("a", result_text("done"), false),
            ContentBlock::HarnessNote {
                note: "a note".to_string(),
            },
            ContentBlock::Image { source: png() },
            text("and a steer"),
        ]),
    ]);
    assert_eq!(steps[2]["type"], "function_result", "{steps:?}");
    let content = steps[3]["content"].as_array().expect("content");
    assert_eq!(steps[3]["type"], "user_input", "{steps:?}");
    assert_eq!(content[0]["text"], "<context>now</context>");
    assert!(
        content[1]["text"]
            .as_str()
            .is_some_and(|note| note.contains("a note") && note != "a note"),
        "{content:?}"
    );
    assert_eq!(content[2]["type"], "image");
    assert_eq!(content[3]["text"], "and a steer");
    assert_eq!(steps.len(), 4, "{steps:?}");
}

/// A refusal has no slot of its own on this wire and goes as the words it is, and a call whose
/// arguments could not be read goes with the empty object its record holds.
#[test]
fn a_refusal_goes_as_text_and_an_unread_call_with_its_empty_arguments() {
    let steps = steps_of(&[assistant(vec![
        ContentBlock::Refusal {
            text: "I can't help with that.".to_string(),
            provider_fields: None,
        },
        ContentBlock::ToolUse {
            id: "a".to_string(),
            name: "t".to_string(),
            input: json!({}),
            unparsed: Some(UnparsedArguments {
                text: Some("{\"na".to_string()),
                error: "eof".to_string(),
            }),
            provider_fields: None,
        },
    ])]);
    assert_eq!(
        steps[0],
        json!({
            "type": "model_output",
            "content": [{"type": "text", "text": "I can't help with that."}],
        })
    );
    assert_eq!(steps[2]["arguments"], json!({}), "{steps:?}");
}

/// A tool with a description and parameters of its own, so a declaration is told from another's.
fn definition(name: &str) -> ToolDefinition {
    ToolDefinition::new(
        name,
        format!("What {name} does."),
        json!({"type": "object", "properties": {name: {"type": "string"}}}),
    )
}

/// The body `messages` go out in under `delivery`, to the endpoint at [`GEMINI_ORIGIN`].
fn body_under(
    delivery: DeferredToolDelivery,
    messages: &[Message],
    tools: &[ToolDefinition],
    deferred_tools: &[ToolDefinition],
) -> serde_json::Value {
    build_request_body(
        delivery,
        deferred_tools,
        "gemini-4-neon",
        "",
        messages,
        tools,
        None,
        false,
        None,
        Some(GEMINI_ORIGIN),
    )
}

/// A search of `arguments` and the result it was answered with, as the conversation records them.
fn searched(arguments: serde_json::Value, content: Vec<ToolResultContent>) -> [Message; 3] {
    [
        Message::user("hi"),
        assistant(vec![call("call_1", SEARCH_TOOL_NAME, arguments)]),
        user(vec![result("call_1", content, false)]),
    ]
}

fn reference(tool_name: &str) -> ToolResultContent {
    ToolResultContent::ToolReference {
        tool_name: tool_name.to_string(),
    }
}

/// The `tool_search` a request is handed where the endpoint's own search item loads, as the
/// registry declares it there.
fn search_item() -> ToolDefinition {
    ToolDefinition::new(
        SEARCH_TOOL_NAME,
        "Find deferred tools by keyword, or load them by exact name.",
        json!({
            "type": "object",
            "properties": {
                "query": {"type": "string"},
                "names": {"type": "array", "items": {"type": "string"}},
            },
        }),
    )
}

/// Under `Searched` the `tool_search` the request was handed is declared as the endpoint's
/// search item in the shape its beta takes, client-executed, under the tool's own name,
/// description and parameters and in its place in the array, which holds no deferred tool: this
/// wire declares one in a search's result alone. An appending wire declares what it is handed
/// as functions, the discovery tools among it.
#[test]
fn a_searched_wire_declares_the_tool_search_it_is_handed_as_the_endpoint_s_search_item() {
    let deferred = [definition("mcp__kv__probe")];
    let declared = |delivery: DeferredToolDelivery, tools: &[ToolDefinition]| {
        body_under(delivery, &[Message::user("hi")], tools, &deferred)["tools"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    };
    let file_read = json!({
        "type": "function",
        "name": "file_read",
        "description": "What file_read does.",
        "parameters": {"type": "object", "properties": {"file_read": {"type": "string"}}},
    });

    let item = search_item();
    let searched = declared(DeferredToolDelivery::Searched, &[
        definition("file_read"),
        item.clone(),
    ]);
    assert_eq!(searched, [
        file_read.clone(),
        json!({
            "type": "tool_search",
            "execution": "client",
            "name": "tool_search",
            "description": item.description,
            "parameters": item.parameters,
        }),
    ]);

    let appended = declared(DeferredToolDelivery::Appended, &[
        definition(LOAD_TOOL_NAME),
        definition(SEARCH_TOOL_NAME),
        definition("file_read"),
    ]);
    let names: Vec<&str> = appended
        .iter()
        .map(|tool| tool["name"].as_str().unwrap_or(""))
        .collect();
    assert_eq!(names, [LOAD_TOOL_NAME, SEARCH_TOOL_NAME, "file_read"]);
    assert!(appended.iter().all(|tool| tool["type"] == "function"));
    assert_eq!(appended[2], file_read);
}

/// The search item is the `tool_search` the request was handed: with none among its tools, where
/// a filter or a scope withholds it or nothing is deferred, the wire declares no item whatever
/// is deferred, and a search the conversation holds goes back as the function call and result
/// it reads as, its references the names they are. So a request that wants words alone, as a
/// summary's does, offers no call in their place.
#[test]
fn a_request_handed_no_tool_search_declares_no_search_item() {
    let history = searched(json!({"names": ["mcp__kv__probe"]}), vec![reference(
        "mcp__kv__probe",
    )]);
    let deferred = [definition("mcp__kv__probe")];
    let withheld = body_under(
        DeferredToolDelivery::Searched,
        &history,
        &[definition("file_read")],
        &deferred,
    );
    let declared = withheld["tools"].as_array().expect("tools");
    assert_eq!(declared.len(), 1, "{withheld}");
    assert_eq!(declared[0]["type"], "function", "{withheld}");
    assert_eq!(declared[0]["name"], "file_read", "{withheld}");
    assert_eq!(withheld["input"][2]["type"], "function_call", "{withheld}");
    assert_eq!(withheld["input"][2]["name"], "tool_search", "{withheld}");
    assert_eq!(
        withheld["input"][3]["result"], "mcp__kv__probe",
        "{withheld}"
    );

    let summary = body_under(DeferredToolDelivery::Searched, &history, &[], &[]);
    assert!(summary.get("tools").is_none(), "{summary}");
    assert_eq!(summary["input"][3]["result"], "mcp__kv__probe", "{summary}");

    // Handed the tool, the same history's result declares, from the array where the tool is
    // declared there by now.
    let tools = [search_item(), definition("mcp__kv__probe")];
    let held = body_under(DeferredToolDelivery::Searched, &history, &tools, &[]);
    assert_eq!(held["tools"][0]["type"], "tool_search", "{held}");
    assert_eq!(held["input"][3]["result"][0]["name"], "mcp__kv__probe");
}

/// A load's result goes back as the declarations of the tools it referenced, which is what makes
/// them callable on this wire, behind a call that is a function call like any other; a tool that
/// is gone since is left out. Only the endpoint's own item answers so: where the wire appends, and
/// for a `tool_load` another wire recorded, the same references read as the names they are.
#[test]
fn a_load_s_result_declares_the_tools_it_referenced() {
    let names = json!({"names": ["mcp__kv__probe", "mcp__kv__gone", "file_read"]});
    let content = vec![
        reference("mcp__kv__probe"),
        reference("mcp__kv__gone"),
        reference("file_read"),
    ];
    let history = searched(names.clone(), content.clone());
    let tools = [search_item(), definition("file_read")];
    let deferred = [definition("mcp__kv__other"), definition("mcp__kv__probe")];
    let steps = |delivery: DeferredToolDelivery, history: &[Message]| {
        body_under(delivery, history, &tools, &deferred)["input"]
            .as_array()
            .cloned()
            .expect("input")
    };

    let loaded = steps(DeferredToolDelivery::Searched, &history);
    assert_eq!(loaded[1..], [
        json!({"type": "thought", "signature": SKIP_THOUGHT_SIGNATURE}),
        json!({
            "type": "function_call",
            "id": "call_1",
            "name": "tool_search",
            "arguments": names,
        }),
        json!({
            "type": "function_result",
            "call_id": "call_1",
            "name": "tool_search",
            "result": [
                {
                    "type": "function",
                    "name": "mcp__kv__probe",
                    "description": "What mcp__kv__probe does.",
                    "parameters": {
                        "type": "object",
                        "properties": {"mcp__kv__probe": {"type": "string"}},
                    },
                },
                {
                    "type": "function",
                    "name": "file_read",
                    "description": "What file_read does.",
                    "parameters": {
                        "type": "object",
                        "properties": {"file_read": {"type": "string"}},
                    },
                },
            ],
        }),
    ]);

    let appended = steps(DeferredToolDelivery::Appended, &history);
    let read = appended[3]["result"].as_str().expect("a text result");
    for name in ["mcp__kv__probe", "mcp__kv__gone", "file_read"] {
        assert!(read.contains(name), "{name}: {read}");
    }

    let by_tool_load = [
        Message::user("hi"),
        assistant(vec![call("call_1", LOAD_TOOL_NAME, names)]),
        user(vec![result("call_1", content, false)]),
    ];
    let foreign = steps(DeferredToolDelivery::Searched, &by_tool_load);
    assert_eq!(foreign[2]["name"], LOAD_TOOL_NAME, "{foreign:?}");
    assert_eq!(foreign[3]["result"], appended[3]["result"], "{foreign:?}");
}

/// A search that declares nothing answers as any function does, in the words of its result and
/// with its failure said: what a keyword search found among the tools already declared, why a
/// load was refused, and the name of a tool that is gone since it was loaded.
#[test]
fn a_search_that_declares_nothing_answers_as_any_function_does() {
    let deferred = [definition("mcp__kv__probe")];
    let answered = |arguments: serde_json::Value, content: Vec<ToolResultContent>, failed| {
        let history = [
            Message::user("hi"),
            assistant(vec![call("call_1", SEARCH_TOOL_NAME, arguments)]),
            user(vec![result("call_1", content, failed)]),
        ];
        body_under(
            DeferredToolDelivery::Searched,
            &history,
            &[search_item()],
            &deferred,
        )["input"][3]
            .clone()
    };

    let found = answered(
        json!({"query": "read"}),
        result_text("file_read (callable at your level): reads a file."),
        false,
    );
    assert_eq!(
        found,
        json!({
            "type": "function_result",
            "call_id": "call_1",
            "name": "tool_search",
            "result": "file_read (callable at your level): reads a file.",
        })
    );

    let refused = answered(
        json!({"names": ["mcp__kv__nope"]}),
        result_text("[error] Tool 'mcp__kv__nope' is not registered. nothing was loaded."),
        true,
    );
    assert_eq!(
        refused["result"],
        "[error] Tool 'mcp__kv__nope' is not registered. nothing was loaded."
    );
    assert_eq!(refused["is_error"], true, "{refused}");

    let gone = answered(
        json!({"names": ["mcp__kv__gone"]}),
        vec![reference("mcp__kv__gone")],
        false,
    );
    assert_eq!(gone["result"], "mcp__kv__gone", "{gone}");
}

/// What a search says beside the tools it loads follows its result as part of the message, since a
/// list of declarations holds nothing else.
#[test]
fn what_a_search_says_beside_its_declarations_follows_its_result() {
    let history = searched(json!({"names": ["mcp__kv__probe"]}), vec![
        ToolResultContent::Text {
            text: "loaded".to_string(),
        },
        reference("mcp__kv__probe"),
    ]);
    let deferred = [definition("mcp__kv__probe")];
    let body = body_under(
        DeferredToolDelivery::Searched,
        &history,
        &[search_item()],
        &deferred,
    );
    let steps = body["input"].as_array().expect("input");
    assert_eq!(
        steps[3]["result"].as_array().map(|declared| declared
            .iter()
            .map(|tool| &tool["name"])
            .collect::<Vec<_>>()),
        Some(vec![&json!("mcp__kv__probe")]),
        "{steps:?}"
    );
    assert_eq!(
        steps[4],
        json!({"type": "user_input", "content": [{"type": "text", "text": "loaded"}]})
    );
    assert_eq!(steps.len(), 5, "{steps:?}");
}

/// `frames` as the endpoint streams them: each under an `event:` line and naming itself again as
/// its payload's `event_type`.
fn sse_body(frames: &[(&str, serde_json::Value)]) -> String {
    frames
        .iter()
        .map(|(name, data)| {
            let mut data = data.clone();
            if let Some(object) = data.as_object_mut() {
                object.insert("event_type".to_string(), json!(name));
            }
            format!("event: {name}\ndata: {data}\n\n")
        })
        .collect()
}

/// The frame every captured stream ends with.
const DONE: &str = "event: done\ndata: [DONE]\n\n";

/// The two frames every captured stream opens with.
fn opening(model: &str) -> Vec<(&'static str, serde_json::Value)> {
    vec![
        (
            "interaction.created",
            json!({"interaction": {"object": "interaction", "model": model}}),
        ),
        (
            "interaction.status_update",
            json!({"status": "in_progress"}),
        ),
    ]
}

/// The thought every captured reply opens with when it streams no summary: started bare, signed by
/// one delta, stopped.
fn signed_thought(index: u64, signature: &str) -> Vec<(&'static str, serde_json::Value)> {
    vec![
        (
            "step.start",
            json!({"index": index, "step": {"type": "thought"}}),
        ),
        (
            "step.delta",
            json!({
                "index": index,
                "delta": {"signature": signature, "type": "thought_signature"},
            }),
        ),
        ("step.stop", json!({"index": index})),
    ]
}

/// A captured function call: started with empty arguments, which one delta then states whole.
fn streamed_call(
    index: u64,
    id: &str,
    name: &str,
    arguments: &str,
) -> Vec<(&'static str, serde_json::Value)> {
    vec![
        (
            "step.start",
            json!({
                "index": index,
                "step": {"id": id, "type": "function_call", "name": name, "arguments": {}},
            }),
        ),
        (
            "step.delta",
            json!({
                "index": index,
                "delta": {"arguments": arguments, "type": "arguments_delta"},
            }),
        ),
        ("step.stop", json!({"index": index})),
    ]
}

/// A captured model output: started bare, its text in one delta.
fn streamed_output(index: u64, words: &str) -> Vec<(&'static str, serde_json::Value)> {
    vec![
        (
            "step.start",
            json!({"index": index, "step": {"type": "model_output"}}),
        ),
        (
            "step.delta",
            json!({"index": index, "delta": {"text": words, "type": "text"}}),
        ),
        ("step.stop", json!({"index": index})),
    ]
}

/// `process_event` over `frames`, without the driver: the events and how the last frame ended.
fn run_events(frames: &[(&str, serde_json::Value)]) -> (Vec<StreamEvent>, Result<()>) {
    let mut state = SseState {
        origin: Some(GEMINI_ORIGIN.to_string()),
        ..SseState::default()
    };
    let mut emitted = Vec::new();
    for (name, data) in frames {
        match process_event(name, data, &mut state) {
            Ok(events) => emitted.extend(events),
            Err(error) => {
                emitted.extend(std::mem::take(&mut state.told_before_failing));
                return (emitted, Err(error));
            }
        }
    }
    (emitted, Ok(()))
}

/// The events `body` decodes to through the real driver, which alone decides what the end of a
/// stream means, with the request's fields as a request states them.
async fn decode_sse(body: &str) -> (Vec<StreamEvent>, Result<()>) {
    decode_response(
        http::Response::builder()
            .status(200)
            .header("content-type", "text/event-stream")
            .body(body.to_string())
            .expect("build response")
            .into(),
    )
    .await
}

/// [`decode_sse`] over a response whose body is `body` and then whatever `after` yields: a
/// connection that fails, or one the endpoint holds open.
async fn decode_sse_then(
    body: String,
    after: impl futures::Stream<Item = std::io::Result<String>> + Send + Sync + 'static,
) -> (Vec<StreamEvent>, Result<()>) {
    use futures::StreamExt as _;
    let stream = futures::stream::once(async move { Ok(body) }).chain(after);
    decode_response(
        http::Response::builder()
            .status(200)
            .header("content-type", "text/event-stream")
            .body(reqwest::Body::wrap_stream(stream))
            .expect("build response")
            .into(),
    )
    .await
}

/// The events a stream decodes to through the real driver when the turn is stopped once an event
/// `seen` answers for has arrived, and how the driver ended. The stream sends `body` and then holds
/// its connection open, so nothing but the stop ends it.
async fn decode_sse_until_stopped(
    body: String,
    seen: impl Fn(&StreamEvent) -> bool,
) -> (Vec<StreamEvent>, Result<()>) {
    use futures::StreamExt as _;
    let stream = futures::stream::once(async move { Ok::<_, std::io::Error>(body) })
        .chain(futures::stream::pending());
    let response: reqwest::Response = http::Response::builder()
        .status(200)
        .header("content-type", "text/event-stream")
        .body(reqwest::Body::wrap_stream(stream))
        .expect("build response")
        .into();
    let (sender, mut receiver) = mpsc::channel(1024);
    let cancellation = CancellationToken::new();
    let driver = tokio::spawn(drive_interactions_sse_stream(
        response,
        Some(GEMINI_ORIGIN.to_string()),
        Vec::new(),
        sender,
        cancellation.clone(),
    ));
    let mut events = Vec::new();
    while let Some(event) = receiver.recv().await {
        if seen(&event) {
            cancellation.cancel();
        }
        events.push(event);
    }
    (events, driver.await.expect("the driver"))
}

/// The events `response` decodes to through the real driver, and how it ended.
async fn decode_response(response: reqwest::Response) -> (Vec<StreamEvent>, Result<()>) {
    let (sender, mut receiver) = mpsc::channel(1024);
    let restated = ["model", "input", "store", "stream", "generation_config"]
        .map(str::to_string)
        .to_vec();
    let outcome = drive_interactions_sse_stream(
        response,
        Some(GEMINI_ORIGIN.to_string()),
        restated,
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

/// Each of `events` as a word and what it carries, for a test that holds a stream's events in order
/// and not only what they fold to.
fn told(events: &[StreamEvent]) -> Vec<String> {
    events
        .iter()
        .map(|event| match event {
            StreamEvent::Model(model) => format!("model {model}"),
            StreamEvent::Place(place) => format!("place {place}"),
            StreamEvent::ThinkingProgress { .. } => "thinking".to_string(),
            StreamEvent::ThinkingPart { kind, .. } => format!("thinking part {kind:?}"),
            StreamEvent::ThinkingDelta(words) => format!("thinking {words:?}"),
            StreamEvent::ThinkingComplete { opaque, .. } => {
                format!("thinking complete, signed: {}", opaque.is_some())
            }
            StreamEvent::ToolUseStart { id, name } => format!("call {name} {id}"),
            StreamEvent::ToolArgumentsDelta(fragment) => format!("arguments {fragment}"),
            StreamEvent::ToolUseEnd { input, .. } => format!("call end {input}"),
            StreamEvent::ToolCallRefused { unparsed, .. } => {
                format!("call refused {:?}: {}", unparsed.text, unparsed.error)
            }
            StreamEvent::TextDelta(words) => format!("text {words:?}"),
            StreamEvent::TextEnd { .. } => "text end".to_string(),
            StreamEvent::Usage(usage) => {
                format!(
                    "usage {} in, {} out",
                    usage.input_tokens, usage.output_tokens
                )
            }
            StreamEvent::ResponseFields(fields) => {
                format!(
                    "fields {}",
                    fields.keys().cloned().collect::<Vec<_>>().join(" ")
                )
            }
            StreamEvent::MessageEnd { stop } => format!("end {:?}", stop.reason),
            other => format!("{other:?}"),
        })
        .collect()
}

/// The completion `events` fold to, as the turn folds them.
fn completion_of(events: Vec<StreamEvent>) -> crate::Completion {
    let mut accumulator = crate::MessageAccumulator::new();
    for event in events {
        accumulator.push(event);
    }
    accumulator.finish()
}

/// The reply a captured stream decodes and folds to, which must end without an error.
async fn captured_reply(frames: Vec<(&str, serde_json::Value)>) -> crate::Completion {
    let (events, outcome) = decode_sse(&(sse_body(&frames) + DONE)).await;
    outcome.expect("a captured stream decodes");
    completion_of(events)
}

/// A thought of this endpoint's with no summary, as a block.
fn signed_block(signature: &str) -> ContentBlock {
    thought(
        Vec::new(),
        Some(OpaqueReasoning::ThoughtSignature {
            signature: signature.to_string(),
            origin: Some(GEMINI_ORIGIN.to_string()),
        }),
    )
}

/// `text.sse`: a thought that streams only its signature, then the answer. The reply is the two
/// blocks, ended as the interaction's status says, with its usage counted as the agent counts it
/// and the interaction's own fields kept.
#[tokio::test]
async fn a_text_reply_is_its_signed_thought_and_its_words() {
    let mut frames = opening("gemini-4-hydrogen");
    frames.extend(signed_thought(0, "EtmF1QUS9Qh1pY0p+eao9ra8fE6Qz00tDZ"));
    frames.extend(streamed_output(1, "Hello to you."));
    frames.push((
        "interaction.completed",
        json!({"interaction": {
            "status": "completed",
            "usage": {
                "total_tokens": 121,
                "total_input_tokens": 61,
                "input_tokens_by_modality": [{"modality": "text", "tokens": 61}],
                "total_cached_tokens": 0,
                "total_output_tokens": 5,
                "output_tokens_by_modality": [{"modality": "text", "tokens": 5}],
                "total_tool_use_tokens": 0,
                "total_thought_tokens": 55,
                "initial_input_tokens": 61,
            },
            "created": "2026-12-20T11:11:25Z",
            "updated": "2026-12-20T11:11:25Z",
            "service_tier": "standard",
            "object": "interaction",
            "model": "gemini-4-hydrogen",
        }}),
    ));
    let reply = captured_reply(frames).await;
    assert_eq!(reply.message.content, [
        signed_block("EtmF1QUS9Qh1pY0p+eao9ra8fE6Qz00tDZ"),
        text("Hello to you."),
    ]);
    assert_eq!(reply.stop, Stop {
        reason: StopReason::EndTurn,
        word: Some("completed".to_string()),
        explanation: None,
        details: None,
    });
    assert_eq!(reply.model.as_deref(), Some("gemini-4-hydrogen"));
    assert_eq!(reply.usage, TokenUsage {
        input_tokens: 61,
        output_tokens: 60,
        cache_creation_input_tokens: 0,
        cache_read_input_tokens: 0,
    });
    assert_eq!(
        reply.response_fields.map(serde_json::Value::Object),
        Some(json!({
            "created": "2026-12-20T11:11:25Z",
            "updated": "2026-12-20T11:11:25Z",
            "service_tier": "standard",
            "object": "interaction",
        }))
    );
}

/// `tool-call.sse`: the thought, then a call whose arguments one delta states. The reply ends for
/// its tools.
#[tokio::test]
async fn a_call_is_read_with_the_arguments_its_delta_states() {
    let mut frames = opening("gemini-4-hydrogen");
    frames.extend(signed_thought(0, "EH7Ox7b+1YFxxr2Xb0aG2Kq00GbjvfbFJl"));
    frames.extend(streamed_call(
        1,
        "call_1510331747393092509",
        "read_note",
        "{\"name\":\"alpha\"}",
    ));
    frames.push((
        "interaction.completed",
        json!({
            "interaction": {
                "status": "requires_action",
                "usage": {
                    "total_tokens": 198,
                    "total_input_tokens": 127,
                    "input_tokens_by_modality": [{"modality": "text", "tokens": 127}],
                    "total_cached_tokens": 0,
                    "total_output_tokens": 19,
                    "output_tokens_by_modality": [{"modality": "text", "tokens": 19}],
                    "total_tool_use_tokens": 0,
                    "total_thought_tokens": 52,
                    "initial_input_tokens": 127,
                },
                "created": "2026-12-20T11:11:26Z",
                "updated": "2026-12-20T11:11:26Z",
                "service_tier": "standard",
                "object": "interaction",
                "model": "gemini-4-hydrogen",
            },
        }),
    ));
    let reply = captured_reply(frames).await;
    assert_eq!(reply.message.content, [
        signed_block("EH7Ox7b+1YFxxr2Xb0aG2Kq00GbjvfbFJl"),
        call(
            "call_1510331747393092509",
            "read_note",
            json!({"name": "alpha"})
        ),
    ]);
    assert_eq!(reply.stop.reason, StopReason::ToolUse);
    assert_eq!(reply.stop.word.as_deref(), Some("requires_action"));
}

/// `tool-call.sse`, event by event: the thought is announced when its step starts, the call when
/// its step does, and its arguments as they stream, ahead of the call itself. A host shows a call
/// being composed from the first two, and a reply cut inside a call is rebuilt from them.
#[test]
fn a_call_is_told_as_it_streams() {
    let mut frames = opening("gemini-4-hydrogen");
    frames.extend(signed_thought(0, "EH7Ox7b+1YFxxr2Xb0aG2Kq00GbjvfbFJl"));
    frames.extend(streamed_call(
        1,
        "call_1510331747393092509",
        "read_note",
        "{\"name\":\"alpha\"}",
    ));
    frames.push((
        "interaction.completed",
        json!({"interaction": {
            "status": "requires_action",
            "usage": {
                "total_tokens": 198,
                "total_input_tokens": 127,
                "total_cached_tokens": 0,
                "total_output_tokens": 19,
                "total_tool_use_tokens": 0,
                "total_thought_tokens": 52,
            },
            "object": "interaction",
            "model": "gemini-4-hydrogen",
        }}),
    ));
    let (events, outcome) = run_events(&frames);
    outcome.expect("a whole reply");
    assert_eq!(told(&events), [
        "model gemini-4-hydrogen",
        "fields object",
        "thinking",
        "thinking complete, signed: true",
        "place 1",
        "call read_note call_1510331747393092509",
        "arguments {\"name\":\"alpha\"}",
        "call end {\"name\":\"alpha\"}",
        "model gemini-4-hydrogen",
        "usage 127 in, 71 out",
        "fields object",
        "end ToolUse",
    ]);
}

/// `parallel-calls.sse`: one thought, then two calls, each a step of its own. Both are read, in the
/// order of their indexes.
#[tokio::test]
async fn parallel_calls_are_read_each_from_its_own_step() {
    let mut frames = opening("gemini-4-hydrogen");
    frames.extend(signed_thought(0, "EyoeyjDrVntPzZOvg4TFDabajWdmsDNHOC"));
    frames.extend(streamed_call(
        1,
        "call_1517385581510939598",
        "read_note",
        "{\"name\":\"alpha\"}",
    ));
    frames.extend(streamed_call(
        2,
        "call_1113338090153543756",
        "read_note",
        "{\"name\":\"beta\"}",
    ));
    frames.push((
        "interaction.completed",
        json!({
            "interaction": {
                "status": "requires_action",
                "usage": {
                    "total_tokens": 222,
                    "total_input_tokens": 138,
                    "input_tokens_by_modality": [{"modality": "text", "tokens": 138}],
                    "total_cached_tokens": 0,
                    "total_output_tokens": 37,
                    "output_tokens_by_modality": [{"modality": "text", "tokens": 37}],
                    "total_tool_use_tokens": 0,
                    "total_thought_tokens": 47,
                    "initial_input_tokens": 138,
                },
                "created": "2026-12-20T11:12:31Z",
                "updated": "2026-12-20T11:12:31Z",
                "service_tier": "standard",
                "object": "interaction",
                "model": "gemini-4-hydrogen",
            },
        }),
    ));
    let reply = captured_reply(frames).await;
    assert_eq!(reply.message.content, [
        signed_block("EyoeyjDrVntPzZOvg4TFDabajWdmsDNHOC"),
        call(
            "call_1517385581510939598",
            "read_note",
            json!({"name": "alpha"})
        ),
        call(
            "call_1113338090153543756",
            "read_note",
            json!({"name": "beta"})
        ),
    ]);
    assert_eq!(reply.stop.reason, StopReason::ToolUse);
}

/// `text-then-call.sse`: words and a call share a reply, each in its own step and in the order they
/// came.
#[tokio::test]
async fn text_and_a_call_share_a_reply_in_their_order() {
    let mut frames = opening("gemini-4-hydrogen");
    frames.extend(signed_thought(0, "EpbKcudUYOjlXzTpks1OSNkEp8f48LE9D1"));
    frames.extend(streamed_output(1, "Checking"));
    frames.extend(streamed_call(
        2,
        "call_17668310506327843409",
        "read_note",
        "{\"name\":\"alpha\"}",
    ));
    frames.push((
        "interaction.completed",
        json!({
            "interaction": {
                "status": "requires_action",
                "usage": {
                    "total_tokens": 208,
                    "total_input_tokens": 129,
                    "input_tokens_by_modality": [{"modality": "text", "tokens": 129}],
                    "total_cached_tokens": 0,
                    "total_output_tokens": 20,
                    "output_tokens_by_modality": [{"modality": "text", "tokens": 20}],
                    "total_tool_use_tokens": 0,
                    "total_thought_tokens": 59,
                    "initial_input_tokens": 129,
                },
                "created": "2026-12-20T11:13:17Z",
                "updated": "2026-12-20T11:13:17Z",
                "service_tier": "standard",
                "object": "interaction",
                "model": "gemini-4-hydrogen",
            },
        }),
    ));
    let reply = captured_reply(frames).await;
    assert_eq!(reply.message.content, [
        signed_block("EpbKcudUYOjlXzTpks1OSNkEp8f48LE9D1"),
        text("Checking"),
        call(
            "call_17668310506327843409",
            "read_note",
            json!({"name": "alpha"})
        ),
    ]);
    assert_eq!(reply.stop.reason, StopReason::ToolUse);
}

/// `incomplete-in-thought.sse`: the output cap cuts the reply inside its thinking, so the thought
/// stops with a summary and no signature. It is kept as the summary alone, the reply ends at the
/// cap, and the token to continue it stays with the interaction's fields.
#[tokio::test]
async fn a_reply_cut_in_its_thought_keeps_the_summary_unsigned() {
    let summary = "**Examining prime number theorem applications**\n\nI am analyzing the \
                   structure of the requested arithmetic progression to identify suitable \
                   Dirichlet characters or algebraic constraints. By leveraging known density \
                   results, I am mapping out a tailored sequence of congruences to establish the \
                   infinitude of primes in this specific form efficiently.\n\n";
    let mut frames = opening("gemini-4-hydrogen");
    frames.extend([
        (
            "step.start",
            json!({"index": 0, "step": {"type": "thought"}}),
        ),
        (
            "step.delta",
            json!({
                "index": 0,
                "delta": {"content": {"text": summary, "type": "text"}, "type": "thought_summary"},
            }),
        ),
        ("step.stop", json!({"index": 0})),
        (
            "interaction.completed",
            json!({
                "interaction": {
                    "status": "incomplete",
                    "usage": {
                        "total_tokens": 88,
                        "total_input_tokens": 72,
                        "input_tokens_by_modality": [{"modality": "text", "tokens": 72}],
                        "total_cached_tokens": 0,
                        "total_output_tokens": 0,
                        "total_tool_use_tokens": 0,
                        "total_thought_tokens": 16,
                        "initial_input_tokens": 72,
                    },
                    "created": "2026-12-20T11:13:16Z",
                    "updated": "2026-12-20T11:13:16Z",
                    "service_tier": "standard",
                    "continuation_token": "C1csxB/74FzeuuRfQXRzS5Iekb",
                    "object": "interaction",
                    "model": "gemini-4-hydrogen",
                },
            }),
        ),
    ]);
    let reply = captured_reply(frames).await;
    assert_eq!(reply.message.content, [thought(
        vec![ReasoningPart::summary(summary)],
        None
    )]);
    assert_eq!(reply.stop.reason, StopReason::MaxTokens);
    assert_eq!(reply.stop.word.as_deref(), Some("incomplete"));
    assert_eq!(reply.usage.output_tokens, 16);
    assert_eq!(
        reply
            .response_fields
            .as_ref()
            .and_then(|fields| fields.get("continuation_token")),
        Some(&json!("C1csxB/74FzeuuRfQXRzS5Iekb"))
    );
}

/// `long-summary.sse`: a long think streams its summary in three deltas, which are increments of
/// one text, as the same request unstreamed returns one item. They fold into one part, under the
/// signature that follows them.
#[tokio::test]
async fn a_summary_s_deltas_fold_into_one_part() {
    let deltas = [
        "**Analyzing seating constraints**\n\nI am mapping out the initial position rules for the \
         five individuals, focusing first on Ann's restriction of staying away from the row's \
         endpoints. This sets the baseline for evaluating the remaining four people's possible \
         placements across the five available seats.\n\n",
        "**Synthesizing final seating count**\n\nI am reconciling the conflicting prompt \
         directives regarding output format, noting the strict instruction to provide solely the \
         final numerical count despite internal enumeration.\n\n",
        "**Resolving output format and positions**\n\nI am aligning my approach with the strict \
         system constraints, prioritizing a final numerical output. Simultaneously, I am working \
         through Ed and Di's adjacent placements for the remaining seat configurations, \
         systematically testing valid indices while ensuring Ann avoids the endpoints and Cy \
         maintains proper separation.\n\n",
    ];
    let mut frames = opening("gemini-4-hydrogen");
    frames.push((
        "step.start",
        json!({"index": 0, "step": {"type": "thought"}}),
    ));
    frames.extend(deltas.map(|words| {
        (
            "step.delta",
            json!({
                "index": 0,
                "delta": {"content": {"text": words, "type": "text"}, "type": "thought_summary"},
            }),
        )
    }));
    frames.extend([
        (
            "step.delta",
            json!({
                "index": 0,
                "delta": {
                    "signature": "E4BsLXK4mB/bhyMs/jwFNiS8VPKtZn+MgW",
                    "type": "thought_signature",
                },
            }),
        ),
        ("step.stop", json!({"index": 0})),
    ]);
    frames.extend(streamed_output(1, "1"));
    frames.push((
        "interaction.completed",
        json!({
            "interaction": {
                "status": "completed",
                "usage": {
                    "total_tokens": 1489,
                    "total_input_tokens": 121,
                    "input_tokens_by_modality": [{"modality": "text", "tokens": 121}],
                    "total_cached_tokens": 0,
                    "total_output_tokens": 2,
                    "output_tokens_by_modality": [{"modality": "text", "tokens": 2}],
                    "total_tool_use_tokens": 0,
                    "total_thought_tokens": 1366,
                    "initial_input_tokens": 121,
                },
                "created": "2026-12-20T11:25:05Z",
                "updated": "2026-12-20T11:25:05Z",
                "service_tier": "standard",
                "object": "interaction",
                "model": "gemini-4-hydrogen",
            },
        }),
    ));
    let reply = captured_reply(frames).await;
    assert_eq!(reply.message.content, [
        thought(
            vec![ReasoningPart::summary(deltas.concat())],
            Some(OpaqueReasoning::ThoughtSignature {
                signature: "E4BsLXK4mB/bhyMs/jwFNiS8VPKtZn+MgW".to_string(),
                origin: Some(GEMINI_ORIGIN.to_string()),
            }),
        ),
        text("1"),
    ]);
}

/// `server-tool-steps-v1beta.sse`: the beta's own tool search streams two steps of types Meka reads
/// nothing from, ahead of the thought and the call. Each is kept as its frames came, in its place,
/// and the steps Meka reads are read as ever; what the endpoint's tool read counts as input.
#[tokio::test]
async fn steps_of_an_unknown_type_are_kept_as_they_came() {
    let search_call = [
        (
            "step.start",
            json!({
                "index": 0,
                "step": {"id": "call_1100715696110258374", "type": "tool_search_call"},
            }),
        ),
        (
            "step.delta",
            json!({
                "index": 0,
                "delta": {
                    "signature": "EQiWAATAJNpcas01G0lpMO2udAA4bDNrM3",
                    "type": "tool_search_call",
                    "arguments": {"function_names": ["read_archive"]},
                },
            }),
        ),
    ];
    let search_result = [
        (
            "step.start",
            json!({
                "index": 1,
                "step": {"call_id": "call_1100715696110258374", "type": "tool_search_result"},
            }),
        ),
        (
            "step.delta",
            json!({
                "index": 1,
                "delta": {
                    "signature": "ECCDziOVf1HgtEKZ9gwZmP3Y7O1cRvkdBZ",
                    "type": "tool_search_result",
                    "result": [
                        {
                            "name": "default_api:read_archive",
                            "description": "Read an archived note by its name. Use for anything \
                                            older than a year.",
                            "parameters": {
                                "properties": {
                                    "name": {
                                        "description": "The note's name.",
                                        "type": "string",
                                    },
                                },
                                "required": ["name"],
                                "type": "object",
                            },
                            "type": "function",
                        },
                    ],
                },
            }),
        ),
    ];
    let mut frames = opening("gemini-4-hydrogen");
    frames.extend(search_call.clone());
    frames.push(("step.stop", json!({"index": 0})));
    frames.extend(search_result.clone());
    frames.push(("step.stop", json!({"index": 1})));
    frames.extend(signed_thought(2, "EPQ/k/fmpKqEPzHhWoBFsYGjO3m/mGUCy2"));
    frames.extend(streamed_call(
        3,
        "call_11087013640293348479",
        "read_archive",
        "{\"name\":\"omega\"}",
    ));
    frames.push((
        "interaction.completed",
        json!({
            "interaction": {
                "status": "requires_action",
                "usage": {
                    "total_tokens": 983,
                    "total_input_tokens": 341,
                    "input_tokens_by_modality": [{"modality": "text", "tokens": 341}],
                    "total_cached_tokens": 0,
                    "total_output_tokens": 44,
                    "output_tokens_by_modality": [{"modality": "text", "tokens": 44}],
                    "total_tool_use_tokens": 516,
                    "tool_use_tokens_by_modality": [{"modality": "text", "tokens": 516}],
                    "total_thought_tokens": 82,
                    "initial_input_tokens": 341,
                },
                "created": "2026-12-20T11:14:50Z",
                "updated": "2026-12-20T11:14:50Z",
                "service_tier": "standard",
                "object": "interaction",
                "model": "gemini-4-hydrogen",
            },
        }),
    ));
    let reply = captured_reply(frames).await;
    // A frame is kept whole, with the `event_type` it named itself by.
    let kept = |frames: &[(&str, serde_json::Value)]| ContentBlock::Unrecognized {
        parts: frames
            .iter()
            .map(|(name, data)| {
                let mut data = data.clone();
                data["event_type"] = json!(name);
                data
            })
            .collect(),
    };
    assert_eq!(reply.message.content, [
        kept(&search_call),
        kept(&search_result),
        signed_block("EPQ/k/fmpKqEPzHhWoBFsYGjO3m/mGUCy2"),
        call(
            "call_11087013640293348479",
            "read_archive",
            json!({"name": "omega"})
        ),
    ]);
    assert_eq!(reply.usage.input_tokens, 341 + 516);
    assert_eq!(reply.usage.output_tokens, 44 + 82);
}

/// `unary-tool-call.json`: the reply the endpoint states whole. A stream that sent no step and ends
/// on an interaction carrying `steps` takes those as its reply, the summary an unstreamed thought
/// carries with it.
#[tokio::test]
async fn a_reply_the_terminal_event_states_whole_is_the_reply() {
    let summary = "**Processing the Request to Read Note 'Alpha'**\n\nI recognize that the user \
                   wants me to retrieve and relay the contents of the note named 'alpha'. To \
                   accomplish this, I've identified that I need to utilize the `read_note` tool, \
                   specifically passing 'alpha' as the `name` parameter. I will now proceed to \
                   execute this tool call.\n\n";
    let reply = captured_reply(vec![(
        "interaction.completed",
        json!({
            "interaction": {
                "status": "requires_action",
                "usage": {
                    "total_tokens": 195,
                    "total_input_tokens": 127,
                    "input_tokens_by_modality": [{"modality": "text", "tokens": 127}],
                    "total_cached_tokens": 0,
                    "total_output_tokens": 19,
                    "output_tokens_by_modality": [{"modality": "text", "tokens": 19}],
                    "total_tool_use_tokens": 0,
                    "total_thought_tokens": 49,
                    "initial_input_tokens": 127,
                },
                "created": "2026-12-20T11:13:10Z",
                "updated": "2026-12-20T11:13:10Z",
                "service_tier": "standard",
                "steps": [
                    {
                        "signature": "EogKkcsRUuuKYaVLBYU102UORC1lZCbpoS",
                        "summary": [{"text": summary, "type": "text"}],
                        "type": "thought",
                    },
                    {
                        "id": "call_1635262777627618508",
                        "type": "function_call",
                        "name": "read_note",
                        "arguments": {"name": "alpha"},
                    },
                ],
                "object": "interaction",
                "model": "gemini-4-hydrogen",
            },
        }),
    )])
    .await;
    assert_eq!(reply.message.content, [
        thought(
            vec![ReasoningPart::summary(summary)],
            Some(OpaqueReasoning::ThoughtSignature {
                signature: "EogKkcsRUuuKYaVLBYU102UORC1lZCbpoS".to_string(),
                origin: Some(GEMINI_ORIGIN.to_string()),
            }),
        ),
        call(
            "call_1635262777627618508",
            "read_note",
            json!({"name": "alpha"})
        ),
    ]);
    assert_eq!(reply.stop.reason, StopReason::ToolUse);
    // What the stream sent is the reply; the terminal event restating it adds nothing.
    let mut frames = streamed_output(0, "streamed");
    frames.push((
        "interaction.completed",
        json!({"interaction": {
            "status": "completed",
            "steps": [{"type": "model_output", "content": [{"type": "text", "text": "stated"}]}],
        }}),
    ));
    assert_eq!(captured_reply(frames).await.message.content, [text(
        "streamed"
    )]);
}

/// The frame that ends a stream carries `[DONE]` in place of JSON. It is read as the end, after a
/// whole reply, and never as a frame that fails to parse.
#[tokio::test]
async fn the_done_frame_ends_the_stream() {
    let frames = [(
        "interaction.completed",
        json!({"interaction": {"status": "completed"}}),
    )];
    let (events, outcome) = decode_sse(&(sse_body(&frames) + DONE)).await;
    outcome.expect("`[DONE]` after the terminal event ends a whole reply");
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, StreamEvent::Error(_))),
        "{events:?}"
    );
    // A server that closes the stream at the terminal event, without the frame, said as much.
    let (_, outcome) = decode_sse(&sse_body(&frames)).await;
    outcome.expect("a stream that reached its terminal event is complete");
}

/// A reply is whole at `interaction.completed`, where the driver stops reading: a connection that
/// resets after it, one the endpoint holds open with no `[DONE]`, and a frame that follows it cost
/// nothing of the reply.
#[tokio::test(start_paused = true)]
async fn a_reply_is_whole_at_its_terminal_event_whatever_follows() {
    let mut frames = streamed_output(0, "PONG");
    frames.push((
        "interaction.completed",
        json!({"interaction": {"status": "completed"}}),
    ));
    let whole = sse_body(&frames);
    let reset = futures::stream::once(async {
        Err(std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "connection reset by peer",
        ))
    });
    for (what, (events, outcome)) in [
        ("a reset", decode_sse_then(whole.clone(), reset).await),
        (
            "a socket held open",
            decode_sse_then(whole.clone(), futures::stream::pending()).await,
        ),
        (
            "a frame that is no JSON",
            decode_sse(&(whole.clone() + "data: {half a frame\n\n")).await,
        ),
    ] {
        outcome.unwrap_or_else(|error| panic!("{what} after the terminal event: {error}"));
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, StreamEvent::Error(_))),
            "{what}: {events:?}"
        );
        let reply = completion_of(events);
        assert_eq!(reply.message.content, [text("PONG")], "{what}");
        assert_eq!(reply.stop.reason, StopReason::EndTurn, "{what}");
    }
}

/// A stream that ends before `interaction.completed`, with its bytes or at `[DONE]`, is a cut
/// reply: an error the retry path sees, never a short turn committed as a whole one. What had
/// streamed stays for the partial reply, and what the open step held unread follows the error.
#[tokio::test]
async fn a_stream_cut_before_its_terminal_event_is_an_error() {
    let stray = json!({
        "index": 0,
        "delta": {"type": "arguments_delta", "arguments": "{}"},
        "event_type": "step.delta",
    });
    let mut frames = opening("gemini-4-hydrogen");
    frames.extend([
        (
            "step.start",
            json!({"index": 0, "step": {"type": "model_output"}}),
        ),
        ("step.delta", stray.clone()),
        (
            "step.delta",
            json!({"index": 0, "delta": {"text": "half an ans", "type": "text"}}),
        ),
    ]);
    for body in [sse_body(&frames), sse_body(&frames) + DONE] {
        let (events, outcome) = decode_sse(&body).await;
        assert!(
            matches!(&outcome, Err(MekaError::StreamError(message))
                if message == "the Interactions stream ended before a terminal event"),
            "{outcome:?}"
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, StreamEvent::Error(_))),
            "and say so on the stream: {events:?}"
        );
        let mut accumulator = crate::MessageAccumulator::new();
        events.into_iter().for_each(|event| accumulator.push(event));
        let partial = accumulator.partial().expect("what streamed");
        assert_eq!(partial.message.content, [
            text("half an ans"),
            ContentBlock::Unrecognized {
                parts: vec![stray.clone()],
            },
        ]);
    }

    // Cut inside a call: the call the stream had begun stays, refused with the arguments that had
    // streamed, never dropped and never run.
    let mut frames = opening("gemini-4-hydrogen");
    frames.extend([
        (
            "step.start",
            json!({"index": 0, "step": {
                "id": "call_1", "type": "function_call", "name": "read_note", "arguments": {},
            }}),
        ),
        (
            "step.delta",
            json!({"index": 0, "delta": {"arguments": "{\"na", "type": "arguments_delta"}}),
        ),
    ]);
    let (events, outcome) = decode_sse(&sse_body(&frames)).await;
    assert!(
        matches!(&outcome, Err(MekaError::StreamError(_))),
        "{outcome:?}"
    );
    let mut accumulator = crate::MessageAccumulator::new();
    events.into_iter().for_each(|event| accumulator.push(event));
    let partial = accumulator.partial().expect("what streamed");
    assert_eq!(partial.message.content, [ContentBlock::ToolUse {
        id: "call_1".to_string(),
        name: "read_note".to_string(),
        input: json!({}),
        unparsed: Some(crate::unfinished_call("{\"na".to_string())),
        provider_fields: None,
    }]);
}

/// A stop leaves the record a broken stream leaves: every step still open is closed as unfinished,
/// a thought unsigned and a call refused with the arguments that had streamed, each with the fields
/// its start step stated and what it received unread after it. The driver closes them on every end;
/// what a stop leaves undrawn is its reader's to decide.
#[tokio::test]
async fn a_stop_leaves_the_record_a_broken_stream_leaves() {
    let stray = json!({
        "index": 1,
        "delta": {"type": "text", "text": "stray"},
        "event_type": "step.delta",
    });
    let frames = [
        (
            "step.start",
            json!({"index": 0, "step": {"type": "thought", "summary": []}}),
        ),
        (
            "step.delta",
            json!({"index": 0, "delta": {
                "type": "thought_summary", "content": {"type": "text", "text": "plan"},
            }}),
        ),
        (
            "step.start",
            json!({"index": 1, "step": {
                "type": "function_call", "id": "c", "name": "file_read", "arguments": {},
                "trace": "t",
            }}),
        ),
        ("step.delta", stray.clone()),
        (
            "step.delta",
            json!({"index": 1, "delta": {"type": "arguments_delta", "arguments": "{\"pa"}}),
        ),
    ];
    let recorded = |events: Vec<StreamEvent>| {
        let mut accumulator = crate::MessageAccumulator::new();
        events.into_iter().for_each(|event| accumulator.push(event));
        accumulator
            .partial()
            .expect("what streamed")
            .message
            .content
    };
    let (stopped, outcome) = decode_sse_until_stopped(sse_body(&frames), |event| {
        matches!(event, StreamEvent::ToolArgumentsDelta(_))
    })
    .await;
    assert!(
        matches!(outcome, Err(MekaError::Interrupted)),
        "{outcome:?}"
    );
    let (broken, outcome) = decode_sse(&sse_body(&frames)).await;
    assert!(
        matches!(&outcome, Err(MekaError::StreamError(_))),
        "{outcome:?}"
    );
    let stopped = recorded(stopped);
    assert_eq!(stopped, recorded(broken));
    assert!(
        matches!(stopped.as_slice(), [
            ContentBlock::Thinking { .. },
            ContentBlock::ToolUse { id, unparsed: Some(unparsed), provider_fields: Some(fields), .. },
            ContentBlock::Unrecognized { parts },
        ] if id == "c"
            && *unparsed == crate::unfinished_call("{\"pa".to_string())
            && fields.get("trace") == Some(&json!("t"))
            && *parts == [stray]),
        "{stopped:?}"
    );
}

/// The stream's own `error` frame fails the request, classed by the code it names: a transient one
/// is retried, a spent quota fails over, and any other is permanent.
#[test]
fn an_error_frame_is_classed_by_its_code() {
    let failed = |code: &str| {
        let (_, outcome) = run_events(&[(
            "error",
            json!({"error": {"code": code, "message": "it broke"}}),
        )]);
        outcome.expect_err("an error frame fails the request")
    };
    for code in [
        "service_unavailable",
        "deadline_exceeded",
        "too_many_requests",
        "api_error",
    ] {
        let error = failed(code);
        assert!(
            matches!(&error, MekaError::RetryableProvider { message, .. }
                if message.starts_with("the endpoint reported an error in the stream: ")
                    && message.contains("it broke")),
            "{code}: {error:?}"
        );
    }
    for code in ["quota_exceeded", "payment_required"] {
        let error = failed(code);
        assert!(
            matches!(error, MekaError::ProviderExhausted { .. }),
            "{code}: {error:?}"
        );
    }
    assert!(matches!(failed("invalid_request"), MekaError::Provider(_)));
    // A gateway may relay the error's fields at the frame's top level, or beside an `error` that
    // is no object: the frame is then the error.
    for frame in [
        json!({"code": "service_unavailable", "message": "it broke"}),
        json!({"error": "it broke", "code": "service_unavailable"}),
    ] {
        let (_, outcome) = run_events(&[("error", frame.clone())]);
        assert!(
            matches!(&outcome, Err(MekaError::RetryableProvider { message, .. })
                if message.contains("it broke")),
            "{frame}: {outcome:?}"
        );
    }
}

/// A failed interaction fails the request with the first of the `errors` it states, classed by
/// that error's code as the stream's own `error` frame is, so a spent quota fails over and a
/// transient fault is retried. One that states none is a stream that failed.
#[test]
fn a_failed_interaction_is_classed_by_the_errors_it_states() {
    let failed = |errors: serde_json::Value| {
        let (_, outcome) = run_events(&[(
            "interaction.completed",
            json!({"interaction": {"status": "failed", "errors": errors}}),
        )]);
        outcome.expect_err("a failed interaction fails the request")
    };
    let error = failed(json!([
        {"code": "quota_exceeded", "message": "the daily quota is spent"},
        {"code": "internal", "message": "and then it crashed"},
    ]));
    assert!(
        matches!(&error, MekaError::ProviderExhausted { message, .. }
            if message.starts_with("the interaction failed: ")
                && message.contains("the daily quota is spent")),
        "{error:?}"
    );
    let error = failed(json!([{"code": "service_unavailable", "message": "busy"}]));
    assert!(
        matches!(error, MekaError::RetryableProvider { .. }),
        "{error:?}"
    );
    let error = failed(json!([{"code": "internal", "message": "the model crashed"}]));
    assert!(
        matches!(&error, MekaError::Provider(message)
            if message.starts_with("the interaction failed: ")
                && message.contains("the model crashed")),
        "{error:?}"
    );
    // The stream's own interaction is typed with no `errors`: a failure that states none is a
    // failure of the stream, which is retried and which a fallback may answer.
    for stated in [json!([]), json!(null), json!([null])] {
        let error = failed(stated.clone());
        assert!(
            matches!(&error, MekaError::StreamError(message)
                if message == "the interaction failed"),
            "{stated}: {error:?}"
        );
    }
}

/// What a failed interaction states of itself reaches the partial reply through the driver: its
/// model, its usage and its fields ahead of the failure, and the steps it states when the stream
/// sent none, so a reply that failed once it was written is kept as far as it came.
#[tokio::test]
async fn a_failed_interaction_hands_over_what_it_states() {
    let failure = json!({"interaction": {
        "status": "failed",
        "errors": [{"code": "internal", "message": "the model crashed"}],
        "usage": {"total_input_tokens": 7},
        "model": "gemini-4-hydrogen",
        "object": "interaction",
        "steps": [
            {"type": "model_output", "content": [{"type": "text", "text": "half an ans"}]},
        ],
    }});
    let partial_of = |events: Vec<StreamEvent>| {
        let mut accumulator = crate::MessageAccumulator::new();
        events.into_iter().for_each(|event| accumulator.push(event));
        accumulator.partial().expect("what the interaction held")
    };
    let (events, outcome) =
        decode_sse(&sse_body(&[("interaction.completed", failure.clone())])).await;
    assert!(
        matches!(&outcome, Err(MekaError::Provider(message))
            if message.contains("the model crashed")),
        "{outcome:?}"
    );
    let said = events
        .iter()
        .position(|event| matches!(event, StreamEvent::Error(_)))
        .expect("the failure is said on the stream");
    assert!(
        matches!(&events[..said], [
            StreamEvent::Model(model),
            StreamEvent::Usage(TokenUsage { input_tokens: 7, .. }),
            StreamEvent::ResponseFields(fields),
        ] if model == "gemini-4-hydrogen"
            && fields.contains_key("errors")
            && fields.contains_key("object")
            && !fields.contains_key("steps")),
        "{events:?}"
    );
    let partial = partial_of(events);
    assert_eq!(partial.message.content, [text("half an ans")]);
    assert_eq!(partial.model.as_deref(), Some("gemini-4-hydrogen"));
    assert_eq!(partial.usage.input_tokens, 7);

    // What the stream sent is the reply; the failed interaction restating it adds nothing.
    let mut frames = streamed_output(0, "streamed");
    frames.push(("interaction.completed", failure));
    let (events, outcome) = decode_sse(&sse_body(&frames)).await;
    outcome.expect_err("a failed interaction");
    assert_eq!(partial_of(events).message.content, [text("streamed")]);
}

/// The model a reply names is told by whichever event names it: the terminal one when no event
/// before it did, an empty name being none, so a reply the terminal event states whole is recorded
/// with its model.
#[test]
fn a_model_only_the_terminal_event_names_is_the_reply_s() {
    let (events, outcome) = run_events(&[
        ("interaction.created", json!({"interaction": {"model": ""}})),
        (
            "interaction.completed",
            json!({"interaction": {
                "status": "completed",
                "model": "gemini-4-hydrogen",
                "steps": [{"type": "model_output", "content": [{"type": "text", "text": "PONG"}]}],
            }}),
        ),
    ]);
    outcome.expect("a whole reply");
    let reply = completion_of(events);
    assert_eq!(reply.message.content, [text("PONG")]);
    assert_eq!(reply.model.as_deref(), Some("gemini-4-hydrogen"));
}

/// How an interaction's status ends the reply: a call ends it for its tools under either word, both
/// caps end it as cut, since Meka continues no long decode, and a word Meka has no class for is
/// recorded as said.
#[test]
fn an_interaction_s_status_is_how_the_reply_ended() {
    let stop_of = |status: Option<&str>, with_a_call: bool| {
        let mut frames = Vec::new();
        if with_a_call {
            frames.extend(streamed_call(0, "c", "t", "{}"));
        }
        frames.push((
            "interaction.completed",
            json!({"interaction": {"status": status}}),
        ));
        let (events, outcome) = run_events(&frames);
        outcome.expect("a status that is no failure");
        completion_of(events).stop
    };
    for (status, with_a_call, reason) in [
        (Some("completed"), false, StopReason::EndTurn),
        (Some("completed"), true, StopReason::ToolUse),
        (Some("requires_action"), true, StopReason::ToolUse),
        (Some("incomplete"), false, StopReason::MaxTokens),
        (Some("requires_continuation"), false, StopReason::MaxTokens),
        (Some("cancelled"), false, StopReason::Unknown),
        (None, false, StopReason::EndTurn),
    ] {
        assert_eq!(
            stop_of(status, with_a_call),
            Stop {
                reason,
                word: status.map(str::to_string),
                explanation: None,
                details: None,
            },
            "{status:?} with_a_call={with_a_call}"
        );
    }
}

/// Usage is counted as the agent counts it: cached tokens once, out of the input the wire folds
/// them into and never more than it; what the endpoint's tools read as input; thinking as output.
/// Every frame that states usage tells it, and the latest stands.
#[test]
fn usage_is_told_from_every_frame_that_states_it() {
    let usage = json!({
        "total_tokens": 1000,
        "total_input_tokens": 700,
        "total_cached_tokens": 500,
        "total_output_tokens": 100,
        "total_tool_use_tokens": 50,
        "total_thought_tokens": 150,
    });
    let counted = TokenUsage {
        input_tokens: 250,
        output_tokens: 250,
        cache_creation_input_tokens: 0,
        cache_read_input_tokens: 500,
    };
    let mut delta = streamed_output(0, "hi");
    delta[1].1["metadata"] = json!({"total_usage": usage});
    let mut stop = streamed_output(0, "hi");
    stop[2].1["usage"] = usage.clone();
    for frames in [
        vec![(
            "interaction.status_update",
            json!({"status": "in_progress", "usage": usage}),
        )],
        delta,
        stop,
        vec![(
            "interaction.completed",
            json!({"interaction": {"status": "completed", "usage": usage}}),
        )],
    ] {
        let (events, _) = run_events(&frames);
        let told: Vec<&TokenUsage> = events
            .iter()
            .filter_map(|event| match event {
                StreamEvent::Usage(usage) => Some(usage),
                _ => None,
            })
            .collect();
        assert_eq!(told, [&counted], "{frames:?}");
    }
    let overstated = usage_from(&json!({"total_input_tokens": 10, "total_cached_tokens": 99}));
    assert_eq!(
        (overstated.input_tokens, overstated.cache_read_input_tokens),
        (0, 10)
    );
    // A count no real reply states is summed without a wrap or a panic: the endpoint behind
    // `base_url` is anyone's.
    let enormous = usage_from(&json!({
        "total_input_tokens": u64::MAX,
        "total_tool_use_tokens": 3,
        "total_output_tokens": u64::MAX,
        "total_thought_tokens": 1,
    }));
    assert_eq!(
        (enormous.input_tokens, enormous.output_tokens),
        (u64::MAX, u64::MAX)
    );
}

/// A `usage` that is no object states no count. Told, it would stand as zero over the count an
/// earlier frame stated.
#[test]
fn a_usage_that_is_no_object_tells_nothing() {
    let mut delta = streamed_output(0, "hi");
    delta[1].1["metadata"] = json!({"total_usage": null});
    let mut stop = streamed_output(0, "hi");
    stop[2].1["usage"] = json!(null);
    for frames in [
        vec![(
            "interaction.status_update",
            json!({"status": "in_progress", "usage": null}),
        )],
        delta,
        stop,
        vec![(
            "interaction.completed",
            json!({"interaction": {"status": "completed", "usage": null}}),
        )],
    ] {
        let (events, _) = run_events(&frames);
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, StreamEvent::Usage(_))),
            "{frames:?}"
        );
    }
}

/// What a start step already holds is the beginning of its step: a thought's summary so far, which
/// its deltas go on in the same part, a signature that is not empty, a model output's text, and the
/// arguments of a call that streams none. A step's fields beyond those are kept with its block.
#[test]
fn what_a_start_step_holds_begins_its_step() {
    let (events, outcome) = run_events(&[
        (
            "step.start",
            json!({"index": 0, "step": {
                "type": "thought",
                "signature": "",
                "summary": [{"type": "text", "text": "Plan"}],
                "trace": "t1",
            }}),
        ),
        (
            "step.delta",
            json!({"index": 0, "delta": {
                "type": "thought_summary",
                "content": {"type": "text", "text": "ning"},
            }}),
        ),
        ("step.stop", json!({"index": 0})),
        (
            "step.start",
            json!({"index": 1, "step": {
                "type": "thought",
                "signature": "WHOLE",
            }}),
        ),
        ("step.stop", json!({"index": 1})),
        (
            "step.start",
            json!({"index": 2, "step": {
                "type": "model_output",
                "content": [{"type": "text", "text": "Hel"}],
                "annotations": [],
            }}),
        ),
        (
            "step.delta",
            json!({"index": 2, "delta": {"type": "text", "text": "lo"}}),
        ),
        ("step.stop", json!({"index": 2})),
        (
            "step.start",
            json!({"index": 3, "step": {
                "type": "function_call",
                "id": "c",
                "name": "t",
                "arguments": {"name": "alpha"},
                "trace": "t2",
            }}),
        ),
        ("step.stop", json!({"index": 3})),
        (
            "interaction.completed",
            json!({"interaction": {"status": "requires_action"}}),
        ),
    ]);
    outcome.expect("a whole reply");
    let fields = |value: serde_json::Value| value.as_object().cloned();
    assert_eq!(completion_of(events).message.content, [
        ContentBlock::Thinking {
            parts: vec![ReasoningPart::summary("Planning")],
            opaque: None,
            provider_fields: fields(json!({"trace": "t1"})),
        },
        signed_block("WHOLE"),
        ContentBlock::Text {
            text: "Hello".to_string(),
            provider_fields: fields(json!({"annotations": []})),
        },
        ContentBlock::ToolUse {
            id: "c".to_string(),
            name: "t".to_string(),
            input: json!({"name": "alpha"}),
            unparsed: None,
            provider_fields: fields(json!({"trace": "t2"})),
        },
    ]);
}

/// A content entry's fields beyond its words are its block's, kept at the entry's place in the
/// list its step stated it in: a text's `annotations`, and whatever a summary's entry carries.
#[test]
fn a_content_entry_keeps_its_fields_beyond_its_words() {
    let citations = json!([{"type": "url_citation", "url": "https://example.com"}]);
    let (events, outcome) = run_events(&[
        (
            "step.start",
            json!({"index": 0, "step": {
                "type": "thought",
                "signature": "WHOLE",
                "summary": [{"type": "text", "text": "Plan", "trace": "s1"}],
            }}),
        ),
        ("step.stop", json!({"index": 0})),
        (
            "step.start",
            json!({"index": 1, "step": {
                "type": "model_output",
                "content": [
                    {"type": "text", "text": "Hello"},
                    {"type": "text", "text": ", cited.", "annotations": citations},
                ],
            }}),
        ),
        ("step.stop", json!({"index": 1})),
        (
            "interaction.completed",
            json!({"interaction": {"status": "completed"}}),
        ),
    ]);
    outcome.expect("a whole reply");
    let fields = |value: serde_json::Value| value.as_object().cloned();
    assert_eq!(completion_of(events).message.content, [
        ContentBlock::Thinking {
            parts: vec![ReasoningPart::summary("Plan")],
            opaque: Some(OpaqueReasoning::ThoughtSignature {
                signature: "WHOLE".to_string(),
                origin: Some(GEMINI_ORIGIN.to_string()),
            }),
            provider_fields: fields(json!({"summary": [{"trace": "s1"}]})),
        },
        ContentBlock::Text {
            text: "Hello, cited.".to_string(),
            provider_fields: fields(json!({"content": [{}, {"annotations": citations}]})),
        },
    ]);
}

/// A thought that ends with no words and no signature holds nothing a block could, so it is kept
/// as it came, whether its step stopped or the reply ended over it, as a think cut at the output
/// cap does.
#[test]
fn a_thought_with_no_words_and_no_signature_is_kept_as_it_came() {
    let start = json!({"index": 0, "step": {"type": "thought"}});
    for stopped in [true, false] {
        let mut frames = vec![("step.start", start.clone())];
        if stopped {
            frames.push(("step.stop", json!({"index": 0})));
        }
        frames.push((
            "interaction.completed",
            json!({"interaction": {"status": "incomplete"}}),
        ));
        let (events, outcome) = run_events(&frames);
        outcome.expect("an incomplete reply is a stop");
        // The thought's end is told ahead of what is kept of it: a reader of the stream closes
        // the thinking it was shown beginning on that.
        assert!(
            matches!(events.as_slice(), [
                StreamEvent::ThinkingProgress { .. },
                StreamEvent::ThinkingComplete {
                    opaque: None,
                    provider_fields: None,
                },
                StreamEvent::Unrecognized(_),
                ..
            ]),
            "stopped: {stopped}: {events:?}"
        );
        assert_eq!(
            completion_of(events).message.content,
            [ContentBlock::Unrecognized {
                parts: vec![start.clone()],
            }],
            "stopped: {stopped}"
        );
    }
}

/// A signature delta that states no signature signs nothing: the thought stays signed as its start
/// step signed it, or unsigned.
#[test]
fn a_signature_delta_with_no_signature_signs_nothing() {
    let content_of = |step: serde_json::Value| {
        let (events, outcome) = run_events(&[
            ("step.start", json!({"index": 0, "step": step})),
            (
                "step.delta",
                json!({"index": 0, "delta": {"type": "thought_signature", "signature": ""}}),
            ),
            ("step.stop", json!({"index": 0})),
            (
                "interaction.completed",
                json!({"interaction": {"status": "completed"}}),
            ),
        ]);
        outcome.expect("a whole reply");
        completion_of(events).message.content
    };
    assert_eq!(
        content_of(json!({"type": "thought", "signature": "WHOLE"})),
        [signed_block("WHOLE")]
    );
    assert_eq!(
        content_of(json!({
            "type": "thought",
            "summary": [{"type": "text", "text": "Plan"}],
        })),
        [thought(vec![ReasoningPart::summary("Plan")], None)]
    );
}

/// Words are read from a `text` content alone. A content of another type is kept as it came where
/// it arrived, on a start step among its step's blocks and in a summary's delta behind its step,
/// and one that carries a `text` of its own is still not the reply's words.
#[test]
fn a_content_that_is_no_text_is_kept_as_it_came() {
    let image = json!({"type": "image", "mime_type": "image/png", "data": "AAAA"});
    let captioned = json!({"type": "audio", "text": "a transcript"});
    let drawn = json!({"index": 0, "delta": {"type": "thought_summary", "content": image}});
    let (events, outcome) = run_events(&[
        (
            "step.start",
            json!({"index": 0, "step": {
                "type": "thought",
                "summary": [{"type": "text", "text": "Plan"}, image],
            }}),
        ),
        ("step.delta", drawn.clone()),
        (
            "step.delta",
            json!({"index": 0, "delta": {"type": "thought_signature", "signature": "SIG"}}),
        ),
        ("step.stop", json!({"index": 0})),
        (
            "step.start",
            json!({"index": 1, "step": {
                "type": "model_output",
                "content": [captioned, {"type": "text", "text": "words"}],
            }}),
        ),
        ("step.stop", json!({"index": 1})),
        (
            "interaction.completed",
            json!({"interaction": {"status": "completed"}}),
        ),
    ]);
    outcome.expect("a whole reply");
    let laid_out: Vec<serde_json::Value> = completion_of(events)
        .message
        .content
        .into_iter()
        .map(|block| match block {
            ContentBlock::Thinking { parts, .. } => {
                json!(meka_base::conversation::reasoning_text(&parts))
            }
            ContentBlock::Text { text, .. } => json!(text),
            ContentBlock::Unrecognized { parts } => json!(parts),
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(laid_out, [
        json!([image]),
        json!("Plan"),
        json!([drawn]),
        json!([captioned]),
        json!("words"),
    ]);
}

/// A delta of a type its step does not take, a delta or a stop for a step that is not open and a
/// call that names no id are kept as they came, each at the place it names, and the call is never
/// run. A delta an open step does not take follows the step, so its block is not split.
#[test]
fn a_frame_its_step_does_not_take_is_kept_as_it_came() {
    let stray = json!({"index": 0, "delta": {"type": "arguments_delta", "arguments": "{}"}});
    let late = json!({"index": 0, "delta": {"type": "text", "text": "late"}});
    let unopened = json!({"index": 7});
    let nameless = json!({"index": 1, "step": {"type": "function_call", "id": "c"}});
    let its_delta = json!({"index": 1, "delta": {"type": "arguments_delta", "arguments": "{}"}});
    let (events, outcome) = run_events(&[
        (
            "step.start",
            json!({"index": 0, "step": {"type": "model_output"}}),
        ),
        (
            "step.delta",
            json!({"index": 0, "delta": {"type": "text", "text": "words"}}),
        ),
        ("step.delta", stray.clone()),
        ("step.stop", json!({"index": 0})),
        ("step.delta", late.clone()),
        ("step.start", nameless.clone()),
        ("step.delta", its_delta.clone()),
        ("step.stop", json!({"index": 1})),
        ("step.stop", unopened.clone()),
        (
            "interaction.completed",
            json!({"interaction": {"status": "completed"}}),
        ),
    ]);
    outcome.expect("a whole reply");
    let reply = completion_of(events);
    assert_eq!(reply.message.content, [
        text("words"),
        ContentBlock::Unrecognized {
            parts: vec![stray, late],
        },
        ContentBlock::Unrecognized {
            parts: vec![nameless, its_delta],
        },
        ContentBlock::Unrecognized {
            parts: vec![unopened],
        },
    ]);
    assert_eq!(reply.stop.reason, StopReason::EndTurn);
}

/// A step frame that names no index is kept where the events before it were, which is the step
/// the stream was on, never the reply's first place.
#[test]
fn a_frame_that_names_no_index_is_kept_where_the_stream_was() {
    let indexless = json!({"delta": {"type": "text", "text": "whose?"}});
    let mut frames = streamed_output(0, "first");
    frames.extend(streamed_output(2, "second"));
    frames.push(("step.delta", indexless.clone()));
    frames.push((
        "interaction.completed",
        json!({"interaction": {"status": "completed"}}),
    ));
    let (events, outcome) = run_events(&frames);
    outcome.expect("a whole reply");
    assert_eq!(completion_of(events).message.content, [
        text("first"),
        text("second"),
        ContentBlock::Unrecognized {
            parts: vec![indexless],
        },
    ]);
}

/// A step still open when the interaction completes is closed as it stands: text as its words, a
/// thought without the signature it never finished stating, and a call refused with the arguments
/// that had streamed. A repeated index closes the step open there the same way.
#[test]
fn a_step_left_open_is_closed_as_unfinished() {
    let (events, outcome) = run_events(&[
        (
            "step.start",
            json!({"index": 0, "step": {"type": "thought"}}),
        ),
        (
            "step.delta",
            json!({"index": 0, "delta": {
                "type": "thought_summary",
                "content": {"type": "text", "text": "thinking"},
            }}),
        ),
        (
            "step.delta",
            json!({"index": 0, "delta": {"type": "thought_signature", "signature": "PARTIAL"}}),
        ),
        (
            "step.start",
            json!({"index": 1, "step": {"type": "model_output"}}),
        ),
        (
            "step.delta",
            json!({"index": 1, "delta": {"type": "text", "text": "first"}}),
        ),
        (
            "step.start",
            json!({"index": 1, "step": {"type": "model_output"}}),
        ),
        (
            "step.delta",
            json!({"index": 1, "delta": {"type": "text", "text": "second"}}),
        ),
        (
            "step.start",
            json!({"index": 2, "step": {
                "type": "function_call", "id": "c", "name": "t", "arguments": {},
            }}),
        ),
        (
            "step.delta",
            json!({"index": 2, "delta": {"type": "arguments_delta", "arguments": "{\"na"}}),
        ),
        (
            "interaction.completed",
            json!({"interaction": {"status": "incomplete"}}),
        ),
    ]);
    outcome.expect("an incomplete reply is a stop");
    // What the terminal event itself tells, after the last delta: each step still open closed in
    // index order, ahead of the reply's end. The fold would close them the same way, so the events
    // are what shows the decoder did.
    let last_delta = events
        .iter()
        .rposition(|event| matches!(event, StreamEvent::ToolArgumentsDelta(_)))
        .expect("the call's delta");
    assert_eq!(told(&events[last_delta + 1..]), [
        "place 0",
        "thinking complete, signed: false",
        "place 1",
        "text end",
        "place 2",
        "call refused Some(\"{\\\"na\"): the reply ended before the call's arguments did",
        "end MaxTokens",
    ]);
    // The index started twice closed its first step when the second began.
    assert_eq!(
        told(&events)
            .iter()
            .filter(|event| *event == "text end")
            .count(),
        2
    );
    assert_eq!(completion_of(events).message.content, [
        thought(vec![ReasoningPart::summary("thinking")], None),
        text("first"),
        text("second"),
        ContentBlock::ToolUse {
            id: "c".to_string(),
            name: "t".to_string(),
            input: json!({}),
            unparsed: Some(crate::unfinished_call("{\"na".to_string())),
            provider_fields: None,
        },
    ]);
}

/// A step that never finishes keeps what its start step stated: its fields beyond the ones its
/// block holds, and the arguments of a call that streamed none, refused as cut. What it received
/// unread follows it. The reply ending over it and the stream breaking off close it alike.
#[tokio::test]
async fn an_unfinished_step_keeps_what_its_start_stated() {
    let stray = json!({
        "index": 0,
        "delta": {"type": "arguments_delta", "arguments": "{}"},
        "event_type": "step.delta",
    });
    let frames = vec![
        (
            "step.start",
            json!({"index": 0, "step": {
                "type": "model_output",
                "content": [{"type": "text", "text": "half"}],
                "error": {"code": 13, "message": "cut"},
            }}),
        ),
        ("step.delta", stray.clone()),
        (
            "step.start",
            json!({"index": 1, "step": {
                "type": "thought",
                "summary": [{"type": "text", "text": "Plan"}],
                "trace": "t1",
            }}),
        ),
        (
            "step.start",
            json!({"index": 2, "step": {
                "type": "function_call",
                "id": "c",
                "name": "t",
                "arguments": {"name": "alpha"},
                "trace": "t2",
            }}),
        ),
        // Arguments stated as null are no arguments stated.
        (
            "step.start",
            json!({"index": 3, "step": {
                "type": "function_call", "id": "d", "name": "t", "arguments": null,
            }}),
        ),
    ];
    let fields = |value: serde_json::Value| value.as_object().cloned();
    let unfinished = [
        ContentBlock::Text {
            text: "half".to_string(),
            provider_fields: fields(json!({"error": {"code": 13, "message": "cut"}})),
        },
        ContentBlock::Unrecognized { parts: vec![stray] },
        ContentBlock::Thinking {
            parts: vec![ReasoningPart::summary("Plan")],
            opaque: None,
            provider_fields: fields(json!({"trace": "t1"})),
        },
        ContentBlock::ToolUse {
            id: "c".to_string(),
            name: "t".to_string(),
            input: json!({}),
            unparsed: Some(crate::unfinished_call("{\"name\":\"alpha\"}".to_string())),
            provider_fields: fields(json!({"trace": "t2"})),
        },
        ContentBlock::ToolUse {
            id: "d".to_string(),
            name: "t".to_string(),
            input: json!({}),
            unparsed: Some(crate::unfinished_call(String::new())),
            provider_fields: None,
        },
    ];

    let mut ended = frames.clone();
    ended.push((
        "interaction.completed",
        json!({"interaction": {"status": "incomplete"}}),
    ));
    let (events, outcome) = decode_sse(&sse_body(&ended)).await;
    outcome.expect("an incomplete reply is a stop");
    assert_eq!(completion_of(events).message.content, unfinished);

    let (events, outcome) = decode_sse(&sse_body(&frames)).await;
    outcome.expect_err("a stream cut before its terminal event");
    let mut accumulator = crate::MessageAccumulator::new();
    events.into_iter().for_each(|event| accumulator.push(event));
    assert_eq!(
        accumulator
            .partial()
            .expect("what streamed")
            .message
            .content,
        unfinished
    );
}

/// A call whose arguments are no JSON object is refused with what the model sent, never run on an
/// empty object in its place.
#[test]
fn a_call_with_unreadable_arguments_is_refused_not_run_empty() {
    let mut frames = streamed_call(0, "c", "t", "{\"name\": ");
    frames.push((
        "interaction.completed",
        json!({"interaction": {"status": "requires_action"}}),
    ));
    let (events, _) = run_events(&frames);
    assert!(
        events.iter().any(|event| matches!(event,
            StreamEvent::ToolCallRefused { id, unparsed, .. }
                if id == "c" && unparsed.text.as_deref() == Some("{\"name\": "))),
        "{events:?}"
    );
}

/// A call whose start step states no arguments and that streams none is in a shape the protocol
/// does not define, and is refused for it, never run on `{}`. One whose start step states `{}` and
/// that streams nothing is a call with no arguments, and runs.
#[test]
fn a_call_with_no_arguments_anywhere_is_refused() {
    let called = |step: serde_json::Value| {
        let (events, outcome) = run_events(&[
            ("step.start", json!({"index": 0, "step": step})),
            ("step.stop", json!({"index": 0})),
            (
                "interaction.completed",
                json!({"interaction": {"status": "requires_action"}}),
            ),
        ]);
        outcome.expect("a whole reply");
        completion_of(events).message.content
    };
    for stated in [
        json!({"id": "c", "type": "function_call", "name": "t"}),
        json!({"id": "c", "type": "function_call", "name": "t", "arguments": null}),
    ] {
        assert_eq!(
            called(stated.clone()),
            [ContentBlock::ToolUse {
                id: "c".to_string(),
                name: "t".to_string(),
                input: json!({}),
                unparsed: Some(UnparsedArguments {
                    text: None,
                    error: "the call carried no arguments".to_string(),
                }),
                provider_fields: None,
            }],
            "{stated}"
        );
    }
    assert_eq!(
        called(json!({"id": "c", "type": "function_call", "name": "t", "arguments": {}})),
        [call("c", "t", json!({}))]
    );
}

/// An event Meka reads nothing from is the interaction's own: its record keeps it under the event's
/// type, beside the fields the interaction states, and what restates the request is left out of
/// those.
#[test]
fn an_event_meka_reads_nothing_from_is_kept_with_the_interaction_s_fields() {
    let mut state = SseState {
        restated: vec![
            "model".to_string(),
            "service_tier".to_string(),
            "tools".to_string(),
        ],
        ..SseState::default()
    };
    let mut events = Vec::new();
    for (name, data) in [
        (
            "interaction.created",
            json!({"interaction": {"object": "interaction", "tools": [], "service_tier": "flex"}}),
        ),
        ("interaction.heartbeat", json!({"beat": 1})),
        ("interaction.heartbeat", json!({"beat": 2})),
    ] {
        events.extend(process_event(name, &data, &mut state).expect("no failure"));
    }
    let Some(StreamEvent::ResponseFields(fields)) = events.last() else {
        panic!("{events:?}");
    };
    assert_eq!(
        serde_json::Value::Object(fields.clone()),
        json!({
            "object": "interaction",
            "service_tier": "flex",
            "interaction.heartbeat": [{"beat": 1}, {"beat": 2}],
        })
    );
    // The terminal event's interaction is the whole of its fields, and the events stay beside
    // them.
    let ended = process_event(
        "interaction.completed",
        &json!({"interaction": {"status": "completed", "created": "2026-12-20T11:11:25Z"}}),
        &mut state,
    )
    .expect("no failure");
    let Some(StreamEvent::ResponseFields(fields)) = ended
        .iter()
        .find(|event| matches!(event, StreamEvent::ResponseFields(_)))
    else {
        panic!("{ended:?}");
    };
    assert_eq!(
        serde_json::Value::Object(fields.clone()),
        json!({
            "created": "2026-12-20T11:11:25Z",
            "interaction.heartbeat": [{"beat": 1}, {"beat": 2}],
        })
    );
}

/// A frame is named by its payload's `event_type`, and by the SSE `event:` line when the payload
/// names none: a gateway may relay either alone, and where the two disagree the payload is the
/// frame's own word.
#[tokio::test]
async fn a_frame_is_named_by_its_payload_or_its_event_line() {
    assert_eq!(
        frame_name(&json!({"event_type": "step.delta"}), ""),
        "step.delta"
    );
    assert_eq!(frame_name(&json!({}), "step.stop"), "step.stop");
    assert_eq!(
        frame_name(&json!({"event_type": "step.delta"}), "step.stop"),
        "step.delta"
    );
    let frames = [
        (
            "step.start",
            json!({"index": 0, "step": {"type": "model_output"}}),
        ),
        (
            "step.delta",
            json!({"index": 0, "delta": {"type": "text", "text": "PONG"}}),
        ),
        (
            "interaction.completed",
            json!({"interaction": {"status": "completed"}}),
        ),
    ];
    // Bare `data:` frames that name themselves, then frames only their `event:` lines name.
    let by_payload: String = sse_body(&frames)
        .lines()
        .filter(|line| !line.starts_with("event:"))
        .map(|line| format!("{line}\n"))
        .collect();
    let by_event_line: String = frames
        .iter()
        .map(|(name, data)| format!("event: {name}\ndata: {data}\n\n"))
        .collect();
    // Frames whose `event:` line names another event than their payload does.
    let under_another_line: String = sse_body(&frames)
        .lines()
        .map(|line| {
            if line.starts_with("event:") {
                "event: interaction.status_update\n".to_string()
            } else {
                format!("{line}\n")
            }
        })
        .collect();
    assert!(!by_payload.contains("event:") && !by_event_line.contains("event_type"));
    assert_eq!(
        under_another_line
            .matches("event: interaction.status_update\n")
            .count(),
        3
    );
    for body in [by_payload, by_event_line, under_another_line] {
        let (events, outcome) = decode_sse(&body).await;
        outcome.expect("a whole reply");
        assert_eq!(completion_of(events).message.content, [text("PONG")]);
    }
}
