//! `google-ai-subscription`: Gemini billed to a Google AI subscription, over Cloud Code.
//!
//! Speaks `generateContent` in the envelope Cloud Code wraps it in, authenticated by the OAuth
//! tokens of the Antigravity CLI's sign-in and shaped as that client shapes its requests. What is
//! copied from the client is the transport ([`transport`]), the envelope and the identity block the
//! system instruction opens with ([`envelope`]) and the tags around a user message (the wire,
//! [`super::generate_content_wire`]); the system prompt, the tools and the conversation are Meka's
//! own. Meka sends none of the client's telemetry, its title request or its experiment reads.
//!
//! Around a request the client makes three calls Meka makes too: `loadCodeAssist` for the account's
//! project, `fetchAvailableModels` for its roster, each once per provider, and
//! `writeTrajectoryAcls` ahead of a conversation's first request.

mod envelope;
mod transport;

use async_trait::async_trait;
use meka_base::{
    conversation::Message,
    error::{MekaError, ProviderRequest, Result},
};
use meka_store::AuthCredential;
use serde::Deserialize;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
pub use transport::{http_client, token_request};

use super::generate_content_wire::{self, drive_generate_content_sse_stream};
use crate::{
    AccountIdentity, AccountUsage, CompletionRequest, DEFAULT_GOOGLE_AI_SUBSCRIPTION_CLIENT_ID,
    DEFAULT_GOOGLE_AI_SUBSCRIPTION_TOKEN_URL, GOOGLE_AI_SUBSCRIPTION_CLIENT_SECRET, Provider,
    StreamEvent, UsageWindow, credential::LoginMark,
};

/// Google's userinfo endpoint, which the client reads the account's address from.
const USERINFO_URL: &str = "https://www.googleapis.com/oauth2/v2/userinfo";

/// The scopes the client's refresh names, in its order.
const REFRESH_SCOPE: &str = "https://www.googleapis.com/auth/cloud-platform \
                             https://www.googleapis.com/auth/userinfo.email \
                             https://www.googleapis.com/auth/userinfo.profile \
                             https://www.googleapis.com/auth/cclog \
                             https://www.googleapis.com/auth/experimentsandconfigs \
                             https://www.googleapis.com/auth/aicode";

/// The body of `loadCodeAssist`, as the client sends it.
const LOAD_CODE_ASSIST_BODY: &str = r#"{"metadata":{"ideType":"ANTIGRAVITY"}}"#;

/// What a request for a reply is refused with on an account that has no Cloud Code project.
const NO_PROJECT: &str = "the account has no Cloud Code project; sign in with the Antigravity CLI \
                          once to set it up";

/// One login's side of this process, as the client keeps one for its run. The registry keeps it
/// for an account while the account stays on the login and hands it to each provider built for a
/// profile on the account: a provider is rebuilt each time its credential is refreshed, and what
/// is kept here outlasts one.
pub(crate) struct LoginSession {
    /// The login the session is of. Another login under the account's name, another Google
    /// identity perhaps, begins a session of its own: one id under both would tie them together.
    login: LoginMark,
    /// The session id every request of the login carries from this process.
    id: String,
    /// The trajectories announced to Cloud Code under the login.
    announced: std::sync::Mutex<std::collections::HashSet<uuid::Uuid>>,
}

impl LoginSession {
    /// A session of `login` that has announced nothing, under an id drawn for it.
    pub(crate) fn new(login: LoginMark) -> Self {
        Self {
            login,
            id: drawn_session_id(),
            announced: std::sync::Mutex::new(std::collections::HashSet::new()),
        }
    }

    /// Whether the session is that of `login`.
    pub(crate) fn is_of(&self, login: &LoginMark) -> bool {
        self.login == *login
    }
}

/// A session id as the client draws one: 63 uniform bits, in decimal. Drawn from a random UUID,
/// whose version sits in the low sixteen bits of its high half and whose variant in the top two of
/// its low half: the 32 bits above the one and the 31 at the bottom of the other are uniform.
fn drawn_session_id() -> String {
    let (high, low) = uuid::Uuid::new_v4().as_u64_pair();
    (((high >> 32) << 31) | (low & 0x7FFF_FFFF)).to_string()
}

/// What `loadCodeAssist` answers, as far as Meka reads it.
#[derive(Deserialize)]
struct CodeAssist {
    /// The Cloud Code project every later request names. An account the Antigravity CLI never set
    /// up has none.
    #[serde(rename = "cloudaicompanionProject")]
    project: Option<String>,
    #[serde(rename = "paidTier")]
    paid_tier: Option<PaidTier>,
}

/// The subscription's plan.
#[derive(Deserialize)]
struct PaidTier {
    id: Option<String>,
    name: Option<String>,
}

/// What `fetchAvailableModels` answers: the account's roster, by model id. Each entry is kept as it
/// came, so one in a shape Meka does not read fails no profile but the one on that model.
#[derive(Deserialize)]
struct Roster {
    models: std::collections::BTreeMap<String, serde_json::Value>,
}

/// One model of the roster, as far as a request reads it.
#[derive(Deserialize)]
struct RosterModel {
    /// The enum name the labels carry for the model.
    model: Option<String>,
    #[serde(rename = "maxOutputTokens")]
    max_output_tokens: Option<u64>,
    /// The model's thinking tier, as the number the client maps to a level's name.
    #[serde(rename = "thinkingLevel")]
    thinking_level: Option<u64>,
    /// Whose model it is, as the roster names the vendor (`MODEL_PROVIDER_GOOGLE`).
    #[serde(rename = "modelProvider")]
    model_provider: Option<String>,
}

/// What Google's token endpoint answers a refresh with.
#[derive(Deserialize)]
pub struct RefreshResponse {
    /// The token the requests after the refresh carry.
    pub access_token: String,
    refresh_token: Option<String>,
    expires_in: Option<u64>,
    #[serde(
        default,
        deserialize_with = "meka_base::oauth::deserialize_stated_scope"
    )]
    scope: Option<String>,
}

impl RefreshResponse {
    /// The credential the answer makes: one rule for the backend's own refresh and for the one a
    /// login makes right after its code exchange. `spent` is the refresh token the refresh was
    /// asked with, which stays the grant, since Google's answer carries no new one. It names no
    /// account: this backend sends no account id and keeps none.
    pub fn into_credential(self, spent: String) -> AuthCredential {
        AuthCredential::OAuthToken {
            access_token: self.access_token,
            refresh_token: self.refresh_token.or(Some(spent)),
            expires_at: Some(crate::credential::refreshed_expiry(
                crate::credential::now_epoch_millis(),
                self.expires_in,
            )),
            account_id: None,
            scopes: meka_base::oauth::stated_scopes(self.scope.as_deref()),
        }
    }
}

/// What `retrieveUserQuotaSummary` answers.
#[derive(Deserialize)]
struct QuotaSummary {
    #[serde(default)]
    groups: Vec<QuotaGroup>,
}

#[derive(Deserialize)]
struct QuotaGroup {
    #[serde(rename = "displayName")]
    display_name: Option<String>,
    #[serde(default)]
    buckets: Vec<QuotaBucket>,
}

#[derive(Deserialize)]
struct QuotaBucket {
    /// The window the bucket measures, `weekly` or `5h`.
    window: Option<String>,
    /// The bucket's own name, which says "remaining" beside a figure Meka shows as used.
    #[serde(rename = "displayName")]
    display_name: Option<String>,
    /// When the window resets, RFC 3339; absent while the window is untouched.
    #[serde(rename = "resetTime")]
    reset_time: Option<String>,
    #[serde(rename = "remainingFraction")]
    remaining_fraction: Option<f64>,
}

impl QuotaSummary {
    /// One window per bucket, labeled by its group and the window it measures, or by the bucket's
    /// own name where it states no window.
    fn into_account_usage(self) -> AccountUsage {
        let windows = self
            .groups
            .into_iter()
            .flat_map(|group| {
                let group_name = group.display_name.unwrap_or_default();
                group.buckets.into_iter().map(move |bucket| UsageWindow {
                    label: format!(
                        "{group_name}: {}",
                        bucket.window.or(bucket.display_name).unwrap_or_default()
                    ),
                    // The answer is proto3 JSON, which leaves a number out when it is zero: a
                    // bucket that states no remainder has none left. An untouched one states `1`.
                    used_percent: (1.0 - bucket.remaining_fraction.unwrap_or(0.0)) * 100.0,
                    resets_at: bucket.reset_time.as_deref().and_then(|time| {
                        chrono::DateTime::parse_from_rfc3339(time)
                            .ok()
                            .map(|time| time.timestamp())
                    }),
                })
            })
            .collect();
        AccountUsage {
            windows,
            extra_usage: None,
            note: None,
        }
    }
}

/// The `google-ai-subscription` backend: one profile's model and the OAuth credential it bills.
pub(crate) struct GoogleAiSubscriptionProvider {
    client: reqwest::Client,
    /// The token, its refresh gate, the rejected slot and the row, in the one machine every
    /// subscription backend runs.
    credential: crate::credential::SubscriptionCredential,
    base_url: String,
    model: String,
    client_id: String,
    oauth_token_url: String,
    /// Where the account's address is read: [`USERINFO_URL`] for an account on the backend's own
    /// endpoint, and nowhere for one that names a `base_url`, whose token goes to that host
    /// alone.
    userinfo_url: Option<String>,
    /// The login's side of this process, which the registry keeps across this provider's rebuilds;
    /// a provider built with none keeps one of its own. The credential is held to the same login,
    /// so no token of another goes out beside it.
    session: std::sync::Arc<LoginSession>,
    /// Per-request output token cap from the profile; `None` takes the roster's for the model.
    max_output_tokens: Option<u64>,
    /// See [`meka_base::config::ProfileConfig::max_request_bytes`]; unset means no ceiling here.
    max_request_bytes: Option<usize>,
    /// See `ProfileConfig::deferred_tools`: whether a loaded tool joins the array or is called
    /// through `tool_call`. Cloud Code's `generateContent` has no mechanism of its own, so
    /// `native` is refused when the profile is read.
    deferred_tools: meka_base::config::DeferredTools,
    /// The account's project and plan, asked once.
    code_assist: tokio::sync::OnceCell<CodeAssist>,
    /// The profile's model as the account's roster lists it, asked once.
    roster_model: tokio::sync::OnceCell<RosterModel>,
}

impl GoogleAiSubscriptionProvider {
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
            max_output_tokens,
            max_request_bytes,
            deferred_tools,
            login_session,
            ..
        } = settings;
        let base_url = endpoint_of(base_url.as_deref());
        Ok(Self {
            client: transport::http_client()?,
            session: login_session.unwrap_or_else(|| {
                std::sync::Arc::new(LoginSession::new(LoginMark::of(&credential)))
            }),
            credential: crate::credential::SubscriptionCredential::new(
                credential,
                token_store,
                credential_key,
                "google-ai-subscription",
            )
            .held_to_its_login(),
            userinfo_url: (base_url == endpoint_of(None)).then(|| USERINFO_URL.to_string()),
            base_url,
            model,
            client_id: client_id
                .unwrap_or_else(|| DEFAULT_GOOGLE_AI_SUBSCRIPTION_CLIENT_ID.to_string()),
            oauth_token_url: oauth_token_url
                .unwrap_or_else(|| DEFAULT_GOOGLE_AI_SUBSCRIPTION_TOKEN_URL.to_string()),
            max_output_tokens,
            max_request_bytes,
            deferred_tools,
            code_assist: tokio::sync::OnceCell::new(),
            roster_model: tokio::sync::OnceCell::new(),
        })
    }

    /// The origin of the endpoint, which a signature it issues records and which alone gets that
    /// signature back; see [`meka_base::conversation::OpaqueReasoning::ThoughtSignature`].
    fn origin(&self) -> Option<String> {
        crate::endpoint_origin(&self.base_url)
    }

    /// The access token to send, refreshed first when it is due or was rejected; see
    /// [`crate::credential::SubscriptionCredential::ensure_valid`].
    async fn ensure_valid_credential(&self) -> Result<String> {
        let access = self
            .credential
            .ensure_valid(|grant| async move { self.refresh_oauth_token(grant).await })
            .await?;
        Ok(access.access_token)
    }

    async fn refresh_oauth_token(
        &self,
        grant: crate::credential::RefreshGrant,
    ) -> Result<AuthCredential> {
        tracing::info!("refreshing Google AI subscription OAuth token");

        let crate::credential::RefreshGrant { refresh_token, .. } = grant;
        // The exchange is the one every subscription backend shares; the request is the client's,
        // which names its own six scopes whatever the credential records, so the exchange has none
        // to hand it and none to ask after.
        let data: RefreshResponse =
            crate::credential::exchange_refresh_token(crate::credential::RefreshExchange {
                request: |_scope: Option<&str>| {
                    refresh_request(
                        &self.client,
                        &self.oauth_token_url,
                        &self.client_id,
                        &refresh_token,
                    )
                },
                scopes: &[None],
                account: self.credential.account(),
                context: "Google AI subscription OAuth token refresh",
            })
            .await?;
        Ok(data.into_credential(refresh_token))
    }

    /// Send one request with the one retry a rejected credential gets, and hand back its reply
    /// whatever its status. `build` shapes the request for the access token it is given; `what`
    /// names the call in a transport error.
    async fn send(
        &self,
        what: &str,
        request: ProviderRequest,
        build: impl Fn(&str) -> reqwest::RequestBuilder,
        cancellation: &CancellationToken,
    ) -> Result<reqwest::Response> {
        crate::credential::send_with_one_refresh(
            self,
            request,
            |error| {
                meka_base::error::provider_transport_error(
                    &format!("Google AI subscription {what} request failed"),
                    error,
                    None,
                )
            },
            || async {
                let access_token = self.ensure_valid_credential().await?;
                Ok(build(&access_token))
            },
            cancellation,
        )
        .await
    }

    /// Send one of Cloud Code's small calls and hand back its reply, whatever its status. Classed
    /// as an auxiliary request: it carries no conversation, so a status that rejects it has nothing
    /// of a turn to degrade.
    async fn control_call(
        &self,
        method: &str,
        body: String,
        cancellation: &CancellationToken,
    ) -> Result<reqwest::Response> {
        let payload = transport::Payload::from_json(body)?;
        self.send(
            method,
            ProviderRequest::Auxiliary,
            |access_token| {
                control_request(&self.client, &self.base_url, method, access_token, &payload)
            },
            cancellation,
        )
        .await
    }

    /// One of Cloud Code's small calls, answered: its reply as text, or the error of the status
    /// that rejected it.
    async fn call(
        &self,
        method: &str,
        body: String,
        cancellation: &CancellationToken,
    ) -> Result<String> {
        let response = self.control_call(method, body, cancellation).await?;
        let response =
            crate::succeeded(response, method, ProviderRequest::Auxiliary, cancellation).await?;
        let retry_after = meka_base::error::parse_retry_after(response.headers());
        meka_base::error::read_whole_reply(response, retry_after, cancellation).await
    }

    /// The account's project and plan, asked of `loadCodeAssist` on the first use.
    async fn code_assist(&self, cancellation: &CancellationToken) -> Result<&CodeAssist> {
        self.code_assist
            .get_or_try_init(|| async {
                let text = self
                    .call(
                        "loadCodeAssist",
                        LOAD_CODE_ASSIST_BODY.to_string(),
                        cancellation,
                    )
                    .await?;
                parse_code_assist(&text)
            })
            .await
    }

    /// The account's Cloud Code project, which every request after `loadCodeAssist` names.
    async fn project(&self, cancellation: &CancellationToken) -> Result<&str> {
        self.code_assist(cancellation)
            .await?
            .project
            .as_deref()
            .ok_or_else(|| MekaError::Provider(NO_PROJECT.to_string()))
    }

    /// The profile's model as the account's roster lists it, asked of `fetchAvailableModels` on the
    /// first use. A model the roster does not list is refused here, ahead of any request for a
    /// reply, naming the ids the account does have.
    async fn roster_model(&self, cancellation: &CancellationToken) -> Result<&RosterModel> {
        self.roster_model
            .get_or_try_init(|| async {
                let project = self.project(cancellation).await?;
                let text = self
                    .call(
                        "fetchAvailableModels",
                        serde_json::json!({"project": project}).to_string(),
                        cancellation,
                    )
                    .await?;
                let roster: Roster = serde_json::from_str(&text).map_err(|error| {
                    MekaError::Provider(format!(
                        "invalid Google AI subscription roster JSON: {error}"
                    ))
                })?;
                let entry = roster.models.get(&self.model).ok_or_else(|| {
                    MekaError::Config(meka_base::text::unknown_name_among(
                        "model",
                        &self.model,
                        roster.models.keys(),
                        "listed",
                    ))
                })?;
                RosterModel::deserialize(entry).map_err(|error| {
                    MekaError::Provider(format!(
                        "invalid Google AI subscription roster entry for '{}': {error}",
                        self.model
                    ))
                })
            })
            .await
    }

    /// Tell Cloud Code of the conversation's trajectory, as the client does ahead of a
    /// conversation's first request, at most once for the login in this process. A failure is no
    /// reason to fail the turn: it is logged. A person's stop is no failure of the announcement: it
    /// ends the request as the interruption it is, with nothing logged.
    async fn announce_trajectory(
        &self,
        ids: &envelope::Ids,
        cancellation: &CancellationToken,
    ) -> Result<()> {
        if meka_base::sync::lock(&self.session.announced).contains(&ids.trajectory) {
            return Ok(());
        }
        match self
            .write_trajectory_acls(ids.trajectory, cancellation)
            .await
        {
            Ok(()) => {
                meka_base::sync::lock(&self.session.announced).insert(ids.trajectory);
            }
            Err(MekaError::Interrupted) => return Err(MekaError::Interrupted),
            Err(error) => {
                tracing::warn!("failed to announce the conversation to Cloud Code: {error}");
            }
        }
        Ok(())
    }

    /// One `writeTrajectoryAcls` for `trajectory`. Cloud Code holding the trajectory already is the
    /// state the call asks for: a process that served the conversation before announced it, and the
    /// endpoint answers a second announcement with a conflict.
    async fn write_trajectory_acls(
        &self,
        trajectory: uuid::Uuid,
        cancellation: &CancellationToken,
    ) -> Result<()> {
        let body = serde_json::json!({"trajectoryId": trajectory.to_string()}).to_string();
        let response = self
            .control_call("writeTrajectoryAcls", body, cancellation)
            .await?;
        let status = response.status();
        if status.is_success() {
            return Ok(());
        }
        let retry_after = meka_base::error::parse_retry_after(response.headers());
        let text = meka_base::error::read_whole_reply(response, retry_after, cancellation).await?;
        if status == reqwest::StatusCode::CONFLICT && names_status(&text, "ALREADY_EXISTS") {
            tracing::debug!("Cloud Code holds the conversation's trajectory already");
            return Ok(());
        }
        Err(meka_base::error::provider_http_error(
            status,
            &text,
            retry_after,
            ProviderRequest::Auxiliary,
            None,
        ))
    }

    /// The address Google's userinfo at `userinfo_url` states for the account.
    async fn email_at(
        &self,
        userinfo_url: &str,
        cancellation: &CancellationToken,
    ) -> Result<Option<String>> {
        #[derive(Deserialize)]
        struct UserInfo {
            email: Option<String>,
        }

        let response = self
            .send(
                "userinfo",
                ProviderRequest::Auxiliary,
                |access_token| {
                    transport::get(&self.client, userinfo_url, access_token)
                        .timeout(crate::credential::ACCOUNT_READ_TIMEOUT)
                },
                cancellation,
            )
            .await?;
        let response = crate::succeeded(
            response,
            "userinfo",
            ProviderRequest::Auxiliary,
            cancellation,
        )
        .await?;
        let text = meka_base::error::read_whole_reply(response, None, cancellation).await?;
        let user: UserInfo = serde_json::from_str(&text).map_err(|error| {
            MekaError::Provider(format!("invalid Google userinfo JSON: {error}"))
        })?;
        Ok(user.email)
    }

    /// What wraps a request made now: everything of it that is not the conversation, the prompt
    /// or the tools, as the account, its roster and this process state it. Built once for a
    /// request and handed to [`envelope::body`], the only body builder this backend has, so a
    /// test asserting what is on the wire is asserting the shipping path, and every fit the
    /// budget tries is the one request, under the one request id.
    fn envelope<'a>(
        &'a self,
        project: &'a str,
        roster_model: &'a RosterModel,
        ids: &'a envelope::Ids,
        turn: Option<u64>,
        replays_signatures_from: Option<&'a str>,
    ) -> envelope::Envelope<'a> {
        envelope::Envelope {
            project,
            model: &self.model,
            model_enum: roster_model.model.as_deref(),
            model_provider: roster_model.model_provider.as_deref(),
            max_output_tokens: self.max_output_tokens.or(roster_model.max_output_tokens),
            thinking_level: roster_model.thinking_level,
            ids,
            turn,
            process_session: &self.session.id,
            now_millis: crate::credential::now_epoch_millis(),
            replays_signatures_from,
        }
    }

    /// The serialized request, within the profile's ceiling when it states one; see
    /// [`crate::budget`].
    fn body_within_budget(
        &self,
        build: impl Fn(&[Message]) -> serde_json::Value,
        messages: &[Message],
    ) -> Result<(String, Option<meka_base::ports::Notice>)> {
        crate::budget::fit_body_to_budget(messages, self.max_request_bytes, None, |messages| {
            crate::budget::serialize_body(&build(messages))
        })
    }
}

/// A refresh as the client sends it: its form in its order, with the client secret Google's
/// endpoint wants with every grant and the client's six scopes, under the headers Go's HTTP client
/// writes. One request for the backend's own refresh and for the one a login makes right after its
/// code exchange, as the client does.
pub fn refresh_request(
    client: &reqwest::Client,
    token_url: &str,
    client_id: &str,
    refresh_token: &str,
) -> reqwest::RequestBuilder {
    transport::token_request(client, token_url, &[
        ("client_id", client_id),
        ("client_secret", GOOGLE_AI_SUBSCRIPTION_CLIENT_SECRET),
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token),
        ("scope", REFRESH_SCOPE),
    ])
}

/// The endpoint an account's requests go to: its `base_url`, or the backend's own.
fn endpoint_of(base_url: Option<&str>) -> String {
    crate::normalize_base_url(base_url.unwrap_or(crate::DEFAULT_CLOUD_CODE_BASE_URL))
}

/// The URL of one of Cloud Code's methods at `base_url`.
fn method_url(base_url: &str, method: &str) -> String {
    format!("{base_url}/v1internal:{method}")
}

/// Refuse a `base_url` Cloud Code's methods appended to make no request URL: one that is no
/// `http` or `https` URL with a host. This backend's part of [`crate::check_base_url`].
pub(crate) fn check_base_url(base_url: &str) -> Result<()> {
    let url = method_url(&endpoint_of(Some(base_url)), "loadCodeAssist");
    match reqwest::Url::parse(&url) {
        Ok(url) if matches!(url.scheme(), "http" | "https") && url.has_host() => Ok(()),
        _ => Err(crate::no_url_to_build_on(
            meka_base::config::Backend::GoogleAiSubscription,
            base_url,
        )),
    }
}

/// One of Cloud Code's small calls as a request: `payload` posted to `method` under `access_token`.
/// Bounded as an account read is: the calls around a request are that kind of small request, and
/// the client runs no clock of its own on a reply.
fn control_request(
    client: &reqwest::Client,
    base_url: &str,
    method: &str,
    access_token: &str,
    payload: &transport::Payload,
) -> reqwest::RequestBuilder {
    transport::post(client, &method_url(base_url, method), access_token, payload)
        .timeout(crate::credential::ACCOUNT_READ_TIMEOUT)
}

/// Whether `body`, a `google.rpc.Status` answered in place of a reply, names `status`.
fn names_status(body: &str, status: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(body).is_ok_and(|answer| {
        answer
            .get("error")
            .and_then(|error| error.get("status"))
            .and_then(serde_json::Value::as_str)
            == Some(status)
    })
}

/// A `loadCodeAssist` reply, read.
fn parse_code_assist(text: &str) -> Result<CodeAssist> {
    serde_json::from_str(text).map_err(|error| {
        MekaError::Provider(format!(
            "invalid Google AI subscription loadCodeAssist JSON: {error}"
        ))
    })
}

/// The read of an account's Cloud Code project as a login sends it, under `access_token` at the
/// account's `base_url` or the backend's own: the `loadCodeAssist` the backend itself asks it with.
pub fn project_request(
    client: &reqwest::Client,
    base_url: Option<&str>,
    access_token: &str,
) -> Result<reqwest::RequestBuilder> {
    let payload = transport::Payload::from_json(LOAD_CODE_ASSIST_BODY.to_string())?;
    Ok(control_request(
        client,
        &endpoint_of(base_url),
        "loadCodeAssist",
        access_token,
        &payload,
    ))
}

/// The project a `loadCodeAssist` reply names: `None` for an account the Antigravity CLI never set
/// up, which Meka does not onboard.
pub fn project_in(reply: &str) -> Result<Option<String>> {
    Ok(parse_code_assist(reply)?.project)
}

impl crate::credential::RefreshesCredential for GoogleAiSubscriptionProvider {
    fn subscription_credential(&self) -> Option<&crate::credential::SubscriptionCredential> {
        Some(&self.credential)
    }
}

#[async_trait]
impl Provider for GoogleAiSubscriptionProvider {
    fn model(&self) -> Option<&str> {
        Some(&self.model)
    }

    fn deferred_tool_delivery(&self) -> crate::DeferredToolDelivery {
        crate::DeferredToolDelivery::of(self.deferred_tools, crate::DeferredToolDelivery::Appended)
    }

    /// A whole reply is the stream aggregated: the client asks Cloud Code for a stream alone.
    async fn complete(
        &self,
        request: CompletionRequest<'_>,
        cancellation: CancellationToken,
    ) -> Result<crate::Completion> {
        crate::complete_by_streaming(|event_sender| {
            self.stream(request, event_sender, cancellation)
        })
        .await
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
            attribution,
            ..
        } = request;
        let project = self.project(&cancellation).await?;
        let roster_model = self.roster_model(&cancellation).await?;
        // A request no session makes, which no turn sends, is a conversation of its own.
        let ids = envelope::Ids::of(
            attribution.session_id.unwrap_or_else(uuid::Uuid::new_v4),
            attribution.root_session_id,
        );

        let origin = self.origin();
        let envelope = self.envelope(
            project,
            roster_model,
            &ids,
            attribution
                .turn_position
                .map(|position| position.turn_index),
            origin.as_deref(),
        );
        // Converted once for the request, where the body is built once for each fit the budget
        // tries.
        let declared_tools = generate_content_wire::tools(tools);
        let (body_json, redaction_notice) = self.body_within_budget(
            |messages| envelope::body(&envelope, system_prompt, messages, declared_tools.as_ref()),
            messages,
        )?;
        // Announced once the request is known to be one Meka sends: a body past the profile's
        // ceiling is refused above, with nothing told to Cloud Code of a conversation it never
        // hears from.
        if envelope::opens_a_conversation(messages) {
            self.announce_trajectory(&ids, &cancellation).await?;
        }
        crate::forward_notice(redaction_notice, &event_sender).await;

        let payload = transport::Payload::from_json(body_json)?;
        let url = format!(
            "{}?alt=sse",
            method_url(&self.base_url, "streamGenerateContent")
        );
        let response = self
            .send(
                "generateContent",
                ProviderRequest::Completion,
                |access_token| transport::post(&self.client, &url, access_token, &payload),
                &cancellation,
            )
            .await?;
        drive_generate_content_sse_stream(response, self.origin(), event_sender, cancellation).await
    }

    async fn fetch_usage(&self) -> Result<Option<AccountUsage>> {
        // A token nothing fires: an account read answers a command, not a turn, and the request's
        // own timeout is its bound.
        let cancellation = CancellationToken::new();
        let project = self.project(&cancellation).await?;
        let text = self
            .call(
                "retrieveUserQuotaSummary",
                serde_json::json!({"project": project}).to_string(),
                &cancellation,
            )
            .await?;
        let summary: QuotaSummary = serde_json::from_str(&text).map_err(|error| {
            MekaError::Provider(format!(
                "invalid Google AI subscription quota JSON: {error}"
            ))
        })?;
        Ok(Some(summary.into_account_usage()))
    }

    async fn fetch_identity(&self) -> Result<Option<AccountIdentity>> {
        let cancellation = CancellationToken::new();
        // Google's userinfo is another host than the account's: an account that names a
        // `base_url` is answered from there alone, with the plan and no address.
        let email = match &self.userinfo_url {
            Some(userinfo_url) => self.email_at(userinfo_url, &cancellation).await?,
            None => None,
        };
        let paid_tier = self.code_assist(&cancellation).await?.paid_tier.as_ref();
        Ok(Some(AccountIdentity {
            display_name: None,
            email,
            plan: paid_tier.and_then(|tier| tier.name.clone()),
            tier: paid_tier.and_then(|tier| tier.id.clone()),
            subscription_status: None,
            organization: None,
            role: None,
        }))
    }
}

#[cfg(test)]
mod tests;
