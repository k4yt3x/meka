//! Cloud Code's `generateContent` as the Antigravity CLI writes it: the contents encoder and the
//! stream decoder, both pure.
//!
//! This is that client's dialect, not the public Gemini API's. A tool's result goes back under the
//! role `model`, a call and its result carry the call's id, a thought's signature rides the part it
//! came on, and what a turn asks of the model is wrapped in the tags the client's identity block
//! names to it. [`super::subscription`] owns where a request goes and what wraps it; nothing here
//! knows the endpoint.

mod schema;

use meka_base::{
    conversation::{
        ContentBlock, Message, OpaqueReasoning, ProviderFields, ReasoningKind, ReasoningPart, Role,
        ToolResultContent,
    },
    error::Result,
    image::ImageSource,
    stats::TokenUsage,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::SKIP_THOUGHT_SIGNATURE;
use crate::{
    Stop, StopReason, StreamEvent, ToolDefinition,
    sse::{End, Step},
};

/// The element the client encloses what a turn asks of the model in, opening and closing: its
/// identity block tells the model that a request is found there.
const USER_REQUEST: [&str; 2] = ["<USER_REQUEST>", "</USER_REQUEST>"];

/// The element what the client itself adds to a request rides in, opening and closing, which
/// carries Meka's context block.
const ADDITIONAL_METADATA: [&str; 2] = ["<ADDITIONAL_METADATA>", "</ADDITIONAL_METADATA>"];

/// `text` inside `tag`, each on a line of its own, as the client writes an element.
fn element([opening, closing]: [&str; 2], text: &str) -> String {
    format!("{opening}\n{text}\n{closing}")
}

/// The `tools` of a request: one entry declaring every function, its parameters as Gemini's
/// `Schema`; `None` when there is no tool to declare.
pub(super) fn tools(tools: &[ToolDefinition]) -> Option<serde_json::Value> {
    if tools.is_empty() {
        return None;
    }
    let declarations: Vec<serde_json::Value> = tools
        .iter()
        .map(|tool| {
            serde_json::json!({
                "name": tool.name,
                "description": tool.description,
                "parameters": schema::gemini_schema(&tool.parameters),
            })
        })
        .collect();
    Some(serde_json::json!([{"functionDeclarations": declarations}]))
}

/// The conversation as `contents`, in the order it holds its messages.
///
/// A thought's signature goes back to `replays_signatures_from` alone, the origin of the endpoint
/// the request goes to: a signature is a blob only its issuer can open.
pub(super) fn contents(
    messages: &[Message],
    replays_signatures_from: Option<&str>,
) -> Vec<serde_json::Value> {
    let mut contents = Vec::with_capacity(messages.len());
    // The name of each call by its id, as far as the conversation has come.
    let mut call_names: std::collections::HashMap<&str, &str> = std::collections::HashMap::new();
    for message in messages {
        match message.role {
            Role::User => {
                // The results of a reply's calls go together, ahead of what the message says beside
                // them, under the role the client sends them under.
                let responses: Vec<serde_json::Value> = message
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::ToolResult {
                            tool_use_id,
                            content,
                            is_error,
                            ..
                        } => Some(function_response(
                            tool_use_id,
                            call_names.get(tool_use_id.as_str()).copied(),
                            content,
                            *is_error,
                        )),
                        _ => None,
                    })
                    .collect();
                if !responses.is_empty() {
                    contents.push(serde_json::json!({"role": "model", "parts": responses}));
                }
                let (text, images) = user_parts(message);
                let mut parts: Vec<serde_json::Value> = text
                    .map(|text| serde_json::json!({"text": text}))
                    .into_iter()
                    .collect();
                parts.extend(images.into_iter().map(inline_data));
                if !parts.is_empty() {
                    contents.push(serde_json::json!({"role": "user", "parts": parts}));
                }
            }
            Role::Assistant => {
                let parts = model_parts(message, replays_signatures_from);
                if !parts.is_empty() {
                    contents.push(serde_json::json!({"role": "model", "parts": parts}));
                }
                call_names.extend(super::calls_of(message));
            }
        }
    }
    contents
}

/// Whether a user message says anything beside its tool results, which makes it a content of its
/// own and a step of the conversation.
pub(super) fn carries_words_or_images(message: &Message) -> bool {
    let (text, images) = user_parts(message);
    text.is_some() || !images.is_empty()
}

/// What a user message says beside its tool results: its one text part, tagged as the client tags
/// its own, and its images in block order, a tool result's among them.
///
/// The text is every block that renders text but the context block, a blank line between, inside
/// the request element: a nudge, an inbox item, a schedule's fire, a report and a summary are what
/// the turn asks of the model, and a model that reads this client's tags may pass over what sits
/// outside them. The context block follows in the element the client keeps for what it adds itself.
/// No other function spells a tag.
fn user_parts(message: &Message) -> (Option<String>, Vec<LoadedImage<'_>>) {
    let mut requests: Vec<std::borrow::Cow<'_, str>> = Vec::new();
    let mut contexts: Vec<&str> = Vec::new();
    let mut images: Vec<LoadedImage<'_>> = Vec::new();
    for block in &message.content {
        match block {
            ContentBlock::TurnContext { text } => contexts.push(text),
            ContentBlock::Text { .. }
            | ContentBlock::Nudge { .. }
            | ContentBlock::HarnessNote { .. }
            | ContentBlock::Summary { .. }
            | ContentBlock::Inbox { .. }
            | ContentBlock::Scheduled { .. }
            | ContentBlock::BackgroundReport { .. }
            | ContentBlock::Invocation { .. }
            | ContentBlock::Resource { .. } => requests.extend(block.model_text()),
            ContentBlock::Image { source } => take_image(source, &mut requests, &mut images),
            // A result's images follow it here, since a `functionResponse` holds text alone. Not
            // captured: the client's own tools return none.
            ContentBlock::ToolResult { content, .. } => {
                for item in content {
                    if let ToolResultContent::Image { source } = item {
                        take_image(source, &mut requests, &mut images);
                    }
                }
            }
            ContentBlock::Thinking { .. }
            | ContentBlock::RedactedThinking { .. }
            | ContentBlock::ToolUse { .. }
            | ContentBlock::Refusal { .. }
            | ContentBlock::Unrecognized { .. } => {}
        }
    }
    requests.retain(|text| !text.is_empty());
    let mut text = String::new();
    if !requests.is_empty() {
        text.push_str(&element(USER_REQUEST, &requests.join("\n\n")));
    }
    for context in contexts.into_iter().filter(|context| !context.is_empty()) {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&element(ADDITIONAL_METADATA, context));
    }
    ((!text.is_empty()).then_some(text), images)
}

/// An image whose bytes are here: its MIME type and its base64 payload.
type LoadedImage<'a> = (&'a str, &'a str);

/// Take the image at `source` into a user message's parts: among `images`, which follow the text,
/// or, its bytes never loaded, among `requests` as the sentence that says so, where the image
/// stood among the words.
fn take_image<'a>(
    source: &'a ImageSource,
    requests: &mut Vec<std::borrow::Cow<'a, str>>,
    images: &mut Vec<LoadedImage<'a>>,
) {
    match source.base64_data() {
        Some(data) => images.push((source.media_type(), data)),
        None => requests.push(std::borrow::Cow::Borrowed(
            meka_base::image::UNRESOLVED_IMAGE_PLACEHOLDER,
        )),
    }
}

/// An `inlineData` part.
fn inline_data((media_type, data): LoadedImage<'_>) -> serde_json::Value {
    serde_json::json!({"inlineData": {"mimeType": media_type, "data": data}})
}

/// A `functionResponse` part: the call's id, the function's name where the conversation holds the
/// call, and the result as text under `output`. A failed result goes under `error` in its place,
/// which is not captured: the client's own tools report a failure in their output.
fn function_response(
    tool_use_id: &str,
    name: Option<&str>,
    content: &[ToolResultContent],
    is_error: bool,
) -> serde_json::Value {
    let mut response = serde_json::Map::from_iter([("id".into(), serde_json::json!(tool_use_id))]);
    if let Some(name) = name {
        response.insert("name".into(), serde_json::json!(name));
    }
    let key = if is_error { "error" } else { "output" };
    response.insert(
        "response".into(),
        serde_json::json!({key: ContentBlock::tool_result_text_content(content)}),
    );
    serde_json::json!({"functionResponse": response})
}

/// The summary a thinking block showed, as one text: this wire has a part for a thought's summary
/// and none for raw reasoning.
fn summary_text(parts: &[ReasoningPart]) -> String {
    parts
        .iter()
        .filter(|part| part.kind == ReasoningKind::Summary && !part.text.is_empty())
        .map(|part| part.text.as_str())
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// One assistant message's parts, its blocks in order.
///
/// A signature this endpoint issued goes back on the part it came on: a thought's own part when the
/// thought showed a summary, the call it led when it stands directly before one, and otherwise the
/// text before it, or an empty text part when there is none. The first call of a message that would
/// carry no signature carries Google's placeholder, which the endpoint takes for a call it did not
/// generate.
fn model_parts(
    message: &Message,
    replays_signatures_from: Option<&str>,
) -> Vec<serde_json::Map<String, serde_json::Value>> {
    let mut parts: Vec<serde_json::Map<String, serde_json::Value>> = Vec::new();
    // The signature the next block, a call, carries.
    let mut leading: Option<&str> = None;
    let mut called = false;
    for (index, block) in message.content.iter().enumerate() {
        match block {
            ContentBlock::Text { text, .. } | ContentBlock::Refusal { text, .. } => {
                if !text.is_empty() {
                    parts.push(serde_json::Map::from_iter([(
                        "text".into(),
                        serde_json::json!(text),
                    )]));
                }
            }
            ContentBlock::Thinking {
                parts: reasoning,
                opaque,
                ..
            } => {
                let signature = super::replayed_signature(opaque.as_ref(), replays_signatures_from);
                let summary = summary_text(reasoning);
                if !summary.is_empty() {
                    let mut part = serde_json::Map::from_iter([
                        ("thought".into(), serde_json::Value::Bool(true)),
                        ("text".into(), serde_json::json!(summary)),
                    ]);
                    if let Some(signature) = signature {
                        part.insert("thoughtSignature".into(), serde_json::json!(signature));
                    }
                    parts.push(part);
                } else if let Some(signature) = signature {
                    let before_a_call = matches!(
                        message.content.get(index + 1),
                        Some(ContentBlock::ToolUse { .. })
                    );
                    let text_before = parts.last_mut().filter(|part| {
                        part.contains_key("text")
                            && !part.contains_key("thought")
                            && !part.contains_key("thoughtSignature")
                    });
                    match (before_a_call, text_before) {
                        (true, _) => leading = Some(signature),
                        (false, Some(text)) => {
                            text.insert("thoughtSignature".into(), serde_json::json!(signature));
                        }
                        (false, None) => parts.push(serde_json::Map::from_iter([
                            ("text".into(), serde_json::json!("")),
                            ("thoughtSignature".into(), serde_json::json!(signature)),
                        ])),
                    }
                }
            }
            ContentBlock::ToolUse {
                id, name, input, ..
            } => {
                let mut part = serde_json::Map::from_iter([(
                    "functionCall".into(),
                    serde_json::json!({"id": id, "name": name, "args": input}),
                )]);
                let signature = leading
                    .take()
                    .or((!called).then_some(SKIP_THOUGHT_SIGNATURE));
                if let Some(signature) = signature {
                    part.insert("thoughtSignature".into(), serde_json::json!(signature));
                }
                called = true;
                parts.push(part);
            }
            // What Meka could not read is never sent; the rest belongs to a user message.
            ContentBlock::RedactedThinking { .. }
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
    parts
}

/// What [`process_event`] carries between frames: the block in progress and what the response has
/// said of itself.
#[derive(Default)]
pub(super) struct SseState {
    /// The block the parts arriving now add to, when one is open.
    open: Option<OpenBlock>,
    /// How many blocks the reply has opened, the next block's place; see [`StreamEvent::Place`].
    blocks: u64,
    /// The place the events returned so far are of.
    place: crate::CurrentPlace,
    /// Whether the reply held a function call, which ends it for its tools: the endpoint ends such
    /// a reply with `STOP` like any other.
    held_a_call: bool,
    /// Whether the response's model has been told, which every frame restates.
    told_the_model: bool,
    /// How the reply said it ended, in the endpoint's word. The stream goes on past the frame that
    /// says it, so the end is told, and classed, when the stream ends; see [`Self::message_end`].
    ending: Option<Ending>,
    /// The origin of the endpoint answering, which every signature it issues records.
    pub(super) origin: Option<String>,
    /// The candidate's own fields as last stated: the candidate stands for the message.
    message_fields: ProviderFields,
    /// The response's own fields as last stated.
    fields: ProviderFields,
}

/// How a reply said it ended.
enum Ending {
    /// A candidate's `finishReason`.
    Finished(String),
    /// The `blockReason` of a prompt the endpoint blocked.
    Blocked(String),
}

/// A block between its first part and what ends it: a part of another kind, a part that carries
/// a signature, or the reply's end.
enum OpenBlock {
    /// A thought: whether its summary has begun, the signature a part of it carried, and its parts'
    /// fields beyond the ones read.
    Thought {
        summarized: bool,
        signature: Option<String>,
        fields: ProviderFields,
    },
    /// Text, with its parts' fields beyond the ones read.
    Text { fields: ProviderFields },
}

/// The fields of `object` beyond `read`, the ones the element that stands for it holds.
fn fields_beyond(object: &serde_json::Value, read: &[&str]) -> ProviderFields {
    object
        .as_object()
        .and_then(|object| crate::fields_beyond(object, read))
        .unwrap_or_default()
}

/// Fold what a frame states into `fields`, the latest statement of each standing, and say whether
/// any of it is new. A null states nothing.
fn restate(fields: &mut ProviderFields, stated: ProviderFields) -> bool {
    let mut changed = false;
    for (key, value) in stated {
        if !value.is_null() && fields.get(&key) != Some(&value) {
            fields.insert(key, value);
            changed = true;
        }
    }
    changed
}

impl SseState {
    /// The place of the block that opens now.
    fn next_place(&mut self) -> u64 {
        let place = self.blocks;
        self.blocks += 1;
        place
    }

    /// Close the block in progress: a part of another kind arrived, a part carried the block's
    /// signature, or the reply ended.
    fn close_open(&mut self, out: &mut Vec<StreamEvent>) {
        let event = match self.open.take() {
            Some(OpenBlock::Thought {
                signature, fields, ..
            }) => StreamEvent::ThinkingComplete {
                opaque: signature.map(|signature| self.signed(signature)),
                provider_fields: (!fields.is_empty()).then_some(fields),
            },
            Some(OpenBlock::Text { fields }) => StreamEvent::TextEnd {
                provider_fields: (!fields.is_empty()).then_some(fields),
            },
            None => return,
        };
        self.place
            .at(self.blocks.saturating_sub(1), vec![event], out);
    }

    /// `signature` as the block that carries it forward, under the endpoint that issued it.
    fn signed(&self, signature: String) -> OpaqueReasoning {
        OpaqueReasoning::ThoughtSignature {
            signature,
            origin: self.origin.clone(),
        }
    }

    /// A signature that arrived on a part of another kind, as a thinking block of its own with
    /// nothing to show: the part it rode is where it goes back.
    fn signature_block(&mut self, signature: &str, out: &mut Vec<StreamEvent>) {
        let place = self.next_place();
        let event = StreamEvent::ThinkingComplete {
            opaque: Some(self.signed(signature.to_string())),
            provider_fields: None,
        };
        self.place.at(place, vec![event], out);
    }

    /// Fold one part of the candidate's content.
    fn part(&mut self, part: &serde_json::Value, out: &mut Vec<StreamEvent>) {
        let signature = part
            .get("thoughtSignature")
            .and_then(serde_json::Value::as_str)
            .filter(|signature| !signature.is_empty());
        let text = part.get("text").and_then(serde_json::Value::as_str);
        let is_thought = part.get("thought").and_then(serde_json::Value::as_bool) == Some(true);
        if let Some(call) = part.get("functionCall").filter(|call| call.is_object()) {
            self.close_open(out);
            if let Some(signature) = signature {
                self.signature_block(signature, out);
            }
            self.call(part, call, out);
        } else if is_thought && (text.is_some() || signature.is_some()) {
            // A thought part may carry its signature and no text: the part's data is a oneof the
            // wire lets go unset. That shape is not captured.
            let words = text.unwrap_or_default();
            if !matches!(self.open, Some(OpenBlock::Thought { .. })) {
                self.close_open(out);
                self.open = Some(OpenBlock::Thought {
                    summarized: false,
                    signature: None,
                    fields: ProviderFields::new(),
                });
                let place = self.next_place();
                let progress = StreamEvent::ThinkingProgress {
                    estimated_tokens: None,
                };
                self.place.at(place, vec![progress], out);
            }
            let mut events = Vec::new();
            if let Some(OpenBlock::Thought {
                summarized,
                signature: held,
                fields,
            }) = &mut self.open
            {
                fields.extend(fields_beyond(part, &[
                    "thought",
                    "text",
                    "thoughtSignature",
                ]));
                if let Some(signature) = signature {
                    *held = Some(signature.to_string());
                }
                events.extend(super::summary_words(summarized, words));
            }
            self.place.at(self.blocks.saturating_sub(1), events, out);
            // A signature is that of the words it came with, so the part that carries one ends
            // the block: a thought part after it is a thought of its own.
            if signature.is_some() {
                self.close_open(out);
            }
        } else if let Some(words) = text {
            let beyond = fields_beyond(part, &["text", "thoughtSignature"]);
            // A text part with nothing in it opens no block: the reply's last frame carries one,
            // and so does the part a signature rides.
            if !words.is_empty() || !beyond.is_empty() {
                if !matches!(self.open, Some(OpenBlock::Text { .. })) {
                    self.close_open(out);
                    self.open = Some(OpenBlock::Text {
                        fields: ProviderFields::new(),
                    });
                    self.next_place();
                }
                if let Some(OpenBlock::Text { fields }) = &mut self.open {
                    fields.extend(beyond);
                }
                let events = if words.is_empty() {
                    Vec::new()
                } else {
                    vec![StreamEvent::TextDelta(words.to_string())]
                };
                self.place.at(self.blocks.saturating_sub(1), events, out);
            }
            if let Some(signature) = signature {
                self.close_open(out);
                self.signature_block(signature, out);
            }
        } else {
            // A part of a shape Meka reads nothing from, kept as it came.
            self.close_open(out);
            let place = self.next_place();
            self.place
                .at(place, vec![StreamEvent::Unrecognized(part.clone())], out);
        }
    }

    /// A `functionCall` part as a call: its arguments are an object here, and anything else refuses
    /// the call with what was there. One that names no function is in a shape nothing can run,
    /// kept as it came.
    ///
    /// The call's `id` is optional on this wire. A call whose `id` is absent, empty or no string
    /// runs under an id made here, and it and its response go back under that id: an id is what
    /// pairs a call part with its response part within one request, and the endpoint keeps no
    /// memory of the ones it issued, which is why a call another provider made goes back under
    /// an id this endpoint never saw. What such a call did state for an `id` stays among its
    /// fields, as any field the block does not hold.
    fn call(
        &mut self,
        part: &serde_json::Value,
        call: &serde_json::Value,
        out: &mut Vec<StreamEvent>,
    ) {
        let named = |key: &str| {
            call.get(key)
                .and_then(serde_json::Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        };
        let place = self.next_place();
        let Some(name) = named("name") else {
            self.place
                .at(place, vec![StreamEvent::Unrecognized(part.clone())], out);
            return;
        };
        self.held_a_call = true;
        let mut fields = fields_beyond(part, &["functionCall", "thoughtSignature"]);
        let stated_id = named("id");
        let beyond = match stated_id {
            Some(_) => fields_beyond(call, &["id", "name", "args"]),
            None => fields_beyond(call, &["name", "args"]),
        };
        let id = stated_id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        if !beyond.is_empty() {
            fields.insert("functionCall".into(), serde_json::Value::Object(beyond));
        }
        let arguments = match call.get("args") {
            Some(arguments) if !arguments.is_null() => arguments.to_string(),
            _ => String::new(),
        };
        let events = vec![
            StreamEvent::ToolUseStart {
                id: id.clone(),
                name: name.clone(),
            },
            crate::tool_use_event(id, name, &arguments, (!fields.is_empty()).then_some(fields)),
        ];
        self.place.at(place, events, out);
    }

    /// The events that end the reply, once a frame said how it ended: what a later frame left open
    /// closed, then the end itself; `None` for a stream that never said. Classed here and not where
    /// the word arrives: parts in a later frame still fold, and a reply that holds a call ends for
    /// its tools wherever the call came.
    pub(super) fn message_end(&mut self) -> Option<Vec<StreamEvent>> {
        let stop = match self.ending.take()? {
            Ending::Finished(word) => finish_stop(&word, self.held_a_call),
            Ending::Blocked(reason) => Stop {
                reason: StopReason::ContentFilter,
                word: Some(reason),
                details: None,
            },
        };
        let mut events = Vec::new();
        self.close_open(&mut events);
        events.push(StreamEvent::MessageEnd { stop });
        Some(events)
    }
}

/// Pure SSE-frame handler. Folds one frame's payload into `state` and returns the Meka-level
/// [`StreamEvent`]s to forward to the agent. Returns `Err` when the frame is the endpoint's report
/// of an error; the driver propagates this back to the caller.
pub(super) fn process_event(
    data: &serde_json::Value,
    state: &mut SseState,
) -> Result<Vec<StreamEvent>> {
    // A `google.rpc.Status` in place of a response: the request died in the stream. Not captured;
    // the shape is the one other readers of this wire handle.
    if let Some(error) = data.get("error").filter(|error| error.is_object()) {
        tracing::debug!("generateContent error frame: {data}");
        return Err(meka_base::error::provider_stream_error_object(
            error,
            "the endpoint reported an error in the stream",
        ));
    }
    let mut out = Vec::new();
    let response = data.get("response").unwrap_or(&serde_json::Value::Null);

    if !state.told_the_model
        && let Some(model) = response
            .get("modelVersion")
            .and_then(serde_json::Value::as_str)
            .filter(|model| !model.is_empty())
    {
        state.told_the_model = true;
        out.push(StreamEvent::Model(model.to_string()));
    }

    let candidate = response
        .get("candidates")
        .and_then(|candidates| candidates.get(0));
    let parts = candidate
        .and_then(|candidate| candidate.get("content")?.get("parts")?.as_array())
        .into_iter()
        .flatten();
    for part in parts {
        state.part(part, &mut out);
    }
    if let Some(word) = candidate
        .and_then(|candidate| candidate.get("finishReason"))
        .and_then(serde_json::Value::as_str)
    {
        state.close_open(&mut out);
        state.ending = Some(Ending::Finished(word.to_string()));
    }
    // The candidate stands for the message, so what it carries beyond its content and how it ended
    // is the message's own.
    if let Some(candidate) = candidate
        && restate(
            &mut state.message_fields,
            fields_beyond(candidate, &["content", "finishReason"]),
        )
    {
        out.push(StreamEvent::MessageFields(state.message_fields.clone()));
    }

    // A prompt the endpoint blocks is answered with no candidate and the reason in
    // `promptFeedback`: the reply ends there, filtered, with nothing in it. The shape is the one
    // the public API documents; it is not captured here.
    if candidate.is_none()
        && let Some(reason) = response
            .get("promptFeedback")
            .and_then(|feedback| feedback.get("blockReason"))
            .and_then(serde_json::Value::as_str)
    {
        state.close_open(&mut out);
        state.ending = Some(Ending::Blocked(reason.to_string()));
    }

    if let Some(usage) = response
        .get("usageMetadata")
        .filter(|usage| usage.is_object())
    {
        out.push(StreamEvent::Usage(usage_from(usage)));
    }

    // The response's own fields: what it carries beyond the candidates, the usage and the model,
    // which the reply's record holds, and what the frame carries beside it. The frame after the
    // reply's end carries the `metadata` the earlier ones state empty, so an empty one states
    // nothing.
    let mut stated = fields_beyond(response, &["candidates", "usageMetadata", "modelVersion"]);
    stated.extend(fields_beyond(data, &["response"]));
    if stated
        .get("metadata")
        .and_then(serde_json::Value::as_object)
        .is_some_and(serde_json::Map::is_empty)
    {
        stated.remove("metadata");
    }
    if restate(&mut state.fields, stated) {
        out.push(StreamEvent::ResponseFields(state.fields.clone()));
    }
    Ok(out)
}

/// A `usageMetadata` object as the agent counts it. The wire folds the cached tokens into the
/// prompt's and counts thought tokens apart from the candidate's, where the agent counts each input
/// tier once and thinking as output.
fn usage_from(usage: &serde_json::Value) -> TokenUsage {
    tracing::debug!("generateContent usage: {usage}");
    let field = |key: &str| {
        usage
            .get(key)
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0)
    };
    let prompt = field("promptTokenCount");
    let cached = field("cachedContentTokenCount").min(prompt);
    // Saturating, as every sum of counts a peer states is.
    TokenUsage {
        input_tokens: prompt - cached,
        output_tokens: field("candidatesTokenCount").saturating_add(field("thoughtsTokenCount")),
        cache_creation_input_tokens: 0,
        cache_read_input_tokens: cached,
    }
}

/// How a reply ended: its `finishReason` as the word, classed for the loop.
fn finish_stop(word: &str, held_a_call: bool) -> Stop {
    let reason = match word {
        "STOP" if held_a_call => StopReason::ToolUse,
        "STOP" => StopReason::EndTurn,
        "MAX_TOKENS" => StopReason::MaxTokens,
        "SAFETY" | "RECITATION" | "BLOCKLIST" | "PROHIBITED_CONTENT" | "SPII" => {
            StopReason::ContentFilter
        }
        other => {
            tracing::warn!(
                "the generateContent endpoint returned an unrecognized finish reason {other:?}; mapping to Unknown"
            );
            StopReason::Unknown
        }
    };
    Stop {
        reason,
        word: Some(word.to_string()),
        details: None,
    }
}

/// Drive the SSE stream of a `streamGenerateContent` call. Pulls frames off the transport, runs
/// them through [`process_event`], and forwards the resulting [`StreamEvent`]s to the agent.
pub(super) async fn drive_generate_content_sse_stream(
    response: reqwest::Response,
    origin: Option<String>,
    event_sender: mpsc::Sender<StreamEvent>,
    cancellation: CancellationToken,
) -> Result<()> {
    let mut protocol = GenerateContentStream {
        state: SseState {
            origin,
            ..SseState::default()
        },
    };
    let end = crate::sse::drive(
        response,
        "generateContent",
        &event_sender,
        &cancellation,
        &mut protocol,
    )
    .await?;
    if matches!(end, End::ReceiverGone) {
        return Ok(());
    }
    // The wire has no terminal frame: the reply ends at the frame that says how, and the stream
    // then ends when the endpoint has nothing more to state. One that ends without a finish reason
    // was cut, and committing it would write a truncated turn as a complete one with the retry path
    // never consulted.
    let Some(ending) = protocol.state.message_end() else {
        return Err(crate::sse::stream_error(
            &event_sender,
            "the generateContent stream ended before a finish reason".to_string(),
        )
        .await);
    };
    crate::sse::send_all(ending, &event_sender).await;
    Ok(())
}

/// The driver's state between frames: [`process_event`]'s accumulator.
struct GenerateContentStream {
    state: SseState,
}

#[async_trait::async_trait]
impl crate::sse::Protocol for GenerateContentStream {
    async fn frame(
        &mut self,
        event: eventsource_stream::Event,
        event_sender: &mpsc::Sender<StreamEvent>,
    ) -> Result<Step> {
        let data = crate::sse::frame_json("generateContent", &event.data)?;
        let events = process_event(&data, &mut self.state)?;
        if !crate::sse::send_all(events, event_sender).await {
            return Ok(Step::ReceiverGone);
        }
        Ok(Step::Continue)
    }
}

/// [`schema::gemini_schema`], for the sweep of every built-in tool's schema in the crate that holds
/// the tools.
#[cfg(any(test, feature = "testing"))]
pub fn gemini_schema_for_test(schema: &serde_json::Value) -> serde_json::Value {
    schema::gemini_schema(schema)
}

#[cfg(test)]
mod tests;
