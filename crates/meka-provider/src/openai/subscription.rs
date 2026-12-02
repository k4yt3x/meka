//! `chatgpt-subscription`: the Responses API billed to a ChatGPT subscription.
//!
//! Talks the Responses API to `chatgpt.com/backend-api/codex/responses`, authenticated by the
//! bearer token + `ChatGPT-Account-ID` header issued by the Codex OAuth flow. Mirrors how OpenAI's
//! own first-party Codex CLI authenticates so the wire shape matches.
//!
//! The protocol itself lives in [`super::responses_wire`], shared with the API-key
//! [`super::responses`] backend. What is particular to this one is the endpoint, the OAuth
//! credential, the Codex client headers, the two reasoning parameters Codex sends (the `include`
//! of encrypted reasoning content and the `reasoning.summary` that makes the reasoning visible),
//! and the cyber access program a profile may ask for, as Codex does under `/daybreak`. The two
//! reasoning parameters stay here because this backend's endpoint is always ChatGPT.

mod auth;

use async_trait::async_trait;
use meka_base::{
    conversation::Message,
    error::{MekaError, Result},
};
use meka_store::AuthCredential;
use serde::Deserialize;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use self::auth::{extract_account_id, extract_expiration_seconds};
use super::responses_wire::{
    ResponsesBackend, build_request_body_for, include_encrypted_reasoning,
    request_reasoning_summary,
};
use crate::{
    AccountIdentity, AccountUsage, CompletionRequest, DEFAULT_CHATGPT_SUBSCRIPTION_CLIENT_ID,
    DailyUsage, ExtraUsage, Provider, StreamEvent, ToolDefinition, UsageStats, UsageWindow,
};

/// Default OAuth token endpoint. Refresh requests POST here as JSON.
const DEFAULT_TOKEN_URL: &str = "https://auth.openai.com/oauth/token";

/// The `originator` Codex CLI sends, on its requests and in its login URL, which Meka sends as the
/// official client's.
pub const ORIGINATOR: &str = "codex_cli_rs";

/// The Codex CLI release whose user agent Meka's requests carry, moved to the current release at
/// each parity check against the reference client.
const CODEX_VERSION: &str = "0.173.0";

/// Codex CLI's user agent for this machine, worked out once as Codex works it out, since reading
/// the operating system can start a process.
static CODEX_USER_AGENT: std::sync::LazyLock<String> =
    std::sync::LazyLock::new(|| codex_user_agent(&os_info::get()));

/// Codex's `get_codex_user_agent`: the originator and release, the operating system's type,
/// version and architecture as `os_info` names them, and the terminal as `unknown`, the token
/// Codex sends when it finds none, so nothing of the user's terminal is sent. A character a header
/// value cannot carry is made `_`.
fn codex_user_agent(os: &os_info::Info) -> String {
    let candidate = format!(
        "{ORIGINATOR}/{CODEX_VERSION} ({} {}; {}) unknown",
        os.os_type(),
        os.version(),
        os.architecture().unwrap_or("unknown")
    );
    if reqwest::header::HeaderValue::from_str(&candidate).is_ok() {
        return candidate;
    }
    candidate
        .chars()
        .map(|character| {
            if matches!(character, ' '..='~') {
                character
            } else {
                '_'
            }
        })
        .collect()
}

/// The `chatgpt-subscription` backend: one profile's model and the OAuth credential it bills.
pub(crate) struct ChatGptSubscriptionProvider {
    client: reqwest::Client,
    /// The token, its refresh gate, the rejected slot and the row, in the one machine both
    /// subscription backends run.
    credential: crate::credential::SubscriptionCredential,
    base_url: String,
    /// What `base_url` names, settled once so every request path appends to it the same way.
    base_url_shape: ChatGptBaseUrlShape,
    model: String,
    client_id: String,
    oauth_token_url: String,
    /// The settled `reasoning.effort` for the request body, resolved once at construction from the
    /// profile's override. `None` (the unconfigured case) skips the reasoning block entirely, so
    /// the Responses API applies its own default.
    resolved_effort: Option<String>,
    /// Per-request output token cap from the profile; `None` leaves the Responses API default.
    max_output_tokens: Option<u64>,
    /// See [`meka_base::config::ProfileConfig::max_request_bytes`]; unset means no ceiling here.
    max_request_bytes: Option<usize>,
    /// See `ProfileConfig::deferred_tools`: whether deferred tools are declared with
    /// `defer_loading` and loaded through the endpoint's own `tool_search`.
    deferred_tools: meka_base::config::DeferredTools,
    /// See `ProfileConfig::cyber_access_program`; `None` sends no `access_programs`.
    cyber_access_program: Option<String>,
}

impl ChatGptSubscriptionProvider {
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
            effort: reasoning_effort,
            max_output_tokens,
            max_request_bytes,
            deferred_tools,
            cyber_access_program,
            ..
        } = settings;
        // chatgpt.com is fronted by Cloudflare; enabling the cookie jar lets bot-clearance cookies
        // (e.g. `__cf_bm`) persist across requests.
        let client =
            crate::build_http_client("chatgpt-subscription", |builder| builder.cookie_store(true))?;

        let resolved_effort = crate::resolve_effort_level(reasoning_effort.as_deref());
        let base_url = crate::normalize_base_url(
            base_url
                .as_deref()
                .unwrap_or(crate::DEFAULT_CHATGPT_BASE_URL),
        );
        // The same refusal `meka account add` makes, for a `base_url` that reached config.toml by
        // another route: an unusable endpoint is reported here, before a turn is spent on it.
        let base_url_shape = chatgpt_base_url_shape(&base_url)?;
        Ok(Self {
            client,
            credential: crate::credential::SubscriptionCredential::new(
                credential,
                token_store,
                credential_key,
                "chatgpt-subscription",
            ),
            base_url,
            base_url_shape,
            model,
            client_id: client_id
                .unwrap_or_else(|| DEFAULT_CHATGPT_SUBSCRIPTION_CLIENT_ID.to_string()),
            oauth_token_url: oauth_token_url.unwrap_or_else(|| DEFAULT_TOKEN_URL.to_string()),
            resolved_effort,
            max_output_tokens,
            max_request_bytes,
            deferred_tools,
            cyber_access_program,
        })
    }

    /// The settled reasoning-effort to send as `reasoning.effort` (see [`Self::resolved_effort`]).
    fn wire_effort(&self) -> Option<String> {
        self.resolved_effort.clone()
    }

    /// The request body: the shared Responses encoding, plus the fields Codex sends that this
    /// backend writes itself.
    ///
    /// A named method rather than inline in `stream` so the `include` can be asserted without a
    /// live endpoint. It is the half of the split that has to keep *sending*, and a test that only
    /// covered the other half would let it fall away silently.
    fn build_body(
        &self,
        system_prompt: &str,
        messages: &[Message],
        tools: &[ToolDefinition],
        deferred_tools: &[ToolDefinition],
        attribution: &crate::Attribution,
    ) -> serde_json::Value {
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
            self.origin().as_deref(),
        );
        // What the first-party Codex client asks for: a summary so the reasoning is visible, and
        // the encrypted content so it survives a stateless round trip.
        request_reasoning_summary(&mut body);
        include_encrypted_reasoning(&mut body);
        // The cache affinity Codex sends, its thread id as `prompt_cache_key`: the endpoint routes
        // on it, so one conversation's requests reach the machine holding its cached prefix.
        // Measured without it, the cache answered one request in four of a conversation whose
        // prefix never changed.
        if let Some(session_id) = attribution.session_id
            && let Some(fields) = body.as_object_mut()
        {
            fields.insert(
                "prompt_cache_key".into(),
                serde_json::Value::String(session_id.to_string()),
            );
        }
        if let Some(program) = &self.cyber_access_program
            && let Some(fields) = body.as_object_mut()
        {
            fields.insert(
                "access_programs".into(),
                serde_json::json!({ "cyber": program }),
            );
        }
        body
    }

    /// Returns the URL the request POSTs to. Codex's own client appends `/backend-api`
    /// automatically when the base URL is one of the chatgpt.com domains; the path is kept explicit
    /// here so a profile whose `base_url` names a custom proxy doesn't need its author to know the
    /// rewrite rule.
    fn responses_url(&self) -> String {
        let base = &self.base_url;
        match self.base_url_shape {
            ChatGptBaseUrlShape::Root => format!("{base}/backend-api/codex/responses"),
            ChatGptBaseUrlShape::CodexRoot => format!("{base}/responses"),
        }
    }

    /// The `/backend-api` root the account endpoints hang off: `base_url` with a trailing `codex`
    /// segment removed, and `/backend-api` appended when the path has none.
    ///
    /// The account endpoints live beside `codex`, not under it: built from a `/backend-api/codex`
    /// base verbatim they would land on `/backend-api/codex/wham/usage`, and `meka account` would
    /// fail on a profile whose turns work.
    fn backend_api_root(&self) -> String {
        let base = &self.base_url;
        match self.base_url_shape {
            ChatGptBaseUrlShape::Root => format!("{base}/backend-api"),
            ChatGptBaseUrlShape::CodexRoot => {
                base.strip_suffix("/codex").unwrap_or(base).to_string()
            }
        }
    }

    /// URL of the ChatGPT-backend usage endpoint (`/wham/usage`), which lives under `/backend-api`
    /// alongside the responses endpoint.
    fn usage_url(&self) -> String {
        format!("{}/wham/usage", self.backend_api_root())
    }

    /// URL of the ChatGPT-backend token-usage-profile endpoint (`/wham/profiles/me`).
    fn profiles_url(&self) -> String {
        format!("{}/wham/profiles/me", self.backend_api_root())
    }

    /// GET `/wham/usage` and parse it. Shared by `fetch_usage` (rate-limit windows) and
    /// `fetch_identity` (the `plan_type` field), which both read this one payload.
    async fn fetch_wham_usage(&self) -> Result<CodexUsageResponse> {
        let response_text = self.fetch_json_endpoint(self.usage_url(), "usage").await?;
        serde_json::from_str(&response_text)
            .map_err(|error| MekaError::Provider(format!("invalid Codex usage JSON: {error}")))
    }

    /// Record that the backend rejected the bearer a request carried, so every credential read
    /// until it is replaced refreshes it instead of trusting the stored expiry.
    async fn note_credential_rejected(&self, sent_authorization: Option<&str>) {
        tracing::warn!(
            "chatgpt-subscription rejected the access token; refreshing it and retrying once"
        );
        self.credential.note_rejected(sent_authorization).await;
    }

    /// GET one of the account endpoints (usage, profile) as text, with the one retry after a 401
    /// that a completion gets. `what` names the call in a transport error and in a refused status.
    ///
    /// Not `apply_headers`: Codex 0.173.0 makes these reads through its backend client, which
    /// names the user agent, the token and the account, in that order, and nothing else, the
    /// originator a completion carries included.
    async fn fetch_json_endpoint(&self, url: String, what: &str) -> Result<String> {
        // A token nothing fires: these calls answer a command, not a turn, so no stop reaches
        // them and the request's own timeout is their bound. Held for the whole reply so the body
        // is read through the same door as every other.
        let cancellation = tokio_util::sync::CancellationToken::new();
        let response = crate::credential::send_with_one_refresh(
            self,
            meka_base::error::ProviderRequest::Auxiliary,
            |error| {
                meka_base::error::provider_transport_error(
                    &format!("Codex {what} request failed"),
                    error,
                    None,
                )
            },
            || async {
                let (access_token, account_id) = self.ensure_valid_credential().await?;
                let mut request = self
                    .client
                    .get(&url)
                    .timeout(crate::credential::ACCOUNT_READ_TIMEOUT)
                    .header("User-Agent", CODEX_USER_AGENT.as_str())
                    .header("Authorization", meka_base::text::bearer(&access_token));
                if let Some(account_id) = account_id.as_deref() {
                    request = request.header("ChatGPT-Account-ID", account_id);
                }
                Ok(request)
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

    /// The `(bearer_token, account_id)` to send, refreshed first when the token is due or was
    /// rejected; see [`crate::credential::SubscriptionCredential::ensure_valid`]. The
    /// account id is `Option<String>` because free-tier accounts may not have one (Codex's
    /// auth/manager.rs treats the missing claim as non-fatal).
    async fn ensure_valid_credential(&self) -> Result<(String, Option<String>)> {
        let access = self
            .credential
            .ensure_valid(|grant| async move { self.refresh_oauth_token(grant).await })
            .await?;
        Ok((access.access_token, access.account_id))
    }

    async fn refresh_oauth_token(
        &self,
        grant: crate::credential::RefreshGrant,
    ) -> Result<AuthCredential> {
        tracing::info!("refreshing Codex OAuth token");

        /// The refresh's body as Codex 0.173.0 sends it: its members in name order, with why the
        /// client refreshes.
        #[derive(serde::Serialize)]
        struct RefreshRequest<'a> {
            client_id: &'a str,
            grant_type: &'static str,
            refresh_reason: &'static str,
            refresh_token: &'a str,
        }
        let crate::credential::RefreshGrant {
            refresh_token,
            after_rejection,
            account_id: prior_account_id,
            ..
        } = grant;
        let refresh_token = refresh_token.as_str();
        // Codex's words for the two refreshes Meka makes: one ahead of an expiry, one after a 401.
        let refresh_reason = if after_rejection {
            "unauthorized_recovery"
        } else {
            "proactive_expiry"
        };

        #[derive(Deserialize)]
        struct RefreshResponse {
            id_token: Option<String>,
            access_token: Option<String>,
            refresh_token: Option<String>,
        }

        // The exchange itself is shared with the Claude backend; what is this backend's own is
        // the request and everything below, because ChatGPT's issuer states neither an expiry nor
        // an account and both have to be read out of the JWTs it returns.
        let data: RefreshResponse =
            crate::credential::exchange_refresh_token(crate::credential::RefreshExchange {
                // Under the identity every request of Codex's client carries, in its order, and no
                // scope: Codex names none.
                request: |_scope: Option<&str>| {
                    self.client
                        .post(&self.oauth_token_url)
                        .header("Content-Type", "application/json")
                        .header("originator", ORIGINATOR)
                        .header("User-Agent", CODEX_USER_AGENT.as_str())
                        .json(&RefreshRequest {
                            client_id: &self.client_id,
                            grant_type: "refresh_token",
                            refresh_reason,
                            refresh_token,
                        })
                },
                scopes: &[None],
                account: self.credential.account(),
                context: "Codex OAuth token refresh",
            })
            .await?;

        let access_token = data.access_token.ok_or_else(|| {
            MekaError::Provider("Codex refresh response missing access_token".to_string())
        })?;

        // Re-extract `chatgpt_account_id` from the new id_token if the server returned one: the
        // workspace association can change. A refresh that returns no id token, or one without
        // the claim, says nothing about the account, so the one already known stands; blanking
        // it would bill a workspace subscriber's traffic to the personal account, durably.
        let account_id = data
            .id_token
            .as_deref()
            .and_then(|id_token| extract_account_id(id_token).ok().flatten())
            .or(prior_account_id);

        // expires_at comes from the access_token JWT's `exp` claim. A token carrying no readable
        // `exp`, or one too large to hold in milliseconds, gets the assumed lifetime: `None` reads
        // as due and would send every later request back through this whole path, rotating the
        // refresh token each time, while a far-future stamp would pin whatever the issuer actually
        // minted for the rest of the process. The 401 that corrects a wrong expiry forces one
        // refresh; a bounded guess keeps that the exception.
        let expires_at = Some(match extract_expiration_seconds(&access_token) {
            Ok(Some(seconds)) => seconds.checked_mul(1000).unwrap_or_else(|| {
                crate::credential::oauth_assumed_expiry(crate::credential::now_epoch_millis())
            }),
            _ => crate::credential::oauth_assumed_expiry(crate::credential::now_epoch_millis()),
        });

        Ok(AuthCredential::OAuthToken {
            access_token,
            refresh_token: data
                .refresh_token
                .or_else(|| Some(refresh_token.to_string())),
            expires_at,
            account_id,
            scopes: None,
        })
    }

    fn apply_headers(
        &self,
        request: reqwest::RequestBuilder,
        access_token: &str,
        account_id: Option<&str>,
    ) -> reqwest::RequestBuilder {
        let mut request = request
            .header("Authorization", meka_base::text::bearer(access_token))
            .header("originator", ORIGINATOR)
            .header("User-Agent", CODEX_USER_AGENT.as_str())
            .header("Accept", "text/event-stream");
        // No `Content-Type` here: the shared send in `responses_wire` sets it when it attaches the
        // serialized body, and `reqwest` appends a second header rather than replacing the first,
        // which the backend rejects as an unsupported content type.
        if let Some(account_id) = account_id {
            request = request.header("ChatGPT-Account-ID", account_id);
        }
        request
    }
}

#[async_trait]
impl super::responses_wire::ResponsesBackend for ChatGptSubscriptionProvider {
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
        attribution: &crate::Attribution,
    ) -> serde_json::Value {
        self.build_body(system_prompt, messages, tools, deferred_tools, attribution)
    }

    fn max_request_bytes(&self) -> Option<usize> {
        self.max_request_bytes
    }

    async fn authenticated_request(
        &self,
        request: reqwest::RequestBuilder,
        attribution: &crate::Attribution,
    ) -> Result<reqwest::RequestBuilder> {
        let (access_token, account_id) = self.ensure_valid_credential().await?;
        let mut request = self.apply_headers(request, &access_token, account_id.as_deref());
        // Beside the body's `prompt_cache_key`, the two headers Codex sends with it; a root
        // thread's are both its own id.
        if let Some(session_id) = attribution.session_id {
            let id = session_id.to_string();
            request = request.header("session-id", &id).header("thread-id", id);
        }
        Ok(request)
    }
}

#[async_trait]
impl crate::credential::RefreshesCredential for ChatGptSubscriptionProvider {
    /// Sent once more after a 401, on a credential refreshed for the purpose. A second rejection
    /// gets the login remedy instead.
    async fn refresh_after_rejection(&self, sent_authorization: Option<&str>) -> bool {
        self.note_credential_rejected(sent_authorization).await;
        true
    }

    fn with_login_remedy(&self, error: MekaError) -> MekaError {
        crate::credential::with_login_remedy(error, self.credential.account())
    }
}

#[async_trait]
impl Provider for ChatGptSubscriptionProvider {
    fn model(&self) -> Option<&str> {
        Some(&self.model)
    }

    fn deferred_tool_delivery(&self) -> crate::DeferredToolDelivery {
        match self.deferred_tools {
            meka_base::config::DeferredTools::Native => crate::DeferredToolDelivery::Searched,
            meka_base::config::DeferredTools::Append => crate::DeferredToolDelivery::Appended,
        }
    }

    async fn complete(
        &self,
        request: CompletionRequest<'_>,
        cancellation: CancellationToken,
    ) -> Result<crate::Completion> {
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

    async fn fetch_usage(&self) -> Result<Option<AccountUsage>> {
        Ok(Some(self.fetch_wham_usage().await?.into_account_usage()))
    }

    async fn fetch_usage_stats(&self) -> Result<Option<UsageStats>> {
        let text = self
            .fetch_json_endpoint(self.profiles_url(), "profile")
            .await?;
        let parsed: CodexProfileResponse = serde_json::from_str(&text)
            .map_err(|error| MekaError::Provider(format!("invalid Codex profile JSON: {error}")))?;
        Ok(Some(parsed.into_usage_stats()))
    }

    async fn fetch_identity(&self) -> Result<Option<AccountIdentity>> {
        // The plan is the one identity field the usage payload carries; name, org and role need
        // `accounts/check`, so they stay `None`.
        let plan = self.fetch_wham_usage().await?.plan_type;
        Ok(Some(AccountIdentity {
            display_name: None,
            email: None,
            plan,
            tier: None,
            subscription_status: None,
            organization: None,
            role: None,
        }))
    }
}

/// The subset of the ChatGPT backend `GET /wham/usage` body that is rendered. Mirrors the fields
/// the Codex CLI reads (`RateLimitStatusPayload`), tolerant of absent/null buckets.
#[derive(Deserialize)]
struct CodexUsageResponse {
    #[serde(default)]
    plan_type: Option<String>,
    #[serde(default)]
    rate_limit: Option<CodexRateLimit>,
    #[serde(default)]
    credits: Option<CodexCredits>,
    #[serde(default)]
    spend_control: Option<CodexSpendControl>,
}

#[derive(Deserialize)]
struct CodexRateLimit {
    #[serde(default)]
    primary_window: Option<CodexWindow>,
    #[serde(default)]
    secondary_window: Option<CodexWindow>,
}

#[derive(Deserialize)]
struct CodexWindow {
    #[serde(default)]
    used_percent: Option<f64>,
    #[serde(default)]
    limit_window_seconds: Option<i64>,
    #[serde(default)]
    reset_at: Option<i64>,
}

#[derive(Deserialize)]
struct CodexCredits {
    #[serde(default)]
    has_credits: Option<bool>,
    /// Dollar string, e.g. `"9.99"` or `"$9.99"`.
    #[serde(default)]
    balance: Option<String>,
}

#[derive(Deserialize)]
struct CodexSpendControl {
    #[serde(default)]
    individual_limit: Option<CodexIndividualLimit>,
}

#[derive(Deserialize)]
struct CodexIndividualLimit {
    /// Dollar string of the amount spent against the cap.
    #[serde(default)]
    used: Option<String>,
    #[serde(default)]
    used_percent: Option<f64>,
}

impl CodexUsageResponse {
    fn into_account_usage(self) -> AccountUsage {
        let mut windows = Vec::new();
        if let Some(rate_limit) = self.rate_limit {
            push_codex_window(&mut windows, rate_limit.primary_window, "Primary");
            push_codex_window(&mut windows, rate_limit.secondary_window, "Secondary");
        }
        let note = self
            .plan_type
            .filter(|plan| !plan.is_empty())
            .map(|plan| format!("plan: {plan}"));
        AccountUsage {
            windows,
            extra_usage: codex_extra_usage(self.credits, self.spend_control),
            note,
        }
    }
}

/// Parse a dollar string like `"$9.99"` / `"9.99"` / `"1,234.50"` into an `f64`.
fn parse_dollars(value: &str) -> Option<f64> {
    value
        .trim()
        .trim_start_matches('$')
        .replace(',', "")
        .parse::<f64>()
        .ok()
}

/// Normalize Codex's `credits` + `spend_control` blocks into [`ExtraUsage`].
fn codex_extra_usage(
    credits: Option<CodexCredits>,
    spend_control: Option<CodexSpendControl>,
) -> Option<ExtraUsage> {
    if credits.is_none() && spend_control.is_none() {
        return None;
    }
    let (has_credits, balance) = match credits {
        Some(credits) => (
            credits.has_credits.unwrap_or(false),
            credits.balance.as_deref().and_then(parse_dollars),
        ),
        None => (false, None),
    };
    let (used, utilization) = match spend_control.and_then(|control| control.individual_limit) {
        Some(limit) => (
            limit.used.as_deref().and_then(parse_dollars),
            limit.used_percent,
        ),
        None => (None, None),
    };
    Some(ExtraUsage {
        // Extra usage is active if the account holds credits or has recorded spend against a cap;
        // keying only on `has_credits` would mislabel spend-only accounts as "disabled".
        enabled: has_credits || used.is_some(),
        utilization,
        used,
        balance,
        currency: None,
    })
}

fn push_codex_window(windows: &mut Vec<UsageWindow>, window: Option<CodexWindow>, fallback: &str) {
    if let Some(window) = window
        && let Some(used_percent) = window.used_percent
    {
        windows.push(UsageWindow {
            label: codex_window_label(window.limit_window_seconds, fallback),
            used_percent,
            resets_at: window.reset_at,
        });
    }
}

/// Subset of Codex's `GET /wham/profiles/me` body (`TokenUsageProfile`).
#[derive(Deserialize)]
struct CodexProfileResponse {
    #[serde(default)]
    stats: Option<CodexProfileStats>,
}

#[derive(Deserialize)]
struct CodexProfileStats {
    #[serde(default)]
    lifetime_tokens: Option<i64>,
    #[serde(default)]
    peak_daily_tokens: Option<i64>,
    #[serde(default)]
    current_streak_days: Option<i64>,
    #[serde(default)]
    longest_streak_days: Option<i64>,
    /// Optional and nullable in Codex's own type, so `null` reads as no buckets.
    #[serde(default)]
    daily_usage_buckets: Option<Vec<CodexDailyBucket>>,
}

#[derive(Deserialize)]
struct CodexDailyBucket {
    start_date: String,
    tokens: i64,
}

impl CodexProfileResponse {
    fn into_usage_stats(self) -> UsageStats {
        let stats = self.stats;
        UsageStats {
            lifetime_tokens: stats.as_ref().and_then(|s| s.lifetime_tokens),
            peak_daily_tokens: stats.as_ref().and_then(|s| s.peak_daily_tokens),
            current_streak_days: stats.as_ref().and_then(|s| s.current_streak_days),
            longest_streak_days: stats.as_ref().and_then(|s| s.longest_streak_days),
            first_used: None,
            daily: stats
                .map(|s| {
                    s.daily_usage_buckets
                        .into_iter()
                        .flatten()
                        .map(|bucket| DailyUsage {
                            date: bucket.start_date,
                            tokens: bucket.tokens,
                        })
                        .collect()
                })
                .unwrap_or_default(),
        }
    }
}

/// Human label for a window from its duration (seconds). Common durations get friendly names; the
/// rest fall back to the primary/secondary position label.
fn codex_window_label(limit_window_seconds: Option<i64>, fallback: &str) -> String {
    let Some(minutes) = limit_window_seconds.map(|seconds| seconds / 60) else {
        return fallback.to_string();
    };
    match minutes {
        m if m == 7 * 24 * 60 => "Weekly".to_string(),
        m if m % (24 * 60) == 0 => format!("{}-day", m / (24 * 60)),
        m if m % 60 == 0 => format!("{}-hour", m / 60),
        m => format!("{m}-min"),
    }
}

/// What a `chatgpt-subscription` account's `base_url` names, which decides what this backend
/// appends to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatGptBaseUrlShape {
    /// A root whose path has neither a `backend-api` nor a `codex` segment (`https://chatgpt.com`,
    /// or a proxy forwarding from any other prefix): Meka appends `/backend-api/codex/responses`
    /// for turns and `/backend-api/wham/...` for the account endpoints.
    Root,
    /// A path ending in `/backend-api/codex`, the Codex client's own layout: Meka appends
    /// `/responses` for turns and reaches the account endpoints beside `codex`.
    CodexRoot,
}

/// Classify a `base_url`, refusing every shape the appended paths would not reach.
///
/// One definition for `meka account add` and for building the provider, so a URL the first
/// accepts is one the second can use. Judged on path segments rather than substrings, so a host
/// named `codex.example.com` is not routed as if its path already ended in `/codex`.
pub fn chatgpt_base_url_shape(base_url: &str) -> Result<ChatGptBaseUrlShape> {
    let normalized = crate::normalize_base_url(base_url);
    let segments: Vec<String> = reqwest::Url::parse(&normalized)
        .ok()
        .and_then(|url| {
            url.path_segments().map(|segments| {
                segments
                    .filter(|segment| !segment.is_empty())
                    .map(str::to_string)
                    .collect()
            })
        })
        .ok_or_else(|| {
            MekaError::Installation(format!(
                "`base_url` '{base_url}' is not a URL the chatgpt-subscription backend can build \
                 requests on"
            ))
        })?;
    let is_reserved = |segment: &String| segment == "backend-api" || segment == "codex";
    let reserved_count = segments
        .iter()
        .filter(|segment| is_reserved(segment))
        .count();
    if reserved_count == 0 {
        return Ok(ChatGptBaseUrlShape::Root);
    }
    if reserved_count == 2
        && let [.., before_last, last] = segments.as_slice()
        && before_last == "backend-api"
        && last == "codex"
    {
        return Ok(ChatGptBaseUrlShape::CodexRoot);
    }
    Err(MekaError::Installation(format!(
        "`base_url` '{base_url}' is not a shape the chatgpt-subscription backend accepts: give the \
         origin, or a path ending in '/backend-api/codex'"
    )))
}

#[cfg(test)]
mod tests;
