//! OpenAI Responses API encoder + SSE decoder.
//!
//! The protocol, not a backend: both [`super::responses`] (API key, any endpoint serving
//! `/v1/responses`) and [`super::subscription`] (ChatGPT's `/backend-api/codex/responses`) drive
//! this. It is the OpenAI counterpart of [`crate::provider::anthropic`]'s `shared`, and the reason
//! Chat Completions is a separate module rather than a flag: the two are different wire formats,
//! not two dialects of one.
//!
//! Nothing here may assume which endpoint is on the other end. `store: false` is set
//! unconditionally because Meka replays the whole conversation every turn and never uses
//! server-side state, which also happens to be all the stateless implementations (Ollama, vLLM)
//! support. Anything that *is* endpoint-specific (the encrypted-reasoning `include`, auth
//! headers, the URL) belongs to the backend, not here.
//!
//! The on-the-wire request shape is documented at
//! <https://platform.openai.com/docs/guides/function-calling?api-mode=responses>. Verified against
//! the first-party Codex client:
//! - request shape: `codex-rs/codex-api/src/common.rs`
//! - input items:   `codex-rs/protocol/src/models.rs`
//! - SSE events:    `codex-rs/codex-api/src/sse/responses.rs`

use meka_base::{
    conversation::{ContentBlock, Message, OpaqueReasoning, ResultPart, Role, ToolResultContent},
    error::Result,
    stats::TokenUsage,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::provider::{
    CompletionRequest, DeferredToolDelivery, LOAD_TOOL_NAME, SEARCH_TOOL_NAME, Stop, StopReason,
    StreamEvent, ToolDefinition, search_tool_parameters,
    sse::{End, Step},
};

/// Build the JSON body POSTed to `/responses`. Translates the Meka internal `Message` /
/// `ContentBlock` shape into Responses API `input` items (`message`, `function_call`,
/// `function_call_output`).
///
/// The request body for one completion, for a backend that may declare its deferred tools.
///
/// The result carries only what every Responses implementation understands, and replays sealed
/// reasoning sealed at `replays_reasoning_from` alone: reasoning from another endpoint is a blob
/// this one cannot open. A backend that knows more about its own endpoint adds OpenAI's own fields
/// afterwards; see [`include_encrypted_reasoning`].
///
/// Under [`DeferredToolDelivery::Searched`] the endpoint's own `tool_search` is declared with
/// client execution in place of Meka's two discovery tools, `deferred_tools` ride with
/// `defer_loading`, a recorded `tool_search` call replays as the endpoint's `tool_search_call`
/// item, and its result as a `tool_search_output` carrying the definitions the result referenced,
/// since only that item registers a definition on this wire. Under the other deliveries nothing
/// changes but the deferred entries, which the agent hands over empty when the wire appends.
#[allow(
    clippy::too_many_arguments,
    reason = "one argument per request field, as the wrapper has"
)]
pub(super) fn build_request_body_for(
    delivery: DeferredToolDelivery,
    deferred_tools: &[ToolDefinition],
    model: &str,
    system_prompt: &str,
    messages: &[Message],
    tools: &[ToolDefinition],
    reasoning_effort: Option<&str>,
    max_output_tokens: Option<u64>,
    stream: bool,
    replays_reasoning_from: Option<&str>,
) -> serde_json::Value {
    let searched = searched_call_ids(delivery, messages);
    let mut input = Vec::with_capacity(messages.len());

    for message in messages {
        match message.role {
            Role::User => {
                encode_user_message(message, &mut input, &searched, tools, deferred_tools)
            }
            Role::Assistant => {
                encode_assistant_message(message, &mut input, &searched, replays_reasoning_from)
            }
        }
    }

    let mut body = serde_json::Map::from_iter([
        ("model".into(), serde_json::json!(model)),
        ("input".into(), serde_json::json!(input)),
        ("tool_choice".into(), serde_json::json!("auto")),
        ("store".into(), serde_json::json!(false)),
        ("stream".into(), serde_json::json!(stream)),
    ]);

    if !system_prompt.is_empty() {
        body.insert(
            "instructions".into(),
            serde_json::Value::String(system_prompt.to_string()),
        );
    }

    let declared = encode_tools(tools, deferred_tools, delivery, !searched.is_empty());
    if !declared.is_empty() {
        body.insert("tools".into(), serde_json::Value::Array(declared));
    }

    if let Some(effort) = reasoning_effort {
        body.insert("reasoning".into(), serde_json::json!({"effort": effort}));
    }

    if let Some(max_output) = max_output_tokens {
        body.insert("max_output_tokens".into(), serde_json::json!(max_output));
    }

    serde_json::Value::Object(body)
}

/// Ask the server to round-trip its reasoning as `reasoning.encrypted_content`.
///
/// Not in [`build_request_body_for`] because it is OpenAI's field rather than the protocol's:
/// `chatgpt-subscription` always sends it, as the first-party Codex client does, and
/// `openai-responses` sends it unless the profile's `encrypted_reasoning` is off. A model reasons
/// whether or not the request carries a `reasoning` object, so this asks regardless of one.
pub(super) fn include_encrypted_reasoning(body: &mut serde_json::Value) {
    body["include"] = serde_json::json!(["reasoning.encrypted_content"]);
}

/// Ask the server for a reasoning summary, the only part of its reasoning it will show a person.
///
/// Without this the model still reasons, but `summary` comes back empty and there is nothing for
/// the screen to render, so a long think looks like a hang. Codex asks for `auto` by default
/// (`ReasoningSummary::Auto`, and its `supports_reasoning_summary_parameter` defaults to true), so
/// this is what the first-party client's own users see.
///
/// Establishes the `reasoning` object when the profile configured no effort, as Codex does: it
/// sends `reasoning` on every request and omits only the fields it has no value for.
///
/// Not in [`build_request_body_for`] for the reason [`include_encrypted_reasoning`] is not:
/// `summary` is an OpenAI parameter, which `chatgpt-subscription` always sends and
/// `openai-responses` sends unless the profile's `reasoning_summary` is off.
///
/// Takes the body [`build_request_body_for`] returns, where `reasoning` is either an object or
/// absent; an absent one is created here, which is how the no-effort case gets its `reasoning`
/// block.
pub(super) fn request_reasoning_summary(body: &mut serde_json::Value) {
    if let Some(fields) = body.as_object_mut()
        && let Some(reasoning) = fields
            .entry("reasoning")
            .or_insert_with(|| serde_json::json!({}))
            .as_object_mut()
    {
        reasoning.insert("summary".into(), serde_json::json!("auto"));
    }
}

/// Build the `output` field of a `function_call_output` item from a slice of `ToolResultContent`.
/// The Responses API accepts either a plain string or an array of `input_text` / `input_image` /
/// `input_file` content items (per OpenAI's docs: "For functions that return images or files, you
/// can pass an array of image or file objects instead of a string."). The array form is emitted
/// when at least one image is present, to preserve it; otherwise the simpler string.
///
/// Sent unconditionally: a non-vision model returns a clear API error, which beats guessing at
/// model capabilities client-side. The Claude path also sends images without a model gate.
fn build_tool_result_output(content: &[ToolResultContent]) -> serde_json::Value {
    let has_image = content
        .iter()
        .any(|block| matches!(block, ToolResultContent::Image { .. }));

    if !has_image {
        return serde_json::Value::String(ContentBlock::tool_result_text_content(content));
    }

    let parts: Vec<serde_json::Value> = content
        .iter()
        .map(|block| match block.wire_part() {
            ResultPart::Text(text) => serde_json::json!({
                "type": "input_text",
                "text": text,
            }),
            ResultPart::Image(source) => input_image_part(source),
            ResultPart::ToolReference(tool_name) => serde_json::json!({
                "type": "input_text",
                "text": tool_name,
            }),
        })
        .collect();
    serde_json::Value::Array(parts)
}

/// Build a Responses API `input_image` content part from an image source. Shared by the tool-result
/// and user-message encoders.
fn input_image_part(source: &meka_base::image::ImageSource) -> serde_json::Value {
    match super::data_url(source) {
        Some(url) => serde_json::json!({
            "type": "input_image",
            "image_url": url,
            "detail": "auto",
        }),
        None => serde_json::json!({
            "type": "input_text",
            "text": meka_base::image::UNRESOLVED_IMAGE_PLACEHOLDER,
        }),
    }
}

/// The ids of the `tool_search` calls a conversation recorded, which replay as the endpoint's own
/// search item under [`DeferredToolDelivery::Searched`]; empty under every other delivery, where
/// the same name is Meka's function tool.
fn searched_call_ids(
    delivery: DeferredToolDelivery,
    messages: &[Message],
) -> std::collections::HashSet<String> {
    if delivery != DeferredToolDelivery::Searched {
        return std::collections::HashSet::new();
    }
    messages
        .iter()
        .filter(|message| message.role == Role::Assistant)
        .flat_map(|message| message.content.iter())
        .filter_map(|block| match block {
            ContentBlock::ToolUse { id, name, .. } if name == SEARCH_TOOL_NAME => Some(id.clone()),
            _ => None,
        })
        .collect()
}

/// One function entry of the `tools` array; `deferred` marks it `defer_loading`, which withholds
/// the schema until a `tool_search_output` carries it.
fn function_declaration(tool: &ToolDefinition, deferred: bool) -> serde_json::Value {
    let mut declaration = serde_json::Map::from_iter([
        ("type".into(), serde_json::json!("function")),
        ("name".into(), serde_json::json!(tool.name)),
        ("description".into(), serde_json::json!(tool.description)),
        ("strict".into(), serde_json::json!(false)),
        ("parameters".into(), serde_json::json!(tool.parameters)),
    ]);
    if deferred {
        declaration.insert("defer_loading".into(), serde_json::Value::Bool(true));
    }
    serde_json::Value::Object(declaration)
}

/// The endpoint's own search item, declared with client execution so Meka answers it. One door
/// for finding by keyword and loading by name, because only its output registers a definition on
/// this wire.
fn tool_search_declaration() -> serde_json::Value {
    serde_json::json!({
        "type": "tool_search",
        "execution": "client",
        "description": "Find deferred tools by keyword, or load them by exact name from the \
                        catalog. Every tool returned becomes callable.",
        "parameters": search_tool_parameters(DeferredToolDelivery::Searched),
    })
}

fn encode_user_message(
    message: &Message,
    input: &mut Vec<serde_json::Value>,
    searched: &std::collections::HashSet<String>,
    tools: &[ToolDefinition],
    deferred_tools: &[ToolDefinition],
) {
    let mut text_parts: Vec<std::borrow::Cow<'_, str>> = Vec::new();
    let mut image_parts: Vec<serde_json::Value> = Vec::new();

    for block in &message.content {
        match block {
            // The context block, a nudge, a note and what arrived for the model are text on this
            // wire too, in the order the message holds them.
            ContentBlock::Text { .. }
            | ContentBlock::TurnContext { .. }
            | ContentBlock::Nudge { .. }
            | ContentBlock::HarnessNote { .. }
            | ContentBlock::Summary { .. }
            | ContentBlock::Inbox { .. }
            | ContentBlock::Scheduled { .. }
            | ContentBlock::BackgroundReport { .. }
            | ContentBlock::Invocation { .. }
            | ContentBlock::Resource { .. } => text_parts.extend(block.model_text()),
            // Responses takes `input_image` content parts on the user message. No model gate;
            // non-vision models return a clear error.
            ContentBlock::Image { source } => image_parts.push(input_image_part(source)),
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                ..
            } => {
                if searched.contains(tool_use_id) {
                    // The definitions the result referenced, looked up in what this request
                    // declares; a name no longer registered (a server withdrew it) is left out.
                    let definitions: Vec<serde_json::Value> = content
                        .iter()
                        .filter_map(|item| match item {
                            ToolResultContent::ToolReference { tool_name } => tools
                                .iter()
                                .chain(deferred_tools)
                                .find(|tool| &tool.name == tool_name)
                                .map(|tool| function_declaration(tool, false)),
                            _ => None,
                        })
                        .collect();
                    input.push(serde_json::json!({
                        "type": "tool_search_output",
                        "call_id": tool_use_id,
                        "execution": "client",
                        "status": "completed",
                        "tools": definitions,
                    }));
                    // The output item carries definitions and nothing else, so what the search
                    // said in words, a match list or why nothing was loaded, follows as the
                    // message's text.
                    text_parts.extend(content.iter().filter_map(|item| match item.wire_part() {
                        ResultPart::Text(text) => Some(text),
                        ResultPart::Image(_) | ResultPart::ToolReference(_) => None,
                    }));
                } else {
                    input.push(serde_json::json!({
                        "type": "function_call_output",
                        "call_id": tool_use_id,
                        "output": build_tool_result_output(content),
                    }));
                }
            }
            // ToolUse / Thinking on a user message would be malformed; ignore defensively to match
            // the Chat Completions encoder's behavior.
            ContentBlock::Thinking { .. }
            | ContentBlock::RedactedThinking { .. }
            | ContentBlock::ToolUse { .. }
            | ContentBlock::Refusal { .. }
            | ContentBlock::Unrecognized { .. } => {}
        }
    }

    // One part per block, in order: the context block ahead of the words, as the other wires send
    // them, rather than the two joined into one part.
    let mut content_parts: Vec<serde_json::Value> = text_parts
        .iter()
        .map(|text| serde_json::json!({"type": "input_text", "text": text}))
        .collect();
    content_parts.extend(image_parts);
    if !content_parts.is_empty() {
        input.push(serde_json::json!({
            "type": "message",
            "role": "user",
            "content": content_parts,
        }));
    }
}

/// Send `part`, a text or refusal part of an assistant message, in the `message` item it came in:
/// the one the block before it went into when both name the same item, else a new one with the
/// `phase` its item carried.
fn message_part(
    input: &mut Vec<serde_json::Value>,
    open_message: &mut Option<(String, usize)>,
    part: serde_json::Value,
    provider_fields: Option<&meka_base::conversation::ProviderFields>,
) {
    let id = provider_fields
        .and_then(|fields| fields.get("id"))
        .and_then(serde_json::Value::as_str);
    if let (Some(id), Some((open_id, at))) = (id, open_message.as_ref())
        && id == open_id
        && let Some(content) = input
            .get_mut(*at)
            .and_then(|item| item.get_mut("content"))
            .and_then(serde_json::Value::as_array_mut)
    {
        content.push(part);
        return;
    }
    let mut item = serde_json::json!({
        "type": "message",
        "role": "assistant",
        "content": [part],
    });
    if let Some(phase) = provider_fields
        .and_then(|fields| fields.get("phase"))
        .filter(|phase| phase.is_string())
        && let Some(object) = item.as_object_mut()
    {
        object.insert("phase".to_string(), phase.clone());
    }
    input.push(item);
    *open_message = id.map(|id| (id.to_string(), input.len().saturating_sub(1)));
}

/// Encode one assistant turn as `input` items, in the order its blocks arrived.
///
/// Order is load-bearing here in a way it is not for the user encoder. A `reasoning` item must be
/// followed by the output that reasoning produced, or the API rejects the whole request: `Item
/// '<id>' of type 'reasoning' was provided without its required following item`. Emitting all the
/// text first and then all the calls breaks that pairing as soon as a turn thinks twice.
fn encode_assistant_message(
    message: &Message,
    input: &mut Vec<serde_json::Value>,
    searched: &std::collections::HashSet<String>,
    replays_reasoning_from: Option<&str>,
) {
    // The `message` item the last block went into, by its id, which the blocks of its other parts
    // join.
    let mut open_message: Option<(String, usize)> = None;
    for (index, block) in message.content.iter().enumerate() {
        if !matches!(
            block,
            ContentBlock::Text { .. } | ContentBlock::Refusal { .. }
        ) {
            open_message = None;
        }
        match block {
            // A `message` item per item the server returned, its parts in it as they came, each
            // item with its `phase`, which the spec asks to be sent back on every assistant
            // message.
            ContentBlock::Text {
                text,
                provider_fields,
            } => {
                if text.is_empty() {
                    continue;
                }
                // The fields the spec defines on an `output_text` part go back as the part held
                // them.
                let mut part = serde_json::Map::from_iter([
                    ("type".to_string(), serde_json::json!("output_text")),
                    ("text".to_string(), serde_json::json!(text)),
                ]);
                if let Some(held) = provider_fields
                    .as_ref()
                    .and_then(|fields| fields.get("content"))
                    .and_then(|parts| parts.get(0))
                    .and_then(serde_json::Value::as_object)
                {
                    for key in ["annotations", "logprobs"] {
                        if let Some(value) = held.get(key) {
                            part.insert(key.to_string(), value.clone());
                        }
                    }
                }
                message_part(
                    input,
                    &mut open_message,
                    serde_json::Value::Object(part),
                    provider_fields.as_ref(),
                );
            }
            ContentBlock::Refusal {
                text,
                provider_fields,
            } => message_part(
                input,
                &mut open_message,
                serde_json::json!({"type": "refusal", "refusal": text}),
                provider_fields.as_ref(),
            ),
            // Reasoning goes back as a `reasoning` item, whichever endpoint returned it: its
            // summary and reasoning parts as returned, and its `encrypted_content` with the id it
            // names only to the host that sealed it. With `store: false` an id names nothing the
            // endpoint kept but the sealed copy beside it. One with no output after it is left
            // out; see `an_emitted_item_follows`.
            ContentBlock::Thinking { parts, opaque, .. }
                if an_emitted_item_follows(&message.content, index) =>
            {
                let sealed = match opaque {
                    Some(OpaqueReasoning::Sealed {
                        encrypted_content,
                        id,
                        origin: Some(origin),
                    }) if replays_reasoning_from == Some(origin.as_str()) => {
                        Some((id.as_deref(), encrypted_content.as_str()))
                    }
                    _ => None,
                };
                if sealed.is_some() || parts.iter().any(|part| !part.text.is_empty()) {
                    input.push(reasoning_input_item(parts, sealed));
                }
            }
            ContentBlock::ToolUse {
                id,
                name,
                input: arguments,
                unparsed,
                ..
            } => {
                if searched.contains(id) {
                    input.push(serde_json::json!({
                        "type": "tool_search_call",
                        "call_id": id,
                        "arguments": arguments,
                        "execution": "client",
                        "status": "completed",
                    }));
                } else {
                    input.push(serde_json::json!({
                        "type": "function_call",
                        "name": name,
                        "call_id": id,
                        "arguments": meka_base::conversation::call_arguments_text(
                            arguments,
                            unparsed.as_ref(),
                        ),
                    }));
                }
            }
            // Reasoning with no output after it, and what Meka could not read, are never sent; the
            // rest belongs to a user message.
            ContentBlock::Thinking { .. }
            | ContentBlock::RedactedThinking { .. }
            | ContentBlock::Unrecognized { .. }
            | ContentBlock::TurnContext { .. }
            | ContentBlock::Nudge { .. }
            | ContentBlock::HarnessNote { .. }
            | ContentBlock::Summary { .. }
            | ContentBlock::Inbox { .. }
            | ContentBlock::Scheduled { .. }
            | ContentBlock::BackgroundReport { .. }
            | ContentBlock::Invocation { .. }
            | ContentBlock::Resource { .. }
            | ContentBlock::Image { .. }
            | ContentBlock::ToolResult { .. } => {}
        }
    }
}

/// Whether anything this encoder will actually emit follows `index` in the same turn.
///
/// OpenAI rejects a request whose reasoning item has nothing it led to after it, and that shape is
/// nobody's choice: [`Message::without_tool_use`] drops a cut reply's calls but keeps its thinking,
/// the thinking-only nudge follows a reply that is only reasoning, and a reply can stop
/// mid-reasoning. Leaving such an item out keeps the session going, and the record keeps it; an
/// endpoint that returns reasoning after its output does not get that reasoning back.
///
/// Only output counts, so a run of reasoning items is carried by whatever follows the run rather
/// than by each other, which is the order the server produced them in, and so the order they may
/// be replayed in. What this refuses is a turn that ends in reasoning with no output at all.
fn an_emitted_item_follows(content: &[ContentBlock], index: usize) -> bool {
    content.iter().skip(index + 1).any(|block| match block {
        ContentBlock::Text { text, .. } => !text.is_empty(),
        ContentBlock::ToolUse { .. } | ContentBlock::Refusal { .. } => true,
        _ => false,
    })
}

/// A `reasoning` item, shaped as the server sent it so it can be replayed verbatim: each summary
/// part as a `summary_text` entry and each part of reasoning as a `reasoning_text` one, in the
/// order they came, with the id and `encrypted_content` of the endpoint's seal when it goes back
/// to the endpoint that sealed it.
fn reasoning_input_item(
    parts: &[meka_base::conversation::ReasoningPart],
    sealed: Option<(Option<&str>, &str)>,
) -> serde_json::Value {
    use meka_base::conversation::ReasoningKind;
    let entries = |kind: ReasoningKind, entry_type: &str| -> Vec<serde_json::Value> {
        parts
            .iter()
            .filter(|part| part.kind == kind)
            .map(|part| serde_json::json!({ "type": entry_type, "text": part.text }))
            .collect()
    };
    let summary = entries(ReasoningKind::Summary, "summary_text");
    let content = entries(ReasoningKind::Reasoning, "reasoning_text");
    let mut item = serde_json::Map::from_iter([
        ("type".into(), serde_json::json!("reasoning")),
        ("summary".into(), serde_json::json!(summary)),
    ]);
    if !content.is_empty() {
        item.insert("content".into(), serde_json::json!(content));
    }
    if let Some((id, encrypted_content)) = sealed {
        item.insert(
            "encrypted_content".into(),
            serde_json::json!(encrypted_content),
        );
        if let Some(id) = id {
            item.insert("id".into(), serde_json::Value::String(id.to_string()));
        }
    }
    serde_json::Value::Object(item)
}

fn encode_tools(
    tools: &[ToolDefinition],
    deferred_tools: &[ToolDefinition],
    delivery: DeferredToolDelivery,
    replays_a_search: bool,
) -> Vec<serde_json::Value> {
    let searched = delivery == DeferredToolDelivery::Searched;
    let mut declared = Vec::with_capacity(tools.len() + deferred_tools.len() + 1);
    // The endpoint's search item rides while there is something for it to find, or while the
    // history replays a search it answered; with neither it is a tool the model can only call
    // for nothing, as Meka's own discovery tools would be.
    if searched && (!deferred_tools.is_empty() || replays_a_search) {
        declared.push(tool_search_declaration());
    }
    declared.extend(
        tools
            .iter()
            // The endpoint's search item does both jobs here; Meka's two function tools would
            // be a second door whose results register nothing.
            .filter(|tool| {
                !(searched && (tool.name == LOAD_TOOL_NAME || tool.name == SEARCH_TOOL_NAME))
            })
            .map(|tool| function_declaration(tool, false)),
    );
    declared.extend(
        deferred_tools
            .iter()
            .map(|tool| function_declaration(tool, true)),
    );
    declared
}

/// What [`process_event`] carries between frames: the output items in progress, by the index the
/// spec addresses each by, and what the response has said of itself.
#[derive(Default)]
pub(super) struct SseState {
    /// The output items open now, by `output_index`: every item and content event names its item
    /// by it, and items may stream at once.
    items: std::collections::BTreeMap<u64, OpenItem>,
    /// Whether the stream opened or finished any output item, which makes what it sent the reply
    /// rather than the terminal response's output; see [`Self::finish_from_output`].
    sent_an_item: bool,
    /// The `output_index` of the item opened last, after which an event that names no item is
    /// kept.
    latest: u64,
    /// The place the events returned so far are of; see [`StreamEvent::Place`].
    place: u64,
    /// Whether this response emitted any `function_call` output item. The Responses API reports
    /// `status: "completed"` even for tool-call turns, so the stop reason has to be inferred from
    /// the presence of function calls rather than the status (mirrors the Chat Completions
    /// `finish_reason: "tool_calls"` mapping).
    emitted_tool_call: bool,
    /// Once `response.completed` (or `response.failed` / `response.incomplete`) has been
    /// processed, the driver should stop pulling new events.
    pub(super) finished: bool,
    /// The origin of the endpoint answering, which every sealed reasoning block records.
    pub(super) origin: Option<String>,
    /// The fields Meka's request set, which the response object restates and which are not the
    /// response's own to record.
    pub(super) restated: Vec<String>,
    /// What a failed response states of itself, its usage and fields, told ahead of its failure so
    /// the partial reply keeps them.
    told_before_failing: Vec<StreamEvent>,
    /// What a failed response's output finished of the items still open, handed over after its
    /// failure with the items it leaves open.
    finished_by_failure: Vec<StreamEvent>,
    /// The name each item the stream sent gave itself, once per item. A name given to more than
    /// one item finds none of them in the terminal output; see [`Self::finish_from_output`].
    named: Vec<ItemIdentity>,
    /// The response's own fields as last stated, which [`Self::response_events`] are told with.
    fields: Option<meka_base::conversation::ProviderFields>,
    /// Events of the response itself that Meka reads nothing from, ChatGPT's `response.metadata`
    /// among them, each as it came under its type, several of one type as a list. They are the
    /// response's, not its output's, so the reply's record keeps them beside its fields rather
    /// than in its content.
    response_events: meka_base::conversation::ProviderFields,
}

/// The fields of the response object that are the response's own: all but its output, which the
/// reply holds, its model and how it ended, which the reply's record holds, and what restates the
/// request. `service_tier` is the response's even when the request set it: the spec defines it
/// there as the tier actually used, which may differ from the one asked for.
fn response_fields(
    response: &serde_json::Value,
    restated: &[String],
) -> Option<meka_base::conversation::ProviderFields> {
    let response = response.as_object()?;
    let fields: meka_base::conversation::ProviderFields = response
        .iter()
        .filter(|(key, _)| {
            !["output", "model", "status", "incomplete_details"].contains(&key.as_str())
                && (*key == "service_tier" || !restated.contains(key))
        })
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    (!fields.is_empty()).then_some(fields)
}

/// An output item's fields beyond `held`, the ones its blocks hold, with each list of parts under
/// a key of `parts` kept as the parts' own remainders, in place: each part's fields beyond those
/// listed beside the key. A part left with nothing is an empty object, so the places hold; a list
/// whose parts all are is left out, since its blocks restate it. An empty list stays, since no
/// block tells it from a list never stated, and so does a value under the key that is no list.
fn item_fields(
    item: &serde_json::Value,
    held: &[&str],
    parts: &[(&str, &[&str])],
) -> Option<meka_base::conversation::ProviderFields> {
    let item = item.as_object()?;
    let mut fields = crate::provider::fields_beyond(item, held).unwrap_or_default();
    for (key, part_held) in parts {
        let Some(list) = item.get(*key).and_then(serde_json::Value::as_array) else {
            continue;
        };
        fields.remove(*key);
        let remainders: Vec<serde_json::Value> = list
            .iter()
            .map(|part| {
                serde_json::Value::Object(
                    part.as_object()
                        .and_then(|part| crate::provider::fields_beyond(part, part_held))
                        .unwrap_or_default(),
                )
            })
            .collect();
        if remainders.is_empty()
            || remainders
                .iter()
                .any(|part| part.as_object().is_some_and(|part| !part.is_empty()))
        {
            fields.insert((*key).to_string(), serde_json::Value::Array(remainders));
        }
    }
    (!fields.is_empty()).then_some(fields)
}

/// An output item between its `output_item.added` and its `output_item.done`.
#[derive(Default)]
struct OpenItem {
    kind: ItemKind,
    /// What the item that opened it named it; see [`item_identity`].
    identity: Option<ItemIdentity>,
    parts: Parts,
    /// Events addressed to the item in a shape the spec does not allow (a part event naming no
    /// part), kept whole after the item so it is not split.
    unread: Vec<serde_json::Value>,
}

/// What an open item is, with what its end needs.
#[derive(Default)]
enum ItemKind {
    /// A function call or the endpoint's search call: its id and name as the item that opened it
    /// named them, `None` when it did not, which leaves the call to the item that finishes it, and
    /// its arguments as they streamed.
    Call {
        opened: Option<(String, String)>,
        arguments: String,
    },
    /// A reasoning item, and whether it streamed anything readable.
    Reasoning { showed: bool },
    /// A message.
    Message,
    /// An item of a type Meka reads nothing from until it is done.
    #[default]
    Other,
}

/// One of a reasoning item's lists of parts: the key it is listed under, and the index the spec
/// numbers its parts with.
type ReasoningList = (&'static str, fn(u64) -> PartIndex);

/// A part of an item, by the index the spec numbers it with: a message's content and a reasoning
/// item's raw text by `content_index`, a reasoning summary by `summary_index`.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum PartIndex {
    Content(u64),
    Summary(u64),
}

impl PartIndex {
    /// The event that begins this part of a reasoning item, with its kind and number.
    fn opening(self) -> StreamEvent {
        let (kind, number) = match self {
            Self::Summary(number) => (meka_base::conversation::ReasoningKind::Summary, number),
            Self::Content(number) => (meka_base::conversation::ReasoningKind::Reasoning, number),
        };
        StreamEvent::ThinkingPart {
            kind,
            number: Some(number),
        }
    }

    /// Whether `self` and `other` are numbered by the same index.
    fn same_kind(self, other: Self) -> bool {
        matches!(
            (self, other),
            (Self::Content(_), Self::Content(_)) | (Self::Summary(_), Self::Summary(_))
        )
    }
}

/// An item's parts in progress, handed over one part at a time and each kind in its indexes'
/// order, as the reference client folds them by index: the words of a part go on the part in
/// progress, so what a part streams while another part streams, or while a lower part of its kind
/// is open, waits, and follows when that part ends.
#[derive(Default)]
struct Parts {
    /// The parts begun and not ended.
    open: std::collections::BTreeSet<PartIndex>,
    /// The parts that have begun, so a reasoning part opens once.
    begun: std::collections::BTreeSet<PartIndex>,
    /// The parts that have ended, whose words are whole.
    ended: std::collections::BTreeSet<PartIndex>,
    /// The parts that received words, by delta or whole at their end.
    worded: std::collections::BTreeSet<PartIndex>,
    /// The part streaming now: it has handed over events and not ended.
    streaming: Option<PartIndex>,
    /// What parts streamed while they waited.
    waiting: std::collections::BTreeMap<PartIndex, Vec<StreamEvent>>,
}

impl Parts {
    /// Whether `part` waits: another part is streaming, or a lower part of its kind is open.
    fn held_back(&self, part: PartIndex) -> bool {
        self.streaming.is_some_and(|streaming| streaming != part)
            || self.open.range(..part).any(|lower| lower.same_kind(part))
    }

    /// `events` of `part`, which is open from its first: returned to go out now, or kept until
    /// the lower parts of its kind end.
    fn stream(&mut self, part: PartIndex, events: Vec<StreamEvent>) -> Vec<StreamEvent> {
        self.open.insert(part);
        if self.held_back(part) || self.waiting.contains_key(&part) {
            self.waiting.entry(part).or_default().extend(events);
            return Vec::new();
        }
        if !events.is_empty() {
            self.streaming = Some(part);
        }
        events
    }

    /// End `part`, and return what waited on it, in order, as far as no open part holds it back.
    fn end(&mut self, part: PartIndex) -> Vec<StreamEvent> {
        self.open.remove(&part);
        self.ended.insert(part);
        if self.streaming == Some(part) {
            self.streaming = None;
        }
        let mut released = Vec::new();
        while let Some(next) = self
            .waiting
            .keys()
            .copied()
            .find(|waiting| !self.held_back(*waiting))
        {
            let events = self.waiting.remove(&next).unwrap_or_default();
            // A part still open streams on from what it held, ahead of the rest.
            if self.open.contains(&next) && !events.is_empty() {
                self.streaming = Some(next);
            }
            released.extend(events);
        }
        released
    }

    /// `events`, the words of message part `part`, after the mark that begins it when they are
    /// its first, so the part is a block of its own; see [`StreamEvent::ContentPart`].
    fn begin_content(&mut self, part: PartIndex, mut events: Vec<StreamEvent>) -> Vec<StreamEvent> {
        if let PartIndex::Content(number) = part
            && !events.is_empty()
            && self.begun.insert(part)
        {
            events.insert(0, StreamEvent::ContentPart(number));
        }
        events
    }

    /// Everything still waiting, in order, once the item ends.
    fn finish(&mut self) -> Vec<StreamEvent> {
        self.open.clear();
        self.streaming = None;
        std::mem::take(&mut self.waiting)
            .into_values()
            .flatten()
            .collect()
    }
}

/// The parts an item lists under `key`, as its done item states them.
fn parts_of<'a>(
    item: &'a serde_json::Value,
    key: &str,
) -> impl Iterator<Item = &'a serde_json::Value> {
    item.get(key)
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
}

/// The words a part states under `key`, when it states any.
fn text_of(part: &serde_json::Value, key: &str) -> Option<String> {
    part.get(key)
        .and_then(serde_json::Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

/// The id and name a call item names, which the spec has the item that opens a call and the one
/// that finishes it both carry. The endpoint's search item has no name of its own; it dispatches
/// as Meka's search tool, which answers both a query and a list of names.
fn call_identity(item: &serde_json::Value) -> Option<(String, String)> {
    let text = |key: &str| item.get(key).and_then(serde_json::Value::as_str);
    match item.get("type").and_then(serde_json::Value::as_str) {
        Some("tool_search_call") => Some((
            text("call_id").or_else(|| text("id"))?.to_string(),
            SEARCH_TOOL_NAME.to_string(),
        )),
        _ => Some((text("call_id")?.to_string(), text("name")?.to_string())),
    }
}

/// What an output item names itself, by which the terminal response's output is matched to an item
/// the stream left open: its place there need not be the `output_index` the stream gave it.
#[derive(Clone, PartialEq, Eq)]
enum ItemIdentity {
    /// An item that carries a `call_id`, a call, by it.
    Call(String),
    /// Any other item, by its `id`. Never compared with a call's `call_id`: an endpoint may give
    /// reasoning an `id` equal to the `call_id` of the call it led to, as OpenRouter's Gemini
    /// route does.
    Item(String),
}

/// What `item` names itself, when it names itself at all; see [`ItemIdentity`].
fn item_identity(item: &serde_json::Value) -> Option<ItemIdentity> {
    let text = |key: &str| {
        item.get(key)
            .and_then(serde_json::Value::as_str)
            .filter(|identity| !identity.is_empty())
            .map(str::to_string)
    };
    match item.get("call_id") {
        Some(_) => text("call_id").map(ItemIdentity::Call),
        None => text("id").map(ItemIdentity::Item),
    }
}

/// Which Responses frame this is: the payload's `type`, falling back to the SSE `event:` line.
///
/// The payload field is the spec's discriminator and is always present; the `event:` line is an
/// optional convenience only some servers set. ChatGPT and OpenAI send both, but an API-key
/// backend can point anywhere, and OpenRouter streams bare `data:` frames: read from the event
/// name alone, every one of its frames looks unhandled and a perfectly good turn dies with "stream
/// ended before a terminal response event". The fallback keeps working for any server that names
/// the event but omits `type`.
fn frame_name<'a>(data: &'a serde_json::Value, event_name: &'a str) -> &'a str {
    data.get("type")
        .and_then(|value| value.as_str())
        .unwrap_or(event_name)
}

impl SseState {
    /// Add `events` of the item at `index` to `out`, saying first which item they are of when the
    /// events before them were another's.
    fn at(&mut self, index: u64, events: Vec<StreamEvent>, out: &mut Vec<StreamEvent>) {
        if events.is_empty() {
            return;
        }
        if index != self.place {
            out.push(StreamEvent::Place(index));
            self.place = index;
        }
        out.extend(events);
    }

    /// Keep `frame`, an item event in a shape the spec does not allow, as it came: after the item
    /// it names, or, naming none, inside the item opened last while it is open so the item is not
    /// split, else after it.
    fn keep_unread(
        &mut self,
        index: Option<u64>,
        frame: &serde_json::Value,
        out: &mut Vec<StreamEvent>,
    ) {
        let index = match index {
            Some(index) => index,
            None => match self.items.get_mut(&self.latest) {
                Some(item) => {
                    item.unread.push(frame.clone());
                    return;
                }
                None => self.latest,
            },
        };
        self.at(index, vec![StreamEvent::Unrecognized(frame.clone())], out);
    }

    /// The response's fields to tell, `stated` by the response object when it states them, with
    /// the response's own events beside them.
    fn fields_with(
        &mut self,
        stated: Option<meka_base::conversation::ProviderFields>,
    ) -> Option<StreamEvent> {
        if let Some(stated) = stated {
            self.fields = Some(stated);
        }
        let mut fields = self.fields.clone().unwrap_or_default();
        fields.extend(self.response_events.clone());
        (!fields.is_empty()).then_some(StreamEvent::ResponseFields(fields))
    }

    /// Keep `frame`, an event of a type Meka reads nothing from, as it came: inside the item it
    /// names, unless that item is of a type Meka reads nothing from, whose done item restates
    /// what it streamed; after the item it names when that item is not open; and, naming none,
    /// as the response's own, which its record keeps under the event's type.
    fn keep_event(&mut self, frame: &serde_json::Value, out: &mut Vec<StreamEvent>) {
        let Some(index) = frame
            .get("output_index")
            .and_then(serde_json::Value::as_u64)
        else {
            let name = frame
                .get("type")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("event")
                .to_string();
            let kept = match self.response_events.remove(&name) {
                None => frame.clone(),
                Some(serde_json::Value::Array(mut frames)) => {
                    frames.push(frame.clone());
                    serde_json::Value::Array(frames)
                }
                Some(earlier) => serde_json::json!([earlier, frame]),
            };
            self.response_events.insert(name, kept);
            out.extend(self.fields_with(None));
            return;
        };
        match self.items.get_mut(&index) {
            Some(OpenItem {
                kind: ItemKind::Other,
                ..
            }) => {}
            Some(item) => item.unread.push(frame.clone()),
            None => self.keep_unread(Some(index), frame, out),
        }
    }

    /// Open the item `output_item.added` names. A repeated index closes the item open there
    /// first, as one that never finished, so each keeps what it streamed.
    fn open_item(&mut self, data: &serde_json::Value, out: &mut Vec<StreamEvent>) {
        let index = data.get("output_index").and_then(serde_json::Value::as_u64);
        // An `added` without its item says nothing, as the reference client reads it.
        let Some(item) = data.get("item") else {
            return;
        };
        let Some(index) = index else {
            self.keep_unread(None, data, out);
            return;
        };
        if let Some(earlier) = self.items.remove(&index) {
            self.close_unfinished(index, earlier, out);
        }
        self.sent_an_item = true;
        self.latest = index;
        let kind = match item.get("type").and_then(serde_json::Value::as_str) {
            Some("function_call" | "tool_search_call") => {
                let opened = call_identity(item);
                if let Some((id, name)) = opened.clone() {
                    self.emitted_tool_call = true;
                    self.at(index, vec![StreamEvent::ToolUseStart { id, name }], out);
                }
                ItemKind::Call {
                    opened,
                    arguments: String::new(),
                }
            }
            Some("reasoning") => ItemKind::Reasoning { showed: false },
            Some("message") => ItemKind::Message,
            _ => ItemKind::Other,
        };
        let identity = item_identity(item);
        self.named.extend(identity.clone());
        self.items.insert(index, OpenItem {
            kind,
            identity,
            ..OpenItem::default()
        });
    }

    /// Fold an event of an item in progress into it: a delta to the part its index names, a part
    /// beginning or ending. One for an item that is not open is kept as it came; one of a kind its
    /// item does not read is left to the item's done, as the reference client leaves it.
    fn item_event(
        &mut self,
        event_name: &str,
        data: &serde_json::Value,
        out: &mut Vec<StreamEvent>,
    ) {
        let index = data.get("output_index").and_then(serde_json::Value::as_u64);
        let Some(item) = index.and_then(|index| self.items.get_mut(&index)) else {
            self.keep_unread(index, data, out);
            return;
        };
        let index = index.unwrap_or_default();
        let number = |key: &str| data.get(key).and_then(serde_json::Value::as_u64);
        let delta = data
            .get("delta")
            .and_then(serde_json::Value::as_str)
            .filter(|delta| !delta.is_empty());
        let part = match event_name {
            "response.reasoning_summary_text.delta"
            | "response.reasoning_summary_part.added"
            | "response.reasoning_summary_part.done" => {
                number("summary_index").map(PartIndex::Summary)
            }
            "response.function_call_arguments.delta" | "response.custom_tool_call_input.delta" => {
                None
            }
            _ => number("content_index").map(PartIndex::Content),
        };
        // A part's words are whole once it ends; more for it is a shape the spec does not allow.
        if part.is_some_and(|part| item.parts.ended.contains(&part)) {
            item.unread.push(data.clone());
            return;
        }
        let events = match (&mut item.kind, event_name, part) {
            (
                ItemKind::Call { arguments, .. },
                "response.function_call_arguments.delta" | "response.custom_tool_call_input.delta",
                _,
            ) => {
                let Some(delta) = delta else {
                    return;
                };
                arguments.push_str(delta);
                vec![StreamEvent::ToolArgumentsDelta(delta.to_string())]
            }
            // A part event naming no part has no place in its item.
            (ItemKind::Message | ItemKind::Reasoning { .. }, _, None)
                if !event_name.starts_with("response.function_call")
                    && !event_name.starts_with("response.custom_tool_call") =>
            {
                item.unread.push(data.clone());
                return;
            }
            // A part ends whole: one that streamed no words states them in its done, as the
            // reference client takes the part.
            (ItemKind::Message, "response.content_part.done", Some(part)) => {
                let stated = data.get("part");
                let whole: Vec<StreamEvent> = if item.parts.worded.contains(&part) {
                    Vec::new()
                } else {
                    match stated
                        .and_then(|stated| stated.get("type"))
                        .and_then(serde_json::Value::as_str)
                    {
                        Some("output_text") => stated
                            .and_then(|stated| text_of(stated, "text"))
                            .map(StreamEvent::TextDelta),
                        Some("refusal") => stated
                            .and_then(|stated| text_of(stated, "refusal"))
                            .map(StreamEvent::RefusalDelta),
                        _ => None,
                    }
                    .into_iter()
                    .collect()
                };
                if !whole.is_empty() {
                    item.parts.worded.insert(part);
                }
                let whole = item.parts.begin_content(part, whole);
                let mut events = item.parts.stream(part, whole);
                events.extend(item.parts.end(part));
                events
            }
            (
                ItemKind::Reasoning { showed },
                "response.content_part.done" | "response.reasoning_summary_part.done",
                Some(part),
            ) => {
                let mut whole = Vec::new();
                if !item.parts.worded.contains(&part)
                    && let Some(text) = data.get("part").and_then(|stated| text_of(stated, "text"))
                {
                    if item.parts.begun.insert(part) {
                        whole.push(part.opening());
                    }
                    whole.push(StreamEvent::ThinkingDelta(text));
                    *showed = true;
                    item.parts.worded.insert(part);
                }
                let mut events = item.parts.stream(part, whole);
                events.extend(item.parts.end(part));
                events
            }
            (
                ItemKind::Message | ItemKind::Reasoning { .. },
                "response.content_part.added",
                Some(part),
            ) => item.parts.stream(part, Vec::new()),
            (ItemKind::Message, "response.output_text.delta", Some(part)) => {
                if delta.is_some() {
                    item.parts.worded.insert(part);
                }
                let words = delta
                    .map(|delta| StreamEvent::TextDelta(delta.to_string()))
                    .into_iter()
                    .collect();
                let words = item.parts.begin_content(part, words);
                item.parts.stream(part, words)
            }
            (ItemKind::Message, "response.refusal.delta", Some(part)) => {
                if delta.is_some() {
                    item.parts.worded.insert(part);
                }
                let words = delta
                    .map(|delta| StreamEvent::RefusalDelta(delta.to_string()))
                    .into_iter()
                    .collect();
                let words = item.parts.begin_content(part, words);
                item.parts.stream(part, words)
            }
            // Each reasoning part is recorded as the part it is: a summary part opens with its
            // `added`, raw reasoning with its first words.
            (
                ItemKind::Reasoning { showed },
                "response.reasoning_text.delta"
                | "response.reasoning_summary_text.delta"
                | "response.reasoning_summary_part.added",
                Some(part),
            ) => {
                let opens =
                    event_name == "response.reasoning_summary_part.added" || delta.is_some();
                let mut events = Vec::new();
                if opens && item.parts.begun.insert(part) {
                    events.push(part.opening());
                }
                if let Some(delta) = delta {
                    *showed = true;
                    item.parts.worded.insert(part);
                    events.push(StreamEvent::ThinkingDelta(delta.to_string()));
                }
                item.parts.stream(part, events)
            }
            // What an item of a type Meka reads nothing from streams is restated whole by its
            // done item, which is kept as it came.
            (ItemKind::Other, ..) => return,
            // An event of a kind its item does not have is a shape the spec does not allow.
            _ => {
                item.unread.push(data.clone());
                return;
            }
        };
        self.at(index, events, out);
    }

    /// Close the item `output_item.done` finishes, as its done item states it: what its parts still
    /// held, then its block, then what it received unread. The done item alone makes an item too,
    /// as the reference client takes it.
    fn finish_item(&mut self, data: &serde_json::Value, out: &mut Vec<StreamEvent>) {
        let Some(item) = data.get("item") else {
            return;
        };
        let Some(index) = data.get("output_index").and_then(serde_json::Value::as_u64) else {
            self.keep_unread(None, data, out);
            return;
        };
        self.sent_an_item = true;
        let open = self.items.remove(&index).unwrap_or_else(|| {
            self.named.extend(item_identity(item));
            OpenItem::default()
        });
        let events = self.finished(item, open);
        self.at(index, events, out);
    }

    /// The events that finish `open` as its done `item` states it.
    fn finished(&mut self, item: &serde_json::Value, mut open: OpenItem) -> Vec<StreamEvent> {
        let mut events = open.parts.finish();
        let item_type = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
        if item_type == "tool_search_call" || item_type == "function_call" {
            let (opened, buffered) = match open.kind {
                ItemKind::Call { opened, arguments } => (opened, Some(arguments)),
                _ => (None, None),
            };
            // The call is the one the item that finishes it names, as the reference client records
            // the done item; one that names none is the one the item that opened it named. A call
            // neither names is in a shape the spec does not define, kept as it came and never run.
            let Some((call_id, call_name)) = call_identity(item).or_else(|| opened.clone()) else {
                events.push(StreamEvent::Unrecognized(item.clone()));
                events.extend(open.unread.into_iter().map(StreamEvent::Unrecognized));
                return events;
            };
            if opened.is_none() {
                self.emitted_tool_call = true;
                events.push(StreamEvent::ToolUseStart {
                    id: call_id.clone(),
                    name: call_name.clone(),
                });
            }
            if item_type == "tool_search_call" {
                // Arrives whole: the arguments are an object on the done item, with no deltas
                // before it.
                let arguments = match item.get("arguments") {
                    Some(serde_json::Value::String(raw)) => raw.clone(),
                    Some(value) if !value.is_null() => value.to_string(),
                    _ => "{}".to_string(),
                };
                events.push(crate::provider::tool_use_event(
                    call_id,
                    SEARCH_TOOL_NAME.to_string(),
                    &arguments,
                    item.as_object().and_then(|item| {
                        crate::provider::fields_beyond(item, &["type", "call_id", "arguments"])
                    }),
                ));
            } else {
                // The final `arguments` from the item wins over the accumulated buffer, since the
                // server may normalize it; one that is not the string the spec defines refuses
                // the call with what it was.
                let arguments = match item.get("arguments") {
                    Some(serde_json::Value::Null) | None => {
                        crate::provider::finalize_tool_arguments(
                            &call_name,
                            &buffered.unwrap_or_default(),
                        )
                    }
                    arguments => crate::provider::arguments_from_reply(&call_name, arguments),
                };
                events.push(crate::provider::call_event(
                    call_id,
                    call_name,
                    arguments,
                    item.as_object().and_then(|item| {
                        crate::provider::fields_beyond(item, &[
                            "type",
                            "call_id",
                            "name",
                            "arguments",
                        ])
                    }),
                ));
            }
        } else if item_type == "message" {
            // A part that received no words, by delta or whole at its own end, is stated whole by
            // the done item, as the reference client takes it: a block in its place by its
            // number, one with no words too, which still holds its own fields and its kind. A
            // part of a type the spec does not define for a message is kept as it came.
            let mut unread = Vec::new();
            for (number, part) in (0_u64..).zip(parts_of(item, "content")) {
                if open.parts.worded.contains(&PartIndex::Content(number)) {
                    continue;
                }
                let words = match part.get("type").and_then(serde_json::Value::as_str) {
                    Some("output_text") => text_of(part, "text").map(StreamEvent::TextDelta),
                    Some("refusal") => Some(StreamEvent::RefusalDelta(
                        text_of(part, "refusal").unwrap_or_default(),
                    )),
                    _ => {
                        unread.push(StreamEvent::Unrecognized(part.clone()));
                        continue;
                    }
                };
                events.push(StreamEvent::ContentPart(number));
                events.extend(words);
            }
            // One part of the reply: its text closes as a block of its own, with what the item
            // carries beside what its blocks hold, `phase` among it, and each content part's own
            // fields, `annotations` among them.
            events.push(StreamEvent::TextEnd {
                provider_fields: item_fields(item, &["type", "role"], &[("content", &[
                    "type", "text", "refusal",
                ])]),
            });
            events.extend(unread);
        } else if item_type == "reasoning" {
            // True when this item has anything readable, by either spelling: a requested summary,
            // or the raw reasoning text a local server emits unprompted. A part that received no
            // words, by delta or whole at its own end, is stated whole by the done item, as the
            // reference client takes it, and the block keeps it in its place by its number.
            let mut showed_its_reasoning =
                matches!(open.kind, ItemKind::Reasoning { showed: true });
            let lists: [ReasoningList; 2] = [
                ("summary", PartIndex::Summary),
                ("content", PartIndex::Content),
            ];
            for (key, index_of) in lists {
                for (number, part) in (0_u64..).zip(parts_of(item, key)) {
                    if open.parts.worded.contains(&index_of(number)) {
                        continue;
                    }
                    if let Some(text) = text_of(part, "text") {
                        showed_its_reasoning = true;
                        events.push(index_of(number).opening());
                        events.push(StreamEvent::ThinkingDelta(text));
                    }
                }
            }
            let encrypted_content = item
                .get("encrypted_content")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            // Deliberately not gated on that. `encrypted_content` is what the next request
            // replays, and it arrives whether or not summaries were requested, so gating its
            // capture on visible text would silently throw the reasoning chain away for exactly
            // the configuration that asked for it. An item with neither is worth nothing to
            // either the reader or the next turn, so it makes no block.
            if showed_its_reasoning || encrypted_content.is_some() {
                let id = item
                    .get("id")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                // What the block does not hold: the id when nothing sealed it, and each summary
                // and reasoning part's own fields.
                let held: &[&str] = if encrypted_content.is_some() {
                    &["type", "id", "encrypted_content"]
                } else {
                    &["type"]
                };
                let provider_fields = item_fields(item, held, &[
                    ("summary", &["type", "text"]),
                    ("content", &["type", "text"]),
                ]);
                events.push(StreamEvent::ThinkingComplete {
                    opaque: encrypted_content.map(|encrypted_content| OpaqueReasoning::Sealed {
                        encrypted_content,
                        id,
                        origin: self.origin.clone(),
                    }),
                    provider_fields,
                });
            } else {
                // Nothing to read and nothing to carry: no block stands for it, so it is kept as
                // it came.
                events.push(StreamEvent::Unrecognized(item.clone()));
            }
        } else {
            // An item of a type Meka reads nothing from, kept as it came.
            events.push(StreamEvent::Unrecognized(item.clone()));
        }
        events.extend(open.unread.into_iter().map(StreamEvent::Unrecognized));
        events
    }

    /// Close `item`, open at `index`, as one that never finished, so what opens there next is
    /// an item of its own: its text and reasoning as they stand, a call refused with the
    /// arguments that had streamed.
    fn close_unfinished(&mut self, index: u64, mut item: OpenItem, out: &mut Vec<StreamEvent>) {
        let mut events = item.parts.finish();
        match item.kind {
            ItemKind::Call {
                opened: Some((id, name)),
                arguments,
            } => events.push(StreamEvent::ToolCallRefused {
                id,
                name,
                unparsed: crate::provider::unfinished_call(arguments),
                provider_fields: None,
            }),
            ItemKind::Message => events.push(StreamEvent::TextEnd {
                provider_fields: None,
            }),
            ItemKind::Reasoning { .. } => events.push(StreamEvent::ThinkingComplete {
                opaque: None,
                provider_fields: None,
            }),
            ItemKind::Call { opened: None, .. } | ItemKind::Other => {}
        }
        events.extend(item.unread.into_iter().map(StreamEvent::Unrecognized));
        self.at(index, events, out);
    }

    /// Finish the reply from the terminal response's output, whichever event ended it. What the
    /// stream sent is the reply, as Codex takes it: an item still open is finished as the output
    /// item naming itself exactly as the open one did states it, never found by its place there,
    /// and one no output item names is left to [`Self::release_open`]. A name the stream or the
    /// output gave more than one item names none of them for certain, so it finishes nothing. An
    /// item the stream never sent is not added, since a server may restate what it streamed under
    /// new names. A stream that sent no item at all takes the output as its reply, as
    /// openai-python takes the completed response.
    fn finish_from_output(&mut self, data: &serde_json::Value, out: &mut Vec<StreamEvent>) {
        let output: Vec<&serde_json::Value> = data
            .get("response")
            .and_then(|response| response.get("output"))
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .collect();
        if !self.sent_an_item {
            for (index, item) in (0_u64..).zip(output) {
                let events = self.finished(item, OpenItem::default());
                self.at(index, events, out);
            }
            return;
        }
        let output_names: Vec<Option<ItemIdentity>> =
            output.iter().map(|item| item_identity(item)).collect();
        for (item, identity) in output.iter().zip(&output_names) {
            let Some(identity) = identity else {
                continue;
            };
            let streamed = self.named.iter().filter(|name| *name == identity).count();
            let listed = output_names
                .iter()
                .filter(|name| name.as_ref() == Some(identity))
                .count();
            if streamed != 1 || listed != 1 {
                continue;
            }
            let open = self
                .items
                .iter()
                .find(|(_, open)| open.identity.as_ref() == Some(identity))
                .map(|(index, _)| *index);
            if let Some(index) = open {
                self.finish_item(
                    &serde_json::json!({"output_index": index, "item": item}),
                    out,
                );
            }
        }
    }

    /// Hand over what the items still open hold, in index order: the response ended, or the
    /// stream broke off, before they were done.
    fn release_open(&mut self, out: &mut Vec<StreamEvent>) {
        for (index, mut item) in std::mem::take(&mut self.items) {
            let mut events = item.parts.finish();
            events.extend(item.unread.into_iter().map(StreamEvent::Unrecognized));
            self.at(index, events, out);
        }
    }
}

/// Pure SSE-event handler. Inspects the named event and parsed JSON payload, updates `state`, and
/// returns the Meka-level [`StreamEvent`]s to forward to the agent. Returns `Err` when the server
/// reports a fatal stream error; the driver propagates this back to the caller.
pub(super) fn process_event(
    event_name: &str,
    data: &serde_json::Value,
    state: &mut SseState,
) -> Result<Vec<StreamEvent>> {
    let mut out = Vec::new();
    match event_name {
        // The model the response names, which the accumulator keeps the first of.
        "response.created" | "response.queued" | "response.in_progress" => {
            if let Some(model) = data
                .get("response")
                .and_then(|response| response.get("model"))
                .and_then(|model| model.as_str())
                .filter(|model| !model.is_empty())
            {
                out.push(StreamEvent::Model(model.to_string()));
            }
            // Told as soon as it is known, so a reply cut short keeps it; the terminal event's
            // response is the whole of it.
            let stated = data
                .get("response")
                .and_then(|response| response_fields(response, &state.restated));
            out.extend(state.fields_with(stated));
        }

        "response.output_item.added" => state.open_item(data, &mut out),
        "response.output_item.done" => state.finish_item(data, &mut out),
        "response.output_text.delta"
        | "response.refusal.delta"
        | "response.reasoning_text.delta"
        | "response.reasoning_summary_text.delta"
        | "response.reasoning_summary_part.added"
        | "response.reasoning_summary_part.done"
        | "response.content_part.added"
        | "response.content_part.done"
        | "response.function_call_arguments.delta"
        | "response.custom_tool_call_input.delta" => state.item_event(event_name, data, &mut out),

        "response.completed" => {
            state.finished = true;
            state.finish_from_output(data, &mut out);
            state.release_open(&mut out);
            if let Some(response) = data.get("response") {
                if let Some(usage) = response.get("usage") {
                    out.push(StreamEvent::Usage(usage_from(usage)));
                }
                // The Responses API reports `status: "completed"` even when the output is function
                // calls, so a tool-call turn must be surfaced as `ToolUse` regardless of status;
                // otherwise the agent warns and mislabels the turn as `EndTurn`.
                let mut stop = responses_stop(response, "completed");
                if state.emitted_tool_call {
                    stop.reason = StopReason::ToolUse;
                }
                let stated = response_fields(response, &state.restated);
                out.extend(state.fields_with(stated));
                out.push(StreamEvent::MessageEnd { stop });
            } else if state.emitted_tool_call {
                out.push(StreamEvent::MessageEnd {
                    stop: crate::provider::Stop::of(StopReason::ToolUse),
                });
            } else {
                out.push(StreamEvent::MessageEnd {
                    stop: crate::provider::Stop::of(StopReason::EndTurn),
                });
            }
        }

        "response.failed" => {
            state.finished = true;
            let response = data.get("response");
            if let Some(usage) = response
                .and_then(|response| response.get("usage"))
                .filter(|usage| usage.is_object())
            {
                state
                    .told_before_failing
                    .push(StreamEvent::Usage(usage_from(usage)));
            }
            let stated = response.and_then(|response| response_fields(response, &state.restated));
            if let Some(fields) = state.fields_with(stated) {
                state.told_before_failing.push(fields);
            }
            let mut finished = Vec::new();
            state.finish_from_output(data, &mut finished);
            state.finished_by_failure = finished;
            // Sending `StreamEvent::Error` is handled by the caller (`drive_responses_sse_stream`),
            // which has channel access.
            let error_object = data
                .get("response")
                .and_then(|response| response.get("error"))
                .unwrap_or(&serde_json::Value::Null);
            // The message carries the error cut to a bound, so the log keeps it whole.
            tracing::debug!("Responses response.failed error: {error_object}");
            return Err(meka_base::error::provider_stream_error_object(
                error_object,
                "the response failed",
            ));
        }

        // The stream's own top-level error frame, distinct from `response.failed`: the request
        // died rather than the response. Unhandled, it would fall into the catch-all and the turn
        // be reported as a stream that ended early, retried twice against an error that repeats.
        "error" => {
            state.finished = true;
            // The frame's fields sit at its top level on the public endpoint and under `error` on
            // the ChatGPT backend; the message carries them cut to a bound, so the frame itself
            // goes to the log.
            tracing::debug!("Responses error frame: {data}");
            let fields = data
                .get("error")
                .filter(|value| value.is_object())
                .unwrap_or(data);
            return Err(meka_base::error::provider_stream_error_object(
                fields,
                "the endpoint reported an error in the stream",
            ));
        }

        // An incomplete response is a stop, not a failure: the output cap, a content filter or a
        // reason Meka has no class for each end the reply where it stopped, with what streamed.
        "response.incomplete" => {
            state.finished = true;
            state.finish_from_output(data, &mut out);
            state.release_open(&mut out);
            let response = data.get("response").unwrap_or(&serde_json::Value::Null);
            if let Some(usage) = response.get("usage") {
                out.push(StreamEvent::Usage(usage_from(usage)));
            }
            let stated = response_fields(response, &state.restated);
            out.extend(state.fields_with(stated));
            out.push(StreamEvent::MessageEnd {
                stop: responses_stop(response, "incomplete"),
            });
            return Ok(out);
        }

        // What the part's or the item's done states whole again.
        "response.output_text.done"
        | "response.output_text.annotation.added"
        | "response.refusal.done"
        | "response.reasoning_text.done"
        | "response.reasoning_summary_text.done"
        | "response.function_call_arguments.done"
        | "response.custom_tool_call_input.done" => {}

        other => {
            tracing::debug!("Responses SSE event Meka reads nothing from: {other}");
            state.keep_event(data, &mut out);
        }
    }
    Ok(out)
}

/// The `usage` object of a terminal response event, as the agent counts it.
fn usage_from(usage: &serde_json::Value) -> TokenUsage {
    // Without the per-item `attribution` a ChatGPT response adds, which runs to kilobytes per
    // request; the totals are the diagnostic.
    if tracing::enabled!(tracing::Level::DEBUG)
        && let Some(object) = usage.as_object()
    {
        let totals: serde_json::Map<String, serde_json::Value> = object
            .iter()
            .filter(|(key, _)| *key != "attribution")
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        tracing::debug!(
            "responses usage: {totals}",
            totals = serde_json::Value::Object(totals)
        );
    }
    super::parse_usage(
        usage,
        "input_tokens",
        "input_tokens_details",
        "output_tokens",
    )
}

/// How a response ended: its `status` as the word, classed by the reason `incomplete_details`
/// gives for an incomplete one, which is recorded beside it. `ended` is the status the terminal
/// event itself stands for, which classes a response that states none.
fn responses_stop(response: &serde_json::Value, ended: &str) -> Stop {
    let word = response.get("status").and_then(|status| status.as_str());
    let incomplete_details = response
        .get("incomplete_details")
        .filter(|details| !details.is_null());
    let reason = match word.unwrap_or(ended) {
        "completed" => StopReason::EndTurn,
        "incomplete" => match incomplete_details
            .and_then(|details| details.get("reason"))
            .and_then(|reason| reason.as_str())
        {
            Some("max_output_tokens") => StopReason::MaxTokens,
            Some("content_filter") => StopReason::ContentFilter,
            _ => StopReason::Unknown,
        },
        other => {
            tracing::warn!(
                "the Responses endpoint returned an unrecognized response status {other:?}; mapping to Unknown"
            );
            StopReason::Unknown
        }
    };
    Stop {
        reason,
        word: word.map(str::to_string),
        details: incomplete_details.map(|details| {
            serde_json::Map::from_iter([("incomplete_details".to_string(), details.clone())])
        }),
    }
}

/// What the two Responses providers differ in, so one driver serves both: the endpoint, how a
/// request is authenticated, and whether a rejected credential can be refreshed for one more try.
#[async_trait::async_trait]
pub(super) trait ResponsesBackend:
    crate::provider::credential::RefreshesCredential + Send + Sync
{
    /// The HTTP client every request goes through.
    fn client(&self) -> &reqwest::Client;
    /// The URL a completion is posted to.
    fn endpoint(&self) -> String;
    /// The origin of [`Self::endpoint`], which the reasoning it seals records; see
    /// [`OpaqueReasoning::Sealed`].
    fn origin(&self) -> Option<String> {
        crate::provider::endpoint_origin(&self.endpoint())
    }
    /// The request body for one completion, before serialization.
    fn request_body(
        &self,
        system_prompt: &str,
        messages: &[Message],
        tools: &[ToolDefinition],
        deferred_tools: &[ToolDefinition],
        attribution: &crate::provider::Attribution,
    ) -> serde_json::Value;
    /// The profile's request ceiling, when it states one; see [`crate::provider::budget`]. `None`
    /// sends the body as built.
    fn max_request_bytes(&self) -> Option<usize>;
    /// One attempt's authenticated request. Called again after a rejected credential, so a backend
    /// that can refresh one does it here.
    async fn authenticated_request(
        &self,
        request: reqwest::RequestBuilder,
        attribution: &crate::provider::Attribution,
    ) -> Result<reqwest::RequestBuilder>;
}

/// A non-streaming Responses call is the streaming one aggregated: the API is stream-first and the
/// two providers never needed a second wire shape.
pub(super) async fn complete<B: ResponsesBackend>(
    backend: &B,
    request: CompletionRequest<'_>,
    cancellation: CancellationToken,
) -> Result<crate::provider::Completion> {
    let (event_sender, event_receiver) = mpsc::channel::<StreamEvent>(1024);
    let (stream_result, aggregated) = tokio::join!(
        stream(backend, request, event_sender, cancellation),
        crate::provider::aggregate_stream(event_receiver),
    );
    stream_result?;
    Ok(aggregated)
}

/// One streaming Responses call: one send, one retry on a credential the backend could refresh,
/// and the login remedy on a second rejection.
pub(super) async fn stream<B: ResponsesBackend>(
    backend: &B,
    request: CompletionRequest<'_>,
    event_sender: mpsc::Sender<StreamEvent>,
    cancellation: CancellationToken,
) -> Result<()> {
    let CompletionRequest {
        system_prompt,
        messages,
        tools,
        deferred_tools,
        attribution,
        ..
    } = request;
    let (body_json, redaction_notice) = body_within_budget(
        backend,
        system_prompt,
        messages,
        tools,
        deferred_tools,
        &attribution,
    )?;
    // A send error here means the consumer hung up already, which the SSE driver reports itself.
    if let Some(notice) = redaction_notice
        && event_sender
            .send(StreamEvent::Notice(notice))
            .await
            .is_err()
    {
        tracing::trace!("stream event receiver dropped");
    }

    let response = crate::provider::credential::send_with_one_refresh(
        backend,
        meka_base::error::ProviderRequest::Completion,
        |error| {
            meka_base::error::provider_transport_error("Responses HTTP request failed", error, None)
        },
        || async {
            Ok(backend
                .authenticated_request(backend.client().post(backend.endpoint()), &attribution)
                .await?
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body_json.clone()))
        },
        &cancellation,
    )
    .await?;
    drive_responses_sse_stream(
        response,
        backend.origin(),
        restated_fields(&body_json),
        event_sender,
        cancellation,
    )
    .await
}

/// The top-level fields of the serialized request `body`, which a response object restates.
fn restated_fields(body: &str) -> Vec<String> {
    match serde_json::from_str::<std::collections::BTreeMap<String, serde::de::IgnoredAny>>(body) {
        Ok(fields) => fields.into_keys().collect(),
        Err(error) => {
            tracing::warn!("failed to read the request's fields back: {error}");
            Vec::new()
        }
    }
}

/// The serialized request, within the profile's ceiling when it states one.
pub(super) fn body_within_budget<B: ResponsesBackend + ?Sized>(
    backend: &B,
    system_prompt: &str,
    messages: &[Message],
    tools: &[ToolDefinition],
    deferred_tools: &[ToolDefinition],
    attribution: &crate::provider::Attribution,
) -> Result<(String, Option<meka_base::frontend::Notice>)> {
    match backend.max_request_bytes() {
        Some(max_request_bytes) => crate::provider::budget::fit_body_to_budget(
            messages,
            max_request_bytes,
            None,
            |messages| {
                crate::provider::budget::serialize_body(&backend.request_body(
                    system_prompt,
                    messages,
                    tools,
                    deferred_tools,
                    attribution,
                ))
            },
        ),
        None => Ok((
            crate::provider::budget::serialize_body(&backend.request_body(
                system_prompt,
                messages,
                tools,
                deferred_tools,
                attribution,
            ))?,
            None,
        )),
    }
}

/// Drive the SSE stream for a Responses API call. Pulls events off the transport, runs them through
/// [`process_event`], and forwards the resulting [`StreamEvent`]s to the agent.
pub(super) async fn drive_responses_sse_stream(
    response: reqwest::Response,
    origin: Option<String>,
    restated: Vec<String>,
    event_sender: mpsc::Sender<StreamEvent>,
    cancellation: CancellationToken,
) -> Result<()> {
    let mut protocol = ResponsesStream {
        state: SseState {
            origin,
            restated,
            ..SseState::default()
        },
    };
    let ended = match crate::provider::sse::drive(
        response,
        "Responses",
        &event_sender,
        &cancellation,
        &mut protocol,
    )
    .await
    {
        Ok(End::Finished | End::ReceiverGone) => Ok(()),
        // The stream ended without `response.completed`, `response.failed` or
        // `response.incomplete`. Falling through here would commit a truncated turn as a complete
        // one: the agent would see whatever text had arrived, write it to the conversation, and
        // move on, with the retry path never consulted. A connection cut mid-response is exactly
        // what that path exists for.
        Ok(End::Ended) => Err(crate::provider::sse::stream_error(
            &event_sender,
            "the Responses stream ended before a terminal response event".to_string(),
        )
        .await),
        Err(error) => Err(error),
    };
    // What the items still open hold is handed over after the failure is said, so it goes to the
    // attempt's partial reply and leaves the retry the failure allows.
    let mut held = std::mem::take(&mut protocol.state.finished_by_failure);
    protocol.state.release_open(&mut held);
    for event in held {
        if event_sender.send(event).await.is_err() {
            tracing::trace!("stream event receiver dropped");
            break;
        }
    }
    ended
}

/// The Responses driver's state between frames: [`process_event`]'s accumulator.
struct ResponsesStream {
    state: SseState,
}

#[async_trait::async_trait]
impl crate::provider::sse::Protocol for ResponsesStream {
    async fn frame(
        &mut self,
        event: eventsource_stream::Event,
        event_sender: &mpsc::Sender<StreamEvent>,
    ) -> Result<Step> {
        let data = crate::provider::sse::frame_json("Responses", &event.data)?;
        let events = match process_event(frame_name(&data, &event.event), &data, &mut self.state) {
            Ok(events) => events,
            Err(error) => {
                for told in std::mem::take(&mut self.state.told_before_failing) {
                    if event_sender.send(told).await.is_err() {
                        tracing::trace!("stream event receiver dropped");
                        break;
                    }
                }
                return Err(error);
            }
        };
        for emit in events {
            if event_sender.send(emit).await.is_err() {
                tracing::trace!("stream event receiver dropped");
                return Ok(Step::ReceiverGone);
            }
        }
        Ok(if self.state.finished {
            Step::Finished
        } else {
            Step::Continue
        })
    }
}

#[cfg(test)]
mod tests;
