//! Google Interactions API encoder + SSE decoder.
//!
//! The protocol, not the backend: [`super::interactions`] owns the endpoint, the key and the
//! profile's settings, and drives this. A conversation is a list of steps on this wire in both
//! directions (`user_input`, `model_output`, `thought`, `function_call`, `function_result`), so the
//! encoder writes the `input` a request sends and the decoder folds the steps a reply streams.
//!
//! `store: false` is set unconditionally because Meka replays the whole conversation every turn and
//! never uses server-side state, and `stream: true` because a whole reply is the stream aggregated.

use meka_base::{
    conversation::{
        ContentBlock, Message, OpaqueReasoning, ProviderFields, ReasoningKind, ResultPart, Role,
        ToolResultContent,
    },
    error::{MekaError, Result},
    stats::TokenUsage,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::SKIP_THOUGHT_SIGNATURE;
use crate::{
    DeferredToolDelivery, SEARCH_ITEM_DESCRIPTION, SEARCH_TOOL_NAME, Stop, StopReason, StreamEvent,
    ToolDefinition, is_discovery_tool, search_tool_parameters,
    sse::{End, Step},
};

/// The JSON body POSTed to `/interactions` for one completion: the Meka internal `Message` /
/// `ContentBlock` shape as `input` steps, with the three `generation_config` keys Meka writes, each
/// only when it has a value.
///
/// A thought goes back signed to `replays_thoughts_from` alone, the origin of the endpoint the
/// request goes to: a signature is a blob only its issuer can open.
///
/// Under [`DeferredToolDelivery::Searched`] the endpoint's own `tool_search` is declared with
/// client execution in place of Meka's two discovery tools, `deferred_tools` are declared nowhere,
/// and a result of that item carries the definitions of the tools it referenced, since only that
/// result makes a tool callable without the array changing. A call of the item is a
/// `function_call` step like any other. Under any other delivery the request is the one a wire
/// that appends sends.
#[allow(clippy::too_many_arguments, reason = "one argument per request field")]
pub(super) fn build_request_body(
    delivery: DeferredToolDelivery,
    deferred_tools: &[ToolDefinition],
    model: &str,
    system_prompt: &str,
    messages: &[Message],
    tools: &[ToolDefinition],
    thinking_level: Option<&str>,
    thinking_summaries: bool,
    max_output_tokens: Option<u64>,
    replays_thoughts_from: Option<&str>,
) -> serde_json::Value {
    // What a result of the endpoint's search item loads from; nothing where the wire has no such
    // item, and `tool_search` is Meka's function.
    let loadable = (delivery == DeferredToolDelivery::Searched).then_some(Loadable {
        tools,
        deferred_tools,
    });
    let mut steps = Vec::with_capacity(messages.len());
    // The name of each call by its id, as far as the conversation has come.
    let mut call_names: std::collections::HashMap<&str, &str> = std::collections::HashMap::new();
    let mut declares_in_a_result = false;
    for message in messages {
        match message.role {
            Role::User => {
                declares_in_a_result |=
                    encode_user_message(message, &call_names, loadable.as_ref(), &mut steps);
            }
            Role::Assistant => {
                encode_assistant_message(message, replays_thoughts_from, &mut steps);
                call_names.extend(super::calls_of(message));
            }
        }
    }

    let mut body = serde_json::Map::from_iter([
        ("model".into(), serde_json::json!(model)),
        ("input".into(), serde_json::json!(steps)),
        ("store".into(), serde_json::json!(false)),
        ("stream".into(), serde_json::json!(true)),
    ]);

    if !system_prompt.is_empty() {
        body.insert(
            "system_instruction".into(),
            serde_json::Value::String(system_prompt.to_string()),
        );
    }

    let declared = encode_tools(tools, deferred_tools, delivery, declares_in_a_result);
    if !declared.is_empty() {
        body.insert("tools".into(), serde_json::Value::Array(declared));
    }

    let mut generation_config = serde_json::Map::new();
    if let Some(thinking_level) = thinking_level {
        generation_config.insert("thinking_level".into(), serde_json::json!(thinking_level));
    }
    if thinking_summaries {
        generation_config.insert("thinking_summaries".into(), serde_json::json!("auto"));
    }
    if let Some(max_output_tokens) = max_output_tokens {
        generation_config.insert(
            "max_output_tokens".into(),
            serde_json::json!(max_output_tokens),
        );
    }
    if !generation_config.is_empty() {
        body.insert(
            "generation_config".into(),
            serde_json::Value::Object(generation_config),
        );
    }

    serde_json::Value::Object(body)
}

/// One function entry of the `tools` array, which is also how a search's result declares a tool.
fn function_declaration(tool: &ToolDefinition) -> serde_json::Value {
    serde_json::json!({
        "type": "function",
        "name": tool.name,
        "description": tool.description,
        "parameters": tool.parameters,
    })
}

/// The endpoint's own search item, declared with client execution so Meka answers it. One door for
/// finding by keyword and loading by name, because only its result declares a tool on this wire
/// without the array changing. Named as Meka's search tool is, so a call of it dispatches there.
fn tool_search_declaration() -> serde_json::Value {
    serde_json::json!({
        "type": "tool_search",
        "execution": "client",
        "name": SEARCH_TOOL_NAME,
        "description": SEARCH_ITEM_DESCRIPTION,
        "parameters": search_tool_parameters(DeferredToolDelivery::Searched),
    })
}

/// The `tools` array. The deferred tools are in it under no delivery: `defer_loading` belongs to
/// the retrieval the endpoint runs itself, and a search the client answers declares a tool in its
/// result.
fn encode_tools(
    tools: &[ToolDefinition],
    deferred_tools: &[ToolDefinition],
    delivery: DeferredToolDelivery,
    declares_in_a_result: bool,
) -> Vec<serde_json::Value> {
    let searched = delivery == DeferredToolDelivery::Searched;
    let mut declared = Vec::with_capacity(tools.len() + 1);
    // The endpoint's search item rides while there is something for it to find, or while a result
    // in the request declares a tool, which a result does only as that item's. With neither it is a
    // tool the model can only call for nothing, and a request that wants words alone (a summary's,
    // which holds no tool for a result to declare) would offer a call in their place.
    if searched && (!deferred_tools.is_empty() || declares_in_a_result) {
        declared.push(tool_search_declaration());
    }
    declared.extend(
        tools
            .iter()
            // The endpoint's search item does both jobs here, under the name of one of Meka's two
            // function tools, which would be a second door whose results declare nothing.
            .filter(|tool| !(searched && is_discovery_tool(&tool.name)))
            .map(function_declaration),
    );
    declared
}

/// The tools a result of the endpoint's search item may declare: every tool the request holds,
/// declared or deferred.
struct Loadable<'a> {
    tools: &'a [ToolDefinition],
    deferred_tools: &'a [ToolDefinition],
}

impl Loadable<'_> {
    /// The declarations of the tools `content` references, in its order. A name the request no
    /// longer holds (a server withdrew it) is left out.
    fn declarations(&self, content: &[ToolResultContent]) -> Vec<serde_json::Value> {
        content
            .iter()
            .filter_map(|item| match item {
                ToolResultContent::ToolReference { tool_name } => self
                    .tools
                    .iter()
                    .chain(self.deferred_tools)
                    .find(|tool| &tool.name == tool_name)
                    .map(function_declaration),
                _ => None,
            })
            .collect()
    }
}

/// A `text` content part, or `None` for no words: the endpoint rejects a text part holding an empty
/// string (`Missing text in content of type text.`), in a prompt and in a reply alike.
fn text_part(text: &str) -> Option<serde_json::Value> {
    (!text.is_empty()).then(|| serde_json::json!({"type": "text", "text": text}))
}

/// An `image` content part. Shared by the user-message and tool-result encoders.
fn image_part(source: &meka_base::image::ImageSource) -> serde_json::Value {
    match source.base64_data() {
        Some(data) => serde_json::json!({
            "type": "image",
            "mime_type": source.media_type(),
            "data": data,
        }),
        None => serde_json::json!({
            "type": "text",
            "text": meka_base::image::UNRESOLVED_IMAGE_PLACEHOLDER,
        }),
    }
}

/// The `result` field of a `function_result` step: a plain string, or a list of content parts when
/// the result holds an image, to preserve it.
fn function_result_content(content: &[ToolResultContent]) -> serde_json::Value {
    let has_image = content
        .iter()
        .any(|item| matches!(item, ToolResultContent::Image { .. }));

    if !has_image {
        return serde_json::Value::String(ContentBlock::tool_result_text_content(content));
    }

    content
        .iter()
        .filter_map(|item| match item.wire_part() {
            ResultPart::Text(text) => text_part(&text),
            ResultPart::Image(source) => Some(image_part(source)),
            ResultPart::ToolReference(tool_name) => text_part(tool_name),
        })
        .collect()
}

/// The steps of a user message, and whether a result among them declares a tool.
fn encode_user_message(
    message: &Message,
    call_names: &std::collections::HashMap<&str, &str>,
    loadable: Option<&Loadable<'_>>,
    steps: &mut Vec<serde_json::Value>,
) -> bool {
    let mut parts: Vec<serde_json::Value> = Vec::new();
    let mut declares = false;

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
            | ContentBlock::Resource { .. } => {
                parts.extend(block.model_text().and_then(|text| text_part(&text)));
            }
            // No model gate; a model that reads no images returns a clear error.
            ContentBlock::Image { source } => parts.push(image_part(source)),
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
                ..
            } => {
                let mut step = serde_json::Map::from_iter([
                    ("type".into(), serde_json::json!("function_result")),
                    ("call_id".into(), serde_json::json!(tool_use_id)),
                ]);
                // The endpoint requires the name, and a result whose call the conversation does not
                // hold has none Meka could give.
                let name = call_names.get(tool_use_id.as_str()).copied();
                if let Some(name) = name {
                    step.insert("name".into(), serde_json::json!(name));
                }
                let declarations = match loadable {
                    Some(loadable) if name == Some(SEARCH_TOOL_NAME) => {
                        loadable.declarations(content)
                    }
                    _ => Vec::new(),
                };
                if declarations.is_empty() {
                    // A search that declares nothing (what a keyword search found, why a load was
                    // refused, a reference to a tool that is gone) answers as any function does:
                    // `result` is a list of declarations or what a function returned, and an empty
                    // list says neither.
                    step.insert("result".into(), function_result_content(content));
                } else {
                    declares = true;
                    step.insert("result".into(), serde_json::Value::Array(declarations));
                    // A list of declarations has no place for anything else, so what the search
                    // said in words beside them follows as part of the message.
                    parts.extend(content.iter().filter_map(|item| match item.wire_part() {
                        ResultPart::Text(text) => text_part(&text),
                        ResultPart::Image(_) | ResultPart::ToolReference(_) => None,
                    }));
                }
                if *is_error {
                    step.insert("is_error".into(), serde_json::Value::Bool(true));
                }
                steps.push(serde_json::Value::Object(step));
            }
            // ToolUse / Thinking on a user message would be malformed; ignore defensively to match
            // the other encoders' behavior.
            ContentBlock::Thinking { .. }
            | ContentBlock::RedactedThinking { .. }
            | ContentBlock::ToolUse { .. }
            | ContentBlock::Refusal { .. }
            | ContentBlock::Unrecognized { .. } => {}
        }
    }

    // One step for everything the message says, behind its results: the endpoint takes the results
    // of a reply's calls together, and what a person said beside them after.
    if !parts.is_empty() {
        steps.push(serde_json::json!({"type": "user_input", "content": parts}));
    }
    declares
}

/// A `thought` step: its signature when it goes back signed, and the summary it showed.
fn thought_step(signature: Option<&str>, summary: Vec<serde_json::Value>) -> serde_json::Value {
    let mut step = serde_json::Map::from_iter([("type".into(), serde_json::json!("thought"))]);
    if let Some(signature) = signature {
        step.insert("signature".into(), serde_json::json!(signature));
    }
    if !summary.is_empty() {
        step.insert("summary".into(), serde_json::Value::Array(summary));
    }
    serde_json::Value::Object(step)
}

/// Encode one assistant turn as steps, in the order its blocks arrived: the calls of one reply stay
/// together behind their thought, which is the order the endpoint requires and the one the
/// conversation holds.
fn encode_assistant_message(
    message: &Message,
    replays_thoughts_from: Option<&str>,
    steps: &mut Vec<serde_json::Value>,
) {
    // Whether a signed thought has been written for this message, which its calls stand behind.
    // Kept by message, never by turn, so what an earlier message encodes to does not change as the
    // conversation grows.
    let mut signed = false;
    for block in &message.content {
        match block {
            ContentBlock::Text { text, .. } | ContentBlock::Refusal { text, .. } => {
                if let Some(part) = text_part(text) {
                    steps.push(serde_json::json!({"type": "model_output", "content": [part]}));
                }
            }
            // A thought goes back with its signature to the endpoint that issued it, wherever it
            // sits: the endpoint takes one with nothing after it. Any other reasoning goes as the
            // summary it showed, unsigned, and its raw text, which this wire has no slot for, not
            // at all.
            ContentBlock::Thinking { parts, opaque, .. } => {
                let signature = super::replayed_signature(opaque.as_ref(), replays_thoughts_from);
                let summary: Vec<serde_json::Value> = parts
                    .iter()
                    .filter(|part| part.kind == ReasoningKind::Summary)
                    .filter_map(|part| text_part(&part.text))
                    .collect();
                if signature.is_some() || !summary.is_empty() {
                    signed |= signature.is_some();
                    steps.push(thought_step(signature, summary));
                }
            }
            ContentBlock::ToolUse {
                id,
                name,
                input: arguments,
                ..
            } => {
                // A call no thought of this endpoint's leads is one it did not generate, or one
                // whose thought it did not sign for it: Google's placeholder stands in, once for
                // all the calls of the message.
                if !signed {
                    steps.push(thought_step(Some(SKIP_THOUGHT_SIGNATURE), Vec::new()));
                    signed = true;
                }
                steps.push(serde_json::json!({
                    "type": "function_call",
                    "id": id,
                    "name": name,
                    "arguments": arguments,
                }));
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
}

/// What [`process_event`] carries between frames: the steps in progress, by the index the wire
/// addresses each by, and what the interaction has said of itself.
#[derive(Default)]
pub(super) struct SseState {
    /// The steps open now, by `index`.
    steps: std::collections::BTreeMap<u64, OpenStep>,
    /// Whether the stream opened any step, which makes what it sent the reply rather than the
    /// terminal interaction's `steps`; see [`Self::finish_from_steps`].
    sent_a_step: bool,
    /// The place the events returned so far are of; see [`StreamEvent::Place`].
    place: u64,
    /// Whether the reply held a function call, which ends it for its tools whether the endpoint
    /// reports `requires_action` or `completed`.
    held_a_call: bool,
    /// Once `interaction.completed` has been processed the reply is whole, and the stream ending
    /// after it is no cut.
    pub(super) finished: bool,
    /// The origin of the endpoint answering, which every thought it signs records.
    pub(super) origin: Option<String>,
    /// The fields Meka's request set, which the interaction object restates and which are not the
    /// interaction's own to record.
    pub(super) restated: Vec<String>,
    /// What a failed interaction states of itself, its usage and fields, told ahead of its failure
    /// so the partial reply keeps them.
    told_before_failing: Vec<StreamEvent>,
    /// The interaction's own fields as last stated, which [`Self::interaction_events`] are told
    /// with.
    fields: Option<ProviderFields>,
    /// Events of the interaction itself that Meka reads nothing from, each as it came under its
    /// type, several of one type as a list. They are the interaction's, not its steps', so the
    /// reply's record keeps them beside its fields rather than in its content.
    interaction_events: ProviderFields,
}

/// A step between its `step.start` and its `step.stop`.
struct OpenStep {
    kind: StepKind,
    /// Deltas of a type the step does not take, kept whole after the step so its block is not
    /// split.
    unread: Vec<serde_json::Value>,
}

/// What an open step is, with what its end needs. Each kind Meka reads keeps the fields of its
/// start step that its block does not hold.
enum StepKind {
    /// A thought: whether its summary has begun, and the signature it has stated.
    Thought {
        summarized: bool,
        signature: Option<String>,
        fields: Option<ProviderFields>,
    },
    /// A function call: its arguments as they streamed, `None` until a delta comes, and as the
    /// start step stated them.
    Call {
        id: String,
        name: String,
        streamed: Option<String>,
        stated: Option<serde_json::Value>,
        fields: Option<ProviderFields>,
    },
    /// A model output.
    Output { fields: Option<ProviderFields> },
    /// A step of a type Meka reads nothing from, whose frames are kept as they come.
    Other,
}

/// The fields of the interaction object that are the interaction's own: all but its steps, which
/// the reply holds, its model, how it ended and what it spent, which the reply's record holds, and
/// what restates the request. `service_tier` is the interaction's even when the request set it: it
/// is the tier actually used, which may differ from the one asked for.
fn interaction_fields(
    interaction: &serde_json::Value,
    restated: &[String],
) -> Option<ProviderFields> {
    let fields: ProviderFields = interaction
        .as_object()?
        .iter()
        .filter(|(key, _)| {
            !["steps", "model", "status", "usage"].contains(&key.as_str())
                && (*key == "service_tier" || !restated.contains(key))
        })
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    (!fields.is_empty()).then_some(fields)
}

/// The words of `content` when it is a `text` content, the one kind Meka reads words from.
fn text_of(content: &serde_json::Value) -> Option<&str> {
    match content.get("type").and_then(serde_json::Value::as_str) {
        Some("text") => content.get("text").and_then(serde_json::Value::as_str),
        _ => None,
    }
}

/// The entries `object` lists under `key`: a start step's contents, an interaction's steps.
fn entries_of<'a>(
    object: &'a serde_json::Value,
    key: &str,
) -> impl Iterator<Item = &'a serde_json::Value> {
    object
        .get(key)
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
}

/// The events that add `words` to a thought's summary, which is one part: the deltas of a summary
/// are increments of one text, as the same reply unstreamed states it. The part opens ahead of its
/// first words, and `summarized` records that it has.
fn summary_words(summarized: &mut bool, words: &str) -> Vec<StreamEvent> {
    if words.is_empty() {
        return Vec::new();
    }
    let mut events = Vec::with_capacity(2);
    if !std::mem::replace(summarized, true) {
        events.push(StreamEvent::ThinkingPart {
            kind: ReasoningKind::Summary,
            number: None,
        });
    }
    events.push(StreamEvent::ThinkingDelta(words.to_string()));
    events
}

/// Which frame this is: the payload's `event_type`, falling back to the SSE `event:` line. The
/// endpoint sends both, and a gateway behind `base_url` may relay bare `data:` frames.
fn frame_name<'a>(data: &'a serde_json::Value, event_name: &'a str) -> &'a str {
    data.get("event_type")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(event_name)
}

impl SseState {
    /// Add `events` of the step at `index` to `out`, saying first which step they are of when the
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

    /// Keep `frame`, a step event Meka reads nothing from, as it came: at the place it names, or,
    /// naming none, where the events before it were.
    fn keep_unread(
        &mut self,
        index: Option<u64>,
        frame: &serde_json::Value,
        out: &mut Vec<StreamEvent>,
    ) {
        self.at(
            index.unwrap_or(self.place),
            vec![StreamEvent::Unrecognized(frame.clone())],
            out,
        );
    }

    /// The interaction's fields to tell, `stated` by the interaction object when it states them,
    /// with the interaction's own events beside them.
    fn fields_with(&mut self, stated: Option<ProviderFields>) -> Option<StreamEvent> {
        if let Some(stated) = stated {
            self.fields = Some(stated);
        }
        let mut fields = self.fields.clone().unwrap_or_default();
        fields.extend(self.interaction_events.clone());
        (!fields.is_empty()).then_some(StreamEvent::ResponseFields(fields))
    }

    /// Keep `frame`, an event of a type Meka reads nothing from, as the interaction's own: its
    /// record keeps it under the event's type.
    fn keep_event(&mut self, name: &str, frame: &serde_json::Value, out: &mut Vec<StreamEvent>) {
        let kept = match self.interaction_events.remove(name) {
            None => frame.clone(),
            Some(serde_json::Value::Array(mut frames)) => {
                frames.push(frame.clone());
                serde_json::Value::Array(frames)
            }
            Some(earlier) => serde_json::json!([earlier, frame]),
        };
        self.interaction_events.insert(name.to_string(), kept);
        out.extend(self.fields_with(None));
    }

    /// Open `step` at `index`, with what its start step already holds: a thought's summary so far
    /// and its signature, a model output's text. A repeated index closes the step open there first,
    /// as one that never finished. `kept` is what stands for a step Meka reads nothing from: the
    /// frame that started it, or the step itself where the terminal interaction states it whole.
    fn open_step(
        &mut self,
        index: u64,
        step: &serde_json::Value,
        kept: &serde_json::Value,
        out: &mut Vec<StreamEvent>,
    ) {
        if let Some(earlier) = self.steps.remove(&index) {
            self.close_unfinished(index, earlier, out);
        }
        self.sent_a_step = true;
        let text = |key: &str| {
            step.get(key)
                .and_then(serde_json::Value::as_str)
                .filter(|text| !text.is_empty())
                .map(str::to_string)
        };
        let fields_beyond = |held: &[&str]| {
            step.as_object()
                .and_then(|step| crate::fields_beyond(step, held))
        };
        let mut events = Vec::new();
        let kind = match step.get("type").and_then(serde_json::Value::as_str) {
            Some("thought") => {
                events.push(StreamEvent::ThinkingProgress {
                    estimated_tokens: None,
                });
                let mut summarized = false;
                for content in entries_of(step, "summary") {
                    match text_of(content) {
                        Some(words) => events.extend(summary_words(&mut summarized, words)),
                        None => events.push(StreamEvent::Unrecognized(content.clone())),
                    }
                }
                StepKind::Thought {
                    summarized,
                    signature: text("signature"),
                    fields: fields_beyond(&["type", "signature", "summary"]),
                }
            }
            Some("function_call") => match (text("id"), text("name")) {
                (Some(id), Some(name)) => {
                    self.held_a_call = true;
                    events.push(StreamEvent::ToolUseStart {
                        id: id.clone(),
                        name: name.clone(),
                    });
                    StepKind::Call {
                        id,
                        name,
                        streamed: None,
                        stated: step.get("arguments").cloned(),
                        fields: fields_beyond(&["type", "id", "name", "arguments"]),
                    }
                }
                // A call that names no id or no name is in a shape the wire does not define, kept
                // as it came and never run.
                _ => {
                    events.push(StreamEvent::Unrecognized(kept.clone()));
                    StepKind::Other
                }
            },
            Some("model_output") => {
                for content in entries_of(step, "content") {
                    match text_of(content) {
                        Some("") => {}
                        Some(words) => events.push(StreamEvent::TextDelta(words.to_string())),
                        None => events.push(StreamEvent::Unrecognized(content.clone())),
                    }
                }
                StepKind::Output {
                    fields: fields_beyond(&["type", "content"]),
                }
            }
            _ => {
                events.push(StreamEvent::Unrecognized(kept.clone()));
                StepKind::Other
            }
        };
        self.steps.insert(index, OpenStep {
            kind,
            unread: Vec::new(),
        });
        self.at(index, events, out);
    }

    /// Fold a `step.delta` into the step its index names. A delta of a type its step does not take
    /// is kept as it came after the step, and one for a step that is not open where it arrives.
    fn step_delta(&mut self, frame: &serde_json::Value, out: &mut Vec<StreamEvent>) {
        let index = frame.get("index").and_then(serde_json::Value::as_u64);
        let delta = frame.get("delta").unwrap_or(&serde_json::Value::Null);
        let text = |key: &str| delta.get(key).and_then(serde_json::Value::as_str);
        match index.and_then(|index| Some((index, self.steps.get_mut(&index)?))) {
            Some((index, step)) => {
                let read = match (
                    &mut step.kind,
                    delta.get("type").and_then(serde_json::Value::as_str),
                ) {
                    (StepKind::Thought { summarized, .. }, Some("thought_summary")) => delta
                        .get("content")
                        .and_then(text_of)
                        .map(|words| summary_words(summarized, words)),
                    (StepKind::Thought { signature, .. }, Some("thought_signature")) => {
                        text("signature").map(|stated| {
                            if !stated.is_empty() {
                                *signature = Some(stated.to_string());
                            }
                            Vec::new()
                        })
                    }
                    (StepKind::Call { streamed, .. }, Some("arguments_delta")) => text("arguments")
                        .map(|fragment| {
                            streamed.get_or_insert_default().push_str(fragment);
                            vec![StreamEvent::ToolArgumentsDelta(fragment.to_string())]
                        }),
                    (StepKind::Output { .. }, Some("text")) => text("text").map(|words| {
                        if words.is_empty() {
                            Vec::new()
                        } else {
                            vec![StreamEvent::TextDelta(words.to_string())]
                        }
                    }),
                    _ => None,
                };
                match read {
                    Some(events) => self.at(index, events, out),
                    None => step.unread.push(frame.clone()),
                }
            }
            None => self.keep_unread(index, frame, out),
        }
        if let Some(usage) = frame
            .get("metadata")
            .and_then(|metadata| metadata.get("total_usage"))
            .filter(|usage| usage.is_object())
        {
            out.push(StreamEvent::Usage(usage_from(usage)));
        }
    }

    /// Close the step a `step.stop` names as it stands. A stop for a step that is not open is kept
    /// as it came.
    fn stop_step(&mut self, frame: &serde_json::Value, out: &mut Vec<StreamEvent>) {
        let index = frame.get("index").and_then(serde_json::Value::as_u64);
        match index.and_then(|index| Some((index, self.steps.remove(&index)?))) {
            Some((index, step)) => {
                let events = self.finished(step);
                self.at(index, events, out);
            }
            None => self.keep_unread(index, frame, out),
        }
        if let Some(usage) = frame.get("usage").filter(|usage| usage.is_object()) {
            out.push(StreamEvent::Usage(usage_from(usage)));
        }
    }

    /// The events that finish `step` as its stop finds it: its block, then what it received unread.
    fn finished(&self, step: OpenStep) -> Vec<StreamEvent> {
        let mut events = match step.kind {
            StepKind::Thought {
                signature, fields, ..
            } => vec![StreamEvent::ThinkingComplete {
                opaque: signature.map(|signature| OpaqueReasoning::ThoughtSignature {
                    signature,
                    origin: self.origin.clone(),
                }),
                provider_fields: fields,
            }],
            StepKind::Call {
                id,
                name,
                streamed,
                stated,
                fields,
            } => {
                // The arguments stream as the text of a JSON object; a call that streamed none
                // states them whole on its start step, as the object itself. One that states none
                // there either is in a shape the protocol does not define, since a call's step
                // requires them, and running it on `{}` would be a call the model never made.
                let arguments = match (streamed, stated) {
                    (Some(streamed), _) => crate::finalize_tool_arguments(&name, &streamed),
                    (None, Some(stated)) if !stated.is_null() => {
                        crate::finalize_tool_arguments(&name, &stated.to_string())
                    }
                    (None, _) => crate::arguments_from_reply(&name, None),
                };
                vec![crate::call_event(id, name, arguments, fields)]
            }
            StepKind::Output { fields } => vec![StreamEvent::TextEnd {
                provider_fields: fields,
            }],
            StepKind::Other => Vec::new(),
        };
        events.extend(step.unread.into_iter().map(StreamEvent::Unrecognized));
        events
    }

    /// Close `step`, open at `index`, as one that never finished: its text as it stands, a thought
    /// unsigned, since a signature is whole only once its step stops, a call refused with the
    /// arguments that had streamed.
    fn close_unfinished(&mut self, index: u64, step: OpenStep, out: &mut Vec<StreamEvent>) {
        let mut events = match step.kind {
            StepKind::Thought { .. } => vec![StreamEvent::ThinkingComplete {
                opaque: None,
                provider_fields: None,
            }],
            StepKind::Call {
                id, name, streamed, ..
            } => vec![StreamEvent::ToolCallRefused {
                id,
                name,
                unparsed: crate::unfinished_call(streamed.unwrap_or_default()),
                provider_fields: None,
            }],
            StepKind::Output { .. } => vec![StreamEvent::TextEnd {
                provider_fields: None,
            }],
            StepKind::Other => Vec::new(),
        };
        events.extend(step.unread.into_iter().map(StreamEvent::Unrecognized));
        self.at(index, events, out);
    }

    /// Hand over what the steps still open hold, in index order: the stream broke off before they
    /// were done. What they streamed has been told as it arrived, and the fold closes each as it
    /// stands.
    fn release_open(&mut self, out: &mut Vec<StreamEvent>) {
        for (index, step) in std::mem::take(&mut self.steps) {
            let events = step
                .unread
                .into_iter()
                .map(StreamEvent::Unrecognized)
                .collect();
            self.at(index, events, out);
        }
    }

    /// Take the terminal interaction's `steps` as the reply when the stream sent no step, each as a
    /// reply to the same request unstreamed states it: whole.
    fn finish_from_steps(&mut self, interaction: &serde_json::Value, out: &mut Vec<StreamEvent>) {
        if self.sent_a_step {
            return;
        }
        for (index, step) in (0_u64..).zip(entries_of(interaction, "steps")) {
            self.open_step(index, step, step, out);
            if let Some(open) = self.steps.remove(&index) {
                let events = self.finished(open);
                self.at(index, events, out);
            }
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
        "interaction.created" => {
            let interaction = data.get("interaction");
            if let Some(model) = interaction
                .and_then(|interaction| interaction.get("model"))
                .and_then(serde_json::Value::as_str)
                .filter(|model| !model.is_empty())
            {
                out.push(StreamEvent::Model(model.to_string()));
            }
            // Told as soon as it is known, so a reply cut short keeps it; the terminal event's
            // interaction is the whole of it.
            let stated = interaction
                .and_then(|interaction| interaction_fields(interaction, &state.restated));
            out.extend(state.fields_with(stated));
        }

        "interaction.status_update" => {
            if let Some(usage) = data.get("usage").filter(|usage| usage.is_object()) {
                out.push(StreamEvent::Usage(usage_from(usage)));
            }
        }

        "step.start" => {
            match (
                data.get("index").and_then(serde_json::Value::as_u64),
                data.get("step"),
            ) {
                (Some(index), Some(step)) => state.open_step(index, step, data, &mut out),
                (index, _) => state.keep_unread(index, data, &mut out),
            }
        }
        "step.delta" => state.step_delta(data, &mut out),
        "step.stop" => state.stop_step(data, &mut out),

        "interaction.completed" => {
            state.finished = true;
            let interaction = data.get("interaction").unwrap_or(&serde_json::Value::Null);
            let status = interaction
                .get("status")
                .and_then(serde_json::Value::as_str);
            let usage = interaction
                .get("usage")
                .filter(|usage| usage.is_object())
                .map(|usage| StreamEvent::Usage(usage_from(usage)));
            let stated = interaction_fields(interaction, &state.restated);
            if status == Some("failed") {
                state.told_before_failing.extend(usage);
                let fields = state.fields_with(stated);
                state.told_before_failing.extend(fields);
                let error = interaction.get("error").filter(|error| !error.is_null());
                return Err(MekaError::StreamError(match error {
                    Some(error) => format!(
                        "the interaction failed: {}",
                        meka_base::error::bounded_upstream_body(&error.to_string())
                    ),
                    None => "the interaction failed".to_string(),
                }));
            }
            state.finish_from_steps(interaction, &mut out);
            for (index, step) in std::mem::take(&mut state.steps) {
                state.close_unfinished(index, step, &mut out);
            }
            out.extend(usage);
            out.extend(state.fields_with(stated));
            out.push(StreamEvent::MessageEnd {
                stop: interaction_stop(status, state.held_a_call),
            });
        }

        // The stream's own error frame: the request died rather than the interaction.
        "error" => {
            // The message carries the error cut to a bound, so the frame itself goes to the log.
            tracing::debug!("Interactions error frame: {data}");
            let error = data
                .get("error")
                .filter(|error| error.is_object())
                .unwrap_or(data);
            return Err(meka_base::error::provider_stream_error_object(
                error,
                "the endpoint reported an error in the stream",
            ));
        }

        other => {
            tracing::debug!("Interactions SSE event Meka reads nothing from: {other}");
            state.keep_event(other, data, &mut out);
        }
    }
    Ok(out)
}

/// A `usage` object as the agent counts it. The wire folds the cached tokens into the input and
/// counts thought tokens apart from the output, where the agent counts each input tier once and
/// thinking as output; what the endpoint's own tools read is input beside the request's.
fn usage_from(usage: &serde_json::Value) -> TokenUsage {
    tracing::debug!("interactions usage: {usage}");
    let field = |key: &str| {
        usage
            .get(key)
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0)
    };
    let input = field("total_input_tokens");
    let cached = field("total_cached_tokens").min(input);
    // Saturating, as every sum of counts a peer states is: an endpoint behind `base_url` may state
    // any number.
    TokenUsage {
        input_tokens: (input - cached).saturating_add(field("total_tool_use_tokens")),
        output_tokens: field("total_output_tokens").saturating_add(field("total_thought_tokens")),
        cache_creation_input_tokens: 0,
        cache_read_input_tokens: cached,
    }
}

/// How an interaction ended: its `status` as the word, classed for the loop. One that states none
/// ended as the terminal event itself says, completed.
fn interaction_stop(status: Option<&str>, held_a_call: bool) -> Stop {
    let reason = match status.unwrap_or("completed") {
        "completed" if held_a_call => StopReason::ToolUse,
        "completed" => StopReason::EndTurn,
        "requires_action" => StopReason::ToolUse,
        // `requires_continuation` is a reply that reached the cap of one request with more to say.
        // Meka does not continue a long decode, so it ends where the cap cut it.
        "incomplete" | "requires_continuation" => StopReason::MaxTokens,
        other => {
            tracing::warn!(
                "the Interactions endpoint returned an unrecognized interaction status {other:?}; mapping to Unknown"
            );
            StopReason::Unknown
        }
    };
    Stop {
        reason,
        word: status.map(str::to_string),
        details: None,
    }
}

/// Drive the SSE stream for an Interactions API call. Pulls events off the transport, runs them
/// through [`process_event`], and forwards the resulting [`StreamEvent`]s to the agent.
pub(super) async fn drive_interactions_sse_stream(
    response: reqwest::Response,
    origin: Option<String>,
    restated: Vec<String>,
    event_sender: mpsc::Sender<StreamEvent>,
    cancellation: CancellationToken,
) -> Result<()> {
    let mut protocol = InteractionsStream {
        state: SseState {
            origin,
            restated,
            ..SseState::default()
        },
    };
    let ended = match crate::sse::drive(
        response,
        "Gemini Interactions",
        &event_sender,
        &cancellation,
        &mut protocol,
    )
    .await
    {
        Ok(End::ReceiverGone) => Ok(()),
        Ok(End::Finished | End::Ended) if protocol.state.finished => Ok(()),
        // The stream stopped, at `[DONE]` or with its bytes, without `interaction.completed`.
        // Falling through here would commit a truncated turn as a complete one, with the retry path
        // never consulted.
        Ok(End::Finished | End::Ended) => Err(crate::sse::stream_error(
            &event_sender,
            "the Interactions stream ended before a terminal event".to_string(),
        )
        .await),
        Err(error) => Err(error),
    };
    // What the steps still open hold is handed over after the failure is said, so it goes to the
    // attempt's partial reply and leaves the retry the failure allows.
    let mut held = Vec::new();
    protocol.state.release_open(&mut held);
    for event in held {
        if event_sender.send(event).await.is_err() {
            tracing::trace!("stream event receiver dropped");
            break;
        }
    }
    ended
}

/// The Interactions driver's state between frames: [`process_event`]'s accumulator.
struct InteractionsStream {
    state: SseState,
}

#[async_trait::async_trait]
impl crate::sse::Protocol for InteractionsStream {
    async fn frame(
        &mut self,
        event: eventsource_stream::Event,
        event_sender: &mpsc::Sender<StreamEvent>,
    ) -> Result<Step> {
        // The frame that ends the stream, `event: done`, carries this in place of JSON.
        if event.data == "[DONE]" {
            return Ok(Step::Finished);
        }
        let data = crate::sse::frame_json("Gemini Interactions", &event.data)?;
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
        Ok(Step::Continue)
    }
}

#[cfg(test)]
mod tests;
