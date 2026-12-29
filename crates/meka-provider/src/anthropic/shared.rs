//! Helpers shared by [`super::messages::AnthropicMessagesProvider`] and
//! [`super::subscription::ClaudeSubscriptionProvider`]. Everything in this module is independent of
//! the authentication scheme: message/tool conversion to the Claude wire format, SSE streaming,
//! response parsing, per-model capability detection, the thinking override, and the one driver
//! both providers send through.

use std::{borrow::Cow, collections::HashSet};

use meka_base::{
    config::ThinkingMode,
    conversation::{ContentBlock, Message, OpaqueReasoning, ResultPart, Role, ToolResultContent},
    error::{MekaError, Result},
    stats::TokenUsage,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::{
    CompletionRequest, Stop, StopReason, StreamEvent, ToolDefinition,
    sse::{End, Step},
};

/// Normalize a Claude-family base URL: trailing slashes, then one trailing `/v1`.
///
/// A Claude base URL is the *host root*, not the versioned prefix. `AnthropicMessagesProvider`
/// appends `/v1/messages` and `/v1/models/{id}`; `ClaudeSubscriptionProvider` appends those and
/// also `/api/oauth/usage`, `/api/oauth/profile` and `/api/oauth/claude_cli/roles`, which sit under
/// a different root entirely. Baking `/v1` into the base would put that second set out of reach, so
/// the root is the only prefix both can share. The OpenAI family has the opposite convention (`/v1`
/// belongs in the base), which is what makes this worth normalizing rather than merely documenting:
/// a gateway serving both APIs publishes one URL per family, and its Anthropic one is routinely
/// written with the `/v1` its OpenAI sibling needs.
///
/// Left alone, that pastes through to `/v1/v1/messages`, which no gateway routes. Stripping it is
/// safe precisely because there is no reading under which it could have been meant: the segment is
/// re-added on every request. Only a *trailing* `/v1` goes, so a base whose path legitimately
/// contains one mid-way (`https://gateway.ai.cloudflare.com/v1/{account}/{gateway}/anthropic`)
/// survives intact.
pub(crate) fn normalize_claude_base_url(url: &str) -> String {
    let trimmed = crate::normalize_base_url(url);
    match trimmed.strip_suffix("/v1") {
        Some(without_version) => {
            // Reports `trimmed`, not `url`: when both steps apply, the slash-trim has already
            // logged `url` -> `trimmed`, so quoting the original again would read as two unrelated
            // rewrites of the same string rather than one chain.
            tracing::debug!(
                "dropped the trailing '/v1' from Claude base URL '{trimmed}'; Meka appends it per request"
            );
            without_version.to_string()
        }
        None => trimmed,
    }
}

// The redaction itself, its stopping point and the refusal live in `crate::budget`, since
// every backend applies them; the constant above is the Anthropic default ceiling they run against.
// The redaction tests live beside the downscale tests, hence the test-only import.
#[cfg(test)]
pub(super) use crate::budget::redact_oldest_images;
pub(super) use crate::budget::serialize_body;

/// Anthropic accepts up to 8000 px per axis on a *single*-image request, but rejects anything over
/// 2000 px on either axis once the request contains more than one image. Every image is downscaled
/// to fit so a session can freely accumulate images without tripping the multi-image cap. Enforced
/// by the Claude backends only; the others need not pay the resize cost.
pub(super) const MAX_IMAGE_DIMENSION_PX: u32 = 2000;

/// Extract a `TokenUsage` from an Anthropic `usage` object, as `message_start` and `message_delta`
/// carry it (`input_tokens`, `output_tokens`, `cache_creation_input_tokens`,
/// `cache_read_input_tokens`). Missing fields default to 0 (older API responses, or providers that
/// don't surface cache stats).
pub(super) fn parse_usage_object(usage: &serde_json::Value) -> TokenUsage {
    tracing::debug!("claude usage: {usage}");
    let field = |key: &str| usage.get(key).and_then(|v| v.as_u64()).unwrap_or(0);
    TokenUsage {
        input_tokens: field("input_tokens"),
        output_tokens: field("output_tokens"),
        cache_creation_input_tokens: field("cache_creation_input_tokens"),
        cache_read_input_tokens: field("cache_read_input_tokens"),
    }
}

/// Parse a `(major, minor)` version out of a Claude model name. The version is written as
/// hyphen-separated digit groups, which sit after the family on the 4.x line (`claude-opus-4-8`)
/// but before it on the 3.x line (`claude-3-5-sonnet`); in both layouts it is the first one or two
/// *short* numeric segments. The trailing date stamp (`-20250514`) is skipped because it has more
/// than two digits. The first short number becomes the major and the next the minor (defaulting to
/// 0); returns `None` when no version-like segment is present.
fn parse_model_version(model: &str) -> Option<(u32, u32)> {
    let mut numbers = model
        .split('-')
        .filter(|segment| {
            !segment.is_empty()
                && segment.len() <= 2
                && segment.bytes().all(|byte| byte.is_ascii_digit())
        })
        .filter_map(|segment| segment.parse::<u32>().ok());
    let major = numbers.next()?;
    let minor = numbers.next().unwrap_or(0);
    Some((major, minor))
}

/// Whether a model name is in the Haiku family.
pub(super) fn model_is_haiku(model: &str) -> bool {
    model.to_ascii_lowercase().contains("haiku")
}

/// Insert the `max_tokens` + `thinking` fields shared by both Claude providers' request bodies.
/// [`ThinkingMode::Adaptive`] gets a fixed 128k ceiling, [`ThinkingMode::Budgeted`] gets
/// `max(budget*2, 32k)` with an explicit budget, and [`ThinkingMode::Off`] a flat 32k. A
/// `max_output_tokens` override (the profile knob) replaces whichever default would otherwise
/// apply; under `Budgeted` it is clamped to stay above `budget_tokens` (the API rejects
/// `max_tokens <= thinking.budget_tokens`).
///
/// The encoding comes from the profile rather than from the model name: this is what a request
/// reaching an arbitrary Anthropic-compatible endpoint needs, since Meka cannot tell which of the
/// two forms that endpoint implements.
///
/// `display` is the backend's to add, through [`with_display`]: `claude-subscription` sends Claude
/// Code's display mode, and `anthropic-messages` sends none, because the display values are a
/// first-party feature an arbitrary endpoint may not implement.
///
/// The `max_tokens` sent when the profile states no `max_output_tokens`: 128000 under adaptive
/// thinking, which is what Claude Code 2.1.357 sends for Opus 5.6 (verified by wire capture), the
/// model `profile add` suggests, and the most every model that takes adaptive thinking accepts;
/// 32000 otherwise, raised to twice the budget under budgeted thinking when that is more. Claude
/// Code reads the figure off a per-model catalog, which in 2.1.334 says the same for the 5.5
/// line, Fable 5.2 and Mythos 5.2 and 64000 for the rest of the line-up;
/// Meka carries one figure rather than that catalog, and the profile's `max_output_tokens` is
/// where a user states another. The API requires the field, so omitting it is not a way to ask
/// for a default.
pub(super) fn insert_thinking_fields(
    body: &mut serde_json::Map<String, serde_json::Value>,
    thinking: ThinkingMode,
    budget_tokens: u64,
    max_output_tokens: Option<u64>,
    display: Option<&str>,
) {
    match thinking {
        ThinkingMode::Adaptive => {
            let max_tokens = max_output_tokens.unwrap_or(128_000);
            body.insert("max_tokens".to_string(), serde_json::json!(max_tokens));
            body.insert(
                "thinking".to_string(),
                with_display(serde_json::json!({ "type": "adaptive" }), display),
            );
        }
        ThinkingMode::Budgeted => {
            let default_max = std::cmp::max(budget_tokens.saturating_mul(2), 32_000);
            // Clamp above the budget so an override that's too small can't produce a 400.
            let max_tokens = max_output_tokens
                .unwrap_or(default_max)
                .max(budget_tokens.saturating_add(1));
            body.insert("max_tokens".to_string(), serde_json::json!(max_tokens));
            body.insert(
                "thinking".to_string(),
                with_display(
                    serde_json::json!({
                        "type": "enabled",
                        "budget_tokens": budget_tokens
                    }),
                    display,
                ),
            );
        }
        ThinkingMode::Off => {
            let max_tokens = max_output_tokens.unwrap_or(32_000);
            body.insert("max_tokens".to_string(), serde_json::json!(max_tokens));
        }
    }
}

/// The thinking object with Claude Code's `display` added when the backend asks for one.
fn with_display(mut thinking: serde_json::Value, display: Option<&str>) -> serde_json::Value {
    if let (Some(display), Some(object)) = (display, thinking.as_object_mut()) {
        object.insert("display".to_string(), serde_json::json!(display));
    }
    thinking
}

/// Mirrors Claude Code's `modelSupportsThinking` (and the equivalent
/// `modelSupportsISP` / `modelSupportsContextManagement`) on the 1P API:
/// any Claude 4+ model. Claude-3.x is excluded.
pub(super) fn model_supports_modern_features(model: &str) -> bool {
    let lower = model.to_ascii_lowercase();
    lower.contains("claude") && !lower.contains("claude-3-")
}

/// Whether a Claude model accepts the `temperature` sampling parameter. Mirrors Claude Code
/// 2.1.284's gate, an **allowlist** of the models released before Opus 4.7, which still accept
/// sampling params: the Claude 3.x line, Opus 4.0/4.1/4.5/4.6, Sonnet 4.0/4.5/4.6, and Haiku 4.5.
/// Everything newer (Opus 4.7 and up, Sonnet 5, Fable/Mythos 5) rejects `temperature` with a 400.
///
/// The allowlist direction is the point: an unrecognized model, which in practice means one newer
/// than this list, resolves to `false` and the parameter is omitted. A denylist would instead send
/// `temperature` to every future model and earn a 400 until the list was updated. Matching is by
/// family + [`parse_model_version`] rather than Claude Code's exact string equality because Meka
/// accepts date-stamped ids (`claude-haiku-4-5-20251001`) as well as canonical ones.
pub(super) fn model_supports_temperature(model: &str) -> bool {
    let lower = model.to_ascii_lowercase();
    if lower.contains("claude-3-") {
        return true;
    }
    let Some(version) = parse_model_version(&lower) else {
        return false;
    };
    if lower.contains("opus") {
        matches!(version, (4, 0) | (4, 1) | (4, 5) | (4, 6))
    } else if lower.contains("sonnet") {
        matches!(version, (4, 0) | (4, 5) | (4, 6))
    } else if lower.contains("haiku") {
        version == (4, 5)
    } else {
        false
    }
}

/// Whether a Claude model accepts `output_config.effort`.
///
/// A denylist mirroring Claude Code 2.1.334's own gate, which excludes the Claude 3.x line, Opus
/// 4.0/4.1, Sonnet 4.0/4.5 and Haiku 4.5 and sends the field to everything else on the first-party
/// endpoint. Same reasoning and same single caller as
/// [`model_supports_mid_conversation_tool_changes`]: an unrecognized name here is one *newer* than
/// the list, and effort is what those models are for.
pub(super) fn model_supports_effort(model: &str) -> bool {
    let lower = model.to_ascii_lowercase();
    if lower.contains("claude-3-") {
        return false;
    }
    let Some(version) = parse_model_version(&lower) else {
        return true;
    };
    if lower.contains("opus") {
        !matches!(version, (4, 0) | (4, 1))
    } else if lower.contains("sonnet") {
        !matches!(version, (4, 0) | (4, 5))
    } else if lower.contains("haiku") {
        version != (4, 5)
    } else {
        true
    }
}

/// The effort `claude-subscription` sends when the profile configures none.
///
/// Claude Code reads a per-model `default_effort` out of a table bundled in its binary and clamps
/// it to what that model accepts. `medium` is what 2.1.357 sends for Opus 5.6, the model `profile
/// add` suggests, and for Sonnet 5.6 (wire captures), and the 2.1.334 table's figure for the 5.5
/// line, Fable 5.2 and Mythos 5.2; Opus 4.7 says `xhigh`, the other entries say `high`, and `high`
/// is what Claude Code falls back to for a model the table gives none.
///
/// One constant, and deliberately not a transcription of that table. A per-model figure would be a
/// fact about someone else's data that goes stale on their release schedule with nothing in the
/// build to notice, and it would buy nothing: the server cannot tell a default Meka chose from a
/// value the user configured, so the only thing a wrong entry could produce is Meka quietly asking
/// for the wrong tier. Anyone who wants a different one sets `effort` on the profile.
pub(super) const DEFAULT_EFFORT: &str = "medium";

/// Whether a Claude model takes Claude Code's per-turn effort statements (the
/// `per-turn-control-2026-07-01` beta).
///
/// An **allowlist**, because that is the direction Claude Code's own gate points: it reads the
/// `per_turn_effort` capability off the model catalog bundled in its binary, and a model the
/// catalog does not list gets nothing. The 2.1.334 catalog grants it to Opus 5.5, Sonnet 5.5,
/// Haiku 5.5, Fable 5.1, Fable 5.2 and Mythos 5.2, and the 2.1.357 captures show the beta on the
/// two models that release adds, Opus 5.6 and Sonnet 5.6. An unrecognized name, which in practice
/// means one newer than this list, resolves to `false` and the beta is omitted, which every model
/// tolerates.
pub(super) fn model_supports_per_turn_effort(model: &str) -> bool {
    let lower = model.to_ascii_lowercase();
    let Some(version) = parse_model_version(&lower) else {
        return false;
    };
    if lower.contains("opus") || lower.contains("sonnet") {
        matches!(version, (5, 5) | (5, 6))
    } else if lower.contains("haiku") {
        version == (5, 5)
    } else if lower.contains("fable") {
        matches!(version, (5, 1) | (5, 2))
    } else if lower.contains("mythos") {
        version == (5, 2)
    } else {
        false
    }
}

/// Whether a Claude model accepts tool changes mid-conversation (the
/// `mid-conversation-tool-changes-2026-07-01` beta).
///
/// A **denylist**, mirroring Claude Code 2.1.334's gate model for model: it reads the
/// `mid_conv_tool_change` capability off its bundled catalog, which withholds it from the Claude
/// 3.x line, Opus 4.0 through 4.7, Sonnet 4.0 through 5.0 and Haiku 4.5, and sends the beta to a
/// model the catalog does not list. An unrecognized name here is one *newer* than the list, which
/// Claude Code sends the beta to, and withholding it would silently drop the tool changes Meka
/// relies on. Safe only because this gate has exactly one caller, `claude-subscription`, whose
/// endpoint is always Anthropic's, so an unrecognized name there is necessarily a real Claude. Do
/// not reach for it from a backend a `base_url` can point anywhere.
pub(super) fn model_supports_mid_conversation_tool_changes(model: &str) -> bool {
    let lower = model.to_ascii_lowercase();
    if lower.contains("claude-3-") {
        return false;
    }
    let Some(version) = parse_model_version(&lower) else {
        return true;
    };
    if lower.contains("opus") {
        !matches!(version, (4, 0) | (4, 1) | (4, 5) | (4, 6) | (4, 7))
    } else if lower.contains("sonnet") {
        !matches!(version, (4, 0) | (4, 5) | (4, 6) | (5, 0))
    } else if lower.contains("haiku") {
        version != (4, 5)
    } else {
        true
    }
}

/// The name of an SSE frame: the `type` the data names, else the `event:` line.
///
/// Anthropic sends both and they agree. A gateway that forwards the data and drops the `event:`
/// line leaves `eventsource-stream` reporting `message`, and dispatching on that alone would
/// discard every frame of a good turn. The Responses driver keys the same way for the same reason.
fn claude_frame_name<'a>(data: &'a serde_json::Value, event_name: &'a str) -> &'a str {
    data.get("type")
        .and_then(|value| value.as_str())
        .unwrap_or(event_name)
}

/// The cache breakpoint a backend puts on the last block it sends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CacheBreakpoint {
    /// `{"type": "ephemeral"}`: the API's own TTL, which needs no beta and which every endpoint
    /// speaking this protocol accepts.
    Ephemeral,
    /// `{"type": "ephemeral", "ttl": "1h"}`, admitted by the `extended-cache-ttl-2025-04-11` beta
    /// the subscription backend sends, and pinned by its captured wire.
    OneHour,
}

impl CacheBreakpoint {
    pub(super) fn value(self) -> serde_json::Value {
        match self {
            Self::Ephemeral => serde_json::json!({"type": "ephemeral"}),
            Self::OneHour => serde_json::json!({"type": "ephemeral", "ttl": "1h"}),
        }
    }

    /// The same breakpoint on the block that opens the cached prefix, with Claude Code's
    /// `scope: "global"` (the `prompt-caching-scope-2026-01-05` beta) so sessions share it.
    pub(super) fn global_scope_value(self) -> serde_json::Value {
        match self {
            Self::Ephemeral => serde_json::json!({"type": "ephemeral", "scope": "global"}),
            Self::OneHour => {
                serde_json::json!({"type": "ephemeral", "ttl": "1h", "scope": "global"})
            }
        }
    }
}

/// An image block for this wire. A base64 source serializes to exactly Anthropic's `source` object;
/// a blob reference the store did not resolve is not an image the API can take, so it goes out as
/// the same placeholder text the OpenAI encoders send, rather than as a shape the API rejects
/// whole.
fn claude_image_block(source: &meka_base::image::ImageSource) -> serde_json::Value {
    match source {
        meka_base::image::ImageSource::Base64 { .. } => serde_json::json!({
            "type": "image",
            "source": source,
        }),
        meka_base::image::ImageSource::Blob { .. } => serde_json::json!({
            "type": "text",
            "text": meka_base::image::UNRESOLVED_IMAGE_PLACEHOLDER,
        }),
    }
}

/// The text block that stands in for an assistant message the encoder left empty, since the API
/// rejects a message with no content.
fn no_message_content() -> serde_json::Value {
    serde_json::json!({
        "type": "text",
        "text": "[No message content]"
    })
}

/// The conversation as the `messages` array of a Claude request, with the cache breakpoint, when
/// the profile sends one, on its last block.
pub(super) fn convert_messages_to_claude_content(
    messages: &[Message],
    breakpoint: Option<CacheBreakpoint>,
) -> Vec<serde_json::Value> {
    let mut claude_messages: Vec<serde_json::Value> = messages
        .iter()
        .map(|message| {
            let role = match message.role {
                Role::User => "user",
                Role::Assistant => "assistant",
            };

            let content: Vec<serde_json::Value> = message
                .content
                .iter()
                .filter_map(|block| {
                    Some(match block {
                        // The turn's context block, a nudge, a note and what arrived for the model
                        // are text on this wire, in the order the message holds them.
                        // A blank one is left out: the API rejects a text block with no
                        // non-whitespace text in it, and a reply that streamed a newline before
                        // it was cut is saved as one.
                        ContentBlock::Text { .. }
                        | ContentBlock::TurnContext { .. }
                        | ContentBlock::Nudge { .. }
                        | ContentBlock::HarnessNote { .. }
                        | ContentBlock::Summary { .. }
                        | ContentBlock::Inbox { .. }
                        | ContentBlock::Scheduled { .. }
                        | ContentBlock::BackgroundReport { .. }
                        | ContentBlock::Invocation { .. }
                        | ContentBlock::Resource { .. }
                        | ContentBlock::Refusal { .. } => {
                            let text = block.model_text()?;
                            if meka_base::text::is_blank(&text) {
                                return None;
                            }
                            let mut text_block = serde_json::json!({
                                "type": "text",
                                "text": text,
                            });
                            // The citations a text block came with go back on it, where the
                            // spec defines them.
                            if let ContentBlock::Text {
                                provider_fields: Some(fields),
                                ..
                            } = block
                                && let Some(citations) = fields
                                    .get("citations")
                                    .filter(|citations| {
                                        citations.as_array().is_some_and(|list| !list.is_empty())
                                    })
                                && let Some(object) = text_block.as_object_mut()
                            {
                                object.insert("citations".to_string(), citations.clone());
                            }
                            text_block
                        }
                        ContentBlock::Image { source } => claude_image_block(source),
                        // Kept for the record; nothing on this wire carries it.
                        ContentBlock::Unrecognized { .. } => return None,
                        ContentBlock::ToolUse { id, name, input, .. } => {
                            serde_json::json!({
                                "type": "tool_use",
                                "id": id,
                                "name": name,
                                "input": input,
                            })
                        }
                        ContentBlock::ToolResult {
                            tool_use_id,
                            content,
                            is_error,
                            ..
                        } => {
                            // A reference goes out as the block the API expands into the tool's
                            // definition only where the result loads it: one made of references
                            // alone, since the API rejects a reference beside anything else.
                            // Elsewhere it goes as the tool's name.
                            let expands = crate::holds_references_alone(content);
                            let content: Vec<serde_json::Value> = content
                                .iter()
                                .filter(|item| {
                                    !matches!(item, ToolResultContent::Text { text } if meka_base::text::is_blank(text))
                                })
                                .map(|item| match item.wire_part() {
                                    ResultPart::Text(text) => {
                                        serde_json::json!({"type": "text", "text": text})
                                    }
                                    ResultPart::Image(source) => claude_image_block(source),
                                    ResultPart::ToolReference(tool_name) if expands => {
                                        serde_json::json!({
                                            "type": "tool_reference",
                                            "tool_name": tool_name,
                                        })
                                    }
                                    ResultPart::ToolReference(tool_name) => {
                                        serde_json::json!({"type": "text", "text": tool_name})
                                    }
                                })
                                .collect();
                            // `is_error` is the API's optional flag with false as its default, and
                            // Claude Code writes it only on a failure; a success carries no key.
                            let mut block = serde_json::Map::from_iter([
                                ("type".into(), serde_json::json!("tool_result")),
                                ("tool_use_id".into(), serde_json::json!(tool_use_id)),
                                ("content".into(), serde_json::json!(content)),
                            ]);
                            if *is_error {
                                block.insert("is_error".into(), serde_json::Value::Bool(true));
                            }
                            serde_json::Value::Object(block)
                        }
                        // A thinking block goes back with the signature it came with, the empty
                        // string OpenRouter gives a model that does not sign included. One with no
                        // signature at all, sealed by the Responses API or reasoning a Chat
                        // Completions endpoint returned in the clear, has no place here: the
                        // protocol makes `signature` required.
                        ContentBlock::Thinking { parts, opaque, .. } => {
                            let Some(OpaqueReasoning::Signed { signature }) = opaque else {
                                return None;
                            };
                            serde_json::json!({
                                "type": "thinking",
                                "thinking": meka_base::conversation::reasoning_as_streamed(parts),
                                "signature": signature,
                            })
                        }
                        // Replayed verbatim: the API needs the opaque `data` unchanged to continue
                        // the redacted reasoning chain.
                        ContentBlock::RedactedThinking { data, .. } => {
                            serde_json::json!({
                                "type": "redacted_thinking",
                                "data": data,
                            })
                        }
                    })
                })
                .collect();
            // An assistant turn that was unsigned thinking and nothing else is now empty, which
            // the API rejects; it goes out as the placeholder the trailing strip below uses.
            let content = if content.is_empty() {
                vec![no_message_content()]
            } else {
                content
            };

            serde_json::json!({
                "role": role,
                "content": content,
            })
        })
        .collect();

    // Strip trailing thinking blocks from an assistant message the request ends on (Claude API
    // requirement). Only there: one with a message after it, the reply a thinking-only nudge
    // answers, goes out whole as every later request sends it, since Claude rejects a block whose
    // earlier conversation changed and the nudge exists to keep that reasoning.
    if let Some(last_assistant) = claude_messages
        .last_mut()
        .filter(|message| message.get("role").and_then(|r| r.as_str()) == Some("assistant"))
        && let Some(content) = last_assistant
            .get_mut("content")
            .and_then(|c| c.as_array_mut())
    {
        while content
            .last()
            .and_then(|b| b.get("type"))
            .and_then(|t| t.as_str())
            == Some("thinking")
        {
            content.pop();
        }
        if content.is_empty() {
            content.push(no_message_content());
        }
    }

    // After the strip, not before it: attached to the last block first, the breakpoint would go
    // out on a trailing thinking block and leave with it, so a conversation ending on one would
    // carry no breakpoint at all and re-bill its whole prefix at the write tier.
    if let Some(breakpoint) = breakpoint
        && let Some(last) = claude_messages.last_mut()
        && let Some(content) = last.get_mut("content").and_then(|c| c.as_array_mut())
        && let Some(block) = content.last_mut().and_then(|b| b.as_object_mut())
    {
        block.insert("cache_control".to_string(), breakpoint.value());
    }

    claude_messages
}

/// The tool definitions as the `tools` array of a Claude request.
pub(super) fn convert_tools_to_claude_tools(tools: &[ToolDefinition]) -> Vec<serde_json::Value> {
    // No per-tool `cache_control`: Claude Code's captured CLI wire leaves tools unmarked, and the
    // rolling last-message breakpoint already caches the tools+system prefix cumulatively, so the
    // extra tool breakpoint is redundant.
    tools
        .iter()
        .map(|tool| {
            serde_json::json!({
                "name": tool.name,
                "description": tool.description,
                "input_schema": tool.parameters,
            })
        })
        .collect()
}

/// The deferred tools of a request, declared with `defer_loading` so the API withholds their
/// schemas until a `tool_reference` names them: listed beside the active tools, never in the
/// prompt, which is what keeps the cached prefix whole across a load.
pub(super) fn convert_deferred_tools_to_claude_tools(
    tools: &[ToolDefinition],
) -> Vec<serde_json::Value> {
    tools
        .iter()
        .map(|tool| {
            serde_json::json!({
                "name": tool.name,
                "description": tool.description,
                "input_schema": tool.parameters,
                "defer_loading": true,
            })
        })
        .collect()
}

/// Append `deferred` to the body's `tools`, creating the array for a request whose active tools
/// are none, and keep a `tool_reference` block in the history only where this request declares
/// its tool. The API rejects a reference to a tool its `tools` array lacks (a server withdrew or
/// renamed it, or the session moved to a profile that appends). So a result of references keeps
/// those this request declares and leaves the rest out (a tool now active is in the array whole),
/// and one with none declared sends each as the text of its name, in place. A result that carries a
/// reference block is made of them alone: [`convert_messages_to_claude_content`] writes none beside
/// anything else.
pub(super) fn declare_deferred_tools(body: &mut serde_json::Value, deferred: &[ToolDefinition]) {
    let declared: HashSet<&str> = deferred.iter().map(|tool| tool.name.as_str()).collect();
    let is_reference = |item: &serde_json::Value| item["type"] == "tool_reference";
    let is_declared_reference = |item: &serde_json::Value| {
        is_reference(item)
            && item["tool_name"]
                .as_str()
                .is_some_and(|name| declared.contains(name))
    };
    let results = body
        .get_mut("messages")
        .and_then(serde_json::Value::as_array_mut)
        .into_iter()
        .flatten()
        .filter_map(|message| message.get_mut("content")?.as_array_mut())
        .flatten()
        .filter(|block| block["type"] == "tool_result")
        .filter_map(|block| block.get_mut("content")?.as_array_mut());
    for items in results {
        if items.iter().any(is_declared_reference) {
            items.retain(is_declared_reference);
            continue;
        }
        for item in items.iter_mut().filter(|item| is_reference(item)) {
            let name = serde_json::Value::String(
                item["tool_name"].as_str().unwrap_or_default().to_string(),
            );
            if let Some(fields) = item.as_object_mut() {
                fields.remove("tool_name");
                fields.insert("type".to_string(), "text".into());
                fields.insert("text".to_string(), name);
            }
        }
    }
    if deferred.is_empty() {
        return;
    }
    let declared = convert_deferred_tools_to_claude_tools(deferred);
    match body.get_mut("tools").and_then(|tools| tools.as_array_mut()) {
        Some(tools) => tools.extend(declared),
        None => {
            body["tools"] = serde_json::Value::Array(declared);
        }
    }
}

/// A Claude `stop_reason` as Meka's own.
pub(super) fn parse_claude_stop_reason(reason: &str) -> StopReason {
    match reason {
        // A stop sequence ends the reply where the request asked; `stop_sequence` in the details
        // says which.
        "end_turn" | "stop_sequence" => StopReason::EndTurn,
        "tool_use" => StopReason::ToolUse,
        "max_tokens" => StopReason::MaxTokens,
        "model_context_window_exceeded" => StopReason::ContextWindow,
        "refusal" => StopReason::Refusal,
        // Logged so a recurrence is diagnosable; the word itself is recorded with the reply.
        other => {
            tracing::warn!(
                "Claude returned unrecognized stop_reason {other:?}; mapping to Unknown"
            );
            StopReason::Unknown
        }
    }
}

/// How a Claude reply ended, from the `message_delta` that says so: its `stop_reason` classed, the
/// word itself, the explanation `stop_details` gives for a person to read, and beside them
/// `stop_details` (a refusal's category and explanation) and `stop_sequence` as the delta carries
/// them.
fn claude_stop(delta: &serde_json::Value, word: &str) -> Stop {
    let details: serde_json::Map<String, serde_json::Value> = ["stop_details", "stop_sequence"]
        .into_iter()
        .filter_map(|field| {
            delta
                .get(field)
                .filter(|value| !value.is_null())
                .map(|value| (field.to_string(), value.clone()))
        })
        .collect();
    Stop {
        reason: parse_claude_stop_reason(word),
        word: Some(word.to_string()),
        explanation: Stop::explanation_in(delta.pointer("/stop_details/explanation")),
        details: (!details.is_empty()).then_some(details),
    }
}

/// What the two Claude providers differ in, so one driver serves both. The API-key backend has
/// nothing to refresh and no decoration; the subscription backend rotates a rejected credential
/// once, patches the attestation into the serialized body, and remembers the response's request id.
#[async_trait::async_trait]
pub(super) trait ClaudeBackend:
    crate::credential::RefreshesCredential + Send + Sync
{
    /// The HTTP client every request goes through.
    fn client(&self) -> &reqwest::Client;
    /// The URL a completion is posted to.
    fn endpoint(&self) -> String;
    /// Largest request body this backend sends before redacting old images: the profile's
    /// `max_request_bytes`, else [`meka_base::config::ANTHROPIC_MAX_REQUEST_BYTES`].
    fn max_request_bytes(&self) -> usize;
    /// The request body for one completion, before serialization.
    #[allow(
        clippy::too_many_arguments,
        reason = "one argument per request field, as the request has"
    )]
    fn request_body(
        &self,
        system_prompt: &str,
        messages: &[Message],
        tools: &[ToolDefinition],
        deferred_tools: &[ToolDefinition],
        stream: bool,
        attribution: &crate::Attribution,
    ) -> serde_json::Value;
    /// The serialized body after any decoration that needs the whole of it.
    fn finish_body(&self, _system_prompt: &str, body_json: String) -> Result<String> {
        Ok(body_json)
    }
    /// One attempt's authenticated request. Called again after a rejected credential, so a backend
    /// that can refresh one does it here.
    async fn authenticated_request(
        &self,
        request: reqwest::RequestBuilder,
        has_tools: bool,
        declares_deferred: bool,
        stream: bool,
        attribution: &crate::Attribution,
    ) -> Result<reqwest::RequestBuilder>;
    /// Whether a thinking block's text is the summary the request asked for (Claude's
    /// `thinking.display = "summarized"`) rather than the reasoning itself, which the fold then
    /// records as a summary part. `false` where the request states no display, since what the
    /// endpoint returns is then its own fact.
    fn summarizes_thinking(&self) -> bool {
        false
    }
    /// Record the response's request id where the next request can name it; a no-op for a backend
    /// whose wire carries none.
    fn remember_request_id(
        &self,
        _attribution: &crate::Attribution,
        _headers: &reqwest::header::HeaderMap,
    ) {
    }
}

/// Called from inside the `map_err` closure rather than beside the length it reads, so the size
/// `String` is allocated on the failure path only: every provider request pays for what happens
/// here, and the value is read by none of the ones that succeed.
fn transport_error(body_length: usize, error: &reqwest::Error) -> MekaError {
    meka_base::error::provider_transport_error(
        &format!(
            "HTTP request failed (body {})",
            meka_base::text::format_size(body_length)
        ),
        error,
        None,
    )
}

/// A non-streaming Claude call is the streaming one folded in place, so a wire has one request
/// shape. A gateway may keep separate caches for streamed and unstreamed requests (OpenRouter's
/// Vertex route does, measured 2026-10-26 against captured bodies), and a turn streams, so a
/// checkpoint or a summary sent unstreamed would read none of the turn's prefix. The captured
/// subscription wire streams every request too.
pub(super) async fn complete<B: ClaudeBackend>(
    backend: &B,
    request: CompletionRequest<'_>,
    cancellation: CancellationToken,
) -> Result<crate::Completion> {
    crate::complete_by_streaming(|event_sender| {
        stream(backend, request, event_sender, cancellation)
    })
    .await
}

/// One streaming Claude call, with the same retry-once policy as [`complete`]. A redaction notice
/// goes out as the first stream event so a host renders it before any provider text; the agent's
/// `run_streaming` turns it into a `EngineEvent::Notice`.
pub(super) async fn stream<B: ClaudeBackend>(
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
    let (body_json, redaction_notice) =
        build_body_within_budget(messages, backend.max_request_bytes(), |messages| {
            serialize_body(&backend.request_body(
                system_prompt,
                messages,
                tools,
                deferred_tools,
                true,
                &attribution,
            ))
        })?;
    crate::forward_notice(redaction_notice, &event_sender).await;
    let body_json = backend.finish_body(system_prompt, body_json)?;
    let body_length = body_json.len();

    let response = crate::credential::send_with_one_refresh(
        backend,
        meka_base::error::ProviderRequest::Completion,
        |error| transport_error(body_length, error),
        || async {
            Ok(backend
                .authenticated_request(
                    backend.client().post(backend.endpoint()),
                    !tools.is_empty(),
                    !deferred_tools.is_empty(),
                    true,
                    &attribution,
                )
                .await?
                .body(body_json.clone()))
        },
        &cancellation,
    )
    .await?;
    backend.remember_request_id(&attribution, response.headers());
    // A refusal is no response of the conversation's: Claude Code holds a request id, and so
    // records a response, only once the request is answered with a success.
    if response.status().is_success() {
        attribution.note_response_arrived();
    }
    drive_claude_sse_stream(
        response,
        event_sender,
        cancellation,
        Some(attribution),
        backend.summarizes_thinking(),
    )
    .await
}

/// Read a Claude SSE response to its end, forwarding each event on the channel.
pub(super) async fn drive_claude_sse_stream(
    response: reqwest::Response,
    event_sender: mpsc::Sender<StreamEvent>,
    cancellation: CancellationToken,
    attribution: Option<crate::Attribution>,
    summarized_thinking: bool,
) -> Result<()> {
    let mut protocol = ClaudeStream {
        attribution,
        summarized_thinking,
        ..ClaudeStream::default()
    };
    let ended = crate::sse::drive(
        response,
        "Claude",
        &event_sender,
        &cancellation,
        &mut protocol,
    )
    .await;
    let ended = match ended {
        Ok(End::Finished | End::ReceiverGone) => Ok(()),
        // The byte stream ending is not the same as the message ending.
        //
        // An intermediary (a gateway named by `base_url`, a CDN edge, a load balancer closing an
        // idle connection) can terminate a chunked response cleanly mid-message. Treating that as
        // success hands the agent a half-written answer with `stop_reason` left at its `EndTurn`
        // default: no error, so no retry, and nothing to distinguish a truncated reply from a
        // complete one. Worse mid-tool-call, whose arguments never finished. Reporting it as a
        // `StreamError` routes it to the same retry path a dropped connection already takes.
        //
        // A stop reason already seen makes the message complete without `message_stop`: a gateway
        // that forwards the deltas and closes without the final frame delivers a whole answer.
        Ok(End::Ended) if protocol.saw_terminal_event => Ok(()),
        Ok(End::Ended) => Err(crate::sse::stream_error(
            &event_sender,
            "stream ended before a stop reason".to_string(),
        )
        .await),
        Err(error) => Err(error),
    };
    // A block the stream left open is handed over after the failure is said, so it goes to the
    // attempt's partial reply and leaves the retry the failure allows.
    if !protocol.close_open(&event_sender).await {
        tracing::trace!("stream event receiver dropped");
    }
    ended
}

/// The Claude driver's state between frames.
#[derive(Default)]
struct ClaudeStream {
    /// Who the request was for, whose slots `message_start`'s id is recorded in: the next
    /// request's `diagnostics.previous_message_id`, and on the main thread its last response.
    /// `None` on a stream read for no conversation.
    attribution: Option<crate::Attribution>,
    /// Whether the message reached its end rather than the byte stream simply stopping.
    saw_terminal_event: bool,
    /// Whether a thinking block's text is a summary; see [`ClaudeBackend::summarizes_thinking`].
    summarized_thinking: bool,
    /// Whether a `message_delta` has stated the stop, which the reply's record then holds.
    stop_stated: bool,
    /// The message as `message_start` stated it and each `message_delta` updated it, folded as
    /// the reference client folds them, without its content.
    response: serde_json::Map<String, serde_json::Value>,
    /// The blocks open now, by `index`: a block's index is its place in the message's content,
    /// and a stream may open one before an earlier one stops.
    open: std::collections::BTreeMap<u64, OpenBlock>,
    /// The `index` of the block opened last, after which a frame that names no block is kept.
    latest: u64,
    /// The place the events sent so far are of; see [`StreamEvent::Place`].
    place: u64,
}

/// A content block between its start and its stop.
struct OpenBlock {
    kind: BlockKind,
    /// What arrived inside the block that the reference client does not fold (a delta of a type
    /// the block does not read, or an event of a type it does not know), kept whole after the
    /// block so the block is not split.
    unread: Vec<serde_json::Value>,
}

/// What an open block is, with what its deltas and its stop need.
enum BlockKind {
    /// A block of a type Meka has no block for, or one without what the spec requires of its
    /// type: the frames that start it and carry its deltas, whole, as they came, each naming the
    /// block by its `index`.
    Unread(Vec<serde_json::Value>),
    /// A text block, with its fields beyond its type and text.
    Text(Option<meka_base::conversation::ProviderFields>),
    Thinking {
        signature: Option<String>,
        /// The block's fields beyond its type, thinking and signature.
        fields: Option<meka_base::conversation::ProviderFields>,
        /// The thinking tokens the block's deltas have counted so far.
        counted: u64,
    },
    /// A `redacted_thinking` block, with the opaque `data` its start carried whole and its fields
    /// beyond its type and data.
    Redacted {
        data: String,
        fields: Option<meka_base::conversation::ProviderFields>,
        /// The thinking tokens the block's deltas have counted so far.
        counted: u64,
    },
    Call {
        id: String,
        name: String,
        /// The arguments as they streamed.
        arguments: String,
        /// The `input` the block opened with when it held anything, which stands as its arguments
        /// when no `input_json_delta` follows, as the reference client keeps it.
        opened_with: Option<serde_json::Value>,
        /// The block's fields beyond its type, id, name and input.
        fields: Option<meka_base::conversation::ProviderFields>,
    },
}

#[async_trait::async_trait]
impl crate::sse::Protocol for ClaudeStream {
    async fn frame(
        &mut self,
        event: eventsource_stream::Event,
        event_sender: &mpsc::Sender<StreamEvent>,
    ) -> Result<Step> {
        let data = crate::sse::frame_json("Claude", &event.data)?;
        let name = claude_frame_name(&data, &event.event).to_string();
        if !name.starts_with("content_block_") {
            return self.message_frame(&name, data, event_sender).await;
        }
        // Every block event names its block's `index`; one that does not is a shape the protocol
        // does not define, kept as it came.
        let delivered = match data.get("index").and_then(serde_json::Value::as_u64) {
            Some(index) => match name.as_str() {
                "content_block_start" => self.start(index, data, event_sender).await,
                "content_block_delta" => self.delta(index, data, event_sender).await,
                // A stop for a block that is not open closes nothing and is kept where it names,
                // as a delta for one is.
                "content_block_stop" if !self.open.contains_key(&index) => {
                    self.send(index, StreamEvent::Unrecognized(data), event_sender)
                        .await
                }
                "content_block_stop" => self.close(index, true, event_sender).await,
                _ => self.keep_unread(data, event_sender).await,
            },
            None => self.keep_unread(data, event_sender).await,
        };
        Ok(if delivered {
            Step::Continue
        } else {
            Step::ReceiverGone
        })
    }
}

impl ClaudeStream {
    /// The message's fields nothing else holds: all but its role, content, model and how it
    /// stopped, which the reply and its record hold. The raw `usage` stays, and so does a stop
    /// the message states before any `message_delta` does, which the record never receives, and
    /// content other than the empty list the spec opens the message with, which no block holds.
    fn response_fields(&self) -> Option<meka_base::conversation::ProviderFields> {
        let mut held = vec!["role", "model"];
        if self
            .response
            .get("content")
            .is_none_or(|content| content.as_array().is_some_and(Vec::is_empty))
        {
            held.push("content");
        }
        held.extend(
            ["stop_reason", "stop_sequence", "stop_details"]
                .into_iter()
                .filter(|key| {
                    self.stop_stated || self.response.get(*key).is_none_or(|value| value.is_null())
                }),
        );
        crate::fields_beyond(&self.response, &held)
    }

    /// Tell the message's usage as it stands, folded from every statement of it so far, which the
    /// reply's usage takes whole; `false` once the receiver is gone.
    async fn tell_usage(&self, event_sender: &mpsc::Sender<StreamEvent>) -> bool {
        match self.response.get("usage").filter(|usage| usage.is_object()) {
            Some(usage) => event_sender
                .send(StreamEvent::Usage(parse_usage_object(usage)))
                .await
                .is_ok(),
            None => true,
        }
    }

    /// Tell the message's fields as they stand; `false` once the receiver is gone.
    async fn tell_response(&self, event_sender: &mpsc::Sender<StreamEvent>) -> bool {
        match self.response_fields() {
            Some(fields) => event_sender
                .send(StreamEvent::ResponseFields(fields))
                .await
                .is_ok(),
            None => true,
        }
    }

    /// Send `event` of the block at `index`, saying first which block it is of when the event sent
    /// before it was another's. Whether the receiver is still there.
    async fn send(
        &mut self,
        index: u64,
        event: StreamEvent,
        event_sender: &mpsc::Sender<StreamEvent>,
    ) -> bool {
        if index != self.place {
            if event_sender.send(StreamEvent::Place(index)).await.is_err() {
                return false;
            }
            self.place = index;
        }
        event_sender.send(event).await.is_ok()
    }

    /// Keep `frame`, which names no open block, as it came: inside the block opened last while
    /// that block is open, so the block is not split, else after it.
    async fn keep_unread(
        &mut self,
        frame: serde_json::Value,
        event_sender: &mpsc::Sender<StreamEvent>,
    ) -> bool {
        match self.open.get_mut(&self.latest) {
            Some(block) => {
                block.unread.push(frame);
                true
            }
            None => {
                self.send(self.latest, StreamEvent::Unrecognized(frame), event_sender)
                    .await
            }
        }
    }

    /// Open the block `frame` starts at `index`, handing over what its start already carries. A
    /// start at an index already open closes the block there first, as one that never finished.
    async fn start(
        &mut self,
        index: u64,
        frame: serde_json::Value,
        event_sender: &mpsc::Sender<StreamEvent>,
    ) -> bool {
        if self.open.contains_key(&index) && !self.close(index, false, event_sender).await {
            return false;
        }
        self.latest = index;
        let content_block = frame
            .get("content_block")
            .and_then(serde_json::Value::as_object);
        let block_type = content_block
            .and_then(|block| block.get("type"))
            .and_then(serde_json::Value::as_str);
        let field = |name: &str| {
            content_block
                .and_then(|block| block.get(name))
                .and_then(serde_json::Value::as_str)
        };
        // What a text or reasoning block opens with is its first, as the reference client folds
        // it.
        let opening = |name: &str| {
            field(name)
                .filter(|text| !text.is_empty())
                .map(str::to_string)
        };
        let fields_beyond =
            |read: &[&str]| content_block.and_then(|block| crate::fields_beyond(block, read));
        let mut events = Vec::new();
        let kind = match (block_type, field("data"), field("id").zip(field("name"))) {
            (Some("text"), ..) => {
                events.extend(opening("text").map(StreamEvent::TextDelta));
                BlockKind::Text(fields_beyond(&["type", "text"]))
            }
            (Some("thinking"), ..) => {
                // Announce the block itself, before any estimate: this is the earliest point the
                // pause becomes explainable, and on a redacted block it is otherwise the only thing
                // that happens for seconds at a time.
                events.push(StreamEvent::ThinkingProgress {
                    estimated_tokens: None,
                });
                if self.summarized_thinking {
                    events.push(StreamEvent::ThinkingPart {
                        kind: meka_base::conversation::ReasoningKind::Summary,
                        number: None,
                    });
                }
                events.extend(opening("thinking").map(StreamEvent::ThinkingDelta));
                // Both schemas make `signature` required on a thinking block sent back, and
                // require it verbatim, but it does not always arrive as a `signature_delta`.
                // Anthropic opens the block with an empty one and fills it by delta; OpenRouter
                // sends no delta at all for a non-Anthropic model, leaving that empty string as the
                // value. Losing it there costs every later request in the session, rejected for the
                // missing field.
                BlockKind::Thinking {
                    signature: field("signature").map(str::to_string),
                    fields: fields_beyond(&["type", "thinking", "signature"]),
                    counted: 0,
                }
            }
            // The opaque `data` arrives whole in the start event and is handed over when the block
            // stops, after the progress the server streams inside it; the block is announced as a
            // thinking block is.
            (Some("redacted_thinking"), Some(data), _) => {
                events.push(StreamEvent::ThinkingProgress {
                    estimated_tokens: None,
                });
                BlockKind::Redacted {
                    data: data.to_string(),
                    fields: fields_beyond(&["type", "data"]),
                    counted: 0,
                }
            }
            (Some("tool_use"), _, Some((id, name))) => {
                let (id, name) = (id.to_string(), name.to_string());
                events.push(StreamEvent::ToolUseStart {
                    id: id.clone(),
                    name: name.clone(),
                });
                BlockKind::Call {
                    id,
                    name,
                    arguments: String::new(),
                    opened_with: content_block
                        .and_then(|block| block.get("input"))
                        .filter(|input| {
                            !input.is_null()
                                && input.as_object().is_none_or(|input| !input.is_empty())
                        })
                        .cloned(),
                    fields: fields_beyond(&["type", "id", "name", "input"]),
                }
            }
            // A block of a type Meka has no block for, or without what the spec requires of its
            // type (a call without its id and name, redacted reasoning without its data), kept
            // whole with its deltas and never run.
            _ => BlockKind::Unread(vec![frame.clone()]),
        };
        self.open.insert(index, OpenBlock {
            kind,
            unread: Vec::new(),
        });
        for event in events {
            if !self.send(index, event, event_sender).await {
                return false;
            }
        }
        true
    }

    /// Fold a delta into the block at `index` as the reference client folds it. A delta of a type
    /// its block does not read is kept unread after the block, and one for a block that is not
    /// open is kept where it names.
    async fn delta(
        &mut self,
        index: u64,
        frame: serde_json::Value,
        event_sender: &mpsc::Sender<StreamEvent>,
    ) -> bool {
        let Some(block) = self.open.get_mut(&index) else {
            return self
                .send(index, StreamEvent::Unrecognized(frame), event_sender)
                .await;
        };
        let delta = frame.get("delta");
        let field = |name: &str| {
            delta
                .and_then(|delta| delta.get(name))
                .and_then(serde_json::Value::as_str)
        };
        // `estimated_tokens` counts the thinking since the count before it (the
        // `thinking-token-count` beta), so the progress to tell is a sum of them: the block's, as
        // Claude Code keeps it for the block it shows. A delta that carries words states `null`,
        // and so does the final one of a block; skipping it leaves the last real figure on screen
        // rather than blanking the display just before the block ends.
        let estimated = delta
            .and_then(|delta| delta.get("estimated_tokens"))
            .and_then(serde_json::Value::as_u64);
        let thinking = field("thinking").filter(|thinking| !thinking.is_empty());
        let mut events = Vec::new();
        match (&mut block.kind, field("type").unwrap_or("")) {
            (BlockKind::Unread(frames), _) => frames.push(frame.clone()),
            (BlockKind::Thinking { counted, .. }, "thinking_delta") => {
                events.extend(estimated.map(|estimated| thinking_progress(counted, estimated)));
                events.extend(
                    thinking.map(|thinking| StreamEvent::ThinkingDelta(thinking.to_string())),
                );
            }
            // Under the `redact-thinking` beta the server streams the withheld block's progress as
            // `thinking_delta` estimates with no words, which the reference client folds into
            // nothing; words there have no block to go on and are kept unread.
            (BlockKind::Redacted { counted, .. }, "thinking_delta") if thinking.is_none() => {
                events.extend(estimated.map(|estimated| thinking_progress(counted, estimated)));
            }
            // The delta states the signature whole, and replaces what the start held, as the
            // reference client folds it.
            (BlockKind::Thinking { signature, .. }, "signature_delta") => {
                if let Some(stated) = field("signature") {
                    *signature = Some(stated.to_string());
                }
            }
            (BlockKind::Text(_), "text_delta") => {
                if let Some(text) = field("text").filter(|text| !text.is_empty()) {
                    events.push(StreamEvent::TextDelta(text.to_string()));
                }
            }
            // A citation goes on its text block's `citations`, as the reference client folds it.
            (BlockKind::Text(fields), "citations_delta") => {
                if let Some(citation) = delta.and_then(|delta| delta.get("citation")) {
                    let citations = fields
                        .get_or_insert_with(Default::default)
                        .entry("citations".to_string())
                        .or_insert(serde_json::Value::Null);
                    match citations.as_array_mut() {
                        Some(citations) => citations.push(citation.clone()),
                        None => *citations = serde_json::json!([citation]),
                    }
                }
            }
            (BlockKind::Call { arguments, .. }, "input_json_delta") => {
                if let Some(partial_json) = field("partial_json") {
                    arguments.push_str(partial_json);
                    events.push(StreamEvent::ToolArgumentsDelta(partial_json.to_string()));
                }
            }
            _ => block.unread.push(frame.clone()),
        }
        for event in events {
            if !self.send(index, event, event_sender).await {
                return false;
            }
        }
        true
    }

    /// Close the block at `index` and hand it over, then what arrived unread inside it. A block
    /// that `finished` is handed over as it stopped; one the stream ended inside, or a second
    /// start at its index replaced, as one that never finished: its reasoning unsigned, since a
    /// signature that arrived before the block ended may not cover all of it, and a call refused
    /// with the arguments that had streamed. A block that is not open closes nothing. Whether the
    /// receiver is still there.
    async fn close(
        &mut self,
        index: u64,
        finished: bool,
        event_sender: &mpsc::Sender<StreamEvent>,
    ) -> bool {
        let Some(block) = self.open.remove(&index) else {
            return true;
        };
        let events = match block.kind {
            BlockKind::Unread(frames) => {
                frames.into_iter().map(StreamEvent::Unrecognized).collect()
            }
            BlockKind::Text(provider_fields) => vec![StreamEvent::TextEnd { provider_fields }],
            BlockKind::Thinking {
                signature, fields, ..
            } => vec![StreamEvent::ThinkingComplete {
                opaque: signature
                    .filter(|_| finished)
                    .map(|signature| OpaqueReasoning::Signed { signature }),
                provider_fields: fields,
            }],
            BlockKind::Redacted { data, fields, .. } => vec![StreamEvent::RedactedThinking {
                data,
                provider_fields: fields,
            }],
            BlockKind::Call {
                id,
                name,
                arguments,
                opened_with,
                fields,
            } => {
                let arguments = match opened_with {
                    Some(input) if arguments.is_empty() => input.to_string(),
                    _ => arguments,
                };
                // An empty body is a legitimate zero-argument call and becomes `{}`; arguments that
                // arrived but do not parse are refused rather than replaced.
                vec![if finished {
                    crate::tool_use_event(id, name, &arguments, fields)
                } else {
                    StreamEvent::ToolCallRefused {
                        id,
                        name,
                        unparsed: crate::unfinished_call(arguments),
                        provider_fields: fields,
                    }
                }]
            }
        };
        let unread = block.unread.into_iter().map(StreamEvent::Unrecognized);
        for event in events.into_iter().chain(unread) {
            if !self.send(index, event, event_sender).await {
                return false;
            }
        }
        true
    }

    /// Close every block still open as one that never finished, in index order: the stream is
    /// over, whether the message ended or the stream broke off and what arrived of it is the reply
    /// so far. Whether the receiver is still there.
    async fn close_open(&mut self, event_sender: &mpsc::Sender<StreamEvent>) -> bool {
        let indices: Vec<u64> = self.open.keys().copied().collect();
        for index in indices {
            if !self.close(index, false, event_sender).await {
                return false;
            }
        }
        true
    }

    /// Fold a frame of the message's own, outside its blocks.
    async fn message_frame(
        &mut self,
        name: &str,
        data: serde_json::Value,
        event_sender: &mpsc::Sender<StreamEvent>,
    ) -> Result<Step> {
        match name {
            "message_delta" => {
                // Folded into the message alone, as the reference client folds it, and no block is
                // closed here: a gateway may restate the running usage between a block's deltas,
                // and a block's own stop, else the stream's end, closes it. The delta's fields and
                // the event's own set the message's, and each usage field stated overwrites, since
                // the counts are running totals. The reference sets only the fields it types; the
                // rest (OpenRouter's `cost`, a later `service_tier`) are set the same way. A null
                // states nothing, so a stop once stated stands against a trailing delta that
                // restates the fields as null.
                if data
                    .get("delta")
                    .and_then(|delta| delta.get("stop_reason"))
                    .is_some_and(serde_json::Value::is_string)
                {
                    self.stop_stated = true;
                }
                // A `usage` that is not an object is a shape the spec does not define: kept as it
                // came, it leaves the counts stated so far standing.
                let unread_usage = data
                    .get("usage")
                    .is_some_and(|usage| !usage.is_object() && !usage.is_null());
                for (key, value) in data.as_object().into_iter().flatten() {
                    match (key.as_str(), value) {
                        ("type", _) => {}
                        ("usage", _) if unread_usage => {}
                        ("delta" | "usage", serde_json::Value::Object(fields)) => {
                            let target = if key == "delta" {
                                &mut self.response
                            } else {
                                let usage = self
                                    .response
                                    .entry("usage".to_string())
                                    .or_insert(serde_json::Value::Null);
                                if !usage.is_object() {
                                    *usage = serde_json::Value::Object(serde_json::Map::new());
                                }
                                match usage.as_object_mut() {
                                    Some(usage) => usage,
                                    None => continue,
                                }
                            };
                            for (field, value) in fields {
                                crate::state_latest(target, field, value);
                            }
                        }
                        _ => crate::state_latest(&mut self.response, key, value),
                    }
                }
                if !self.tell_response(event_sender).await
                    || (data.get("usage").is_some() && !self.tell_usage(event_sender).await)
                    || (unread_usage && !self.keep_unread(data.clone(), event_sender).await)
                {
                    return Ok(Step::ReceiverGone);
                }
                let Some(delta) = data.get("delta") else {
                    return Ok(Step::Continue);
                };
                if let Some(stop_reason_str) =
                    delta.get("stop_reason").and_then(|reason| reason.as_str())
                {
                    // The stop reason is what ends a message; `message_stop` is
                    // the framing around it. Requiring the frame would make Meka
                    // strictly less tolerant than the wire format needs: a gateway
                    // named by `base_url` that forwards the deltas and closes
                    // without the final event delivers a complete answer, and
                    // every turn through it would fail. What the check is for (a
                    // cut mid-`content_block_delta`) never gets this far.
                    self.saw_terminal_event = true;
                    let stop = claude_stop(delta, stop_reason_str);
                    if event_sender
                        .send(StreamEvent::MessageEnd { stop })
                        .await
                        .is_err()
                    {
                        return Ok(Step::ReceiverGone);
                    }
                }
            }
            "message_stop" => {
                self.saw_terminal_event = true;
                return Ok(Step::Finished);
            }
            "message_start" => {
                if let Some(message) = data.get("message").and_then(|message| message.as_object()) {
                    self.response = message.clone();
                    if !self.tell_response(event_sender).await {
                        return Ok(Step::ReceiverGone);
                    }
                }
                if let (Some(attribution), Some(message_id)) = (
                    &self.attribution,
                    data.get("message")
                        .and_then(|message| message.get("id"))
                        .and_then(|id| id.as_str()),
                ) {
                    if let Some(slot) = &attribution.previous_message {
                        crate::record_message_id(slot, message_id);
                    }
                    attribution.note_message_opened(message_id);
                }
                if let Some(model) = data
                    .get("message")
                    .and_then(|message| message.get("model"))
                    .and_then(|model| model.as_str())
                    .filter(|model| !model.is_empty())
                    && event_sender
                        .send(StreamEvent::Model(model.to_string()))
                        .await
                        .is_err()
                {
                    return Ok(Step::ReceiverGone);
                }
                if self.response.contains_key("usage") && !self.tell_usage(event_sender).await {
                    return Ok(Step::ReceiverGone);
                }
            }
            "ping" => {}
            // Anthropic can send this *after* the 200 response has already started streaming
            // (typically right after `message_start`, before any visible content), e.g.
            // `overloaded_error` during a capacity spike. Letting it fall into the `other`
            // catch-all below would make an overloaded turn look like it succeeded with truncated
            // or empty content, so it is forwarded on the channel for visibility and then returned
            // as the classified error for the caller to retry or not.
            "error" => {
                let error_type = data
                    .get("error")
                    .and_then(|error| error.get("type"))
                    .and_then(|kind| kind.as_str())
                    .unwrap_or("unknown")
                    .to_string();
                let message = data
                    .get("error")
                    .and_then(|error| error.get("message"))
                    .and_then(|message| message.as_str())
                    .unwrap_or("stream error event")
                    .to_string();
                return Err(meka_base::error::provider_stream_error(
                    &error_type,
                    message,
                ));
            }
            // An event of a type Meka does not read, kept whole where it came, or after the block
            // it came inside.
            _ => {
                if !self.keep_unread(data, event_sender).await {
                    return Ok(Step::ReceiverGone);
                }
            }
        }
        Ok(Step::Continue)
    }
}

/// Add what a `thinking_delta` estimated to what its block has `counted`, and tell the block's
/// count so far.
fn thinking_progress(counted: &mut u64, estimated: u64) -> StreamEvent {
    *counted = counted.saturating_add(estimated);
    StreamEvent::ThinkingProgress {
        estimated_tokens: Some(*counted),
    }
}

/// Two independently-salted hashes plus the source length. See [`downscale_cache_key`].
type DownscaleCacheKey = (u64, u64, usize);

/// Downscaled payloads, keyed by a hash of the base64 they were made from.
///
/// The same oversized image rides in the conversation on *every* turn, and without this each turn
/// decodes it, resizes it and re-encodes a PNG again, identical work for an identical result,
/// inside the request-building path. A 4000x3000 screenshot costs tens of milliseconds a turn that
/// way, and a session that pasted three of them pays it three times over for as long as they stay
/// in the window.
///
/// Hashed rather than keyed on the string itself so the map does not hold a second copy of every
/// original. A hash collision would serve the wrong image, which is why the stored entry keeps the
/// source length as a cheap discriminator; `DefaultHasher` is not a security boundary and is not
/// being asked to be one, since both inputs are already in this process's memory.
///
/// Cleared wholesale when full rather than evicted one at a time: the working set is the images in
/// one conversation, so either they all fit or the conversation has moved on.
static DOWNSCALE_CACHE: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<DownscaleCacheKey, (&'static str, String)>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

/// Entries the downscale cache holds before it is cleared. Each is one downscaled image, its media
/// type and its base64, so this bounds residency by roughly this many downscaled images.
const DOWNSCALE_CACHE_ENTRIES: usize = 16;

fn downscale_cache_key(source_base64: &str) -> DownscaleCacheKey {
    use std::hash::{Hash, Hasher};
    // Two independently-seeded hashes plus the length. A single 64-bit hash keys a *whole image*
    // on one collision: two different screenshots landing on the same bucket would serve the
    // wrong one to the model, silently, with the right length. 128 bits of discriminator puts that
    // past the point where it can happen by accident, which is the only way it can happen here:
    // both inputs are already in this process's memory, so there is no attacker to defend against.
    // The salt must be a constant, not a fresh `RandomState`: the key has to be reproducible
    // between the `put` and the `get` that follows it, and a per-call seed makes every lookup miss.
    const SALT: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    source_base64.hash(&mut hasher);
    let mut second = std::collections::hash_map::DefaultHasher::new();
    SALT.hash(&mut second);
    source_base64.hash(&mut second);
    (hasher.finish(), second.finish(), source_base64.len())
}

fn downscale_cache_get(source_base64: &str) -> Option<(&'static str, String)> {
    let cache = meka_base::sync::lock(&DOWNSCALE_CACHE);
    cache.get(&downscale_cache_key(source_base64)).cloned()
}

fn downscale_cache_put(source_base64: &str, media_type: &'static str, downscaled_base64: &str) {
    let mut cache = meka_base::sync::lock(&DOWNSCALE_CACHE);
    if cache.len() >= DOWNSCALE_CACHE_ENTRIES {
        cache.clear();
    }
    cache.insert(
        downscale_cache_key(source_base64),
        (media_type, downscaled_base64.to_string()),
    );
}

/// Walk `messages` and downscale any image whose pixel dimensions exceed
/// [`MAX_IMAGE_DIMENSION_PX`] on either axis. The body bytes (base64) for those images are replaced
/// with a re-encoding that fits within the cap ([`meka_base::image::downscale_to_dim_cap`]);
/// smaller images are left alone. Returns
/// `Cow::Borrowed` when no work was needed.
///
/// Anthropic-specific: the 2000 px cap only matters for Anthropic's multi-image requests, so the
/// other backends do not run it. Decode and resize cost is incurred per turn for each oversized
/// image, but typical sessions have few, and the cheap [`meka_base::image::read_image_dimensions`]
/// header read short-circuits the common case.
pub(super) fn downscale_oversized_images(messages: &[Message]) -> Cow<'_, [Message]> {
    use base64::Engine;
    use image::ImageFormat;

    fn parse_format(media_type: &str) -> Option<ImageFormat> {
        ImageFormat::from_mime_type(media_type)
    }

    // True when this image decodes and exceeds the per-axis pixel cap.
    fn oversized(source: &meka_base::image::ImageSource) -> bool {
        let Some(format) = parse_format(source.media_type()) else {
            return false;
        };
        let Some(data) = source.base64_data() else {
            return false;
        };
        let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(data) else {
            return false;
        };
        meka_base::image::read_image_dimensions(&bytes, format)
            .map(|(w, h)| w > MAX_IMAGE_DIMENSION_PX || h > MAX_IMAGE_DIMENSION_PX)
            .unwrap_or(false)
    }

    // Re-encode `source` within the cap in place; no-op if it can't be decoded or already fits.
    // Served from the cache when this exact payload has been downscaled before.
    fn downscale_in_place(source: &mut meka_base::image::ImageSource) {
        // A reference has no bytes to downscale; hydration resolves every one before a request.
        let meka_base::image::ImageSource::Base64 { media_type, data } = source else {
            return;
        };
        let Some(format) = parse_format(media_type) else {
            return;
        };
        if let Some((cached_type, cached)) = downscale_cache_get(data) {
            *media_type = cached_type.to_string();
            *data = cached;
            return;
        }
        let original = data.clone();
        let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(&*data) else {
            return;
        };
        let Ok((w, h)) = meka_base::image::read_image_dimensions(&bytes, format) else {
            return;
        };
        if w <= MAX_IMAGE_DIMENSION_PX && h <= MAX_IMAGE_DIMENSION_PX {
            return;
        }
        match meka_base::image::downscale_to_dim_cap(&bytes, format, MAX_IMAGE_DIMENSION_PX) {
            Ok((downscaled_type, downscaled)) => {
                let encoded = base64::engine::general_purpose::STANDARD.encode(&downscaled);
                downscale_cache_put(&original, downscaled_type, &encoded);
                *media_type = downscaled_type.to_string();
                *data = encoded;
            }
            Err(error) => {
                tracing::warn!("failed to downscale {w}x{h} {media_type} image: {error}",);
            }
        }
    }

    // First pass: whether any image, tool-result or input (`ContentBlock::Image`), needs
    // downscaling. A cheap header read; when nothing is oversized the clone and rewrite are
    // skipped.
    let needs_work = messages.iter().any(|message| {
        message.content.iter().any(|block| match block {
            ContentBlock::ToolResult { content, .. } => content.iter().any(
                |item| matches!(item, ToolResultContent::Image { source } if oversized(source)),
            ),
            ContentBlock::Image { source } => oversized(source),
            _ => false,
        })
    });
    if !needs_work {
        return Cow::Borrowed(messages);
    }

    let mut owned: Vec<Message> = messages.to_vec();
    for message in owned.iter_mut() {
        for block in message.content.iter_mut() {
            match block {
                ContentBlock::ToolResult { content, .. } => {
                    for item in content.iter_mut() {
                        if let ToolResultContent::Image { source } = item {
                            downscale_in_place(source);
                        }
                    }
                }
                ContentBlock::Image { source } => downscale_in_place(source),
                _ => {}
            }
        }
    }
    Cow::Owned(owned)
}

/// Serialize a Claude request body: downscale oversized images first, then the budget every
/// backend applies, [`crate::budget::fit_body_to_budget`], with the API's image count.
/// Both Claude providers run this; the caller supplies the body builder via `build` so each
/// provider's thinking / metadata wiring stays in its own file. The downscale is the
/// Anthropic-specific half, for the 2000 px multi-image cap; the redaction and the refusal are the
/// shared half.
pub(super) fn build_body_within_budget<F>(
    messages: &[Message],
    max_request_bytes: usize,
    build: F,
) -> Result<(String, Option<meka_base::ports::Notice>)>
where
    F: FnMut(&[Message]) -> Result<String>,
{
    let prepared = downscale_oversized_images(messages);
    crate::budget::fit_body_to_budget(
        prepared.as_ref(),
        Some(max_request_bytes),
        Some(crate::budget::ANTHROPIC_MAX_REQUEST_IMAGES),
        build,
    )
}

#[cfg(test)]
mod tests;
