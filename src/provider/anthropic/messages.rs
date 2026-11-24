//! `anthropic-messages`: the Anthropic Messages API against any endpoint serving it, with an API
//! key.
//!
//! `POST {base_url}/v1/messages` with `x-api-key`, and none of the Claude Code fingerprinting or
//! attestation machinery [`super::subscription`] needs: the two speak the same protocol and
//! differ only in how they authenticate and whose client they look like. The wire format is shared
//! through [`super::shared`].
//!
//! The key comes from the profile's stored credential, never from the environment: Meka reads no
//! provider env vars at all, so an ambient key cannot silently rebind which account a profile
//! bills.

use async_trait::async_trait;
use meka_base::{config::ThinkingMode, conversation::Message, error::Result};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::shared::{self, convert_messages_to_claude_content, convert_tools_to_claude_tools};
use crate::provider::{CompletionRequest, Provider, StreamEvent, ToolDefinition};

/// The `anthropic-messages` backend: one profile's model, endpoint and API key.
pub(crate) struct AnthropicMessagesProvider {
    client: reqwest::Client,
    api_key: String,
    base_url: String,
    model: String,
    /// See `AccountConfig::interleaved_thinking`.
    interleaved_thinking: bool,
    /// See [`meka_base::config::ProfileConfig::cache_control`].
    cache_control: bool,
    /// See `ProfileConfig::deferred_tools`: whether deferred tools are declared with
    /// `defer_loading` and loaded in place, under the `advanced-tool-use-2025-11-20` beta.
    deferred_tools: meka_base::config::DeferredTools,
    thinking: ThinkingMode,
    thinking_budget_tokens: u64,
    /// The settled `output_config.effort` for the request body, resolved once at construction from
    /// the profile's override. `None` (the unconfigured case) omits the field so Anthropic (or
    /// whatever endpoint `base_url` names) applies its own default. The direct Messages API takes
    /// effort with no beta header.
    resolved_effort: Option<String>,
    /// Per-request output token cap from the profile; `None` keeps the built-in default.
    max_output_tokens: Option<u64>,
    /// See [`meka_base::config::ProfileConfig::max_request_bytes`].
    max_request_bytes: Option<usize>,
    /// See [`meka_base::config::ProfileConfig::parameters`].
    parameters: serde_json::Map<String, serde_json::Value>,
}

impl AnthropicMessagesProvider {
    /// `api_key` is the credential `settings` carries, already checked to be one by the builder.
    pub(crate) fn from_settings(
        api_key: String,
        settings: crate::provider::ProviderBuilder,
    ) -> Result<Self> {
        let crate::provider::ProviderBuilder {
            model,
            base_url,
            interleaved_thinking,
            cache_control,
            deferred_tools,
            thinking,
            thinking_budget_tokens,
            effort,
            max_output_tokens,
            max_request_bytes,
            parameters,
            ..
        } = settings;
        let resolved_effort = crate::provider::resolve_effort_level(effort.as_deref());
        Ok(Self {
            client: crate::provider::build_http_client("anthropic-messages", |builder| builder)?,
            api_key,
            base_url: shared::normalize_claude_base_url(
                base_url
                    .as_deref()
                    .unwrap_or(crate::provider::DEFAULT_ANTHROPIC_BASE_URL),
            ),
            model,
            interleaved_thinking,
            cache_control,
            deferred_tools,
            thinking,
            thinking_budget_tokens,
            resolved_effort,
            max_output_tokens,
            max_request_bytes,
            parameters,
        })
    }

    /// The settled effort to send as `output_config.effort` (see [`Self::resolved_effort`]).
    fn wire_effort(&self) -> Option<String> {
        self.resolved_effort.clone()
    }

    fn compute_betas(&self, declares_deferred: bool) -> Option<String> {
        let mut parts: Vec<&str> = Vec::new();
        // The beta `defer_loading` and `tool_reference` need, sent only on a request that declares
        // a deferred tool: the profile's `deferred_tools` says whether this endpoint takes it.
        if declares_deferred {
            parts.push("advanced-tool-use-2025-11-20");
        }
        // Whether the endpoint takes the beta is the endpoint's fact, which this backend cannot
        // know from `base_url`; the account states it, defaulting to the direct API's answer, so
        // a gateway that rejects the header has a key rather than a `thinking = off`.
        if self.interleaved_thinking && self.thinking.is_on() {
            parts.push("interleaved-thinking-2025-05-14");
        }
        // No `context-1m-2025-08-07`: on the direct Messages API, 1M context is the *default* for
        // the current large-context models (Opus 4.6+, Sonnet 4.6, Fable 5) with no beta header,
        // so the 1M window is already what the request gets. See
        // <https://platform.claude.com/docs/en/build-with-claude/context-windows>. The
        // claude-subscription path does not send it either; see `compute_betas` there.
        if parts.is_empty() {
            None
        } else {
            Some(parts.join(","))
        }
    }

    pub(super) fn build_request_body(
        &self,
        system_prompt: &str,
        messages: &[Message],
        tools: &[ToolDefinition],
        stream: bool,
    ) -> serde_json::Value {
        // The API's own TTL. The one-hour breakpoint needs a beta this backend does not send, and
        // this endpoint is whatever `base_url` names. Whether a breakpoint goes out at all is the
        // profile's to say: a gateway may turn it into a paid cache of the whole prompt per turn.
        let claude_messages = convert_messages_to_claude_content(
            messages,
            self.cache_control
                .then_some(super::shared::CacheBreakpoint::Ephemeral),
        );

        let mut body = serde_json::Map::new();
        body.insert("model".to_string(), serde_json::json!(self.model));
        if !system_prompt.is_empty() {
            body.insert("system".to_string(), serde_json::json!(system_prompt));
        }
        body.insert("messages".to_string(), serde_json::json!(claude_messages));

        shared::insert_thinking_fields(
            &mut body,
            self.thinking,
            self.thinking_budget_tokens,
            self.max_output_tokens,
            None,
        );

        body.insert("stream".to_string(), serde_json::json!(stream));

        if !tools.is_empty() {
            body.insert(
                "tools".to_string(),
                serde_json::json!(convert_tools_to_claude_tools(tools)),
            );
        }

        // The direct Messages API takes `output_config.effort` in the body with no beta header
        // (unlike claude-subscription, which mirrors Claude Code's `effort-2025-11-24` beta). See
        // <https://platform.claude.com/docs/en/build-with-claude/effort>.
        if let Some(effort) = self.wire_effort() {
            body.insert(
                "output_config".to_string(),
                serde_json::json!({ "effort": effort }),
            );
        }
        crate::provider::add_parameters(&mut body, &self.parameters);

        serde_json::Value::Object(body)
    }

    fn apply_headers(
        &self,
        request: reqwest::RequestBuilder,
        declares_deferred: bool,
    ) -> reqwest::RequestBuilder {
        let mut request = request
            .header("accept", "application/json")
            .header("content-type", "application/json")
            .header("anthropic-version", "2023-06-01")
            .header("x-api-key", &self.api_key);

        if let Some(betas) = self.compute_betas(declares_deferred) {
            request = request.header("anthropic-beta", betas);
        }

        request
    }
}

impl crate::provider::credential::RefreshesCredential for AnthropicMessagesProvider {}

#[async_trait]
impl shared::ClaudeBackend for AnthropicMessagesProvider {
    fn client(&self) -> &reqwest::Client {
        &self.client
    }

    fn endpoint(&self) -> String {
        format!("{}/v1/messages", self.base_url)
    }

    fn max_request_bytes(&self) -> usize {
        self.max_request_bytes
            .unwrap_or(meka_base::config::ANTHROPIC_MAX_REQUEST_BYTES)
    }

    fn request_body(
        &self,
        system_prompt: &str,
        messages: &[Message],
        tools: &[ToolDefinition],
        deferred_tools: &[ToolDefinition],
        stream: bool,
        _attribution: &crate::provider::Attribution,
    ) -> serde_json::Value {
        let mut body = self.build_request_body(system_prompt, messages, tools, stream);
        shared::declare_deferred_tools(&mut body, deferred_tools);
        body
    }

    async fn authenticated_request(
        &self,
        request: reqwest::RequestBuilder,
        _has_tools: bool,
        declares_deferred: bool,
        stream: bool,
        _attribution: &crate::provider::Attribution,
    ) -> Result<reqwest::RequestBuilder> {
        let request = if stream {
            request.header("accept-encoding", "identity")
        } else {
            request
        };
        Ok(self.apply_headers(request, declares_deferred))
    }
}

#[async_trait]
impl Provider for AnthropicMessagesProvider {
    fn model(&self) -> Option<&str> {
        Some(&self.model)
    }

    fn deferred_tool_delivery(&self) -> crate::provider::DeferredToolDelivery {
        match self.deferred_tools {
            meka_base::config::DeferredTools::Native => {
                crate::provider::DeferredToolDelivery::Referenced
            }
            meka_base::config::DeferredTools::Append => {
                crate::provider::DeferredToolDelivery::Appended
            }
        }
    }

    async fn complete(
        &self,
        request: CompletionRequest<'_>,
        cancellation: CancellationToken,
    ) -> Result<crate::provider::Completion> {
        shared::complete(self, request, cancellation).await
    }

    async fn stream(
        &self,
        request: CompletionRequest<'_>,
        event_sender: mpsc::Sender<StreamEvent>,
        cancellation: CancellationToken,
    ) -> Result<()> {
        shared::stream(self, request, event_sender, cancellation).await
    }

    fn resolved_effort(&self) -> Option<String> {
        self.wire_effort()
    }
}

#[cfg(test)]
mod tests;
