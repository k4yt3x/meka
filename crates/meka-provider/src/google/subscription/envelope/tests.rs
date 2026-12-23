//! The envelope is held to the generate requests of the Antigravity CLI 1.6.1's session captured on
//! 2026-12-20: `007`, a conversation's first, `008`, the one after its tool round, and `009`, its
//! second prompt's. What names that session is made up here, in the shapes the client's have: the
//! conversation's ids and the call's id.

use meka_base::conversation::{NudgeKind, ToolResultContent};
use serde_json::json;

use super::*;
use crate::ToolDefinition;

/// A conversation's ids as the client mints them, where Meka derives its trajectory.
const CASCADE: &str = "9467cf17-67d0-4867-8b41-a04852aa6405";
const TRAJECTORY: &str = "6e2a661a-4ab2-4324-ac24-39130acd0614";

/// The system instruction of `007` from its first byte to the end of its identity element.
const CAPTURED_IDENTITY_BLOCK: &str = "<identity>\nYou are Antigravity, a powerful agentic AI assistant designed by the Google Deepmind team.\nYou are working with a USER to solve their task.\nThe USER will send you requests, which you must always prioritize addressing. User requests are enclosed within <USER_REQUEST> tags.\n</identity>";

fn captured_ids() -> Ids {
    let cascade = CASCADE.parse().expect("a uuid");
    Ids {
        cascade,
        trajectory: TRAJECTORY.parse().expect("a uuid"),
    }
}

/// The envelope of the captured requests at `now_millis`: the model the session ran on as its
/// roster lists it.
fn captured_envelope(ids: &Ids, now_millis: i64) -> Envelope<'_> {
    Envelope {
        project: "<project>",
        model: "gemini-4-neon-high",
        model_enum: Some("MODEL_PLACEHOLDER_M532"),
        model_provider: Some("MODEL_PROVIDER_GOOGLE"),
        max_output_tokens: Some(262_144),
        thinking_level: Some(3),
        ids,
        execution: Some(1),
        now_millis,
        replays_signatures_from: Some("https://daily-cloudcode-pa.googleapis.com"),
    }
}

fn user(text: &str) -> Message {
    Message::user(text)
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

fn call(id: &str) -> ContentBlock {
    ContentBlock::ToolUse {
        id: id.to_string(),
        name: "run_command".to_string(),
        input: json!({"CommandLine": "echo hello-from-agy"}),
        unparsed: None,
        provider_fields: None,
    }
}

fn results(ids: &[&str]) -> Message {
    Message {
        role: Role::User,
        content: ids
            .iter()
            .map(|id| ContentBlock::ToolResult {
                tool_use_id: (*id).to_string(),
                content: vec![ToolResultContent::Text {
                    text: "hello-from-agy".to_string(),
                }],
                is_error: false,
                display: None,
            })
            .collect(),
        provider_fields: None,
    }
}

/// The captured conversation as far as `009`'s request: a prompt, a reply that calls, the call's
/// result, the answer, and the second prompt.
fn captured_conversation() -> Vec<Message> {
    vec![
        user("Run the command `echo hello-from-agy` and tell me what it printed."),
        assistant(vec![call("call_19140763745965204770")]),
        results(&["call_19140763745965204770"]),
        assistant(vec![text("It printed:\n\n```\nhello-from-agy\n```")]),
        user("Thanks. Now reply with just the word done."),
    ]
}

fn run_command_tool() -> ToolDefinition {
    ToolDefinition::new(
        "run_command",
        "Run a command.",
        json!({"type": "object", "properties": {"CommandLine": {"type": "string"}}}),
    )
}

/// The keys of an object, in the order it holds them.
fn keys(value: &serde_json::Value) -> Vec<&str> {
    value
        .as_object()
        .expect("an object")
        .keys()
        .map(String::as_str)
        .collect()
}

/// The body's keys are in the order `007.request.txt` holds them, at the top level, in `request`
/// and in `labels`, and everything of it from `labels` on is the capture's text, byte for byte.
#[test]
fn the_body_is_keyed_and_worded_as_the_client_s_first_request() {
    let ids = captured_ids();
    let body = body(
        &captured_envelope(&ids, 1_797_766_799_767),
        "You are Meka.",
        &captured_conversation()[..1],
        generate_content_wire::tools(&[run_command_tool()]).as_ref(),
    );

    assert_eq!(keys(&body), [
        "project",
        "requestId",
        "request",
        "model",
        "userAgent",
        "requestType"
    ]);
    assert_eq!(keys(&body["request"]), [
        "contents",
        "systemInstruction",
        "tools",
        "labels",
        "generationConfig",
        "sessionId",
    ]);
    assert_eq!(keys(&body["request"]["labels"]), [
        "cascade_id",
        "last_step_index",
        "model_enum",
        "request_id",
        "root_cascade_id",
        "trajectory_id",
        "trajectory_source",
        "used_claude",
        "used_claude_conservative",
        "used_non_gemini_model",
    ]);
    assert_eq!(keys(&body["request"]["systemInstruction"]), [
        "role", "parts"
    ]);

    let serialized = body.to_string();
    assert!(
        serialized.starts_with(
            r#"{"project":"<project>","requestId":"agent/9467cf17-67d0-4867-8b41-a04852aa6405/1797766799767/6e2a661a-4ab2-4324-ac24-39130acd0614/1","request":{"contents":[{"role":"user","parts":[{"text":"<USER_REQUEST>\nRun the command `echo hello-from-agy` and tell me what it printed.\n</USER_REQUEST>"}]}],"systemInstruction":{"role":"user","parts":[{"text":"<identity>\nYou are Antigravity, "#
        ),
        "{serialized}"
    );
    assert!(
        serialized.ends_with(
            r#","labels":{"cascade_id":"9467cf17-67d0-4867-8b41-a04852aa6405","last_step_index":"0","model_enum":"MODEL_PLACEHOLDER_M532","request_id":"6e2a661a-4ab2-4324-ac24-39130acd0614-0","root_cascade_id":"9467cf17-67d0-4867-8b41-a04852aa6405","trajectory_id":"6e2a661a-4ab2-4324-ac24-39130acd0614","trajectory_source":"CORTEX_TRAJECTORY_SOURCE_CLI","used_claude":"false","used_claude_conservative":"false","used_non_gemini_model":"false"},"generationConfig":{"maxOutputTokens":262144,"thinkingConfig":{"includeThoughts":true,"thinkingLevel":"HIGH"}},"sessionId":"3006968959769326650"},"model":"gemini-4-neon-high","userAgent":"antigravity","requestType":"agent"}"#
        ),
        "{serialized}"
    );
}

/// A request with no tool leaves `tools` out, and one with none of the roster's numbers leaves out
/// what they would state.
#[test]
fn what_a_request_has_nothing_to_say_in_is_left_out() {
    let ids = captured_ids();
    let body = body(
        &Envelope {
            model_enum: None,
            max_output_tokens: None,
            thinking_level: None,
            ..captured_envelope(&ids, 0)
        },
        "You are Meka.",
        &captured_conversation()[..1],
        None,
    );
    assert_eq!(keys(&body["request"]), [
        "contents",
        "systemInstruction",
        "labels",
        "generationConfig",
        "sessionId",
    ]);
    assert_eq!(
        body["request"]["generationConfig"],
        json!({"thinkingConfig": {"includeThoughts": true}})
    );
    assert!(body["request"]["labels"].get("model_enum").is_none());
}

/// The step a request names is the count of steps the conversation holds, a user message that says
/// something, a reply and each tool result; `last_step_index` is the step before it, and the
/// request id numbers the replies. `1`, `3` and `5` in the capture, as here.
#[test]
fn the_step_and_the_request_number_count_the_conversation() {
    let ids = captured_ids();
    let conversation = captured_conversation();
    let numbered = |held: usize, now_millis: i64| {
        let body = body(
            &captured_envelope(&ids, now_millis),
            "",
            &conversation[..held],
            None,
        );
        (
            body["requestId"].as_str().expect("requestId").to_string(),
            body["request"]["labels"]["last_step_index"].clone(),
            body["request"]["labels"]["request_id"].clone(),
        )
    };
    assert_eq!(
        numbered(1, 1_797_766_799_767),
        (
            format!("agent/{CASCADE}/1797766799767/{TRAJECTORY}/1"),
            json!("0"),
            json!(format!("{TRAJECTORY}-0")),
        )
    );
    assert_eq!(
        numbered(3, 1_797_766_803_274),
        (
            format!("agent/{CASCADE}/1797766803274/{TRAJECTORY}/3"),
            json!("2"),
            json!(format!("{TRAJECTORY}-1")),
        )
    );
    assert_eq!(
        numbered(5, 1_797_766_828_627),
        (
            format!("agent/{CASCADE}/1797766828627/{TRAJECTORY}/5"),
            json!("4"),
            json!(format!("{TRAJECTORY}-2")),
        )
    );

    // Each result of a round is a step of its own, and a message of results alone is no other.
    let parallel = [
        user("Read both."),
        assistant(vec![call("call_1"), call("call_2")]),
        results(&["call_1", "call_2"]),
    ];
    let body = body(&captured_envelope(&ids, 0), "", &parallel, None);
    assert_eq!(
        body["requestId"],
        json!(format!("agent/{CASCADE}/0/{TRAJECTORY}/4"))
    );
}

/// From a conversation's second execution on, the labels name the one before, after `cascade_id`
/// as `009` holds it: an id that follows from the session and the execution's number, so every
/// request of one execution names the same, whatever a compaction left of the conversation. A
/// request of no execution, and one of the first, name none.
#[test]
fn the_labels_name_the_execution_before_from_the_second_on() {
    let ids = captured_ids();
    let conversation = captured_conversation();
    let labels_of = |execution: Option<u64>, messages: &[Message]| {
        body(
            &Envelope {
                execution,
                ..captured_envelope(&ids, 0)
            },
            "",
            messages,
            None,
        )["request"]["labels"]
            .clone()
    };

    for execution in [None, Some(0), Some(1)] {
        assert!(
            labels_of(execution, &conversation)
                .get("last_execution_id")
                .is_none(),
            "{execution:?}"
        );
    }

    let second = labels_of(Some(2), &conversation);
    assert_eq!(
        keys(&second).get(..3),
        Some(["cascade_id", "last_execution_id", "last_step_index"].as_slice())
    );
    assert_eq!(
        second["last_execution_id"],
        json!(ids.execution(1).to_string())
    );
    // The execution's number names it, not what the request carries of the conversation.
    assert_eq!(
        labels_of(Some(2), &conversation[..1])["last_execution_id"],
        second["last_execution_id"]
    );
    assert_eq!(
        labels_of(Some(3), &conversation)["last_execution_id"],
        json!(ids.execution(2).to_string())
    );
    assert_ne!(ids.execution(1), ids.execution(2));
}

/// A nudge is a step, since the model reads it, as a prompt is.
#[test]
fn a_nudge_is_a_step() {
    let ids = captured_ids();
    let conversation = [
        user("Do it."),
        assistant(vec![text("")]),
        Message::nudge_message(NudgeKind::VisibleReply, "Reply in words."),
    ];
    let body = body(&captured_envelope(&ids, 0), "", &conversation, None);
    assert_eq!(
        body["requestId"],
        json!(format!("agent/{CASCADE}/0/{TRAJECTORY}/3"))
    );
}

/// A conversation's first request is the one that holds no reply and does not open on a
/// compaction's summary: the client announces a conversation ahead of that one alone.
#[test]
fn a_conversation_opens_on_a_request_with_no_reply_and_no_summary() {
    let conversation = captured_conversation();
    assert!(opens_a_conversation(&conversation[..1]));
    assert!(opens_a_conversation(&[]));
    assert!(!opens_a_conversation(&conversation[..2]));
    assert!(!opens_a_conversation(&conversation));
    let summarized = Message {
        role: Role::User,
        content: vec![ContentBlock::Summary {
            text: "What came before.".to_string(),
        }],
        provider_fields: None,
    };
    assert!(!opens_a_conversation(&[summarized]));
}

/// The system instruction opens with the client's identity block, byte for byte as `007` carries
/// it, then a blank line and Meka's prompt, with nothing between the two; with no prompt the block
/// goes alone.
#[test]
fn the_system_instruction_opens_with_the_client_s_identity_block() {
    let ids = captured_ids();
    let instruction_of = |system_prompt: &str| {
        let body = body(&captured_envelope(&ids, 0), system_prompt, &[], None);
        assert_eq!(body["request"]["systemInstruction"]["role"], "user");
        let parts = body["request"]["systemInstruction"]["parts"]
            .as_array()
            .expect("parts")
            .clone();
        let [part] = parts.as_slice() else {
            panic!("one part: {parts:?}");
        };
        part["text"].as_str().expect("text").to_string()
    };

    assert_eq!(
        instruction_of("You are Meka.\n\nBe brief."),
        format!("{CAPTURED_IDENTITY_BLOCK}\n\nYou are Meka.\n\nBe brief.")
    );
    assert_eq!(instruction_of(""), CAPTURED_IDENTITY_BLOCK);
}

/// The roster's numeric thinking level goes under the client's name for it, and a number that names
/// no level, or none, leaves the field out.
#[test]
fn a_thinking_level_goes_under_the_client_s_name_for_it() {
    assert_eq!(thinking_level(Some(1)), Some("LOW"));
    assert_eq!(thinking_level(Some(2)), Some("MEDIUM"));
    assert_eq!(thinking_level(Some(3)), Some("HIGH"));
    assert_eq!(thinking_level(Some(100)), Some("XHIGH"));
    assert_eq!(thinking_level(Some(0)), None);
    assert_eq!(thinking_level(Some(4)), None);
    assert_eq!(thinking_level(None), None);

    let ids = captured_ids();
    let config_of = |thinking_level| {
        body(
            &Envelope {
                thinking_level,
                ..captured_envelope(&ids, 0)
            },
            "",
            &[],
            None,
        )["request"]["generationConfig"]["thinkingConfig"]
            .clone()
    };
    assert_eq!(
        config_of(Some(1)),
        json!({"includeThoughts": true, "thinkingLevel": "LOW"})
    );
    assert_eq!(config_of(Some(7)), json!({"includeThoughts": true}));
}

/// The three flags the labels close on say whose model the conversation runs on, as strings, by
/// the vendor the roster names for the model and never by how the model's id is spelled: one of
/// Claude's sets all three, another vendor's the last alone, and a model whose vendor the roster
/// does not state sets none, as one of Google's does.
#[test]
fn the_labels_say_whose_model_the_conversation_runs_on() {
    let ids = captured_ids();
    let flags_of = |model, model_provider| {
        let labels = body(
            &Envelope {
                model,
                model_provider,
                ..captured_envelope(&ids, 0)
            },
            "",
            &[],
            None,
        )["request"]["labels"]
            .clone();
        [
            "used_claude",
            "used_claude_conservative",
            "used_non_gemini_model",
        ]
        .map(|flag| labels[flag].clone())
    };
    let flags = |used: [bool; 3]| used.map(|used| json!(if used { "true" } else { "false" }));
    assert_eq!(
        flags_of("gemini-4-neon-high", Some("MODEL_PROVIDER_GOOGLE")),
        flags([false, false, false])
    );
    assert_eq!(
        flags_of("claude-opus-5-5-high", Some("MODEL_PROVIDER_ANTHROPIC")),
        flags([true, true, true])
    );
    assert_eq!(
        flags_of("gpt-6-astra", Some("MODEL_PROVIDER_OPENAI")),
        flags([false, false, true])
    );
    assert_eq!(
        flags_of("claude-like-name", Some("MODEL_PROVIDER_GOOGLE")),
        flags([false, false, false])
    );
    assert_eq!(
        flags_of("claude-opus-5-5-high", None),
        flags([false, false, false])
    );
}

/// A conversation's ids follow from its session: the cascade is the session, which the labels name
/// as its own root, and the trajectory a random-looking UUID that is another for another session
/// and for an execution.
#[test]
fn a_conversation_s_ids_follow_from_its_session() {
    let session = Uuid::new_v4();
    let ids = Ids::of(session);
    assert_eq!(ids.cascade, session);
    assert_eq!(ids.trajectory.get_version_num(), 4);
    assert_eq!(ids.trajectory.get_variant(), uuid::Variant::RFC4122);
    assert_ne!(ids.trajectory, session);
    assert_ne!(ids.trajectory, Ids::of(Uuid::new_v4()).trajectory);
    assert_ne!(ids.trajectory, ids.execution(1));

    let labels =
        &body(&captured_envelope(&ids, 0), "", &[user("Hello.")], None)["request"]["labels"];
    assert_eq!(labels["cascade_id"], json!(session.to_string()));
    assert_eq!(labels["root_cascade_id"], labels["cascade_id"]);
}

/// A conversation's `sessionId` is the 64-bit FNV-1a hash of its cascade id's text, the UUID in
/// lowercase with its hyphens, read as a signed integer: the same in every process, another for
/// another conversation, and negative where the hash's top bit is set. Pinned by what the
/// algorithm's published parameters give for two made-up ids.
#[test]
fn a_session_id_is_the_hash_of_the_cascade_id_s_text() {
    assert_eq!(
        session_id(CASCADE.parse().expect("a uuid")),
        "3006968959769326650"
    );
    assert_eq!(
        session_id(
            "11111111-2222-4333-8444-555555555555"
                .parse()
                .expect("a uuid")
        ),
        "-2179826075440019614"
    );
}

/// The derivation is pinned by its value for one session: the first sixteen bytes of the SHA-256 of
/// the session id's bytes, the word and a number's decimal digits, marked as a random UUID is. A
/// change to it would rename every conversation an installation has announced.
#[test]
fn a_derived_id_is_pinned_for_a_session() {
    let ids = Ids::of(CASCADE.parse().expect("a uuid"));
    assert_eq!(
        ids.trajectory.to_string(),
        "a12ea710-42e3-4fec-a639-50e5a53446b9"
    );
    assert_eq!(
        ids.execution(1).to_string(),
        "50dcf247-29ea-4e1a-879d-42e8b02cc12f"
    );
    assert_eq!(
        ids.execution(12).to_string(),
        "5c84132d-c5f9-4c8a-8fdc-d316fff7f99d"
    );
}
