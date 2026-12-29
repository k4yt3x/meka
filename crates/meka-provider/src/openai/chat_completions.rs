//! `openai-chat-completions`: the Chat Completions API against any endpoint serving it, with an
//! API key.
//!
//! `POST {base_url}/chat/completions`, reaching OpenAI and anything implementing that format
//! (Ollama, vLLM, LM Studio, OpenRouter, Synthetic, LiteLLM, local proxies). This is *not* the
//! legacy `/v1/completions`, a different protocol with no tool calling that several of those same
//! servers also expose and that Meka does not implement.
//!
//! The protocol sibling is [`super::responses`], which takes the same key against OpenAI's newer
//! format; unlike the Responses pair, Chat Completions has one implementation here and shares no
//! wire module.
//!
//! The key comes from the profile's stored credential, never from the environment.

use async_trait::async_trait;
use meka_base::{
    conversation::{ContentBlock, Message, OpaqueReasoning, Role},
    error::{MekaError, Result},
    stats::TokenUsage,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::{
    CompletionRequest, Provider, Stop, StopReason, StreamEvent, ToolDefinition,
    sse::{End, Step},
};

/// The `openai-chat-completions` backend: one profile's model, endpoint and API key.
pub(crate) struct OpenAiChatCompletionsProvider {
    client: reqwest::Client,
    api_key: String,
    base_url: String,
    model: String,
    /// The settled `reasoning_effort` for the request body, resolved once at construction from the
    /// profile's override. `None` (the unconfigured case) omits the field so the endpoint applies
    /// its own default, which matters most for the local servers this backend also reaches.
    resolved_effort: Option<String>,
    max_output_tokens: Option<u64>,
    /// See [`meka_base::config::ProfileConfig::max_request_bytes`]; unset means no ceiling here.
    max_request_bytes: Option<usize>,
    /// See `ProfileConfig::deferred_tools`: whether a loaded tool joins the array or is called
    /// through `tool_call`. The protocol has no mechanism of its own, so `native` is refused when
    /// the profile is read.
    deferred_tools: meka_base::config::DeferredTools,
    /// See `AccountConfig::stream_usage`.
    stream_usage: bool,
    /// See [`meka_base::config::ProfileConfig::parameters`].
    parameters: serde_json::Map<String, serde_json::Value>,
}

impl OpenAiChatCompletionsProvider {
    /// `api_key` is the credential `settings` carries, already checked to be one by the builder.
    pub(crate) fn from_settings(api_key: String, settings: crate::ProviderBuilder) -> Result<Self> {
        let crate::ProviderBuilder {
            model,
            base_url,
            effort: reasoning_effort,
            max_output_tokens,
            max_request_bytes,
            deferred_tools,
            stream_usage,
            parameters,
            ..
        } = settings;
        let resolved_effort = crate::resolve_effort_level(reasoning_effort.as_deref());
        Ok(Self {
            client: crate::build_http_client("openai-chat-completions", |builder| builder)?,
            api_key,
            base_url: crate::normalize_base_url(
                base_url
                    .as_deref()
                    .unwrap_or(crate::DEFAULT_OPENAI_BASE_URL),
            ),
            model,
            resolved_effort,
            max_output_tokens,
            max_request_bytes,
            deferred_tools,
            stream_usage,
            parameters,
        })
    }

    /// The settled reasoning-effort to send as `reasoning_effort` (see [`Self::resolved_effort`]).
    fn wire_effort(&self) -> Option<String> {
        self.resolved_effort.clone()
    }

    /// The serialized request, within the profile's ceiling when it states one; see
    /// [`crate::budget`].
    fn request_body_within_budget(
        &self,
        system_prompt: &str,
        messages: &[Message],
        tools: &[ToolDefinition],
        stream: bool,
    ) -> Result<(String, Option<meka_base::ports::Notice>)> {
        crate::budget::fit_body_to_budget(messages, self.max_request_bytes, None, |messages| {
            crate::budget::serialize_body(&self.build_request_body(
                system_prompt,
                messages,
                tools,
                stream,
            ))
        })
    }

    /// The request body: the conversation as Chat Completions messages, the tools, and the
    /// profile's effort and output cap when it states them.
    pub(super) fn build_request_body(
        &self,
        system_prompt: &str,
        messages: &[Message],
        tools: &[ToolDefinition],
        stream: bool,
    ) -> serde_json::Value {
        let mut openai_messages = Vec::new();

        if !system_prompt.is_empty() {
            openai_messages.push(serde_json::json!({
                "role": "system",
                "content": system_prompt,
            }));
        }

        for message in messages {
            match message.role {
                Role::User => {
                    let has_tool_results = message.carries_tool_results();

                    if has_tool_results {
                        for block in &message.content {
                            if let ContentBlock::ToolResult {
                                tool_use_id,
                                content,
                                ..
                            } = block
                            {
                                // Chat Completions restricts the `tool` role's content to text: the
                                // reference defines `ChatCompletionToolMessageParam.content` as
                                // `string | array of ChatCompletionContentPartText` and notes "for
                                // tool messages, only type `text` is supported", with vision on
                                // `user` messages only. So image blocks collapse to the literal
                                // "[Image]" via `tool_result_text_content`. The Responses API takes
                                // `input_image` in `function_call_output.output`, and its encoder
                                // emits them.
                                let text = ContentBlock::tool_result_text_content(content);
                                let tool_message = serde_json::json!({
                                    "role": "tool",
                                    "tool_call_id": tool_use_id,
                                    "content": text,
                                });
                                // No `is_error`: the `tool` message has no such field in this
                                // API, and an endpoint that validates its schema rejects the
                                // whole request for it. The text carries the failure.
                                openai_messages.push(tool_message);
                            }
                        }
                    }
                    // No `match` on `ContentBlock` here means the compiler can't force this
                    // path to handle `Image`; it must be done by hand. When the user message
                    // carries images, Chat Completions wants a `content` array of `text` +
                    // `image_url` parts (vision is user-role only); otherwise a plain string.
                    let has_images = message
                        .content
                        .iter()
                        .any(|block| matches!(block, ContentBlock::Image { .. }));
                    // Text beside tool results is a message that arrived while the tools ran (an
                    // inbox item), and this wire has no place for it inside a `tool` message: it
                    // follows them as a `user` message, which the spec allows after the run of
                    // tool messages a call demands. A message of tool results alone adds nothing.
                    let has_text = !message.wire_text().is_empty();
                    if !has_tool_results || has_text || has_images {
                        if has_images {
                            let mut parts: Vec<serde_json::Value> = Vec::new();
                            // The context block and the words, as one text part.
                            let text = message.wire_text();
                            if !text.is_empty() {
                                parts.push(serde_json::json!({"type": "text", "text": text}));
                            }
                            for block in &message.content {
                                if let ContentBlock::Image { source } = block {
                                    parts.push(match super::data_url(source) {
                                        Some(url) => serde_json::json!({
                                            "type": "image_url",
                                            "image_url": { "url": url },
                                        }),
                                        None => serde_json::json!({
                                            "type": "text",
                                            "text": meka_base::image::UNRESOLVED_IMAGE_PLACEHOLDER,
                                        }),
                                    });
                                }
                            }
                            openai_messages.push(serde_json::json!({
                                "role": "user",
                                "content": parts,
                            }));
                        } else {
                            openai_messages.push(serde_json::json!({
                                "role": "user",
                                "content": message.wire_text(),
                            }));
                        }
                    }
                }
                Role::Assistant => {
                    let tool_calls: Vec<_> = message
                        .content
                        .iter()
                        .filter_map(|block| match block {
                            ContentBlock::ToolUse {
                                id,
                                name,
                                input,
                                unparsed,
                                ..
                            } => Some(serde_json::json!({
                                "id": id,
                                "type": "function",
                                "function": {
                                    "name": name,
                                    "arguments": meka_base::conversation::call_arguments_text(
                                        input,
                                        unparsed.as_ref(),
                                    ),
                                }
                            })),
                            _ => None,
                        })
                        .collect();

                    let mut assistant_message = if tool_calls.is_empty() {
                        serde_json::Map::from_iter([
                            ("role".into(), serde_json::json!("assistant")),
                            ("content".into(), serde_json::json!(message.text_content())),
                        ])
                    } else {
                        let text = message.text_content();
                        let mut with_calls = serde_json::Map::from_iter([
                            ("role".into(), serde_json::json!("assistant")),
                            ("tool_calls".into(), serde_json::json!(tool_calls)),
                        ]);
                        if !text.is_empty() {
                            with_calls.insert("content".into(), serde_json::json!(text));
                        }
                        with_calls
                    };
                    // The words the model declined in, in the field the spec keeps for them.
                    let refusal: String = message
                        .content
                        .iter()
                        .filter_map(|block| match block {
                            ContentBlock::Refusal { text, .. } => Some(text.as_str()),
                            _ => None,
                        })
                        .collect();
                    if !refusal.is_empty() {
                        assistant_message.insert("refusal".into(), serde_json::json!(refusal));
                    }
                    // The readable reasoning goes back in the field this wire keeps for it,
                    // whichever endpoint returned it: DeepSeek's thinking mode wants every
                    // earlier turn's reasoning once tools are sent, tool call or not. A Claude
                    // signature or a sealed Responses blob is nothing this endpoint can read,
                    // and has no place here.
                    let reasoning = message
                        .content
                        .iter()
                        .filter_map(|block| match block {
                            ContentBlock::Thinking { parts, .. } => {
                                Some(meka_base::conversation::reasoning_as_streamed(parts))
                            }
                            _ => None,
                        })
                        .collect::<String>();
                    if !reasoning.is_empty() {
                        assistant_message
                            .insert("reasoning_content".into(), serde_json::json!(reasoning));
                    }
                    openai_messages.push(serde_json::Value::Object(assistant_message));
                }
            }
        }

        let mut body = serde_json::Map::from_iter([
            ("model".into(), serde_json::json!(self.model)),
            ("messages".into(), serde_json::json!(openai_messages)),
            ("stream".into(), serde_json::json!(stream)),
        ]);

        // OpenAI omits `usage` from streamed responses unless explicitly asked; without this the
        // final usage-only chunk never arrives and token accounting (the `/status` context gauge,
        // auto-compact) silently reads zero for streaming turns. An endpoint that rejects the field
        // is the account's `stream_usage` to turn off.
        if stream && self.stream_usage {
            body.insert(
                "stream_options".into(),
                serde_json::json!({ "include_usage": true }),
            );
        }

        let reasoning_effort = self.wire_effort();
        if let Some(effort) = &reasoning_effort {
            body.insert("reasoning_effort".into(), serde_json::json!(effort));
        }
        // Only the profile's own cap: the endpoint's default is the endpoint's fact, and this
        // backend reaches whatever `base_url` names. A floor sent whenever `effort` is set would be
        // rejected by every model with a smaller output cap, and each rejection would cost a
        // degraded retry that fails the same way.
        if let Some(max_output) = self.max_output_tokens {
            body.insert(
                "max_completion_tokens".into(),
                serde_json::json!(max_output),
            );
        }

        if !tools.is_empty() {
            let openai_tools: Vec<_> = tools
                .iter()
                .map(|tool| {
                    serde_json::json!({
                        "type": "function",
                        "function": {
                            "name": tool.name,
                            "description": tool.description,
                            "parameters": tool.parameters,
                        }
                    })
                })
                .collect();
            body.insert("tools".into(), serde_json::json!(openai_tools));
        }
        crate::add_parameters(&mut body, &self.parameters);

        serde_json::Value::Object(body)
    }

    /// The assistant message, stop reason and usage out of a non-streaming response.
    pub(super) fn parse_non_streaming_response(
        &self,
        response: &serde_json::Value,
    ) -> Result<(Message, Stop, TokenUsage)> {
        let choice = response
            .get("choices")
            .and_then(|choices| choices.get(0))
            .ok_or_else(|| not_a_completion("no choices in response", &response.to_string()))?;

        let stated_stop = choice
            .get("finish_reason")
            .and_then(|reason| reason.as_str())
            .map(|finish_reason| chat_stop(choice, finish_reason));

        let assistant_message = choice
            .get("message")
            .ok_or_else(|| not_a_completion("no 'message' in choice", &response.to_string()))?;
        let mut content_blocks = Vec::new();

        let reasoning = reasoning_of(assistant_message);
        if let Some((_, reasoning)) = reasoning {
            content_blocks.push(ContentBlock::Thinking {
                parts: vec![meka_base::conversation::ReasoningPart {
                    kind: reasoning_kind(assistant_message)
                        .unwrap_or(meka_base::conversation::ReasoningKind::Reasoning),
                    text: reasoning.to_string(),
                }],
                opaque: Some(OpaqueReasoning::Verbatim),
                provider_fields: None,
            });
        }

        match assistant_message.get("content") {
            Some(serde_json::Value::String(text)) if !text.is_empty() => {
                content_blocks.push(ContentBlock::Text {
                    text: text.clone(),
                    provider_fields: None,
                });
            }
            Some(serde_json::Value::String(_) | serde_json::Value::Null) | None => {}
            // Content in a shape the spec does not define, kept as it came.
            Some(other) => content_blocks.push(ContentBlock::Unrecognized {
                parts: vec![other.clone()],
            }),
        }
        if let Some(refusal) = assistant_message
            .get("refusal")
            .and_then(|refusal| refusal.as_str())
            .filter(|refusal| !refusal.is_empty())
        {
            content_blocks.push(ContentBlock::Refusal {
                text: refusal.to_string(),
                provider_fields: None,
            });
        }

        if let Some(tool_calls) = assistant_message
            .get("tool_calls")
            .and_then(|tool_calls| tool_calls.as_array())
        {
            for tool_call in tool_calls {
                // A call [`call_identity`] does not read is kept as it came and never run.
                let Some((id, name)) = call_identity(
                    stated(tool_call.get("type")),
                    stated(tool_call.get("id")),
                    stated(
                        tool_call
                            .get("function")
                            .and_then(|function| function.get("name")),
                    ),
                ) else {
                    content_blocks.push(ContentBlock::Unrecognized {
                        parts: vec![tool_call.clone()],
                    });
                    continue;
                };
                let arguments = tool_call
                    .get("function")
                    .and_then(|function| function.get("arguments"));
                let provider_fields = tool_call
                    .as_object()
                    .and_then(|call| crate::fields_beyond(call, CALL_FIELDS_READ));
                content_blocks.push(match crate::arguments_from_reply(&name, arguments) {
                    Ok(input) => ContentBlock::ToolUse {
                        id,
                        name,
                        input,
                        unparsed: None,
                        provider_fields,
                    },
                    Err(unparsed) => crate::refused_tool_use(id, name, unparsed, provider_fields),
                });
            }
        }

        let token_usage = response
            .get("usage")
            .map(|usage| {
                super::parse_usage(
                    usage,
                    "prompt_tokens",
                    "prompt_tokens_details",
                    "completion_tokens",
                )
            })
            .unwrap_or_default();

        let has_calls = content_blocks
            .iter()
            .any(|block| matches!(block, ContentBlock::ToolUse { .. }));
        let stop = stated_stop
            .unwrap_or_else(|| unstated_stop(has_calls))
            .with_refusal_of(&content_blocks);
        Ok((
            Message {
                role: Role::Assistant,
                content: content_blocks,
                provider_fields: message_remainder(
                    assistant_message,
                    reasoning.map(|(field, _)| field),
                ),
            },
            stop,
            token_usage,
        ))
    }
}

/// The failure of a whole reply that is not a completion: what is wrong with it, then the body the
/// endpoint sent, cut as a relayed body is. The body is not read for an `error`: the spec defines
/// none under a 200, and its reference client reads none there.
fn not_a_completion(what: &str, body: &str) -> MekaError {
    // The message carries the body cut to a bound, so the log keeps it whole.
    tracing::debug!("Chat Completions reply that is not a completion: {body}");
    MekaError::Provider(format!(
        "{what}: {}",
        meka_base::error::bounded_upstream_body(meka_base::error::render_error_body(body))
    ))
}

// An API key has nothing to refresh; the impl exists so every send goes through the one site that
// races a stop, `crate::credential::send_with_one_refresh`.
impl crate::credential::RefreshesCredential for OpenAiChatCompletionsProvider {}

#[async_trait]
impl Provider for OpenAiChatCompletionsProvider {
    fn model(&self) -> Option<&str> {
        Some(&self.model)
    }

    fn deferred_tool_delivery(&self) -> crate::DeferredToolDelivery {
        crate::DeferredToolDelivery::of(self.deferred_tools, crate::DeferredToolDelivery::Appended)
    }

    async fn complete(
        &self,
        request: CompletionRequest<'_>,
        cancellation: CancellationToken,
    ) -> Result<crate::Completion> {
        // An endpoint may answer only a stream, so a session whose turns stream asks this way too.
        if request.streaming {
            return crate::complete_by_streaming(|event_sender| {
                self.stream(request, event_sender, cancellation)
            })
            .await;
        }
        let CompletionRequest {
            system_prompt,
            messages,
            tools,
            ..
        } = request;
        let (body_json, redaction_notice) =
            self.request_body_within_budget(system_prompt, messages, tools, false)?;

        let response = crate::credential::send_with_one_refresh(
            self,
            meka_base::error::ProviderRequest::Completion,
            |error| meka_base::error::provider_transport_error("HTTP request failed", error, None),
            || async {
                Ok(self
                    .client
                    .post(format!("{}/chat/completions", self.base_url))
                    .header("Authorization", meka_base::text::bearer(&self.api_key))
                    .header(reqwest::header::CONTENT_TYPE, "application/json")
                    .body(body_json.clone()))
            },
            &cancellation,
        )
        .await?;

        let retry_after = meka_base::error::parse_retry_after(response.headers());
        let response = crate::succeeded(
            response,
            "completion",
            meka_base::error::ProviderRequest::Completion,
            &cancellation,
        )
        .await?;
        let response_text =
            meka_base::error::read_whole_reply(response, retry_after, &cancellation).await?;

        let response_json: serde_json::Value =
            serde_json::from_str(&response_text).map_err(|error| {
                not_a_completion(&format!("invalid JSON response ({error})"), &response_text)
            })?;

        let (message, stop, usage) = self.parse_non_streaming_response(&response_json)?;
        Ok(crate::Completion {
            message,
            stop,
            model: crate::response_model(&response_json),
            usage,
            response_fields: response_json
                .as_object()
                .and_then(|response| response_remainder(response, Some(0))),
            notices: redaction_notice.into_iter().collect(),
        })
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
            ..
        } = request;
        let (body_json, redaction_notice) =
            self.request_body_within_budget(system_prompt, messages, tools, true)?;
        crate::forward_notice(redaction_notice, &event_sender).await;

        let response = crate::credential::send_with_one_refresh(
            self,
            meka_base::error::ProviderRequest::Completion,
            |error| meka_base::error::provider_transport_error("HTTP request failed", error, None),
            || async {
                Ok(self
                    .client
                    .post(format!("{}/chat/completions", self.base_url))
                    .header("Authorization", meka_base::text::bearer(&self.api_key))
                    .header(reqwest::header::CONTENT_TYPE, "application/json")
                    .body(body_json.clone()))
            },
            &cancellation,
        )
        .await?;

        let mut protocol = ChatCompletionsStream::default();
        let ended = crate::sse::drive(
            response,
            "Chat Completions",
            &event_sender,
            &cancellation,
            &mut protocol,
        )
        .await;
        match ended {
            Ok(end) => conclude_stream(end, protocol, &event_sender).await,
            // A stream cut short still delivered what arrived: the calls and the fields it held.
            Err(error) => {
                settle_stream(&mut protocol, &event_sender).await;
                Err(error)
            }
        }
    }

    fn resolved_effort(&self) -> Option<String> {
        self.wire_effort()
    }
}

/// End the stream: close reasoning nothing followed, finalize pending tool calls and emit the
/// single `MessageEnd`, preferring the recorded `finish_reason` and falling back to tool presence
/// when none arrived.
///
/// A stream that stopped without saying so is a failure, not a short turn. The read ending before
/// `[DONE]` (a proxy closing the chunked response, a dropped connection) is indistinguishable
/// from the terminal frame unless it is tracked, and treating the two alike commits a truncated
/// message as a finished one: `final_stop` is `None`, so the fallback stamps `EndTurn` and the
/// partial answer is persisted as complete with no retry. `StreamError` is retryable, so the
/// existing retry path applies. A close *after* the `finish_reason` chunk is the other case: the
/// stream has said everything it had to, and a gateway that omits the `[DONE]` sentinel is read
/// the way the Claude driver reads a close after `message_delta`. Failing it would drop every
/// tool call of the turn.
async fn conclude_stream(
    end: End,
    mut protocol: ChatCompletionsStream,
    event_sender: &mpsc::Sender<StreamEvent>,
) -> Result<()> {
    protocol.saw_done = matches!(end, End::Finished);
    if matches!(end, End::Ended) && !protocol.saw_reply_end() {
        let message = "OpenAI stream ended before a terminal event".to_string();
        tracing::warn!("{message}");
        let error = crate::sse::stream_error(event_sender, message).await;
        settle_stream(&mut protocol, event_sender).await;
        return Err(error);
    }
    let Some(has_tools) = settle_stream(&mut protocol, event_sender).await else {
        return Ok(());
    };
    let stop = protocol
        .final_stop
        .take()
        .unwrap_or_else(|| unstated_stop(has_tools));
    if event_sender
        .send(StreamEvent::MessageEnd { stop })
        .await
        .is_err()
    {
        tracing::trace!("stream event receiver dropped");
    }
    Ok(())
}

/// Hand over what the stream holds, however it ended: the reasoning closed, each call it
/// assembled, and the message's and the response's own fields as folded. Whether it made calls;
/// `None` once the receiver is gone.
async fn settle_stream(
    protocol: &mut ChatCompletionsStream,
    event_sender: &mpsc::Sender<StreamEvent>,
) -> Option<bool> {
    if !protocol.close_reasoning(event_sender).await {
        return None;
    }
    let has_tools = protocol.finalize_tool_calls(event_sender).await;
    let followed = place_of(&protocol.completion, protocol.choice_index);
    let message_fields = followed
        .and_then(|followed| {
            protocol
                .completion
                .get("choices")
                .and_then(|choices| choices.get(followed))
                .and_then(|choice| choice.get("message"))
        })
        .and_then(|message| message_remainder(message, protocol.reasoning_field));
    let response_fields = response_remainder(&protocol.completion, followed);
    for event in message_fields
        .map(StreamEvent::MessageFields)
        .into_iter()
        .chain(response_fields.map(StreamEvent::ResponseFields))
    {
        if event_sender.send(event).await.is_err() {
            tracing::trace!("stream event receiver dropped");
            return None;
        }
    }
    Some(has_tools)
}

/// The stop of a reply that named no `finish_reason`, which the spec requires: a round when it
/// made calls, else an end, with no word of the provider's recorded for it. One rule for a whole
/// reply and a streamed one.
fn unstated_stop(has_calls: bool) -> Stop {
    Stop::of(if has_calls {
        StopReason::ToolUse
    } else {
        StopReason::EndTurn
    })
}

/// The Chat Completions driver's state between frames.
#[derive(Default)]
struct ChatCompletionsStream {
    tool_call_accumulators: std::collections::HashMap<u64, ToolCallAccumulator>,
    /// Set when a `finish_reason` chunk arrives. The read keeps going afterward so the trailing
    /// usage chunk (emitted by `stream_options.include_usage`) is captured; finalization and the
    /// single MessageEnd run once the stream ends.
    final_stop: Option<Stop>,
    /// Whether the read ended at the stream's terminal frame, `[DONE]`.
    saw_done: bool,
    /// A reasoning block is open: its deltas have streamed and nothing has followed them yet. The
    /// wire marks no end of reasoning, so the first content or tool-call delta closes it, and the
    /// stream's end closes one that nothing followed.
    reasoning_open: bool,
    /// The kind of the open block's part in progress, once a delta has said it.
    reasoning_kind: Option<meka_base::conversation::ReasoningKind>,
    /// The `index` of the choice this stream follows: the first one it names. A profile's
    /// `parameters` may ask for `n` answers, which stream interleaved, one choice per chunk.
    choice_index: Option<u64>,
    /// Whether the model the chunks name has been passed on: every chunk names it.
    model_named: bool,
    /// The completion as its chunks state it, folded as the reference client folds them.
    completion: serde_json::Map<String, serde_json::Value>,
    /// The field the followed choice's reasoning came under, which its blocks hold.
    reasoning_field: Option<&'static str>,
    /// The place the part events sent so far are of: [`WORDS_PLACE`], or a call's
    /// ([`call_place`]).
    place: crate::CurrentPlace,
}

/// One call of the message's `tool_calls`, as its fragments have assembled it.
#[derive(Default)]
struct ToolCallAccumulator {
    /// The call's fragments as they came, which are what is kept of one that never states what
    /// the spec requires of a call ([`call_identity`]).
    fragments: Vec<serde_json::Value>,
    call_type: Option<String>,
    id: Option<String>,
    name: Option<String>,
    arguments: String,
    /// Whether a fragment carried `arguments` as the string the spec defines; a call none did
    /// carried no arguments, which a whole reply's call may not either.
    carried_arguments: bool,
    /// Arguments a fragment carried as something other than the string the spec defines, which
    /// refuse the call with what they were.
    unread_arguments: Option<serde_json::Value>,
    /// Every field the call's fragments carried beyond its index, id, type and function.
    provider_fields: Option<meka_base::conversation::ProviderFields>,
    /// Whether the call's start has been told.
    announced: bool,
}

impl ToolCallAccumulator {
    /// The call's id and name, once its fragments have stated what the spec requires of a call.
    fn call_identity(&self) -> Option<(String, String)> {
        call_identity(
            self.call_type.as_deref(),
            self.id.as_deref(),
            self.name.as_deref(),
        )
    }

    /// The call's start, once: the first time it is asked with what the spec requires of a call
    /// known.
    fn announce(&mut self) -> Option<StreamEvent> {
        if self.announced {
            return None;
        }
        let (id, name) = self.call_identity()?;
        self.announced = true;
        Some(StreamEvent::ToolUseStart { id, name })
    }
}

/// What a field of a call states: its string, or nothing when the string is empty or the field is
/// absent or holds something else.
fn stated(field: Option<&serde_json::Value>) -> Option<&str> {
    field
        .and_then(serde_json::Value::as_str)
        .filter(|stated| !stated.is_empty())
}

/// The id and the name of a call of a function, the one kind of tool Meka declares, when the call
/// states the `type`, the `id` and the function's `name` the spec requires of one. A call of
/// another type, as of none, is a shape Meka has no reading for.
fn call_identity(
    call_type: Option<&str>,
    id: Option<&str>,
    name: Option<&str>,
) -> Option<(String, String)> {
    (call_type? == "function").then_some(())?;
    Some((id?.to_string(), name?.to_string()))
}

/// The place of the reply's reasoning and words. The message holds its words as one `content`,
/// whatever they arrived between, so a call announced while words still stream stands at a place
/// after them ([`call_place`]) and they are recorded whole ahead of it, as a whole reply's are.
const WORDS_PLACE: u64 = 0;

/// The place of the call at `index` of the message's `tool_calls`: after [`WORDS_PLACE`], in the
/// list's order.
fn call_place(index: u64) -> u64 {
    index.saturating_add(WORDS_PLACE + 1)
}

impl ChatCompletionsStream {
    /// Whether the stream said the reply ended, with a `finish_reason` or with its terminal frame,
    /// rather than simply stopping.
    fn saw_reply_end(&self) -> bool {
        self.final_stop.is_some() || self.saw_done
    }

    /// Send `events`, of the part at `place`, saying first which place they are of when the events
    /// before them were another's. `false` once the receiver is gone.
    async fn send(
        &mut self,
        place: u64,
        events: Vec<StreamEvent>,
        event_sender: &mpsc::Sender<StreamEvent>,
    ) -> bool {
        let mut placed = Vec::new();
        self.place.at(place, events, &mut placed);
        crate::sse::send_all(placed, event_sender).await
    }

    /// Hand over each call the fragments assembled, in index order and each at its place. One that
    /// is no call ([`call_identity`]) is kept as its fragments came and never run. When the stream
    /// said the reply ended ([`Self::saw_reply_end`]), a call is read as a whole reply's is, and
    /// one whose fragments carried no arguments is refused for it. When it did not, no call is
    /// known to be whole, since this wire ends a call only where the reply ends: each is refused as
    /// one the reply ended inside of, with the arguments it had been sent. Whether any call was
    /// made.
    async fn finalize_tool_calls(&mut self, event_sender: &mpsc::Sender<StreamEvent>) -> bool {
        let ended = self.saw_reply_end();
        let mut has_calls = false;
        let mut indices: Vec<u64> = self.tool_call_accumulators.keys().copied().collect();
        indices.sort();
        for index in indices {
            let Some(accumulator) = self.tool_call_accumulators.remove(&index) else {
                continue;
            };
            let events = match accumulator.call_identity() {
                Some((id, name)) => {
                    has_calls = true;
                    let arguments = if ended {
                        match (&accumulator.unread_arguments, accumulator.carried_arguments) {
                            (Some(unread), _) => crate::arguments_from_reply(&name, Some(unread)),
                            (None, true) => {
                                crate::finalize_tool_arguments(&name, &accumulator.arguments)
                            }
                            (None, false) => crate::arguments_from_reply(&name, None),
                        }
                    } else {
                        Err(crate::unfinished_call(match accumulator.unread_arguments {
                            Some(unread) => unread.to_string(),
                            None => accumulator.arguments,
                        }))
                    };
                    vec![crate::call_event(
                        id,
                        name,
                        arguments,
                        accumulator.provider_fields,
                    )]
                }
                None => accumulator
                    .fragments
                    .into_iter()
                    .map(StreamEvent::Unrecognized)
                    .collect(),
            };
            if !self.send(call_place(index), events, event_sender).await {
                return has_calls;
            }
        }
        has_calls
    }

    /// Close the open reasoning block, if any, so its text becomes a thinking block ahead of
    /// whatever comes next. `false` once the receiver is gone.
    async fn close_reasoning(&mut self, event_sender: &mpsc::Sender<StreamEvent>) -> bool {
        if !self.reasoning_open {
            return true;
        }
        self.reasoning_open = false;
        let closed = StreamEvent::ThinkingComplete {
            opaque: Some(OpaqueReasoning::Verbatim),
            provider_fields: None,
        };
        self.send(WORDS_PLACE, vec![closed], event_sender).await
    }
}

/// How a choice ended: its `finish_reason` classed, the word itself, and OpenRouter's
/// `native_finish_reason`, the upstream provider's own word, beside it when the choice carries one.
fn chat_stop(choice: &serde_json::Value, finish_reason: &str) -> Stop {
    let details = choice
        .get("native_finish_reason")
        .filter(|native| !native.is_null())
        .map(|native| {
            serde_json::Map::from_iter([("native_finish_reason".to_string(), native.clone())])
        });
    Stop {
        reason: parse_openai_stop_reason(finish_reason),
        word: Some(finish_reason.to_string()),
        explanation: None,
        details,
    }
}

/// The fields of a tool call Meka reads; every other is the provider's, recorded with the call.
const CALL_FIELDS_READ: &[&str] = &["index", "id", "type", "function"];

/// The reasoning an endpoint attached to a message or delta, under either spelling of the field,
/// with the field it came under: `reasoning_content` (DeepSeek, Kimi, Qwen, GLM, xAI) or
/// `reasoning` (vLLM, OpenRouter). An empty string is what a content chunk carries for it, and is
/// nothing.
fn reasoning_of(carrier: &serde_json::Value) -> Option<(&'static str, &str)> {
    ["reasoning_content", "reasoning"]
        .into_iter()
        .find_map(|field| {
            carrier
                .get(field)
                .and_then(|reasoning| reasoning.as_str())
                .filter(|reasoning| !reasoning.is_empty())
                .map(|reasoning| (field, reasoning))
        })
}

/// What kind of reasoning `carrier`'s reasoning field holds, as OpenRouter's `reasoning_details`
/// beside it says: a summary when its readable entry is a `reasoning.summary`, raw reasoning when
/// it is a `reasoning.text`. `None` when no entry says, which for a whole message, and every other
/// endpoint's reasoning field, is raw reasoning.
fn reasoning_kind(carrier: &serde_json::Value) -> Option<meka_base::conversation::ReasoningKind> {
    carrier
        .get("reasoning_details")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|detail| detail.get("type").and_then(serde_json::Value::as_str))
        .find_map(|kind| match kind {
            "reasoning.summary" => Some(meka_base::conversation::ReasoningKind::Summary),
            "reasoning.text" => Some(meka_base::conversation::ReasoningKind::Reasoning),
            _ => None,
        })
}

/// A message's fields nothing else holds: every one but its role and what its blocks hold, the
/// content, the refusal, the calls and the reasoning field Meka read.
fn message_remainder(
    message: &serde_json::Value,
    reasoning_field: Option<&str>,
) -> Option<meka_base::conversation::ProviderFields> {
    let mut held = vec!["role", "content", "refusal", "tool_calls"];
    held.extend(reasoning_field);
    message
        .as_object()
        .and_then(|message| crate::fields_beyond(message, &held))
}

/// A completion's fields nothing else holds: all of it but the model, and in the choice at
/// `followed` its message, which the reply holds, and how it finished, which its stop holds. The
/// raw `usage` stays, since Meka holds only its own count of it.
fn response_remainder(
    completion: &serde_json::Map<String, serde_json::Value>,
    followed: Option<usize>,
) -> Option<meka_base::conversation::ProviderFields> {
    let mut remainder = completion.clone();
    remainder.remove("model");
    if let Some(choice) = followed.and_then(|followed| {
        remainder
            .get_mut("choices")
            .and_then(serde_json::Value::as_array_mut)
            .and_then(|choices| choices.get_mut(followed))
            .and_then(serde_json::Value::as_object_mut)
    }) {
        for held in ["message", "delta", "finish_reason", "native_finish_reason"] {
            choice.remove(held);
        }
    }
    (!remainder.is_empty()).then_some(remainder)
}

/// Fold `chunk` into `completion` as the reference client folds a streamed completion
/// (openai-python `lib/streaming/chat/_completions.py`): a choice's `delta` folds into its
/// `message` and its `logprobs` into its own, by [`crate::accumulate_delta`]. The
/// reference takes a choice's `finish_reason` from the latest chunk that states one, and keeps any
/// other field from the chunk that first stated it, which drops what a later chunk adds
/// (`service_tier`, OpenRouter's `native_finish_reason`); every field here takes its latest
/// non-null statement, as `finish_reason` does there.
fn fold_chunk(
    completion: &mut serde_json::Map<String, serde_json::Value>,
    chunk: &serde_json::Value,
) {
    use serde_json::Value;
    let Some(chunk) = chunk.as_object() else {
        return;
    };
    for (key, value) in chunk {
        if key != "choices" {
            crate::state_latest(completion, key, value);
            continue;
        }
        let Some(choices) = value.as_array() else {
            continue;
        };
        let folded = completion
            .entry("choices".to_string())
            .or_insert_with(|| Value::Array(Vec::new()));
        let Some(folded) = folded.as_array_mut() else {
            continue;
        };
        for choice in choices.iter().filter_map(Value::as_object) {
            let index = choice.get("index").cloned().unwrap_or(Value::from(0));
            let place = match folded
                .iter()
                .position(|held| held.get("index") == Some(&index))
            {
                Some(place) => place,
                None => {
                    folded.push(serde_json::json!({ "index": index }));
                    folded.len() - 1
                }
            };
            let Some(entry) = folded.get_mut(place).and_then(Value::as_object_mut) else {
                continue;
            };
            for (field, value) in choice {
                let target = match field.as_str() {
                    "delta" => "message",
                    "logprobs" => "logprobs",
                    _ => {
                        crate::state_latest(entry, field, value);
                        continue;
                    }
                };
                let Some(value) = value.as_object() else {
                    continue;
                };
                let slot = entry.entry(target.to_string()).or_insert(Value::Null);
                if !slot.is_object() {
                    *slot = Value::Object(serde_json::Map::new());
                }
                if let Some(slot) = slot.as_object_mut() {
                    crate::accumulate_delta(slot, value);
                }
            }
        }
    }
}

/// Where in `completion`'s folded choices the choice under `index` sits.
fn place_of(
    completion: &serde_json::Map<String, serde_json::Value>,
    index: Option<u64>,
) -> Option<usize> {
    let index = index?;
    completion
        .get("choices")
        .and_then(serde_json::Value::as_array)?
        .iter()
        .position(|choice| choice.get("index").and_then(serde_json::Value::as_u64) == Some(index))
}

#[async_trait]
impl crate::sse::Protocol for ChatCompletionsStream {
    async fn frame(
        &mut self,
        event: eventsource_stream::Event,
        event_sender: &mpsc::Sender<StreamEvent>,
    ) -> Result<Step> {
        if event.data == "[DONE]" {
            return Ok(Step::Finished);
        }
        let data = crate::sse::frame_json("Chat Completions", &event.data)?;
        match handle_stream_chunk(&data, self, event_sender).await {
            ChunkOutcome::Continue => Ok(Step::Continue),
            ChunkOutcome::Stop => Ok(Step::ReceiverGone),
            ChunkOutcome::Fail(error) => Err(error),
        }
    }
}

/// Whether the caller should keep reading the stream after a chunk. `Stop` means the event receiver
/// has been dropped, so there is nobody left to stream to; `Fail` means the endpoint reported an
/// error inside the stream, which ends the turn the way a failed request would; the read loop
/// announces it on the channel.
#[derive(Debug)]
enum ChunkOutcome {
    Continue,
    Stop,
    Fail(MekaError),
}

/// Folds one Chat Completions streaming chunk into the in-progress response: forwards usage,
/// reasoning and text, accumulates tool-call fragments by index, and records the stop reason.
///
/// Extracted from the read loop so the chunk shapes real endpoints emit can be tested without an
/// HTTP server.
async fn handle_stream_chunk(
    data: &serde_json::Value,
    stream: &mut ChatCompletionsStream,
    event_sender: &mpsc::Sender<StreamEvent>,
) -> ChunkOutcome {
    // An error object in a 200 stream is how OpenRouter, vLLM and OpenAI itself report a failure
    // that began after the headers went out. It has no `choices`, so reading past it would commit
    // whatever had streamed as a finished turn with no error and no retry.
    //
    // `"error": null` is a field some servers emit on every chunk, and is no error.
    if let Some(error) = data.get("error").filter(|error| !error.is_null()) {
        tracing::debug!("Chat Completions error frame: {data}");
        return ChunkOutcome::Fail(meka_base::error::provider_stream_error_object(
            error,
            "the endpoint reported an error in the stream",
        ));
    }

    // The response as the chunks state it: its envelope told as soon as it is known, so a reply
    // cut short keeps it, and the whole of it at the stream's end.
    let first = stream.completion.is_empty();
    fold_chunk(&mut stream.completion, data);
    if first
        && let Some(fields) = response_remainder(
            &stream
                .completion
                .iter()
                .filter(|(key, _)| *key != "choices")
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
            None,
        )
        && event_sender
            .send(StreamEvent::ResponseFields(fields))
            .await
            .is_err()
    {
        tracing::trace!("stream event receiver dropped");
        return ChunkOutcome::Stop;
    }

    if !stream.model_named
        && let Some(model) = crate::response_model(data)
    {
        stream.model_named = true;
        if event_sender.send(StreamEvent::Model(model)).await.is_err() {
            tracing::trace!("stream event receiver dropped");
            return ChunkOutcome::Stop;
        }
    }

    // A chunk states the usage whole or not at all. `"usage": null` (OpenAI puts it on every chunk
    // ahead of the usage chunk) states nothing, as the response's record reads a null, so a
    // gateway that repeats it after the usage chunk leaves the reply's counts and its record
    // agreeing.
    if let Some(usage) = data.get("usage").filter(|usage| usage.is_object()) {
        tracing::debug!("chat completions usage: {usage}");
        let token_usage = super::parse_usage(
            usage,
            "prompt_tokens",
            "prompt_tokens_details",
            "completion_tokens",
        );
        if event_sender
            .send(StreamEvent::Usage(token_usage))
            .await
            .is_err()
        {
            tracing::trace!("stream event receiver dropped");
            return ChunkOutcome::Stop;
        }
    }

    // The first choice the stream names is the answer, whatever number a server gives it; a choice
    // under another `index` is one more of `n` answers, left out rather than mixed in.
    let index_of = |choice: &serde_json::Value| {
        choice
            .get("index")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0)
    };
    let Some(choice) = data
        .get("choices")
        .and_then(|choices| choices.as_array())
        .and_then(|choices| {
            let followed = *stream
                .choice_index
                .get_or_insert(index_of(choices.first()?));
            choices.iter().find(|choice| index_of(choice) == followed)
        })
    else {
        return ChunkOutcome::Continue;
    };

    if let Some(finish_reason) = choice
        .get("finish_reason")
        .and_then(|reason| reason.as_str())
    {
        // Record the stop reason but keep reading: with `stream_options.include_usage` the usage
        // arrives in a trailing chunk AFTER this one (and before `[DONE]`). Finalization and the
        // single MessageEnd happen once the stream ends, back in the caller.
        //
        // Fall through to the delta below rather than returning here: OpenAI itself sends
        // `finish_reason` alone with an empty delta, but vLLM-backed endpoints coalesce the final
        // content or tool_calls delta into this same chunk whenever generation ends before the
        // stream flushes it separately. Skipping the delta would drop it, which for a tool call
        // leaves `finish_reason: "tool_calls"` with no tool-use block at all: a silently empty
        // turn.
        stream.final_stop = Some(chat_stop(choice, finish_reason));
    }

    let Some(delta) = choice.get("delta") else {
        return ChunkOutcome::Continue;
    };

    if let Some((field, reasoning)) = reasoning_of(delta) {
        stream.reasoning_field.get_or_insert(field);
        // A block's words open a part of raw reasoning unless a part of another kind opens first;
        // a delta whose details state no kind continues the part in progress.
        let current = stream
            .reasoning_kind
            .filter(|_| stream.reasoning_open)
            .unwrap_or(meka_base::conversation::ReasoningKind::Reasoning);
        let kind = reasoning_kind(delta).unwrap_or(current);
        // The wire marks no start of reasoning, so its first words are what say the model has
        // begun to think, as a block's start says on the wires that have one.
        let begins = (!stream.reasoning_open).then_some(StreamEvent::ThinkingProgress {
            estimated_tokens: None,
        });
        stream.reasoning_open = true;
        stream.reasoning_kind = Some(kind);
        let opens = (kind != current).then_some(StreamEvent::ThinkingPart { kind, number: None });
        let events = begins
            .into_iter()
            .chain(opens)
            .chain([StreamEvent::ThinkingDelta(reasoning.to_string())])
            .collect();
        if !stream.send(WORDS_PLACE, events, event_sender).await {
            return ChunkOutcome::Stop;
        }
    }

    // The answer streams as a string, which the spec defines; anything else is a shape Meka
    // reads nothing from, kept as it came.
    let content = match delta.get("content") {
        Some(serde_json::Value::String(text)) if !text.is_empty() => {
            Some(StreamEvent::TextDelta(text.clone()))
        }
        Some(serde_json::Value::String(_) | serde_json::Value::Null) | None => None,
        Some(other) => Some(StreamEvent::Unrecognized(other.clone())),
    };
    let refusal = delta
        .get("refusal")
        .and_then(|refusal| refusal.as_str())
        .filter(|refusal| !refusal.is_empty())
        .map(|refusal| StreamEvent::RefusalDelta(refusal.to_string()));
    for event in content.into_iter().chain(refusal) {
        if !stream.close_reasoning(event_sender).await
            || !stream.send(WORDS_PLACE, vec![event], event_sender).await
        {
            return ChunkOutcome::Stop;
        }
    }

    let Some(tool_calls) = delta
        .get("tool_calls")
        .and_then(|tool_calls| tool_calls.as_array())
    else {
        return ChunkOutcome::Continue;
    };
    if !tool_calls.is_empty() && !stream.close_reasoning(event_sender).await {
        return ChunkOutcome::Stop;
    }

    for tool_call in tool_calls {
        // A fragment the spec places by its `index` in the message's `tool_calls`; one without,
        // or with one that is no index of a list, is a shape it does not define, kept as it came.
        let Some(index) = tool_call.get("index").and_then(serde_json::Value::as_u64) else {
            let kept = vec![StreamEvent::Unrecognized(tool_call.clone())];
            if !stream.send(WORDS_PLACE, kept, event_sender).await {
                return ChunkOutcome::Stop;
            }
            continue;
        };

        // Keyed on the index alone. The type, the id and the name are each filled in by the first
        // fragment that states one, so an endpoint that sends the name and the first arguments
        // before the id still assembles one call, and an empty string, which states nothing,
        // leaves the field to a fragment that fills it in; a call that never states all three is
        // kept as its fragments came.
        let accumulator = stream.tool_call_accumulators.entry(index).or_default();
        accumulator.fragments.push(tool_call.clone());
        // Whatever else a fragment carries is the provider's, kept as it came (Gemini's
        // `extra_content`).
        if let Some(fields) = tool_call
            .as_object()
            .and_then(|call| crate::fields_beyond(call, CALL_FIELDS_READ))
        {
            crate::accumulate_delta(
                accumulator
                    .provider_fields
                    .get_or_insert_with(Default::default),
                &fields,
            );
        }
        let function = tool_call.get("function");
        for (held, field) in [
            (&mut accumulator.call_type, tool_call.get("type")),
            (&mut accumulator.id, tool_call.get("id")),
            (
                &mut accumulator.name,
                function.and_then(|function| function.get("name")),
            ),
        ] {
            if held.is_none() {
                *held = stated(field).map(str::to_string);
            }
        }
        match function.and_then(|function| function.get("arguments")) {
            Some(serde_json::Value::String(args)) => {
                accumulator.carried_arguments = true;
                accumulator.arguments.push_str(args);
            }
            Some(serde_json::Value::Null) | None => {}
            // Arguments the spec defines as a string, sent as something else: the call is
            // refused with what was sent, never run on the arguments it did not give.
            Some(other) => accumulator.unread_arguments = Some(other.clone()),
        }

        // The call's start is told while its arguments still stream, so a surface shows the call
        // being written as it does on the wires that mark a call's start.
        if let Some(start) = accumulator.announce()
            && !stream
                .send(call_place(index), vec![start], event_sender)
                .await
        {
            return ChunkOutcome::Stop;
        }
    }

    ChunkOutcome::Continue
}

fn parse_openai_stop_reason(reason: &str) -> StopReason {
    match reason {
        "stop" => StopReason::EndTurn,
        "tool_calls" => StopReason::ToolUse,
        "length" => StopReason::MaxTokens,
        "content_filter" => StopReason::ContentFilter,
        other => {
            tracing::warn!(
                "OpenAI returned unrecognized finish_reason {other:?}; mapping to Unknown"
            );
            StopReason::Unknown
        }
    }
}

#[cfg(test)]
mod tests;
