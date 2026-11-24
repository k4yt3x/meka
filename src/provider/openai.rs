//! The OpenAI backends.
//!
//! Three live here, across two protocols. OpenAI serves both, which is why the backend names say
//! which one rather than naming the vendor twice:
//!
//! - [`chat_completions`]: Chat Completions, `POST {base}/chat/completions`, against
//!   `api.openai.com/v1` or any endpoint implementing that format (Ollama, vLLM, OpenRouter,
//!   Synthetic, …). Bearer-token auth. Note this is *not* the legacy `/v1/completions`, a different
//!   protocol several of those same servers also expose.
//! - [`responses`]: the Responses API, `POST {base}/responses`, likewise against OpenAI or any
//!   endpoint serving it (Ollama v0.13.3+, vLLM, LM Studio, OpenRouter). Bearer-token auth.
//! - [`subscription`]: the Responses API against `chatgpt.com/backend-api/codex`, authenticated by
//!   ChatGPT subscription OAuth (Plus / Pro / Team / Business / Enterprise) and shaped like
//!   OpenAI's own Codex CLI.
//!
//! The two Responses backends share the wire format through [`responses_wire`]; Chat Completions
//! is a different protocol and shares nothing but [`data_url`].

pub(crate) mod chat_completions;
pub(crate) mod responses;
pub(crate) mod responses_wire;
pub(crate) mod subscription;

pub(crate) use chat_completions::OpenAiChatCompletionsProvider;
pub(crate) use responses::OpenAiResponsesProvider;
pub(crate) use subscription::ChatGptSubscriptionProvider;

/// A `usage` object of either OpenAI wire as the agent counts it.
///
/// Both wires fold the cache tiers into the total (`input_tokens` on Responses, `prompt_tokens` on
/// Chat Completions) and break them out under a `*_details` object, `cached_tokens` read from the
/// cache and `cache_write_tokens` written to it, while the agent counts each tier once, so both
/// come out of the total here.
pub(super) fn parse_usage(
    usage: &serde_json::Value,
    input_key: &str,
    input_details_key: &str,
    output_key: &str,
) -> meka_base::stats::TokenUsage {
    let field = |key: &str| usage.get(key).and_then(|value| value.as_u64()).unwrap_or(0);
    let detail = |key: &str| {
        usage
            .get(input_details_key)
            .and_then(|details| details.get(key))
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0)
    };
    let input = field(input_key);
    let cached = detail("cached_tokens").min(input);
    let written = detail("cache_write_tokens").min(input - cached);
    meka_base::stats::TokenUsage {
        input_tokens: input - cached - written,
        output_tokens: field(output_key),
        cache_creation_input_tokens: written,
        cache_read_input_tokens: cached,
    }
}

/// A `data:` URL for an image, the one piece of image wire-format both protocols share (Chat
/// Completions `image_url.url` and the Responses API `input_image.image_url`). `None` for a
/// reference whose bytes were never loaded, which the caller sends as a sentence instead.
fn data_url(source: &meka_base::image::ImageSource) -> Option<String> {
    Some(format!(
        "data:{};base64,{}",
        source.media_type(),
        source.base64_data()?
    ))
}

#[cfg(test)]
mod tests;
