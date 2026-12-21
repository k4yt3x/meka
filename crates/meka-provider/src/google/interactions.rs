//! `gemini-interactions`: Google's Interactions API against any endpoint that serves it, with an
//! API key.
//!
//! It posts to `{base_url}/interactions` with the key in `x-goog-api-key`, which reaches Google's
//! beta version by default, the one that serves client-side tool retrieval, and its stable version,
//! or a gateway, through `base_url`. The wire format lives in [`super::interactions_wire`].
//!
//! `generation_config.thinking_summaries` goes out by default behind the profile's
//! `reasoning_summary`, since a model that does not think may reject the field where one that does
//! needs it for its thinking to be shown. The endpoint's `tool_search` goes out behind the
//! profile's `deferred_tools`, since the stable version and some models refuse it.

use async_trait::async_trait;
use meka_base::{conversation::Message, error::Result};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::interactions_wire::{build_request_body, drive_interactions_sse_stream};
use crate::{CompletionRequest, Provider, StreamEvent, ToolDefinition};

/// The `gemini-interactions` backend: one profile's model, endpoint and API key.
pub(crate) struct GeminiInteractionsProvider {
    client: reqwest::Client,
    api_key: String,
    base_url: String,
    model: String,
    /// The settled `generation_config.thinking_level` for the request body, resolved once at
    /// construction from the profile's `effort`. `None` (the unconfigured case) omits the field so
    /// the endpoint applies the model's own default.
    resolved_effort: Option<String>,
    /// Per-request output token cap from the profile; `None` leaves the endpoint's default.
    max_output_tokens: Option<u64>,
    /// See [`meka_base::config::ProfileConfig::max_request_bytes`]; unset means no ceiling here.
    max_request_bytes: Option<usize>,
    /// See `ProfileConfig::deferred_tools`: whether deferred tools are loaded through the
    /// endpoint's own `tool_search`, which only its beta version serves.
    deferred_tools: meka_base::config::DeferredTools,
    /// See `ProfileConfig::reasoning_summary`.
    reasoning_summary: bool,
    /// See [`meka_base::config::ProfileConfig::parameters`].
    parameters: serde_json::Map<String, serde_json::Value>,
}

impl GeminiInteractionsProvider {
    /// `api_key` is the credential `settings` carries, already checked to be one by the builder.
    pub(crate) fn from_settings(api_key: String, settings: crate::ProviderBuilder) -> Result<Self> {
        let crate::ProviderBuilder {
            model,
            base_url,
            effort,
            max_output_tokens,
            max_request_bytes,
            deferred_tools,
            reasoning_summary,
            parameters,
            ..
        } = settings;
        Ok(Self {
            client: crate::build_http_client("gemini-interactions", |builder| builder)?,
            api_key,
            base_url: crate::normalize_base_url(
                base_url
                    .as_deref()
                    .unwrap_or(crate::DEFAULT_GEMINI_BASE_URL),
            ),
            model,
            resolved_effort: crate::resolve_effort_level(effort.as_deref()),
            max_output_tokens,
            max_request_bytes,
            deferred_tools,
            reasoning_summary,
            parameters,
        })
    }

    fn interactions_url(&self) -> String {
        format!("{}/interactions", self.base_url)
    }

    /// The origin of the endpoint, which a thought it signs records and which alone gets that
    /// signature back; see [`meka_base::conversation::OpaqueReasoning::ThoughtSignature`].
    fn origin(&self) -> Option<String> {
        crate::endpoint_origin(&self.interactions_url())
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
    ) -> serde_json::Value {
        let mut body = build_request_body(
            self.deferred_tool_delivery(),
            deferred_tools,
            &self.model,
            system_prompt,
            messages,
            tools,
            self.resolved_effort.as_deref(),
            self.reasoning_summary,
            self.max_output_tokens,
            self.origin().as_deref(),
        );
        if let Some(fields) = body.as_object_mut() {
            crate::add_parameters(fields, &self.parameters);
        }
        body
    }

    /// The serialized request, within the profile's ceiling when it states one; see
    /// [`crate::budget`].
    fn body_within_budget(
        &self,
        system_prompt: &str,
        messages: &[Message],
        tools: &[ToolDefinition],
        deferred_tools: &[ToolDefinition],
    ) -> Result<(String, Option<meka_base::ports::Notice>)> {
        match self.max_request_bytes {
            Some(max_request_bytes) => {
                crate::budget::fit_body_to_budget(messages, max_request_bytes, None, |messages| {
                    crate::budget::serialize_body(&self.build_body(
                        system_prompt,
                        messages,
                        tools,
                        deferred_tools,
                    ))
                })
            }
            None => Ok((
                crate::budget::serialize_body(&self.build_body(
                    system_prompt,
                    messages,
                    tools,
                    deferred_tools,
                ))?,
                None,
            )),
        }
    }
}

// An API key has nothing to refresh; the impl exists so every send goes through the one site that
// races a stop, `crate::credential::send_with_one_refresh`.
impl crate::credential::RefreshesCredential for GeminiInteractionsProvider {}

#[async_trait]
impl Provider for GeminiInteractionsProvider {
    fn model(&self) -> Option<&str> {
        Some(&self.model)
    }

    fn deferred_tool_delivery(&self) -> crate::DeferredToolDelivery {
        match self.deferred_tools {
            meka_base::config::DeferredTools::Native => crate::DeferredToolDelivery::Searched,
            meka_base::config::DeferredTools::Append => crate::DeferredToolDelivery::Appended,
        }
    }

    /// A whole reply is the stream aggregated: the request is always streamed, so this backend
    /// needs no second wire shape.
    async fn complete(
        &self,
        request: CompletionRequest<'_>,
        cancellation: CancellationToken,
    ) -> Result<crate::Completion> {
        let (event_sender, event_receiver) = mpsc::channel::<StreamEvent>(1024);
        let (stream_result, aggregated) = tokio::join!(
            self.stream(request, event_sender, cancellation),
            crate::aggregate_stream(event_receiver),
        );
        stream_result?;
        Ok(aggregated)
    }

    async fn stream(
        &self,
        request: CompletionRequest<'_>,
        event_sender: mpsc::Sender<StreamEvent>,
        cancellation: CancellationToken,
    ) -> Result<()> {
        let CompletionRequest {
            system_prompt,
            messages,
            tools,
            deferred_tools,
            ..
        } = request;
        let (body_json, redaction_notice) =
            self.body_within_budget(system_prompt, messages, tools, deferred_tools)?;
        // A send error here means the consumer hung up already, which the SSE driver reports
        // itself.
        if let Some(notice) = redaction_notice
            && event_sender
                .send(StreamEvent::Notice(notice))
                .await
                .is_err()
        {
            tracing::trace!("stream event receiver dropped");
        }

        let response = crate::credential::send_with_one_refresh(
            self,
            meka_base::error::ProviderRequest::Completion,
            |error| {
                meka_base::error::provider_transport_error(
                    "Interactions HTTP request failed",
                    error,
                    None,
                )
            },
            || async {
                Ok(self
                    .client
                    .post(self.interactions_url())
                    .header("x-goog-api-key", &self.api_key)
                    .header(reqwest::header::CONTENT_TYPE, "application/json")
                    .header(reqwest::header::ACCEPT, "text/event-stream")
                    .body(body_json.clone()))
            },
            &cancellation,
        )
        .await?;
        drive_interactions_sse_stream(
            response,
            self.origin(),
            crate::restated_fields(&body_json),
            event_sender,
            cancellation,
        )
        .await
    }

    fn resolved_effort(&self) -> Option<String> {
        self.resolved_effort.clone()
    }
}

#[cfg(test)]
mod tests;
