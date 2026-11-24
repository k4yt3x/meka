//! `openai-responses`: the Responses API against any endpoint that serves it, with an API key.
//!
//! The protocol sibling of [`super::chat_completions`] and the auth sibling of
//! [`super::subscription`]. It posts to `{base_url}/responses` with a bearer token, which reaches
//! OpenAI itself and equally reaches Ollama (v0.13.3+), vLLM, LM Studio and OpenRouter, all of
//! which implement the same endpoint. The wire format lives in [`super::responses_wire`].
//!
//! OpenAI's own fields go out by default, each behind a switch for an endpoint or a model that
//! refuses it: [`super::responses_wire::include_encrypted_reasoning`] and
//! [`super::responses_wire::request_reasoning_summary`] behind the profile's `encrypted_reasoning`
//! and `reasoning_summary`, since a model that does not reason may refuse them where one that
//! does needs them, and `prompt_cache_key` behind the account's, since only the endpoint decides
//! that one. Most servers ignore a field they do not know, and the one that rejects it names it, so
//! a switch turned off is the remedy rather than a guess made for every endpoint.

use async_trait::async_trait;
use meka_base::{conversation::Message, error::Result};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::responses_wire::{
    ResponsesBackend, build_request_body_for, include_encrypted_reasoning,
    request_reasoning_summary,
};
use crate::provider::{CompletionRequest, Provider, StreamEvent, ToolDefinition};

/// The `openai-responses` backend: one profile's model, endpoint and API key.
pub(crate) struct OpenAiResponsesProvider {
    client: reqwest::Client,
    api_key: String,
    base_url: String,
    model: String,
    /// The settled `reasoning.effort` for the request body, resolved once at construction from the
    /// profile's override. `None` (the unconfigured case) omits the `reasoning` block so the
    /// endpoint applies its own default, which matters most for the local servers this backend
    /// also reaches.
    resolved_effort: Option<String>,
    /// Per-request output token cap from the profile; `None` leaves the endpoint's default.
    max_output_tokens: Option<u64>,
    /// See [`meka_base::config::ProfileConfig::max_request_bytes`]; unset means no ceiling here.
    max_request_bytes: Option<usize>,
    /// See `ProfileConfig::deferred_tools`: whether deferred tools are declared with
    /// `defer_loading` and loaded through the endpoint's own `tool_search`.
    deferred_tools: meka_base::config::DeferredTools,
    /// See `ProfileConfig::encrypted_reasoning`.
    encrypted_reasoning: bool,
    /// See `ProfileConfig::reasoning_summary`.
    reasoning_summary: bool,
    /// See `AccountConfig::prompt_cache_key`.
    prompt_cache_key: bool,
    /// See [`meka_base::config::ProfileConfig::parameters`].
    parameters: serde_json::Map<String, serde_json::Value>,
}

impl OpenAiResponsesProvider {
    /// `api_key` is the credential `settings` carries, already checked to be one by the builder.
    pub(crate) fn from_settings(
        api_key: String,
        settings: crate::provider::ProviderBuilder,
    ) -> Result<Self> {
        let crate::provider::ProviderBuilder {
            model,
            base_url,
            effort: reasoning_effort,
            max_output_tokens,
            max_request_bytes,
            deferred_tools,
            encrypted_reasoning,
            reasoning_summary,
            prompt_cache_key,
            parameters,
            ..
        } = settings;
        let resolved_effort = crate::provider::resolve_effort_level(reasoning_effort.as_deref());
        Ok(Self {
            client: crate::provider::build_http_client("openai-responses", |builder| builder)?,
            api_key,
            // The same normalizer Chat Completions uses, and for the same reason:
            // `{base}/responses` composes exactly as `{base}/chat/completions` does, so
            // `https://api.openai.com/v1`, `http://localhost:11434/v1` and
            // `https://openrouter.ai/api/v1` all work verbatim.
            base_url: crate::provider::normalize_base_url(
                base_url
                    .as_deref()
                    .unwrap_or(crate::provider::DEFAULT_OPENAI_BASE_URL),
            ),
            model,
            resolved_effort,
            max_output_tokens,
            max_request_bytes,
            deferred_tools,
            encrypted_reasoning,
            reasoning_summary,
            prompt_cache_key,
            parameters,
        })
    }

    /// The settled reasoning-effort to send as `reasoning.effort` (see [`Self::resolved_effort`]).
    fn wire_effort(&self) -> Option<String> {
        self.resolved_effort.clone()
    }

    fn responses_url(&self) -> String {
        format!("{}/responses", self.base_url)
    }

    /// The request body, exactly as `stream` sends it.
    ///
    /// A named method rather than inline in `stream`, and the *only* body builder this backend has,
    /// so a test asserting what is on the wire is asserting the shipping path rather than a
    /// parallel copy of it.
    fn build_body(
        &self,
        system_prompt: &str,
        messages: &[Message],
        tools: &[ToolDefinition],
        deferred_tools: &[ToolDefinition],
        attribution: &crate::provider::Attribution,
    ) -> serde_json::Value {
        // A blob in the conversation goes back to the host that sealed it whatever the profile
        // asks of this request: `encrypted_reasoning` decides only whether the reply is sealed.
        let origin = self.origin();
        let mut body = build_request_body_for(
            self.deferred_tool_delivery(),
            deferred_tools,
            &self.model,
            system_prompt,
            messages,
            tools,
            self.wire_effort().as_deref(),
            self.max_output_tokens,
            true,
            origin.as_deref(),
        );
        if self.reasoning_summary {
            request_reasoning_summary(&mut body);
        }
        if self.encrypted_reasoning {
            include_encrypted_reasoning(&mut body);
        }
        // The conversation's id, as `chatgpt-subscription` sends it, so one conversation's
        // requests reach the cache holding its prefix.
        if self.prompt_cache_key
            && let Some(session_id) = attribution.session_id
            && let Some(fields) = body.as_object_mut()
        {
            fields.insert(
                "prompt_cache_key".into(),
                serde_json::Value::String(session_id.to_string()),
            );
        }
        if let Some(fields) = body.as_object_mut() {
            crate::provider::add_parameters(fields, &self.parameters);
        }
        body
    }
}

#[async_trait]
impl crate::provider::credential::RefreshesCredential for OpenAiResponsesProvider {}

#[async_trait::async_trait]
impl ResponsesBackend for OpenAiResponsesProvider {
    fn client(&self) -> &reqwest::Client {
        &self.client
    }

    fn endpoint(&self) -> String {
        self.responses_url()
    }

    fn request_body(
        &self,
        system_prompt: &str,
        messages: &[Message],
        tools: &[ToolDefinition],
        deferred_tools: &[ToolDefinition],
        attribution: &crate::provider::Attribution,
    ) -> serde_json::Value {
        self.build_body(system_prompt, messages, tools, deferred_tools, attribution)
    }

    fn max_request_bytes(&self) -> Option<usize> {
        self.max_request_bytes
    }

    async fn authenticated_request(
        &self,
        request: reqwest::RequestBuilder,
        _attribution: &crate::provider::Attribution,
    ) -> Result<reqwest::RequestBuilder> {
        Ok(request
            .header("Authorization", meka_base::text::bearer(&self.api_key))
            .header("Accept", "text/event-stream"))
    }
}

#[async_trait]
impl Provider for OpenAiResponsesProvider {
    fn model(&self) -> Option<&str> {
        Some(&self.model)
    }

    fn deferred_tool_delivery(&self) -> crate::provider::DeferredToolDelivery {
        match self.deferred_tools {
            meka_base::config::DeferredTools::Native => {
                crate::provider::DeferredToolDelivery::Searched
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
        super::responses_wire::complete(self, request, cancellation).await
    }

    async fn stream(
        &self,
        request: CompletionRequest<'_>,
        event_sender: mpsc::Sender<StreamEvent>,
        cancellation: CancellationToken,
    ) -> Result<()> {
        super::responses_wire::stream(self, request, event_sender, cancellation).await
    }

    fn resolved_effort(&self) -> Option<String> {
        self.wire_effort()
    }
}

#[cfg(test)]
mod tests;
