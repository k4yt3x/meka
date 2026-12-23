//! What Cloud Code wraps a `generateContent` request in, as the Antigravity CLI writes it: the ids
//! that name the conversation and the request, the step count, the labels, the generation settings,
//! the system instruction with the identity block it opens with, and the body in the client's key
//! order. Pure: the clock, the session and the account's roster entry are handed in.

use meka_base::conversation::{ContentBlock, Message, Role};
use sha2::Digest;
use uuid::Uuid;

use crate::google::generate_content_wire;

/// The element the Antigravity CLI's system instruction opens with, byte for byte as the first
/// generate request of the session captured on 2026-12-20 carries it. Its last line is why a user
/// message is tagged as the client tags its own.
const IDENTITY_BLOCK: &str = "<identity>\n\
    You are Antigravity, a powerful agentic AI assistant designed by the Google Deepmind team.\n\
    You are working with a USER to solve their task.\n\
    The USER will send you requests, which you must always prioritize addressing. User requests \
    are enclosed within <USER_REQUEST> tags.\n\
    </identity>";

/// What the labels name every request of this client as.
const TRAJECTORY_SOURCE: &str = "CORTEX_TRAJECTORY_SOURCE_CLI";

/// The roster's names for the two vendors whose models the labels tell apart, as the roster
/// captured on 2026-12-20 states them.
const GOOGLE_MODEL_PROVIDER: &str = "MODEL_PROVIDER_GOOGLE";
/// See [`GOOGLE_MODEL_PROVIDER`].
const ANTHROPIC_MODEL_PROVIDER: &str = "MODEL_PROVIDER_ANTHROPIC";

/// The ids a conversation's requests carry. The client mints a cascade id per conversation and a
/// trajectory id beside it and stores both; Meka has the session's id and stores nothing more, so
/// the cascade is the session and the trajectory is derived from it.
///
/// Every conversation is its own root, a sub-agent's included. The client's child conversation
/// names its parent's as its root, and with that always carries `parent_cascade_id`,
/// `subagent_type` and `inbound_edges`, the step of its sender that each message from another
/// agent left at. Meka has no such steps: a sub-agent's task is its prompt and its answer a tool's
/// result. A root other than the conversation without those labels is a request the client never
/// sends (its session with a sub-agent captured on 2026-12-23), so a sub-agent's conversation goes
/// as one the client would have begun for itself.
pub(super) struct Ids {
    /// The conversation: the session the request serves, which the labels name as its own root.
    pub(super) cascade: Uuid,
    /// The conversation's trajectory, which the request id, the labels and the announcement to
    /// Cloud Code name.
    pub(super) trajectory: Uuid,
}

impl Ids {
    /// The ids of the conversation of `session`.
    pub(super) fn of(session: Uuid) -> Self {
        Self {
            cascade: session,
            trajectory: derived_id(session, "trajectory", None),
        }
    }

    /// The id of the conversation's `number`th execution, counted from one.
    fn execution(&self, number: u64) -> Uuid {
        derived_id(self.cascade, "execution", Some(number))
    }
}

/// An id that follows from a session's and is the same in every process, with nothing stored: the
/// first sixteen bytes of the SHA-256 of the session id's bytes, `word` and `number`'s digits,
/// marked as a random UUID is, which is what the client's own ids are.
fn derived_id(session: Uuid, word: &str, number: Option<u64>) -> Uuid {
    let mut hasher = sha2::Sha256::new();
    hasher.update(session.as_bytes());
    hasher.update(word.as_bytes());
    if let Some(number) = number {
        hasher.update(number.to_string().as_bytes());
    }
    let mut bytes = [0u8; 16];
    for (slot, byte) in bytes.iter_mut().zip(hasher.finalize()) {
        *slot = byte;
    }
    uuid::Builder::from_random_bytes(bytes).into_uuid()
}

/// What the conversation holds, as the client counts it.
struct Tally {
    /// Its steps: a user message that says something, a reply, and each tool result.
    steps: u64,
    /// The replies it holds, which number the request.
    replies: u64,
}

impl Tally {
    fn of(messages: &[Message]) -> Self {
        let mut tally = Self {
            steps: 0,
            replies: 0,
        };
        for message in messages {
            match message.role {
                Role::Assistant => {
                    tally.steps += 1;
                    tally.replies += 1;
                }
                Role::User => {
                    let results = message
                        .content
                        .iter()
                        .filter(|block| matches!(block, ContentBlock::ToolResult { .. }))
                        .count();
                    tally.steps += u64::try_from(results).unwrap_or(u64::MAX);
                    if generate_content_wire::carries_words_or_images(message) {
                        tally.steps += 1;
                    }
                }
            }
        }
        tally
    }
}

/// The client's name for the roster's numeric thinking level. `LOW` and `HIGH` are captured;
/// `MEDIUM` and `XHIGH` follow the client's names for the roster's other two numbers and are not.
/// Any other number names no level, and the field is left out.
fn thinking_level(level: Option<u64>) -> Option<&'static str> {
    match level? {
        1 => Some("LOW"),
        2 => Some("MEDIUM"),
        3 => Some("HIGH"),
        100 => Some("XHIGH"),
        _ => None,
    }
}

/// Everything of a request that is not the conversation, the prompt or the tools.
pub(super) struct Envelope<'a> {
    /// The account's Cloud Code project.
    pub(super) project: &'a str,
    /// The profile's model, a roster id.
    pub(super) model: &'a str,
    /// The roster's `model` for that id, the enum name the labels carry.
    pub(super) model_enum: Option<&'a str>,
    /// The roster's `modelProvider` for that id: whose model the conversation runs on.
    pub(super) model_provider: Option<&'a str>,
    /// The output cap: the profile's, else the roster's for the model.
    pub(super) max_output_tokens: Option<u64>,
    /// The roster's numeric thinking level for the model.
    pub(super) thinking_level: Option<u64>,
    pub(super) ids: &'a Ids,
    /// The execution the request belongs to, as the client counts one for each run of a
    /// conversation, from one: a session's turn, or a sub-agent's run. `None` for a compaction's
    /// request, for every request of a session whose row numbers nothing, and for a sub-agent's
    /// run whose record could not be read. Such a request names no execution before it:
    /// `last_execution_id` is left out.
    pub(super) execution: Option<u64>,
    /// The request's time, in milliseconds since the Unix epoch.
    pub(super) now_millis: i64,
    /// The origin of the endpoint the request goes to, which alone gets its signatures back.
    pub(super) replays_signatures_from: Option<&'a str>,
}

/// The system instruction's one text: the client's identity block, a blank line, and Meka's prompt;
/// with no prompt the block goes alone. Nothing between the two disowns the block: it is where the
/// model learns that a request sits in `<USER_REQUEST>`, the tags every turn's request goes in.
fn system_instruction(system_prompt: &str) -> String {
    if system_prompt.is_empty() {
        return IDENTITY_BLOCK.to_string();
    }
    format!("{IDENTITY_BLOCK}\n\n{system_prompt}")
}

/// Whether `messages` are a conversation's first request, ahead of which the client announces the
/// conversation: one that holds no reply yet and does not open on a compaction's summary.
pub(super) fn opens_a_conversation(messages: &[Message]) -> bool {
    !messages.iter().any(|message| {
        message.role == Role::Assistant
            || message
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::Summary { .. }))
    })
}

/// The `sessionId` of a conversation's requests, as the client computes it: the 64-bit FNV-1a
/// hash of the cascade id's text, written as a signed decimal. Every request of the client's
/// captured conversations that names a cascade carries the number of that cascade, a sub-agent's
/// included (51 of 51, through 2026-12-23), so a conversation's is one number in every process.
fn session_id(cascade: Uuid) -> String {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let hash = cascade
        .to_string()
        .bytes()
        .fold(OFFSET_BASIS, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(PRIME)
        });
    hash.cast_signed().to_string()
}

/// The `labels` of a request, keys in the client's order: what names the conversation, where the
/// request stands in it by `tally`, and whose model it runs on.
fn labels(envelope: &Envelope<'_>, tally: &Tally) -> serde_json::Map<String, serde_json::Value> {
    let ids = envelope.ids;
    let trajectory = ids.trajectory.to_string();
    // The client's own flags for whose model a conversation runs on, as strings, from the vendor
    // the roster names for the model: a model id's spelling is the roster's to choose. Only a
    // Gemini model's flags are captured, all three `false`.
    let flag = |set: bool| if set { "true" } else { "false" };
    let on_claude = flag(envelope.model_provider == Some(ANTHROPIC_MODEL_PROVIDER));
    let off_gemini = flag(
        envelope
            .model_provider
            .is_some_and(|vendor| vendor != GOOGLE_MODEL_PROVIDER),
    );

    let mut labels = serde_json::Map::new();
    labels.insert(
        "cascade_id".into(),
        serde_json::json!(ids.cascade.to_string()),
    );
    // From the conversation's second execution on, the one before this one.
    if let Some(execution) = envelope.execution.filter(|execution| *execution > 1) {
        labels.insert(
            "last_execution_id".into(),
            serde_json::json!(ids.execution(execution - 1).to_string()),
        );
    }
    labels.insert(
        "last_step_index".into(),
        serde_json::json!(tally.steps.saturating_sub(1).to_string()),
    );
    if let Some(model_enum) = envelope.model_enum {
        labels.insert("model_enum".into(), serde_json::json!(model_enum));
    }
    labels.insert(
        "request_id".into(),
        serde_json::json!(format!("{trajectory}-{}", tally.replies)),
    );
    labels.insert(
        "root_cascade_id".into(),
        serde_json::json!(ids.cascade.to_string()),
    );
    labels.insert("trajectory_id".into(), serde_json::json!(trajectory));
    labels.insert(
        "trajectory_source".into(),
        serde_json::json!(TRAJECTORY_SOURCE),
    );
    labels.insert("used_claude".into(), serde_json::json!(on_claude));
    labels.insert(
        "used_claude_conservative".into(),
        serde_json::json!(on_claude),
    );
    labels.insert(
        "used_non_gemini_model".into(),
        serde_json::json!(off_gemini),
    );
    labels
}

/// The body of one `streamGenerateContent` request, its keys in the order the client writes them.
/// `declared_tools` is the request's `tools` as the wire declares them, when it has any.
pub(super) fn body(
    envelope: &Envelope<'_>,
    system_prompt: &str,
    messages: &[Message],
    declared_tools: Option<&serde_json::Value>,
) -> serde_json::Value {
    let Envelope {
        project,
        model,
        ids,
        ..
    } = envelope;
    let tally = Tally::of(messages);
    let trajectory = ids.trajectory.to_string();
    let cascade = ids.cascade.to_string();

    let mut thinking_config =
        serde_json::Map::from_iter([("includeThoughts".into(), serde_json::Value::Bool(true))]);
    if let Some(level) = thinking_level(envelope.thinking_level) {
        thinking_config.insert("thinkingLevel".into(), serde_json::json!(level));
    }
    let mut generation_config = serde_json::Map::new();
    if let Some(max_output_tokens) = envelope.max_output_tokens {
        generation_config.insert(
            "maxOutputTokens".into(),
            serde_json::json!(max_output_tokens),
        );
    }
    generation_config.insert(
        "thinkingConfig".into(),
        serde_json::Value::Object(thinking_config),
    );

    let mut request = serde_json::Map::new();
    request.insert(
        "contents".into(),
        serde_json::Value::Array(generate_content_wire::contents(
            messages,
            envelope.replays_signatures_from,
        )),
    );
    request.insert(
        "systemInstruction".into(),
        serde_json::json!({
            "role": "user",
            "parts": [{"text": system_instruction(system_prompt)}],
        }),
    );
    if let Some(declared_tools) = declared_tools {
        request.insert("tools".into(), declared_tools.clone());
    }
    request.insert(
        "labels".into(),
        serde_json::Value::Object(labels(envelope, &tally)),
    );
    request.insert(
        "generationConfig".into(),
        serde_json::Value::Object(generation_config),
    );
    request.insert(
        "sessionId".into(),
        serde_json::json!(session_id(ids.cascade)),
    );

    let mut body = serde_json::Map::new();
    body.insert("project".into(), serde_json::json!(project));
    body.insert(
        "requestId".into(),
        serde_json::json!(format!(
            "agent/{cascade}/{}/{trajectory}/{}",
            envelope.now_millis, tally.steps
        )),
    );
    body.insert("request".into(), serde_json::Value::Object(request));
    body.insert("model".into(), serde_json::json!(model));
    body.insert("userAgent".into(), serde_json::json!("antigravity"));
    body.insert("requestType".into(), serde_json::json!("agent"));
    serde_json::Value::Object(body)
}

#[cfg(test)]
mod tests;
