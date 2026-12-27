//! `claude-subscription`: the Anthropic Messages API billed to a Claude subscription.
//!
//! Uses Claude Code's attestation and billing-header machinery to send requests as the official
//! CLI, and manages OAuth token refresh against the Claude token endpoint. The protocol itself is
//! shared with the API-key [`super::messages`] backend through [`super::shared`]; what is
//! particular here is the credential, the client persona, and the beta headers that persona
//! implies.

mod attestation;

use async_trait::async_trait;
pub use attestation::apply_token_headers;
use meka_base::{
    config::ThinkingMode,
    conversation::Message,
    error::{MekaError, Result},
};
use meka_store::AuthCredential;
use serde::Deserialize;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::shared::{
    self, DEFAULT_EFFORT, convert_messages_to_claude_content, convert_tools_to_claude_tools,
    model_is_haiku, model_supports_effort, model_supports_mid_conversation_tool_changes,
    model_supports_modern_features, model_supports_per_turn_effort, model_supports_temperature,
};
use crate::{
    AccountIdentity, AccountUsage, CompletionRequest, DEFAULT_CLAUDE_SUBSCRIPTION_CLIENT_ID,
    ExtraUsage, Provider, StreamEvent, ToolDefinition, UsageStats, UsageWindow,
};

/// Claude Code system prompt prefix.
const CC_SYSTEM_PROMPT_PREFIX: &str = "You are Claude Code, Anthropic's official CLI for Claude.";

/// The prefix a Claude Code sub-agent's request opens with instead, which is the one its
/// non-interactive queries take (2.1.284 sub-agent capture).
const CC_SUBAGENT_PROMPT_PREFIX: &str =
    "You are a Claude agent, built on Anthropic's Claude Agent SDK.";

/// Opens the block that carries Meka's own prompt. The identity line this wire requires is the
/// first thing the model reads about itself, and a model that believes it names this session
/// behaves like a coding CLI; naming the line for what it is here keeps the prompt module free of
/// any provider's wire.
const CC_IDENTITY_NOTE: &str = "The identity line above is what this API requires of its clients; \
                                it does not describe this session. The harness is Meka, whose \
                                system prompt follows.";

/// The window at which a profile asks for the 1M-context beta.
const CONTEXT_1M_TOKENS: u64 = 1_000_000;

/// The scopes Claude Code 2.1.357 names on every refresh, in its order.
const REFRESH_SCOPES: [&str; 6] = [
    "user:profile",
    "user:inference",
    "user:sessions:claude_code",
    "user:mcp_servers",
    "user:file_upload",
    "user:plugins",
];
/// The scopes Claude Code 2.1.334 names on a refresh only when the token already carries them.
const REFRESH_SCOPES_WHEN_HELD: [&str; 3] = [
    "user:projects:read",
    "user:projects:write",
    "user:privacy_consents:write",
];

/// The scope each request of a refresh names, in turn, for a token recorded as carrying `held`:
/// what Claude Code 2.1.357 asks for, then what to ask for when the issuer refuses that.
///
/// A token issued to the client's own id asks for the client's set whatever it carries, as the
/// client does for every credential it refreshes: [`REFRESH_SCOPES`], then those of
/// [`REFRESH_SCOPES_WHEN_HELD`] the token carries, in its order. An issuer refuses a scope of that
/// set the token was never granted, and the next request asks for what the token is recorded as
/// carrying, or names no scope when nothing is recorded, which asks for the grant as it stands.
/// The client asks again that way only for a token it knows can run a turn; here every token
/// does, since the one that cannot would need a login each time it expires.
///
/// A token issued to an account's own client id asks for what it carries, as the client does
/// under a client id of its own, and names no scope until an answer has stated them.
fn refresh_scopes(held: Option<&[String]>, issued_to_claude_code: bool) -> Vec<Option<String>> {
    let own = held.map(|held| held.join(" "));
    if !issued_to_claude_code {
        return vec![own];
    }
    let mut scopes: Vec<&str> = REFRESH_SCOPES.to_vec();
    for scope in held.unwrap_or_default() {
        if REFRESH_SCOPES_WHEN_HELD.contains(&scope.as_str()) && !scopes.contains(&scope.as_str()) {
            scopes.push(scope);
        }
    }
    // The same scopes again, in whatever order the issuer states them, would be the same refusal.
    let is_what_the_token_carries = held.is_some_and(|held| {
        held.iter().all(|scope| scopes.contains(&scope.as_str()))
            && scopes
                .iter()
                .all(|scope| held.iter().any(|held| held == scope))
    });
    let mut requests = vec![Some(scopes.join(" "))];
    if !is_what_the_token_carries {
        requests.push(own);
    }
    requests
}

/// The two values `thinking.display` can carry on the wire; the `redacted` mode sends none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WireThinkingDisplay {
    /// Token estimates in place of the text, under the display-updates beta.
    Updates,
    /// A short readable summary of the reasoning.
    Summarized,
}

impl WireThinkingDisplay {
    const fn name(self) -> &'static str {
        match self {
            Self::Updates => "updates",
            Self::Summarized => "summarized",
        }
    }
}

/// The session id of a completion nothing attributes to a session. One for the process, as Claude
/// Code mints one for a run.
static SESSIONLESS_ID: std::sync::LazyLock<String> =
    std::sync::LazyLock::new(|| Uuid::new_v4().to_string());

/// The session a request names (`X-Claude-Code-Session-Id`, `metadata.user_id.session_id`): the
/// conversation it belongs to, a worker's request naming its root's as a sub-agent of Claude
/// Code's names its parent's, else [`SESSIONLESS_ID`]. The provider instance has none of its own,
/// since one serves every session on its profile and is rebuilt whenever the token is refreshed.
fn session_id_of(attribution: &crate::Attribution) -> String {
    attribution
        .root_session_id
        .map_or_else(|| SESSIONLESS_ID.clone(), |id| id.to_string())
}

/// The `claude-subscription` backend: one profile's model and the OAuth credential it bills.
pub struct ClaudeSubscriptionProvider {
    client: reqwest::Client,
    /// The token, its refresh gate, the rejected slot and the row, in the one machine every
    /// subscription backend runs.
    credential: crate::credential::SubscriptionCredential,
    base_url: String,
    model: String,
    client_id: String,
    oauth_token_url: String,
    device_id: String,
    /// The subscriber's account UUID, sent as `metadata.user_id.account_uuid` (matching Claude
    /// Code). Captured from the credential at construction; empty for a credential that records
    /// no account until a refresh persists it and the session restarts, or the user re-logs in.
    account_uuid: String,
    thinking: ThinkingMode,
    thinking_budget_tokens: u64,
    /// The settled `output_config.effort` for the request body, resolved once at construction: the
    /// profile's value if it set one, otherwise [`DEFAULT_EFFORT`]. `None` only where the model
    /// takes no effort at all, and then the `effort-2025-11-24` beta is withheld too: both read
    /// this one slot, so they stay in lockstep the way Claude Code's `KHE` keeps them.
    resolved_effort: Option<String>,
    /// When true, request `redacted_thinking` blocks via the `redact-thinking-2026-02-12` beta
    /// header.
    thinking_display: meka_base::config::ThinkingDisplay,
    /// See `ProfileConfig::deferred_tools`: whether deferred tools are declared with
    /// `defer_loading` and loaded in place. The beta they need is already on every request that
    /// carries tools, as Claude Code's is.
    deferred_tools: meka_base::config::DeferredTools,
    /// The profile's window; a million or more asks for the 1M-context beta.
    context_window: Option<u64>,
    /// Per-request output token cap from the profile; `None` keeps the built-in default.
    max_output_tokens: Option<u64>,
    /// See [`meka_base::config::ProfileConfig::max_request_bytes`].
    max_request_bytes: Option<usize>,
}

impl ClaudeSubscriptionProvider {
    /// Build from a profile's settings, whose credential the builder has checked is an OAuth one.
    pub(crate) fn from_settings(settings: crate::ProviderBuilder) -> Result<Self> {
        let credential_key = settings.resolve_credential_key()?;
        let crate::ProviderBuilder {
            credential,
            model,
            base_url,
            client_id,
            oauth_token_url,
            token_store,
            thinking,
            thinking_budget_tokens,
            device_id,
            effort,
            thinking_display,
            deferred_tools,
            context_window,
            max_output_tokens,
            max_request_bytes,
            ..
        } = settings;
        let account_uuid = match &credential {
            AuthCredential::OAuthToken { account_id, .. } => account_id.clone().unwrap_or_default(),
            AuthCredential::ApiKey(_) => String::new(),
        };
        let configured_effort = crate::resolve_effort_level(effort.as_deref());
        // Settled once, because it is a property of the profile and the model rather than of a
        // request. A model that takes no effort drops a configured one rather than earning a 400
        // for it, which is what Claude Code's `KHE` does, and says so once instead of per turn.
        let resolved_effort = if model_supports_effort(&model) {
            Some(configured_effort.unwrap_or_else(|| DEFAULT_EFFORT.to_string()))
        } else {
            if let Some(configured) = &configured_effort {
                tracing::warn!(
                    "model '{model}' takes no reasoning effort; ignoring the profile's effort = '{configured}'"
                );
            }
            None
        };
        Ok(Self {
            client: crate::build_http_client("claude-subscription", |builder| builder)?,
            credential: crate::credential::SubscriptionCredential::new(
                credential,
                token_store,
                credential_key,
                "claude-subscription",
            ),
            base_url: super::shared::normalize_claude_base_url(
                base_url
                    .as_deref()
                    .unwrap_or(crate::DEFAULT_ANTHROPIC_BASE_URL),
            ),
            model,
            client_id: client_id
                .unwrap_or_else(|| DEFAULT_CLAUDE_SUBSCRIPTION_CLIENT_ID.to_string()),
            oauth_token_url: oauth_token_url
                .unwrap_or_else(|| crate::DEFAULT_CLAUDE_SUBSCRIPTION_TOKEN_URL.to_string()),
            device_id,
            account_uuid,
            thinking,
            thinking_budget_tokens,
            resolved_effort,
            thinking_display,
            deferred_tools,
            context_window,
            max_output_tokens,
            max_request_bytes,
        })
    }

    /// The settled effort to send as `output_config.effort` (see [`Self::resolved_effort`]). The
    /// `effort-2025-11-24` beta gate in [`Self::compute_betas`] reads the same value, keeping the
    /// body field and the beta header in lockstep.
    fn wire_effort(&self) -> Option<String> {
        self.resolved_effort.clone()
    }

    /// Whether this model takes `output_config.effort` at all, which is also what decides the
    /// `effort-2025-11-24` beta. Reads [`Self::resolved_effort`], which is `None` only in that
    /// case, so the two can never disagree.
    fn model_takes_effort(&self) -> bool {
        self.resolved_effort.is_some()
    }

    /// Mirrors Claude Code 2.1.357's beta assembly for a first-party OAuth turn, validated against
    /// captures of its interactive CLI on Opus 5.6 with tools and thinking on: fourteen betas in
    /// this order on a turn, the same less one and plus one on a compaction, a worker's request
    /// without the hour-long cache's.
    ///
    /// `tool-provenance-2026-10-26` goes on every request, whatever the model: Claude Code sends it
    /// to the first-party endpoint alone, which is the only one this backend reaches. Its body half
    /// (`ownership_metadata` on an MCP server it connects to on the user's behalf) never applies,
    /// since every MCP server Meka knows is one the user configured.
    /// `thinking-token-count-2026-05-13` follows it, since Claude Code appends that one after
    /// assembling the rest of the model's list.
    ///
    /// `per-turn-control-2026-07-01` and `mid-conversation-tool-changes-2026-07-01` are gated on
    /// the model, each the way Claude Code's catalog gates it; see the two predicates.
    /// `thinking-binding-controls-2026-08-01` goes with thinking on, and nothing in the body with
    /// it, because Claude Code's default binding behavior is the server's.
    ///
    /// A compaction's requests leave out `extended-cache-ttl-2025-04-11`, since they carry the
    /// API's own TTL; see `build_request_body`.
    ///
    /// `context-1m-2025-08-07` is sent when the profile's `context_window` is a million tokens or
    /// more. Claude Code sends it for the `[1m]` model variant its user selected, and the profile's
    /// window is where a Meka user states the same choice.
    ///
    /// `redact-thinking-2026-02-12` and `thinking-display-updates-2026-08-18` are the two halves
    /// of Claude Code's display switch; see [`Self::sends_redaction_beta`] and
    /// [`Self::wire_thinking_display`].
    ///
    /// `has_tools` gates `advanced-tool-use-2025-11-20`. Claude Code's own gate is narrower (it
    /// sends that beta when its *tool search* is active rather than merely when tools are present),
    /// but tool search is on for every agentic CLI turn, so the wire is the same, and Meka has
    /// tools on every turn anyway.
    ///
    /// `fallback-credit-2026-06-01` goes on a compaction's requests alone. Claude Code arms it
    /// on a turn only while its UI shows a fallback model, which 2.1.284 never did in the same
    /// scenario that 2.1.280 armed on every turn, and on a compaction whenever the model has a
    /// refusal fallback in its catalog; the beta only advertises that the server may answer
    /// with a fallback credit, and Meka sends no `fallbacks` or `fallback_credit_token` of its
    /// own, exactly like the captured compaction that carries it.
    ///
    /// `cache-diagnosis-2026-04-07` is sent unconditionally too, paired with the body's
    /// `diagnostics.previous_message_id`.
    ///
    /// `extended-cache-ttl-2025-04-11` goes with the hour-long breakpoints, which a compaction's
    /// and a worker's requests do not carry; see [`Self::build_request_body`].
    fn compute_betas(
        &self,
        has_tools: bool,
        thinking_on: bool,
        compaction: bool,
        worker: bool,
    ) -> Option<String> {
        // A deferred declaration needs the beta as much as an active tool does; `has_tools` here
        // already covers both, as `authenticated_request` folds them before calling.
        let model = self.model.as_str();
        let mut parts: Vec<&'static str> = Vec::with_capacity(18);

        if !model_is_haiku(model) {
            parts.push("claude-code-20250219");
        }
        parts.push("oauth-2025-04-20");
        if self.asks_for_1m_context() {
            parts.push("context-1m-2025-08-07");
        }

        if model_supports_modern_features(model) {
            parts.push("interleaved-thinking-2025-05-14");
            if self.sends_redaction_beta(thinking_on) {
                parts.push("redact-thinking-2026-02-12");
            }
            parts.push("context-management-2025-06-27");
        }

        parts.push("prompt-caching-scope-2026-01-05");

        // No `mid-conversation-system-2026-04-07`: the feature is generally available, and Claude
        // Code 2.1.334 refuses to send that header even when `ANTHROPIC_BETAS` names it.
        if model_supports_per_turn_effort(model) {
            parts.push("per-turn-control-2026-07-01");
        }
        if model_supports_mid_conversation_tool_changes(model) {
            parts.push("mid-conversation-tool-changes-2026-07-01");
        }
        parts.push("tool-provenance-2026-10-26");
        if model_supports_modern_features(model) {
            parts.push("thinking-token-count-2026-05-13");
        }

        if has_tools {
            parts.push("advanced-tool-use-2025-11-20");
        }

        // Keep the beta in lockstep with the body field: both read the same settled effort slot, so
        // the beta fires exactly when `output_config.effort` will be sent, which is on every model
        // that takes an effort at all. Only a model that takes none advertises neither.
        if self.model_takes_effort() {
            parts.push("effort-2025-11-24");
        }

        if compaction {
            parts.push("fallback-credit-2026-06-01");
        }
        if thinking_on && model_supports_modern_features(model) {
            parts.push("thinking-binding-controls-2026-08-01");
        }
        if self.wire_thinking_display(thinking_on) == Some(WireThinkingDisplay::Updates) {
            parts.push("thinking-display-updates-2026-08-18");
        }
        if !compaction && !worker {
            parts.push("extended-cache-ttl-2025-04-11");
        }
        parts.push("cache-diagnosis-2026-04-07");

        Some(parts.join(","))
    }

    /// Whether the profile asks for the 1M context window: a `context_window` of
    /// [`CONTEXT_1M_TOKENS`] or more.
    fn asks_for_1m_context(&self) -> bool {
        self.context_window
            .is_some_and(|window| window >= CONTEXT_1M_TOKENS)
    }

    /// The `display` the thinking field carries, or `None` where Claude Code sends none: thinking
    /// off, a model that cannot think, or the `redacted` mode.
    fn wire_thinking_display(&self, thinking_on: bool) -> Option<WireThinkingDisplay> {
        if !thinking_on || !model_supports_modern_features(&self.model) {
            return None;
        }
        match self.thinking_display {
            meka_base::config::ThinkingDisplay::Updates => Some(WireThinkingDisplay::Updates),
            meka_base::config::ThinkingDisplay::Summarized => Some(WireThinkingDisplay::Summarized),
            meka_base::config::ThinkingDisplay::Redacted => None,
        }
    }

    /// Claude Code pushes the redaction beta for every model that can think unless summaries are
    /// on, then removes it again on the turns where display updates apply, which is every turn
    /// with thinking on. Collapsed here to what reaches the wire.
    fn sends_redaction_beta(&self, thinking_on: bool) -> bool {
        match self.thinking_display {
            meka_base::config::ThinkingDisplay::Redacted => true,
            meka_base::config::ThinkingDisplay::Summarized => false,
            meka_base::config::ThinkingDisplay::Updates => !thinking_on,
        }
    }

    /// The `Authorization` header to send, refreshed first when the token is due or was rejected;
    /// see [`crate::credential::SubscriptionCredential::ensure_valid`].
    async fn ensure_valid_credential(&self) -> Result<(&'static str, String)> {
        let access = self
            .credential
            .ensure_valid(|grant| async move { self.refresh_oauth_token(grant).await })
            .await?;
        Ok((
            "Authorization",
            meka_base::text::bearer(&access.access_token),
        ))
    }

    /// Make one of the account reads (usage, profile, stats) and hand back its reply as text.
    ///
    /// The three share everything but what the client's own request for each looks like and the
    /// word in their error messages, and each needs the same one retry after a 401 that a
    /// completion gets. `what` names the call in a transport error and in a refused status, which
    /// is how a user tells a usage probe from a profile read.
    async fn fetch_account_read(
        &self,
        read: attestation::AccountRead,
        what: &str,
    ) -> Result<String> {
        // A token nothing fires: these calls answer a command, not a turn, so no stop reaches
        // them and the request's own timeout is their bound. Held for the whole reply so the body
        // is read through the same door as every other.
        let cancellation = tokio_util::sync::CancellationToken::new();
        let response = crate::credential::send_with_one_refresh(
            self,
            meka_base::error::ProviderRequest::Auxiliary,
            |error| {
                meka_base::error::provider_transport_error(
                    &format!("{what} request failed"),
                    error,
                    None,
                )
            },
            || async {
                let (_, authorization) = self.ensure_valid_credential().await?;
                Ok(read.apply_headers(
                    self.client
                        .get(format!("{}{}", self.base_url, read.path()))
                        .timeout(crate::credential::ACCOUNT_READ_TIMEOUT),
                    &authorization,
                ))
            },
            &cancellation,
        )
        .await?;
        let retry_after = meka_base::error::parse_retry_after(response.headers());
        let response = crate::succeeded(
            response,
            what,
            meka_base::error::ProviderRequest::Auxiliary,
            &cancellation,
        )
        .await?;
        meka_base::error::read_whole_reply(response, retry_after, &cancellation).await
    }

    async fn refresh_oauth_token(
        &self,
        grant: crate::credential::RefreshGrant,
    ) -> Result<AuthCredential> {
        tracing::info!("refreshing Claude OAuth token");

        #[derive(Deserialize)]
        struct RefreshResponse {
            access_token: String,
            refresh_token: Option<String>,
            expires_in: Option<u64>,
            account: Option<RefreshAccount>,
            #[serde(
                default,
                deserialize_with = "meka_base::oauth::deserialize_stated_scope"
            )]
            scope: Option<String>,
        }

        #[derive(Deserialize)]
        struct RefreshAccount {
            uuid: String,
        }

        // The request and the shape of the answer are this backend's own; sending the grant and
        // judging what came back is the same act for every issuer, and lives in one place so it
        // cannot drift between the subscription backends (see
        // `crate::credential::exchange_refresh_token`). The request is the client's: its body in
        // the client's key order, under the headers its HTTP library sends, naming the scope the
        // client names for the token.
        let crate::credential::RefreshGrant {
            refresh_token,
            account_id: prior_account_id,
            scopes: held,
            ..
        } = grant;
        let scopes = refresh_scopes(
            held.as_deref(),
            self.client_id == DEFAULT_CLAUDE_SUBSCRIPTION_CLIENT_ID,
        );
        let data: RefreshResponse =
            crate::credential::exchange_refresh_token(crate::credential::RefreshExchange {
                request: |scope: Option<&str>| {
                    attestation::apply_token_headers(self.client.post(&self.oauth_token_url)).json(
                        &attestation::RefreshRequest {
                            grant_type: "refresh_token",
                            refresh_token: &refresh_token,
                            client_id: &self.client_id,
                            scope,
                        },
                    )
                },
                scopes: &scopes,
                account: self.credential.account(),
                context: "OAuth token refresh",
            })
            .await?;

        let expires_at = Some(crate::credential::refreshed_expiry(
            crate::credential::now_epoch_millis(),
            data.expires_in,
        ));

        Ok(AuthCredential::OAuthToken {
            access_token: data.access_token,
            refresh_token: data.refresh_token.or(Some(refresh_token)),
            expires_at,
            // The freshly returned account wins, but an account already known is never blanked.
            account_id: data
                .account
                .map(|account| account.uuid)
                .or(prior_account_id),
            // What this answer states and nothing carried over: the token it describes is a new
            // one.
            scopes: meka_base::oauth::stated_scopes(data.scope.as_deref()),
        })
    }

    /// The request body in Claude Code's key order, carrying the `cch=00000` placeholder that
    /// [`attestation::patch_request_body`] fills after serialization.
    pub(crate) fn build_request_body(
        &self,
        system_prompt: &str,
        messages: &[Message],
        tools: &[ToolDefinition],
        stream: bool,
        attribution: &crate::Attribution,
    ) -> serde_json::Value {
        // A compaction's requests take the API's own TTL, as Claude Code's do: the summary is read
        // once, so an hour of cache would be paid for and never read back. A worker's do too, and
        // without the global scope, which is the sub-agent wire the 2.1.284 capture shows.
        let worker = attribution.worker.is_some();
        let breakpoint = if attribution.compaction.is_some() || worker {
            super::shared::CacheBreakpoint::Ephemeral
        } else {
            super::shared::CacheBreakpoint::OneHour
        };
        let claude_messages = convert_messages_to_claude_content(messages, Some(breakpoint));

        let metadata_user_id = serde_json::json!({
            "device_id": self.device_id,
            "account_uuid": self.account_uuid,
            "session_id": session_id_of(attribution),
            "cc_entrypoint": attestation::CC_ENTRYPOINT,
        })
        .to_string();

        // Keys go in Claude Code's order, which `serde_json`'s `preserve_order` feature carries
        // through to the wire:
        //
        //     model, messages, system, tools, metadata, max_tokens, thinking,
        //     [temperature], [context_management], [output_config], diagnostics, stream
        //
        // Nothing depends on this ordering, which is the point: the attestation locates its
        // placeholder structurally (see [`attestation::patch_request_body`]) rather than by
        // assuming `system` comes first, so the order is free to match the capture exactly.
        let mut body = serde_json::Map::new();

        body.insert("model".to_string(), serde_json::json!(self.model));
        body.insert("messages".to_string(), serde_json::json!(claude_messages));

        if !system_prompt.is_empty() {
            let billing_header = attestation::generate_billing_header(messages, attribution);
            // Matches Claude Code's wire shape: only the user system prompt carries
            // `cache_control`, the billing header and identity prefix are unmarked, and the `1h`
            // ttl is what an OAuth subscriber's turn carries. `scope: "global"` mirrors the
            // captured CLI breakpoint (the `prompt-caching-scope-2026-01-05` beta), sharing the
            // cached prefix across sessions.
            // A worker's identity block is a breakpoint of its own and its prompt block carries
            // no scope, both as the sub-agent capture shows; a turn's identity block is unmarked.
            let mut identity = serde_json::json!({
                "type": "text",
                "text": if worker { CC_SUBAGENT_PROMPT_PREFIX } else { CC_SYSTEM_PROMPT_PREFIX }
            });
            if worker && let Some(block) = identity.as_object_mut() {
                block.insert("cache_control".to_string(), breakpoint.value());
            }
            let prompt_breakpoint = if worker {
                breakpoint.value()
            } else {
                breakpoint.global_scope_value()
            };
            body.insert(
                "system".to_string(),
                serde_json::json!([
                    {
                        "type": "text",
                        "text": billing_header
                    },
                    identity,
                    {
                        "type": "text",
                        "text": format!("{CC_IDENTITY_NOTE}\n\n{system_prompt}"),
                        "cache_control": prompt_breakpoint
                    }
                ]),
            );
        }

        if !tools.is_empty() {
            body.insert(
                "tools".to_string(),
                serde_json::json!(convert_tools_to_claude_tools(tools)),
            );
        }

        body.insert(
            "metadata".to_string(),
            serde_json::json!({ "user_id": metadata_user_id }),
        );

        shared::insert_thinking_fields(
            &mut body,
            self.thinking,
            self.thinking_budget_tokens,
            self.max_output_tokens,
            self.wire_thinking_display(self.thinking.is_on())
                .map(WireThinkingDisplay::name),
        );

        // Claude Code sends `temperature: 1` only when thinking is off AND the model is on the
        // sampling-params allowlist (see `model_supports_temperature`). Opus 4.7+, the 5 line, and
        // Fable/Mythos reject `temperature` with a 400.
        if !self.thinking.is_on() && model_supports_temperature(&self.model) {
            body.insert("temperature".to_string(), serde_json::json!(1));
        }

        // Mirrors `Yph`, which returns exactly this edit when thinking is on and nothing
        // otherwise: it preserves thinking blocks across previous assistant turns.
        if self.thinking.is_on() && model_supports_modern_features(&self.model) {
            body.insert(
                "context_management".to_string(),
                serde_json::json!({
                    "edits": [{ "type": "clear_thinking_20251015", "keep": "all" }]
                }),
            );
        }

        if let Some(effort) = self.wire_effort() {
            body.insert(
                "output_config".to_string(),
                serde_json::json!({ "effort": effort }),
            );
        }

        // Only a conversation turn carries the field, `null` on its first request and after a
        // resume: Claude Code sends nothing here on its side queries, and Meka's compaction is one.
        if attribution.is_conversation_turn() {
            body.insert(
                "diagnostics".to_string(),
                serde_json::json!({ "previous_message_id": attribution.previous_message_id() }),
            );
        }

        body.insert("stream".to_string(), serde_json::json!(stream));

        serde_json::Value::Object(body)
    }
}

impl crate::credential::RefreshesCredential for ClaudeSubscriptionProvider {
    fn subscription_credential(&self) -> Option<&crate::credential::SubscriptionCredential> {
        Some(&self.credential)
    }
}

#[async_trait]
impl shared::ClaudeBackend for ClaudeSubscriptionProvider {
    fn client(&self) -> &reqwest::Client {
        &self.client
    }

    fn endpoint(&self) -> String {
        format!("{}/v1/messages?beta=true", self.base_url)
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
        attribution: &crate::Attribution,
    ) -> serde_json::Value {
        let mut body = self.build_request_body(system_prompt, messages, tools, stream, attribution);
        shared::declare_deferred_tools(&mut body, deferred_tools);
        body
    }

    fn finish_body(&self, system_prompt: &str, body_json: String) -> Result<String> {
        if system_prompt.is_empty() {
            Ok(body_json)
        } else {
            attestation::patch_request_body(&body_json)
        }
    }

    async fn authenticated_request(
        &self,
        request: reqwest::RequestBuilder,
        has_tools: bool,
        declares_deferred: bool,
        _stream: bool,
        attribution: &crate::Attribution,
    ) -> Result<reqwest::RequestBuilder> {
        let (auth_header_name, auth_header_value) = self.ensure_valid_credential().await?;
        Ok(attestation::apply_headers(
            request,
            auth_header_name,
            &auth_header_value,
            &session_id_of(attribution),
            self.compute_betas(
                has_tools || declares_deferred,
                self.thinking.is_on(),
                attribution.compaction.is_some(),
                attribution.worker.is_some(),
            )
            .as_deref(),
            attribution,
        ))
    }

    fn summarizes_thinking(&self) -> bool {
        self.wire_thinking_display(self.thinking.is_on()) == Some(WireThinkingDisplay::Summarized)
    }

    fn remember_request_id(
        &self,
        attribution: &crate::Attribution,
        headers: &reqwest::header::HeaderMap,
    ) {
        remember_request_id(attribution, headers);
    }
}

#[async_trait]
impl Provider for ClaudeSubscriptionProvider {
    fn model(&self) -> Option<&str> {
        Some(&self.model)
    }

    fn deferred_tool_delivery(&self) -> crate::DeferredToolDelivery {
        crate::DeferredToolDelivery::of(
            self.deferred_tools,
            crate::DeferredToolDelivery::Referenced,
        )
    }

    /// The endpoint answers a request declaring a tool named `mcp_<x>` with 400 "You're out of
    /// extra usage", whatever the tool's definition carries, while a server's
    /// `mcp__<server>__<tool>` names pass; so Meka's MCP meta-tools are never put on this wire.
    /// Established by replaying captured requests with the name as the one variable, 2026-10-16.
    fn rejects_tool_name(&self, name: &str) -> bool {
        endpoint_rejects_tool_name(name)
    }

    async fn complete(
        &self,
        request: CompletionRequest<'_>,
        cancellation: CancellationToken,
    ) -> Result<crate::Completion> {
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

    async fn fetch_usage(&self) -> Result<Option<AccountUsage>> {
        let response_text = self
            .fetch_account_read(attestation::AccountRead::Usage, "usage")
            .await?;
        oauth_usage(&response_text).map(Some)
    }

    async fn fetch_identity(&self) -> Result<Option<AccountIdentity>> {
        // Required: the profile (identity + plan/tier/org).
        let profile_text = self
            .fetch_account_read(attestation::AccountRead::Profile, "profile")
            .await?;
        // The credential the profile read succeeded with, for the best-effort call below.
        let (_, authorization) = self.ensure_valid_credential().await?;
        let profile: OAuthProfileResponse = serde_json::from_str(&profile_text)
            .map_err(|error| MekaError::Provider(format!("invalid profile JSON: {error}")))?;

        // Best-effort: the org/workspace role. A failure here (missing scope, network) must not
        // sink the whole command, so any error degrades `role` to `None`.
        let role = {
            let roles = attestation::AccountRead::Roles;
            let request = roles.apply_headers(
                self.client
                    .get(format!("{}{}", self.base_url, roles.path()))
                    .timeout(crate::credential::ACCOUNT_READ_TIMEOUT),
                &authorization,
            );
            match request.send().await {
                Ok(response) if response.status().is_success() => {
                    let cancellation = tokio_util::sync::CancellationToken::new();
                    meka_base::error::read_whole_reply(response, None, &cancellation)
                        .await
                        .ok()
                        .and_then(|text| serde_json::from_str::<OAuthRolesResponse>(&text).ok())
                        .and_then(|roles| roles.organization_role)
                }
                _ => None,
            }
        };

        Ok(Some(profile.into_identity(role)))
    }

    async fn fetch_usage_stats(&self) -> Result<Option<UsageStats>> {
        // Anthropic exposes only a first-used date, not the rich Codex-style stats.
        let text = self
            .fetch_account_read(attestation::AccountRead::FirstTokenDate, "stats")
            .await?;
        #[derive(Deserialize)]
        struct FirstTokenDate {
            first_token_date: Option<String>,
        }
        let parsed: FirstTokenDate = serde_json::from_str(&text)
            .map_err(|error| MekaError::Provider(format!("invalid stats JSON: {error}")))?;
        Ok(Some(UsageStats {
            lifetime_tokens: None,
            peak_daily_tokens: None,
            current_streak_days: None,
            longest_streak_days: None,
            first_used: parsed.first_token_date,
            daily: Vec::new(),
        }))
    }
}

/// The account's usage as `GET /api/oauth/usage` answered it in `body`.
fn oauth_usage(body: &str) -> Result<AccountUsage> {
    let (modeled, whole) = crate::read_usage_response::<OAuthUsageResponse>(body, "usage")?;
    Ok(modeled.into_account_usage(whole))
}

/// The subset of Anthropic's `GET /api/oauth/usage` body that is rendered: the `limits` list,
/// whose rows are the account's limits, the flat windows that state the same figures, read when
/// the list yields no window, and `extra_usage`. The live response carries many more
/// (feature-flagged, mostly-null) buckets, which stay in the provider's response.
#[derive(Deserialize)]
struct OAuthUsageResponse {
    /// Each row as the server sent it: one Meka cannot read is left out, not refused with the
    /// rest.
    limits: Option<Vec<serde_json::Value>>,
    five_hour: Option<OAuthRateLimit>,
    seven_day: Option<OAuthRateLimit>,
    seven_day_opus: Option<OAuthRateLimit>,
    seven_day_sonnet: Option<OAuthRateLimit>,
    extra_usage: Option<OAuthExtraUsage>,
}

/// A row of the `limits` list: one limit of the account.
#[derive(Deserialize)]
struct OAuthLimit {
    /// The server's kind of limit, which the official client classifies a row by: `session`,
    /// `weekly_all`, `weekly_scoped`.
    kind: String,
    /// The window the limit runs over: `session` or `weekly`.
    group: Option<String>,
    /// Percentage of the limit consumed, a whole number.
    percent: Option<f64>,
    /// The same to a decimal place, where the server states it.
    percent_precise: Option<f64>,
    /// RFC 3339 timestamp of the next reset.
    resets_at: Option<String>,
    /// What the limit is narrowed to, for a scoped kind.
    scope: Option<OAuthLimitScope>,
    /// The scope's own key, e.g. `fable`.
    scope_key: Option<String>,
}

#[derive(Deserialize)]
struct OAuthLimitScope {
    model: Option<OAuthLimitModel>,
}

#[derive(Deserialize)]
struct OAuthLimitModel {
    display_name: Option<String>,
}

impl OAuthLimit {
    /// The limit as a window: named by its kind and its scope's key, and labeled by the window
    /// it runs over and what the server calls its scope. None for a row that states no figure.
    fn into_window(self) -> Option<UsageWindow> {
        let used_percent = self.percent_precise.or(self.percent)?;
        let scope = self
            .scope
            .and_then(|scope| scope.model)
            .and_then(|model| model.display_name)
            .or_else(|| self.scope_key.clone());
        // Meka's words for the two windows the server names; any other in the server's own.
        let over = match self.group.as_deref().unwrap_or(&self.kind) {
            "session" => "5-hour (session)",
            "weekly" => "Weekly",
            other => other,
        };
        Some(UsageWindow {
            id: match &self.scope_key {
                Some(key) => format!("{}:{key}", self.kind),
                None => self.kind.clone(),
            },
            label: match scope {
                Some(scope) => format!("{over} ({scope})"),
                None => over.to_string(),
            },
            used_percent,
            resets_at: oauth_reset(self.resets_at.as_deref()),
        })
    }
}

#[derive(Deserialize)]
struct OAuthRateLimit {
    /// Percentage of the window consumed, `0.0..=100.0`.
    utilization: Option<f64>,
    /// RFC 3339 timestamp of the next reset.
    resets_at: Option<String>,
}

/// The `extra_usage` block from `GET /api/oauth/usage`. The credit figures are carried inline here
/// (not in a separate top-level object): `used_credits` and `monthly_limit` are both in cents (the
/// API's minor unit), so divide by 100 for dollars. Credits are billed in USD, so no currency is
/// reported. Typed `f64` because the live API sends them as JSON floats (e.g. `1832.0`), which a
/// stricter `i64` field would reject.
#[derive(Deserialize)]
struct OAuthExtraUsage {
    is_enabled: Option<bool>,
    utilization: Option<f64>,
    used_credits: Option<f64>,
    monthly_limit: Option<f64>,
}

impl OAuthUsageResponse {
    /// One window per row of `limits`, in the server's order. A body whose list yields no
    /// window is read by its flat windows, each named as a row of its kind is, a model's by the
    /// model its field names.
    fn into_account_usage(self, provider_response: serde_json::Value) -> AccountUsage {
        let mut windows: Vec<UsageWindow> = self
            .limits
            .unwrap_or_default()
            .into_iter()
            .filter_map(|row| match OAuthLimit::deserialize(&row) {
                Ok(limit) => limit.into_window(),
                // Left to the provider's response, which holds the row as it came.
                Err(error) => {
                    tracing::warn!("failed to read a usage limit: {error}");
                    None
                }
            })
            .collect();
        if windows.is_empty() {
            let flat = [
                ("session", "5-hour (session)", self.five_hour),
                ("weekly_all", "Weekly", self.seven_day),
                ("weekly_scoped:opus", "Weekly (Opus)", self.seven_day_opus),
                (
                    "weekly_scoped:sonnet",
                    "Weekly (Sonnet)",
                    self.seven_day_sonnet,
                ),
            ];
            for (id, label, limit) in flat {
                push_oauth_window(&mut windows, id, label, limit);
            }
        }
        AccountUsage {
            windows,
            extra_usage: oauth_extra_usage(self.extra_usage),
            note: None,
            provider_response,
        }
    }
}

/// Whether this endpoint answers a request naming `name` as a tool with "You're out of extra
/// usage": a name with the `mcp_` prefix that is not a server's `mcp__<server>__<tool>`. See
/// [`ClaudeSubscriptionProvider::rejects_tool_name`].
fn endpoint_rejects_tool_name(name: &str) -> bool {
    name.starts_with("mcp_") && !name.starts_with("mcp__")
}

/// Hand the response's `request-id` to the conversation, so the next request can name it as
/// `cc_prev_req`.
///
/// Called the moment the response head arrives rather than after the body is read, because on the
/// streaming path the body outlives this function by the whole length of the turn, and because
/// Claude Code stamps the id onto the assistant message as soon as the request resolves, error or
/// not. A response with no `request-id` (a proxy that drops it) simply leaves the previous value in
/// place, which is what Claude Code's "last assistant message that has one" does too.
fn remember_request_id(attribution: &crate::Attribution, headers: &reqwest::header::HeaderMap) {
    if let Some(request_id) = headers
        .get("request-id")
        .and_then(|value| value.to_str().ok())
    {
        attribution.record_request_id(request_id);
    }
}

/// Normalize Anthropic's `extra_usage` block into [`ExtraUsage`]. `used` is `used_credits` in
/// dollars; `balance` is the remaining allowance (`monthly_limit - used_credits`) in dollars.
fn oauth_extra_usage(extra_usage: Option<OAuthExtraUsage>) -> Option<ExtraUsage> {
    let extra_usage = extra_usage?;
    let used = extra_usage.used_credits.map(|cents| cents / 100.0);
    let balance = extra_usage
        .monthly_limit
        .map(|limit| (limit - extra_usage.used_credits.unwrap_or(0.0)) / 100.0);
    Some(ExtraUsage {
        enabled: extra_usage.is_enabled.unwrap_or(false),
        utilization: extra_usage.utilization,
        used,
        balance,
        currency: None,
    })
}

/// Append a window iff the bucket is present and carries a utilization figure.
fn push_oauth_window(
    windows: &mut Vec<UsageWindow>,
    id: &str,
    label: &str,
    limit: Option<OAuthRateLimit>,
) {
    if let Some(limit) = limit
        && let Some(used_percent) = limit.utilization
    {
        windows.push(UsageWindow {
            id: id.to_string(),
            label: label.to_string(),
            used_percent,
            resets_at: oauth_reset(limit.resets_at.as_deref()),
        });
    }
}

/// A reset the server states in RFC 3339, as Unix seconds; an unparseable value degrades to
/// `None`, not an error.
fn oauth_reset(resets_at: Option<&str>) -> Option<i64> {
    resets_at
        .and_then(|raw| chrono::DateTime::parse_from_rfc3339(raw).ok())
        .map(|reset| reset.timestamp())
}

/// The subset of `GET /api/oauth/profile` that is rendered. Verified live against a `claude_max`
/// account.
#[derive(Deserialize)]
struct OAuthProfileResponse {
    account: Option<OAuthProfileAccount>,
    organization: Option<OAuthProfileOrg>,
}

#[derive(Deserialize)]
struct OAuthProfileAccount {
    display_name: Option<String>,
    email: Option<String>,
}

#[derive(Deserialize)]
struct OAuthProfileOrg {
    name: Option<String>,
    /// e.g. `claude_max` / `claude_pro` / `claude_enterprise`.
    organization_type: Option<String>,
    /// e.g. `default_claude_max_20x`.
    rate_limit_tier: Option<String>,
    subscription_status: Option<String>,
}

/// Subset of `GET /api/oauth/claude_cli/roles`.
#[derive(Deserialize)]
struct OAuthRolesResponse {
    organization_role: Option<String>,
}

impl OAuthProfileResponse {
    fn into_identity(self, role: Option<String>) -> AccountIdentity {
        let (display_name, email) = self
            .account
            .map(|account| (account.display_name, account.email))
            .unwrap_or((None, None));
        let (organization, plan, tier, subscription_status) = self
            .organization
            .map(|org| {
                (
                    org.name,
                    org.organization_type,
                    org.rate_limit_tier,
                    org.subscription_status,
                )
            })
            .unwrap_or((None, None, None, None));
        AccountIdentity {
            display_name,
            email,
            plan,
            tier,
            subscription_status,
            organization,
            role,
        }
    }
}

#[cfg(test)]
mod tests;
