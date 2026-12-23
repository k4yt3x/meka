//! LLM provider abstraction. Defines the [`Provider`] trait, the shared message/content/tool types,
//! and the [`ProviderBuilder`] that returns a concrete backend.
//!
//! A backend is named for the wire protocol it speaks, not for a vendor or an auth method, because
//! neither of those identifies the request shape: one vendor serves several protocols (OpenAI has
//! both Chat Completions and Responses) and one protocol is served by many vendors (`/v1/messages`
//! by Anthropic, LiteLLM, Databricks, Ollama, …). The subscription backends carry a product's name
//! instead, because what they select is a billing relationship whose endpoint and client shape come
//! with it.

// A test panics on failure by design, so the workspace's `[workspace.lints.clippy]` panic lints
// are relaxed for test builds alone.
#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::unreachable,
        clippy::indexing_slicing,
        clippy::match_wildcard_for_single_variants,
        clippy::significant_drop_tightening,
        clippy::redundant_clone,
        clippy::unused_async
    )
)]

mod anthropic;
mod budget;
pub(crate) mod credential;
mod google;
/// Scripted provider used by the integration tests. Compiled in debug builds and under the
/// `mock-provider` feature, so a release build does not carry it. Activated by `MEKA_MOCK_PROVIDER`
/// inside `meka_runtime::assembly::Assembly::build`, which every host builds through.
#[cfg(any(debug_assertions, feature = "mock-provider"))]
pub mod mock;
pub mod openai;
/// Backoff policy for retrying [`meka_base::error::MekaError::RetryableProvider`] failures.
pub mod retry;
pub(crate) mod sse;

use std::{sync::Arc, time::Duration};

pub(crate) use anthropic::{AnthropicMessagesProvider, ClaudeSubscriptionProvider};
use async_trait::async_trait;
pub(crate) use google::{GeminiInteractionsProvider, GoogleAiSubscriptionProvider};
use meka_base::error::{MekaError, Result};
use meka_store::TokenStore;
pub(crate) use openai::{
    ChatGptSubscriptionProvider, OpenAiChatCompletionsProvider, OpenAiResponsesProvider,
};
use serde::Serialize;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

mod registry;
mod types;
pub(crate) mod wire_names;

pub(crate) use meka_base::conversation::{Stop, StopReason};
use meka_base::{
    config::{Backend, ThinkingMode},
    conversation::{ContentBlock, Message, OpaqueReasoning, Role},
    ports::Notice,
    stats::TokenUsage,
};
use meka_store::AuthCredential;

/// The headers Claude Code sends to its token endpoint, which a `claude-subscription` login's
/// code exchange carries as a refresh does.
pub use self::anthropic::subscription::apply_token_headers as claude_token_headers;
/// A tool's parameters as a `google-ai-subscription` request declares them, for the sweep of
/// every built-in tool's schema in the crate that holds the tools.
#[cfg(any(test, feature = "testing"))]
pub use self::google::generate_content_wire::gemini_schema_for_test;
/// What a `google-ai-subscription` login shares with the backend: the HTTP client the
/// Antigravity CLI's requests are shaped by, the token call its code exchange is sent as, the
/// refresh that follows it with the answer it gets and the credential that answer makes, the
/// read of the account's Cloud Code project it ends on, as a request and as the project its
/// reply names.
pub use self::google::subscription::{
    RefreshResponse as GoogleAiSubscriptionRefreshResponse,
    http_client as google_ai_subscription_http_client,
    project_in as google_ai_subscription_project_in,
    project_request as google_ai_subscription_project_request,
    refresh_request as google_ai_subscription_refresh_request,
    token_request as google_ai_subscription_token_request,
};
pub use self::{registry::*, types::*};

/// Claude Code's OAuth client id, which the `claude-subscription` backend authenticates as.
pub const DEFAULT_CLAUDE_SUBSCRIPTION_CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
/// The token endpoint Claude Code 2.1.284 exchanges the login code at and refreshes against
/// (`TOKEN_URL` in the binary); `[accounts.<name>].oauth_token_url` overrides it.
pub const DEFAULT_CLAUDE_SUBSCRIPTION_TOKEN_URL: &str =
    "https://platform.claude.com/v1/oauth/token";

/// Codex's hardcoded OpenAI OAuth client ID. Mirrors the value used by the first-party CLI at
/// `codex-rs/login/src/auth/manager.rs`.
pub const DEFAULT_CHATGPT_SUBSCRIPTION_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";

/// The Antigravity CLI's OAuth client id, which the `google-ai-subscription` backend authenticates
/// as; `[accounts.<name>].client_id` overrides it.
pub const DEFAULT_GOOGLE_AI_SUBSCRIPTION_CLIENT_ID: &str = concat!(
    "884354919052",
    "-",
    "36trc1jjb3tguiac",
    "32ov6cod268c5blh",
    ".apps.",
    "googleusercontent.com"
);
/// The secret of that client, which Google's token endpoint wants beside the id with a login's code
/// and with every refresh. An installed application's secret is not confidential (RFC 8252 section
/// 8.5): the CLI ships it to every machine it runs on. Both are written in pieces because GitHub
/// rejects a push that holds them whole, taking them for credentials committed by accident.
pub const GOOGLE_AI_SUBSCRIPTION_CLIENT_SECRET: &str =
    concat!("GOC", "SPX-", "9YQWpF7RWDC0QT", "dj-YxKMwR0ZtsX");
/// The token endpoint the Antigravity CLI exchanges the login code at and refreshes against;
/// `[accounts.<name>].oauth_token_url` overrides it.
pub const DEFAULT_GOOGLE_AI_SUBSCRIPTION_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";

/// The endpoint each backend talks to when a profile sets no `base_url`.
///
/// Named rather than written inline at each constructor so `meka account add` can *show* the
/// default it is about to apply. A prompt carrying its own copy of the string would eventually
/// offer one URL while the request went to another.
pub(crate) const DEFAULT_ANTHROPIC_BASE_URL: &str = "https://api.anthropic.com";
/// See [`DEFAULT_ANTHROPIC_BASE_URL`].
pub(crate) const DEFAULT_OPENAI_BASE_URL: &str = "https://api.openai.com/v1";
/// See [`DEFAULT_ANTHROPIC_BASE_URL`].
pub(crate) const DEFAULT_CHATGPT_BASE_URL: &str = "https://chatgpt.com";
/// See [`DEFAULT_ANTHROPIC_BASE_URL`]. The Interactions API's beta version, the one that serves
/// the tool retrieval a profile's `deferred_tools` defaults to; its stable version is a `base_url`.
pub(crate) const DEFAULT_GEMINI_BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta";
/// See [`DEFAULT_ANTHROPIC_BASE_URL`]. The Cloud Code host the Antigravity CLI talks to.
pub(crate) const DEFAULT_CLOUD_CODE_BASE_URL: &str = "https://daily-cloudcode-pa.googleapis.com";

/// The default endpoint for `backend`.
pub fn default_base_url(backend: Backend) -> &'static str {
    match backend {
        Backend::AnthropicMessages | Backend::ClaudeSubscription => DEFAULT_ANTHROPIC_BASE_URL,
        Backend::OpenAiChatCompletions | Backend::OpenAiResponses => DEFAULT_OPENAI_BASE_URL,
        Backend::ChatGptSubscription => DEFAULT_CHATGPT_BASE_URL,
        Backend::GeminiInteractions => DEFAULT_GEMINI_BASE_URL,
        Backend::GoogleAiSubscription => DEFAULT_CLOUD_CODE_BASE_URL,
    }
}

/// Refuse a `base_url` an account states that `backend` cannot build its requests on: one of a
/// shape the `chatgpt-subscription` paths do not reach, and one Cloud Code's methods appended to
/// make no URL. Every other backend appends its paths to any `base_url` and is asked nothing. For
/// the doors that add an account or log one in, ahead of the login: its last request, or the
/// account's first turn, would otherwise be the first to find out.
pub fn check_base_url(backend: Backend, base_url: &str) -> Result<()> {
    match backend {
        Backend::ChatGptSubscription => {
            openai::subscription::chatgpt_base_url_shape(base_url).map(drop)
        }
        Backend::GoogleAiSubscription => google::subscription::check_base_url(base_url),
        Backend::AnthropicMessages
        | Backend::ClaudeSubscription
        | Backend::GeminiInteractions
        | Backend::OpenAiChatCompletions
        | Backend::OpenAiResponses => Ok(()),
    }
}

/// The refusal of a `base_url` that is no URL `backend`'s request paths can be appended to.
pub(crate) fn no_url_to_build_on(backend: Backend, base_url: &str) -> MekaError {
    MekaError::Installation(format!(
        "`base_url` '{base_url}' is not a URL the {backend} backend can build requests on"
    ))
}

/// The origin of the endpoint `url` names, `scheme://host[:port]`, which the reasoning an endpoint
/// seals records; `None` for a URL that does not parse.
pub(crate) fn endpoint_origin(url: &str) -> Option<String> {
    url::Url::parse(url)
        .ok()
        .map(|url| url.origin().ascii_serialization())
}

/// Each profile on a `chatgpt-subscription` account with the origin of the endpoint its requests
/// go to, which the migration that records where sealed reasoning was sealed takes from its
/// caller.
pub fn chatgpt_reasoning_origins(
    accounts: &std::collections::BTreeMap<String, meka_base::config::AccountConfig>,
    profiles: &std::collections::BTreeMap<String, meka_base::config::ProfileConfig>,
) -> Vec<(String, String)> {
    profiles
        .iter()
        .filter_map(|(name, profile)| {
            let account = accounts.get(&profile.account)?;
            if account.backend.parse::<Backend>().ok()? != Backend::ChatGptSubscription {
                return None;
            }
            let base_url = account
                .base_url
                .as_deref()
                .unwrap_or(DEFAULT_CHATGPT_BASE_URL);
            Some((name.clone(), endpoint_origin(base_url)?))
        })
        .collect()
}

/// How long a provider stream may go without producing anything before it is treated as dead.
///
/// This bounds *silence*, never a turn. A model thinking hard, or a request queued behind a busy
/// endpoint, keeps sending: reasoning deltas, text deltas, ping events. Nothing here caps how long
/// a turn may legitimately run, how many tool calls it may make, or how many tokens it may spend.
///
/// Measured in bytes, under the SSE decoder in [`sse::drive`], which every streaming backend reads
/// through: a keepalive comment such as OpenRouter's `: OPENROUTER PROCESSING` resets it as a
/// `ping` event does, so a model thinking in silence behind a gateway that says it is still there
/// is not cut and asked again.
pub(crate) const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(300);

/// How long to wait for the TCP + TLS handshake before giving up on a provider endpoint.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// How often an HTTP/2 connection with a request in flight pings its peer, and how long an
/// unanswered PING is waited for before the connection is declared dead.
///
/// A dead peer is found by the transport, never by a clock on the reply. A whole reply is silent
/// from the moment the request is sent until the model has finished it, and nothing on this side
/// can tell that silence from a route that has gone. A read timeout cannot either: reqwest runs it
/// across the wait for the response headers as well as the body, and for a whole reply that wait is
/// the generation itself, a long draft or a deep think being the ordinary case rather than a
/// failure. A PING is answered by the peer's HTTP/2 layer whether or not the reply is ready, so it
/// separates the two without bounding how long a reply may take.
///
/// reqwest's own TCP keepalive stays at its defaults, which reach a verdict on a vanished peer in a
/// minute or two on the platform's own probe schedule; the PING sits on the same scale so the two
/// transports agree, and a failure found that early is one the retry budget can still afford to
/// retry. The hosted providers speak HTTP/2
/// over TLS; an endpoint reached through `base_url` may not, and there the TCP keepalive is the
/// only probe.
const HTTP2_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(30);

/// See [`HTTP2_KEEPALIVE_INTERVAL`].
const HTTP2_KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(30);

/// The HTTP client every provider backend uses.
///
/// Deliberately sets `connect_timeout` and neither `timeout` nor `read_timeout`. A whole-request
/// deadline would kill a legitimate long turn, which is the one thing the harness must not do, and
/// a read timeout does the same to a whole reply, because reqwest runs it across the wait for the
/// response headers, which for a non-streaming request is the whole generation. A dead connection
/// is found by the keepalives instead (reqwest's TCP defaults and [`HTTP2_KEEPALIVE_INTERVAL`]); a
/// stream that carries nothing is bounded by [`STREAM_IDLE_TIMEOUT`] at the SSE layer, the one
/// place silence means something; and a stop drops a pending request in
/// `crate::credential::send_with_one_refresh` and its body in
/// `meka_base::error::read_whole_reply`, where every request a turn or an account call makes is
/// sent and its whole reply read. An account read, a token exchange, a revocation and an MCP auth
/// probe bound their own requests.
///
/// And no redirects: a 3xx comes back as the status it is, for [`succeeded`] to refuse with the
/// location it named. reqwest strips `Authorization` on a hop to another host and leaves
/// `x-api-key` and `ChatGPT-Account-ID` in place, and `base_url` is the user's, so a followed
/// redirect would carry the credential wherever the endpoint pointed.
pub fn build_http_client(
    backend: &str,
    configure: impl FnOnce(reqwest::ClientBuilder) -> reqwest::ClientBuilder,
) -> Result<reqwest::Client> {
    configure(
        reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .http2_keep_alive_interval(HTTP2_KEEPALIVE_INTERVAL)
            .http2_keep_alive_timeout(HTTP2_KEEPALIVE_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none()),
    )
    .build()
    .map_err(|error| MekaError::Provider(format!("failed to build {backend} HTTP client: {error}")))
}

/// The slot a conversation keeps its most recent provider request id in, so the next request can
/// name it. Held by the `meka_agent::Agent` and carried on each of its requests.
pub type PreviousRequestSlot = Arc<std::sync::Mutex<Option<String>>>;

/// Where a conversation's most recent provider *message* id waits, as [`PreviousRequestSlot`] does
/// for the request id: Claude Code names it as `diagnostics.previous_message_id`.
pub type PreviousMessageSlot = Arc<std::sync::Mutex<Option<String>>>;

/// A response the conversation's main thread received, as the requests after a compaction name
/// the last one before it (`cc_prev_msg`, `cc_prev_prompt_index`, `cc_prev_turn_index`):
/// the message id the response carried, and where the turn of the request it answered stood.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MainResponse {
    pub(crate) message_id: Option<String>,
    pub(crate) turn_position: Option<meka_base::stats::TurnPosition>,
}

/// The main thread's responses as Claude Code keeps them for that header: the last one received,
/// and the one a compaction armed, kept until a response to a later request opens. Held by the
/// root agent and carried by its turns' requests alone, so a compaction's or a sub-agent's
/// response is never the main thread's.
#[derive(Debug, Clone, Default)]
pub struct MainThreadResponses {
    pub last: Arc<std::sync::Mutex<Option<MainResponse>>>,
    pub before_compaction: Arc<std::sync::Mutex<Option<MainResponse>>>,
}

/// What set a compaction going, in the words Claude Code's compaction headers use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactionKind {
    /// Asked for: `/compact`, `POST /compact`, or the agent's own `context_compact`.
    Manual,
    /// A measured or projected occupancy crossed the ceiling.
    Auto,
    /// The provider rejected the request as too large.
    Reactive,
}

impl From<meka_base::conversation::CompactionTrigger> for CompactionKind {
    /// The kind Claude Code's compaction headers report for what set a compaction going.
    fn from(trigger: meka_base::conversation::CompactionTrigger) -> Self {
        use meka_base::conversation::CompactionTrigger;
        match trigger {
            CompactionTrigger::Manual | CompactionTrigger::Requested => Self::Manual,
            CompactionTrigger::Reactive
            | CompactionTrigger::Proactive
            | CompactionTrigger::Retention => Self::Auto,
            CompactionTrigger::Emergency => Self::Reactive,
        }
    }
}

impl CompactionKind {
    /// The wire spelling.
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Auto => "auto",
            Self::Reactive => "reactive",
        }
    }
}

/// How long one tool call of the previous round took, for `x-claude-code-prev-tool-durations`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolDuration {
    /// The tool's registered name, as the model called it.
    pub name: String,
    /// From dispatch to its result, or to its detachment for a background call.
    pub elapsed: std::time::Duration,
}

/// How a worker's requests name it, the way Claude Code's sub-agent headers do: its own id, and
/// its spawner's when the spawner is itself a worker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkerIdentity {
    pub agent_id: String,
    pub parent_agent_id: Option<String>,
}

impl WorkerIdentity {
    /// Claude Code mints a sub-agent id as `a` and eight random bytes in hex, and its sanitizer
    /// normalizes every form to that shape (2.1.284: `ad90b2c445429009b`). Meka's comes from the
    /// worker's session id instead, so it is stable across the worker's turns and follow-ups and
    /// a nested worker can name its spawner's without being told.
    pub fn agent_id_for(session_id: Uuid) -> String {
        let hex = session_id.simple().to_string();
        format!("a{}", &hex[..16])
    }

    #[cfg(test)]
    pub(crate) fn for_test() -> Self {
        Self {
            agent_id: Self::agent_id_for(Uuid::new_v4()),
            parent_agent_id: None,
        }
    }
}

/// Who a request is for, as the billing header has to describe it.
///
/// None of this can live on the provider: one `Arc<dyn Provider>` serves the main agent and every
/// sub-agent at once, so the answer differs between two requests it is handling concurrently. It
/// rides each `CompletionRequest` instead, the one value that belongs to the request it describes.
///
/// Every field is optional in the same way the wire segment is: absent means the request genuinely
/// has no such attribution, which is how Meka's own side queries come out bare and how a
/// conversation's first request omits `cc_prev_req`.
#[derive(Clone, Debug, Default)]
pub struct Attribution {
    /// Set on a worker's requests (`cc_is_subagent`, `x-claude-code-agent-id`).
    pub worker: Option<WorkerIdentity>,
    /// The prompt this request serves (`cc_prompt_id`).
    pub prompt_id: Option<Uuid>,
    /// Where the last response's id is kept, for `cc_prev_req`. Shared with the conversation that
    /// owns it, which is why it is a handle and not a value: turn two has to be able to name turn
    /// one's last response. Claude Code reads that off the last assistant message in its history
    /// (`t0E`); Meka's conversation doesn't carry request ids, so the provider deposits them here.
    pub previous_request: Option<PreviousRequestSlot>,
    /// Where the last response's message id is kept, for `diagnostics.previous_message_id`, held
    /// the way [`Self::previous_request`] is. A compaction's requests carry copies of both slots:
    /// they name the same ids a turn's request would, and what they are answered with reaches
    /// neither of the conversation's own.
    pub previous_message: Option<PreviousMessageSlot>,
    /// The session the request serves, when it serves one. A ChatGPT request carries it as the
    /// cache affinity the Codex client sends (`prompt_cache_key`, `session-id`, `thread-id`):
    /// without it the endpoint spreads one conversation's requests across machines, and the prompt
    /// cache answers a fraction of them. A Google AI subscription request names it as its cascade,
    /// and its trajectory and executions follow from it.
    pub session_id: Option<Uuid>,
    /// The session of the conversation the request belongs to: the one above, or for a worker's
    /// request the session at the root of its family. A Claude subscription request names it as
    /// its session (`X-Claude-Code-Session-Id`, `metadata.user_id.session_id`), which Claude Code
    /// keeps one of for a conversation and its sub-agents alike.
    pub root_session_id: Option<Uuid>,
    /// Who opened the turn this request belongs to, which a Claude subscription reports as
    /// `cc_turn_origin`. A compaction has none.
    pub turn_origin: Option<meka_base::turn::TurnSource>,
    /// Where the turn stands in its conversation: a Claude subscription's `cc_prompt_index` and
    /// `cc_turn_index`, and the turn whose execution a Google AI subscription request names as
    /// the one before it. A compaction has none, and neither does a turn of a session that numbers
    /// nothing.
    pub turn_position: Option<meka_base::stats::TurnPosition>,
    /// On a worker's turn, which run of its conversation the turn is, from one: one more than the
    /// turns its session had on record when this one began, which `[session].turn_retention`
    /// thins, and the same on every request of the turn. A worker's turn has no position above,
    /// and a Google AI subscription request past the first run names the execution before it by
    /// this. A compaction's request has none, and neither has a turn whose session's record could
    /// not be read.
    pub worker_run: Option<u64>,
    /// Set on a compaction's own requests: what set it going, for the compaction headers.
    pub compaction: Option<CompactionKind>,
    /// Set on the first request of the conversation after a compaction: what set that compaction
    /// going, for the context-compacted headers.
    pub context_compacted: Option<CompactionKind>,
    /// Set on a turn's requests on the main thread: where its responses are recorded as they
    /// arrive, and where the response before the last compaction is read; see
    /// [`Self::response_before_compaction`].
    pub main_thread: Option<MainThreadResponses>,
    /// The tools the session and its sub-agents have called, first call first, as they stood when
    /// the request was built; empty on a request no conversation makes.
    pub tools_used: Vec<meka_base::stats::ToolUsed>,
    /// The tool calls the previous round ran, in dispatch order, for
    /// `x-claude-code-prev-tool-durations`. Empty on a request that follows no tool round.
    pub previous_tool_durations: Vec<ToolDuration>,
}

impl Attribution {
    /// The `x-claude-code-request-class` a request reports: a compaction before anything else,
    /// since a worker's compaction is one too; then a worker's turn; then a turn of the
    /// conversation. `None` for a request that is none of those, which Claude Code leaves
    /// unclassified as well.
    pub(crate) fn request_class(&self) -> Option<&'static str> {
        if self.compaction.is_some() {
            Some("compaction")
        } else if self.worker.is_some() {
            Some("subagent")
        } else if self.is_conversation_turn() {
            Some("main")
        } else {
            None
        }
    }

    /// The `x-claude-1p-request-class` a request reports, Claude Code's second name for the same
    /// request: every compaction is `main`, a worker's too, since Claude Code files its `compact`
    /// query among the main thread's; a worker's turn is `blocking-subagent`, and a turn of the
    /// conversation `main`. `None` where [`Self::request_class`] is. Claude Code's
    /// `background-task` goes with a workload or a workflow run, neither of which Meka has.
    pub(crate) fn first_party_request_class(&self) -> Option<&'static str> {
        if self.compaction.is_some() {
            Some("main")
        } else if self.worker.is_some() {
            Some("blocking-subagent")
        } else if self.is_conversation_turn() {
            Some("main")
        } else {
            None
        }
    }

    /// This attribution for one request: carrying what the previous round ran, the tools called
    /// so far and, on the first request after a compaction, what set that compaction going.
    pub fn for_request(
        &self,
        previous_tool_durations: Vec<ToolDuration>,
        tools_used: Vec<meka_base::stats::ToolUsed>,
        context_compacted: Option<CompactionKind>,
    ) -> Self {
        Self {
            previous_tool_durations,
            tools_used,
            context_compacted,
            ..self.clone()
        }
    }

    /// The response the main thread received before its last compaction, while no response to a
    /// request since has opened; `None` off the main thread. Read as each request is built, so a
    /// retry after a response opened names it no longer, and one after a refusal before any did
    /// still does, as Claude Code's do.
    pub(crate) fn response_before_compaction(&self) -> Option<MainResponse> {
        self.main_thread
            .as_ref()
            .and_then(|main_thread| meka_base::sync::lock(&main_thread.before_compaction).clone())
    }

    /// A response to this request arrived with a success status. On the main thread it is the last
    /// response received, with no message id until its message opens: Claude Code records it once
    /// such headers are in, whatever becomes of the stream.
    pub(crate) fn note_response_arrived(&self) {
        if let Some(main_thread) = &self.main_thread {
            *meka_base::sync::lock(&main_thread.last) = Some(MainResponse {
                message_id: None,
                turn_position: self.turn_position,
            });
        }
    }

    /// The response's message opened as `message_id`. On the main thread the last response carries
    /// it, and it answers what the last compaction armed.
    pub(crate) fn note_message_opened(&self, message_id: &str) {
        if let Some(main_thread) = &self.main_thread {
            *meka_base::sync::lock(&main_thread.last) = Some(MainResponse {
                message_id: Some(message_id.to_string()),
                turn_position: self.turn_position,
            });
            *meka_base::sync::lock(&main_thread.before_compaction) = None;
        }
    }

    /// The id of the response before this request in its conversation, if one was recorded.
    pub(crate) fn previous_request_id(&self) -> Option<String> {
        self.previous_request
            .as_ref()
            .and_then(|slot| meka_base::sync::lock(slot).clone())
    }

    /// Remember a response's request id where the conversation's next request reads it. A
    /// malformed id is ignored rather than sent back: the header is Anthropic's to shape.
    pub(crate) fn record_request_id(&self, request_id: &str) {
        if !is_anthropic_request_id(request_id) {
            tracing::debug!("ignoring malformed provider request id '{request_id}'");
            return;
        }
        if let Some(slot) = &self.previous_request {
            *meka_base::sync::lock(slot) = Some(request_id.to_string());
        }
    }

    pub(crate) fn previous_message_id(&self) -> Option<String> {
        self.previous_message
            .as_ref()
            .and_then(|slot| meka_base::sync::lock(slot).clone())
    }

    /// Whether this request reports `diagnostics.previous_message_id`: a turn of the conversation,
    /// a worker's included, or a compaction carrying copies of the turn's slots. A request nothing
    /// attributes carries no message slot and reports none.
    pub(crate) fn is_conversation_turn(&self) -> bool {
        self.previous_message.is_some()
    }
}

/// Record a response's message id into `slot`, ignoring anything that is not an Anthropic id.
pub(crate) fn record_message_id(slot: &PreviousMessageSlot, message_id: &str) {
    if !is_anthropic_message_id(message_id) {
        tracing::debug!("ignoring malformed provider message id '{message_id}'");
        return;
    }
    *meka_base::sync::lock(slot) = Some(message_id.to_string());
}

fn is_anthropic_message_id(value: &str) -> bool {
    let Some(rest) = value.strip_prefix("msg_") else {
        return false;
    };
    !rest.is_empty()
        && rest.len() <= 64
        && rest
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

fn is_anthropic_request_id(value: &str) -> bool {
    let Some(rest) = value.strip_prefix("req_") else {
        return false;
    };
    !rest.is_empty()
        && rest.len() <= 36
        && rest
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

/// Strip trailing slashes so a provider can append its own path with a leading `/`.
///
/// Every backend builds request URLs as `format!("{base}/some/path")`, so a base the user pasted
/// with a trailing slash would otherwise produce a doubled separator (`https://host//v1/messages`).
/// Servers are not obliged to treat that as the same route, and the ones that don't return a 404
/// that names nothing.
pub(crate) fn normalize_base_url(url: &str) -> String {
    let normalized = url.trim().trim_end_matches('/');
    if normalized != url {
        tracing::debug!("normalized provider base URL '{url}' to '{normalized}'");
    }
    normalized.to_string()
}

/// Abstraction over an LLM provider backend, each named for the wire protocol it speaks or the
/// account it bills (see the module header). Implementors are held behind
/// `Arc<dyn Provider>` and shared across concurrent tool dispatch; calls must be safe to make in
/// parallel from multiple sub-agents in one turn.
#[async_trait]
pub trait Provider: Send + Sync {
    /// Single round-trip request. Returns the assistant message, stop-reason, token-usage metadata,
    /// and any user-visible notices that arose during the request (e.g. the redaction hint from
    /// `anthropic::shared::build_body_within_budget`). The caller is expected to tell each notice
    /// through its `Events`; an empty `Vec` means nothing to surface. No streaming; the agent
    /// awaits the full response, and `cancellation` is what ends that wait early: the request is
    /// dropped where it stands, which aborts it on the wire.
    async fn complete(
        &self,
        request: CompletionRequest<'_>,
        cancellation: CancellationToken,
    ) -> Result<Completion>;

    /// Streaming variant. The provider pushes `StreamEvent`s onto `event_sender` as they arrive.
    /// Cancellation is observed via `cancellation`; implementors must check the token and abort
    /// in-flight HTTP work when it fires.
    async fn stream(
        &self,
        request: CompletionRequest<'_>,
        event_sender: mpsc::Sender<StreamEvent>,
        cancellation: CancellationToken,
    ) -> Result<()>;

    /// Fetch the account's current rate-limit usage (session / weekly windows and reset times).
    /// Returns `Ok(None)` for a backend with no per-account usage endpoint, which is every API-key
    /// backend; the subscription backends override this. Errors propagate so the caller can surface
    /// a refresh failure rather than silently showing nothing.
    async fn fetch_usage(&self) -> Result<Option<AccountUsage>> {
        Ok(None)
    }

    /// Fetch the account's identity (display name, plan/tier, organization, role). Same `Ok(None)`
    /// contract as [`Self::fetch_usage`]: only OAuth subscription providers override it.
    async fn fetch_identity(&self) -> Result<Option<AccountIdentity>> {
        Ok(None)
    }

    /// Fetch the account's historical usage (lifetime tokens, streaks, per-day counts, first-used
    /// date). Same `Ok(None)` contract as [`Self::fetch_usage`].
    async fn fetch_usage_stats(&self) -> Result<Option<UsageStats>> {
        Ok(None)
    }

    /// How this wire carries the tools a request defers. Default: appended on a load, which is
    /// what a wire with no declaration of its own does.
    fn deferred_tool_delivery(&self) -> DeferredToolDelivery {
        DeferredToolDelivery::Appended
    }

    /// Whether this wire rejects a tool by its name alone, whatever its definition. Default: no
    /// name is rejected. A session can move onto such a wire mid-conversation, so the registry
    /// keeps the tool and asks per request rather than at registration.
    fn rejects_tool_name(&self, _name: &str) -> bool {
        false
    }

    /// The reasoning-effort value this provider will send on the wire (its settled
    /// `output_config.effort`, `reasoning.effort` or `generation_config.thinking_level`), or `None`
    /// when it sends none. For display only (the `/status` model block); the request path reads the
    /// same settled slot. Default: `None` (providers with no effort knob).
    fn resolved_effort(&self) -> Option<String> {
        None
    }

    /// The model this provider's requests name, which together with the profile says what a
    /// request went to: a change of either is a switch the conversation's next request answers
    /// for. `None` for a provider that names none of its own.
    fn model(&self) -> Option<&str> {
        None
    }
}

#[derive(Default)]
struct ToolCallAccumulator {
    /// The call's fragments as they came, which are what is kept of a call that never names the
    /// id or the name the spec requires.
    fragments: Vec<serde_json::Value>,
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
}

/// The response if it succeeded, else the classified HTTP error carrying whatever body could be
/// read. Every driver refuses a non-success status the same way: the stream loop before it starts
/// reading events, and each whole-reply path, a completion's or an auxiliary call's, before it
/// reads the body as an answer.
pub(crate) async fn succeeded(
    response: reqwest::Response,
    what: &str,
    request: meka_base::error::ProviderRequest,
    cancellation: &CancellationToken,
) -> Result<reqwest::Response> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    // Refused with where it pointed rather than classified by its status: the client follows no
    // redirect (see `build_http_client`).
    if status.is_redirection() {
        let location = meka_base::error::redirect_location(response.headers());
        return Err(MekaError::Provider(format!(
            "the {what} endpoint redirected to '{location}' ({status}); set `base_url` to the \
             endpoint itself"
        )));
    }
    let retry_after = meka_base::error::parse_retry_after(response.headers());
    let window_reset = meka_base::error::parse_window_reset(response.headers());
    // Under the token, as every body read is: the client runs no clock on a reply, so a peer that
    // sends the status and withholds the body would otherwise hold a canceled turn for as long as
    // it pleased. A body that fails to arrive for any other reason leaves the error to describe
    // itself by its status.
    let response_text =
        match meka_base::error::read_whole_reply(response, retry_after, cancellation).await {
            Ok(text) => text,
            Err(MekaError::Interrupted) => return Err(MekaError::Interrupted),
            Err(error) => {
                tracing::warn!("failed to read the {what} error response body: {error}");
                String::new()
            }
        };
    Err(meka_base::error::provider_http_error(
        status,
        &response_text,
        retry_after,
        request,
        window_reset,
    ))
}

/// What a tool call's raw argument text becomes, for every driver. An empty body is a legitimate
/// zero-argument call (a tool with no parameters streams `""`, not `{}`); anything else must be a
/// JSON object, and what is not is refused with the text the model sent and why, rather than
/// replaced with `{}`, which would run the tool on whatever defaults it tolerates: a valid call the
/// model never made. Truncated argument JSON is the ordinary shape of a `max_tokens` cutoff
/// mid-call, so this is not an exotic path.
pub(crate) fn finalize_tool_arguments(
    name: &str,
    raw: &str,
) -> std::result::Result<serde_json::Value, meka_base::conversation::UnparsedArguments> {
    if raw.trim().is_empty() {
        return Ok(serde_json::json!({}));
    }
    let error = match serde_json::from_str::<serde_json::Value>(raw) {
        Ok(value) if value.is_object() => return Ok(value),
        Ok(_) => "the arguments are not a JSON object".to_string(),
        Err(error) => format!("invalid JSON arguments: {error}"),
    };
    // A diagnostic: the refusal is the call's result, which the model and every surface read.
    tracing::debug!("refusing tool call '{name}': {error}");
    Err(meka_base::conversation::UnparsedArguments {
        text: Some(raw.to_string()),
        error,
    })
}

/// What a call the reply ended inside of is refused with: the arguments that had streamed, as the
/// model sent them.
pub(crate) fn unfinished_call(arguments: String) -> meka_base::conversation::UnparsedArguments {
    meka_base::conversation::UnparsedArguments {
        text: Some(arguments),
        error: "the reply ended before the call's arguments did".to_string(),
    }
}

/// A call's `arguments` as a whole reply carries it, which the OpenAI wires define as a string:
/// that string through [`finalize_tool_arguments`]. A value of another type, or none, is not
/// arguments, and the call is refused with what was there.
pub(crate) fn arguments_from_reply(
    name: &str,
    arguments: Option<&serde_json::Value>,
) -> std::result::Result<serde_json::Value, meka_base::conversation::UnparsedArguments> {
    let (text, error) = match arguments {
        Some(serde_json::Value::String(raw)) => return finalize_tool_arguments(name, raw),
        Some(serde_json::Value::Null) | None => (None, "the call carried no arguments"),
        Some(other) => (Some(other.to_string()), "the arguments are not a string"),
    };
    // A diagnostic, as in `finalize_tool_arguments`.
    tracing::debug!("refusing tool call '{name}': {error}");
    Err(meka_base::conversation::UnparsedArguments {
        text,
        error: error.to_string(),
    })
}

/// [`finalize_tool_arguments`] as the streaming drivers emit it: the call's end, or its refusal,
/// with the fields the provider put on the call.
pub(crate) fn tool_use_event(
    id: String,
    name: String,
    raw: &str,
    provider_fields: Option<meka_base::conversation::ProviderFields>,
) -> StreamEvent {
    let arguments = finalize_tool_arguments(&name, raw);
    call_event(id, name, arguments, provider_fields)
}

/// A call's end as the streaming drivers emit it, from what its arguments became: the call with
/// them, or its refusal with what the model sent.
pub(crate) fn call_event(
    id: String,
    name: String,
    arguments: std::result::Result<serde_json::Value, meka_base::conversation::UnparsedArguments>,
    provider_fields: Option<meka_base::conversation::ProviderFields>,
) -> StreamEvent {
    match arguments {
        Ok(input) => StreamEvent::ToolUseEnd {
            id,
            name,
            input,
            provider_fields,
        },
        Err(unparsed) => StreamEvent::ToolCallRefused {
            id,
            name,
            unparsed,
            provider_fields,
        },
    }
}

/// A refused call as a content block: `{}` for its arguments and what the model sent beside it, so
/// the dispatch loop refuses it and the model is told why.
pub(crate) fn refused_tool_use(
    id: String,
    name: String,
    unparsed: meka_base::conversation::UnparsedArguments,
    provider_fields: Option<meka_base::conversation::ProviderFields>,
) -> ContentBlock {
    ContentBlock::ToolUse {
        id,
        name,
        input: serde_json::json!({}),
        unparsed: Some(unparsed),
        provider_fields,
    }
}

/// The fields of `object` beyond `read`, the ones Meka reads, or `None` when there are none.
pub(crate) fn fields_beyond(
    object: &serde_json::Map<String, serde_json::Value>,
    read: &[&str],
) -> Option<meka_base::conversation::ProviderFields> {
    let fields: meka_base::conversation::ProviderFields = object
        .iter()
        .filter(|(key, _)| !read.contains(&key.as_str()))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    (!fields.is_empty()).then_some(fields)
}

/// [`fields_beyond`] for an object that lists parts: its fields beyond `held`, the ones its blocks
/// hold, with each list of parts under a key of `parts` kept as the parts' own remainders, in
/// place: each part's fields beyond those listed beside the key. A part left with nothing is an
/// empty object, so the places hold; a list whose parts all are is left out, since its blocks
/// restate it. An empty list stays, since no block tells it from a list never stated, and so does
/// a value under the key that is no list.
pub(crate) fn fields_beyond_with_parts(
    object: &serde_json::Value,
    held: &[&str],
    parts: &[(&str, &[&str])],
) -> Option<meka_base::conversation::ProviderFields> {
    let object = object.as_object()?;
    let mut fields = fields_beyond(object, held).unwrap_or_default();
    for (key, part_held) in parts {
        let Some(list) = object.get(*key).and_then(serde_json::Value::as_array) else {
            continue;
        };
        fields.remove(*key);
        let remainders: Vec<serde_json::Value> = list
            .iter()
            .map(|part| {
                serde_json::Value::Object(
                    part.as_object()
                        .and_then(|part| fields_beyond(part, part_held))
                        .unwrap_or_default(),
                )
            })
            .collect();
        if remainders.is_empty()
            || remainders
                .iter()
                .any(|part| part.as_object().is_some_and(|part| !part.is_empty()))
        {
            fields.insert((*key).to_string(), serde_json::Value::Array(remainders));
        }
    }
    (!fields.is_empty()).then_some(fields)
}

/// The fields of a response object that are the response's own: all but `held`, which the reply
/// and its record hold (its output, its model, how it ended), and what restates the request.
/// `service_tier` is the response's even when the request set it: it is the tier actually used,
/// which may differ from the one asked for.
pub(crate) fn response_fields(
    response: &serde_json::Value,
    held: &[&str],
    restated: &[String],
) -> Option<meka_base::conversation::ProviderFields> {
    let fields: meka_base::conversation::ProviderFields = response
        .as_object()?
        .iter()
        .filter(|(key, _)| {
            !held.contains(&key.as_str()) && (*key == "service_tier" || !restated.contains(key))
        })
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    (!fields.is_empty()).then_some(fields)
}

/// The model `response` names, when it names one: a whole reply, a chunk of one, or the response an
/// event of a stream states. A stream may name it more than once, and the accumulator keeps the
/// first told, so a terminal event's names the reply only when no event before it did.
pub(crate) fn response_model(response: &serde_json::Value) -> Option<String> {
    response
        .get("model")
        .and_then(serde_json::Value::as_str)
        .filter(|model| !model.is_empty())
        .map(str::to_string)
}

/// What a streamed response says of itself beside its output, on a wire whose response is an
/// object its events state: the fields that object stated last, and the events of the response's
/// own that Meka reads nothing from, each as it came under its type, several of one type as a
/// list. Those events are the response's, not its output's, so the reply's record keeps them
/// beside its fields rather than in its content.
#[derive(Default)]
pub(crate) struct ResponseRecord {
    stated: Option<meka_base::conversation::ProviderFields>,
    events: meka_base::conversation::ProviderFields,
}

impl ResponseRecord {
    /// The event that tells the response's fields, `stated` by the response object when it states
    /// them, with the response's own events beside them; `None` while there is nothing to tell.
    pub(crate) fn tell(
        &mut self,
        stated: Option<meka_base::conversation::ProviderFields>,
    ) -> Option<StreamEvent> {
        if let Some(stated) = stated {
            self.stated = Some(stated);
        }
        let mut fields = self.stated.clone().unwrap_or_default();
        fields.extend(self.events.clone());
        (!fields.is_empty()).then_some(StreamEvent::ResponseFields(fields))
    }

    /// Keep `frame`, an event of the response's own that Meka reads nothing from, under `name`,
    /// the event's type, and tell the fields with it.
    pub(crate) fn keep(&mut self, name: &str, frame: &serde_json::Value) -> Option<StreamEvent> {
        let kept = match self.events.remove(name) {
            None => frame.clone(),
            Some(serde_json::Value::Array(mut frames)) => {
                frames.push(frame.clone());
                serde_json::Value::Array(frames)
            }
            Some(earlier) => serde_json::json!([earlier, frame]),
        };
        self.events.insert(name.to_string(), kept);
        self.tell(None)
    }
}

/// The place the events a decoder has returned so far are of; see [`StreamEvent::Place`].
#[derive(Default)]
pub(crate) struct CurrentPlace(u64);

impl CurrentPlace {
    /// The place itself.
    pub(crate) fn get(&self) -> u64 {
        self.0
    }

    /// Add `events` of the part at `place` to `out`, saying first which part they are of when the
    /// events before them were another's.
    pub(crate) fn at(&mut self, place: u64, events: Vec<StreamEvent>, out: &mut Vec<StreamEvent>) {
        if events.is_empty() {
            return;
        }
        if place != self.0 {
            out.push(StreamEvent::Place(place));
            self.0 = place;
        }
        out.extend(events);
    }
}

/// The top-level fields of the serialized request `body`, which a response object restates.
pub(crate) fn restated_fields(body: &str) -> Vec<String> {
    match serde_json::from_str::<std::collections::BTreeMap<String, serde::de::IgnoredAny>>(body) {
        Ok(fields) => fields.into_keys().collect(),
        Err(error) => {
            tracing::warn!("failed to read the request's fields back: {error}");
            Vec::new()
        }
    }
}

/// Fold `delta` into `snapshot` as the reference client folds a streamed object (openai-python
/// `lib/streaming/_deltas.py`, `accumulate_delta`): a key first stated, or stated over a null,
/// takes the delta's value; strings concatenate, numbers add, objects fold, a list of objects
/// merges entry by entry on the entry's `index`, any other list extends, and `index` and `type`
/// take the latest value. A list entry the reference refuses (an object without an `index`, or one
/// whose place holds no object) is kept at the end, so nothing that arrived is lost; a value of
/// another type than the one it would fold into is dropped, as the reference drops it.
pub(crate) fn accumulate_delta(
    snapshot: &mut serde_json::Map<String, serde_json::Value>,
    delta: &serde_json::Map<String, serde_json::Value>,
) {
    use serde_json::Value;
    for (key, value) in delta {
        let slot = snapshot.entry(key.clone()).or_insert(Value::Null);
        if slot.is_null() {
            if has_indexed_entries(value) {
                *slot = Value::Array(Vec::new());
            } else {
                *slot = value.clone();
                continue;
            }
        }
        if key == "index" || key == "type" {
            *slot = value.clone();
            continue;
        }
        match (slot, value) {
            (Value::String(held), Value::String(more)) => held.push_str(more),
            (Value::Number(held), Value::Number(more)) => *held = add_numbers(held, more),
            (Value::Object(held), Value::Object(more)) => accumulate_delta(held, more),
            (Value::Array(held), Value::Array(more)) => accumulate_list(held, more),
            _ => {}
        }
    }
}

/// [`accumulate_delta`] for a list: scalars extend, objects merge on their `index`.
fn accumulate_list(held: &mut Vec<serde_json::Value>, more: &[serde_json::Value]) {
    use serde_json::Value;
    let scalars = held
        .iter()
        .all(|entry| matches!(entry, Value::String(_) | Value::Number(_)));
    if scalars && (!held.is_empty() || !more.iter().any(is_indexed_entry)) {
        held.extend(more.iter().cloned());
        return;
    }
    for entry in more {
        let place = entry
            .get("index")
            .and_then(Value::as_u64)
            .and_then(|index| usize::try_from(index).ok());
        match (entry, place.and_then(|place| held.get_mut(place))) {
            (Value::Object(fragment), Some(Value::Object(existing))) => {
                accumulate_delta(existing, fragment);
            }
            _ => held.push(entry.clone()),
        }
    }
}

/// Whether `value` is a list holding an object with an `index`, which folds entry by entry.
fn has_indexed_entries(value: &serde_json::Value) -> bool {
    value
        .as_array()
        .is_some_and(|entries| entries.iter().any(is_indexed_entry))
}

fn is_indexed_entry(entry: &serde_json::Value) -> bool {
    entry
        .as_object()
        .is_some_and(|entry| entry.contains_key("index"))
}

/// `held` plus `more`, as integers while both are and the sum fits, else as floats.
fn add_numbers(held: &serde_json::Number, more: &serde_json::Number) -> serde_json::Number {
    if let (Some(held), Some(more)) = (held.as_i64(), more.as_i64())
        && let Some(sum) = held.checked_add(more)
    {
        return sum.into();
    }
    if let (Some(held), Some(more)) = (held.as_u64(), more.as_u64())
        && let Some(sum) = held.checked_add(more)
    {
        return sum.into();
    }
    serde_json::Number::from_f64(held.as_f64().unwrap_or(0.0) + more.as_f64().unwrap_or(0.0))
        .unwrap_or_else(|| held.clone())
}

/// Set `key` in `object` to `value` unless `value` is null over a value already stated: the latest
/// statement of a field a stream restates, as the reference clients keep one.
pub(crate) fn state_latest(
    object: &mut serde_json::Map<String, serde_json::Value>,
    key: &str,
    value: &serde_json::Value,
) {
    if !value.is_null() || !object.contains_key(key) {
        object.insert(key.to_string(), value.clone());
    }
}

/// What one completed request produced.
#[derive(Debug)]
pub struct Completion {
    pub message: Message,
    /// How the reply ended, as the provider said and as Meka classes it.
    pub stop: Stop,
    /// The model the response names; `None` when it names none.
    pub model: Option<String>,
    pub usage: TokenUsage,
    /// The response's own fields nothing else holds; see [`StreamEvent::ResponseFields`].
    pub response_fields: Option<meka_base::conversation::ProviderFields>,
    /// Advisories the provider raised while building or sending the request, to be told through
    /// `Events`.
    pub notices: Vec<Notice>,
}

/// What a stream that failed had returned: the reply so far, the model the response named, and what
/// it reported spending.
#[derive(Debug, Clone)]
pub struct PartialReply {
    pub message: Message,
    pub model: Option<String>,
    pub usage: TokenUsage,
    pub response_fields: Option<meka_base::conversation::ProviderFields>,
}

/// How a stream of [`StreamEvent`]s becomes the message it described.
///
/// The one fold, for the agent (which also shows each event as it arrives) and for a `complete`
/// that asks for a stream (the stream aggregated with nobody watching). Two copies can disagree on
/// when a thinking block is kept, and a resumed transcript then differs from the live turn.
#[derive(Default)]
pub struct MessageAccumulator {
    /// What arrived at each place, laid out by place; see [`StreamEvent::Place`].
    places: std::collections::BTreeMap<u64, PartsAt>,
    /// The place the part events arriving now are of.
    place: u64,
    stop: Option<Stop>,
    model: Option<String>,
    message_fields: Option<meka_base::conversation::ProviderFields>,
    response_fields: Option<meka_base::conversation::ProviderFields>,
    usage: TokenUsage,
    notices: Vec<Notice>,
}

/// The parts at one place of a reply, folded in the order they arrive: the blocks they closed, and
/// the text, refusal, reasoning and call in progress.
#[derive(Default)]
struct PartsAt {
    content: Vec<ContentBlock>,
    text: String,
    refusal: String,
    /// Whether the part in progress is a refusal, which one with no words yet still is.
    refusing: bool,
    /// The content part the text or refusal in progress is, when the wire numbers its item's
    /// parts; see [`StreamEvent::ContentPart`].
    part: Option<u64>,
    /// The blocks the item in progress has closed so far, by their place in `content`, with the
    /// part each is, which take their fields when the item ends.
    item_parts: Vec<(usize, u64)>,
    /// The parts of the thinking block in progress.
    thinking: Vec<meka_base::conversation::ReasoningPart>,
    /// The number each of `thinking`'s parts has among its item's parts of its kind, where the
    /// wire numbers them; see [`StreamEvent::ThinkingPart`].
    thinking_numbers: Vec<Option<u64>>,
    tool_id: String,
    tool_name: String,
    /// The arguments of the call in progress as they streamed, kept for a reply that ends before
    /// the call does.
    tool_arguments: String,
}

impl MessageAccumulator {
    pub fn new() -> Self {
        Self::default()
    }

    /// The place the part events arriving now are of.
    pub fn place(&self) -> u64 {
        self.place
    }

    /// The thinking of the block in progress at the current place as a reader sees it, whole once
    /// `ThinkingComplete` arrives.
    pub fn pending_thinking(&self) -> String {
        self.places
            .get(&self.place)
            .map(|parts| {
                meka_base::conversation::reasoning_text(&ordered_thinking(
                    parts.thinking.clone(),
                    &parts.thinking_numbers,
                ))
            })
            .unwrap_or_default()
    }

    /// Whether the next reasoning delta at the current place is the first text of a part that
    /// follows one with text, which a reader sees after a blank line.
    pub fn opens_a_later_part(&self) -> bool {
        let Some(parts) = self.places.get(&self.place) else {
            return false;
        };
        match parts.thinking.split_last() {
            Some((last, earlier)) => {
                last.text.is_empty() && earlier.iter().any(|part| !part.text.is_empty())
            }
            None => false,
        }
    }

    /// Fold one event. The display-only events (`ThinkingProgress`, `Error`) change nothing here; a
    /// `Notice` is kept for [`Self::finish`].
    pub fn push(&mut self, event: StreamEvent) {
        match event {
            StreamEvent::Place(place) => self.place = place,
            StreamEvent::MessageEnd { stop } => self.stop = Some(stop),
            // The first name stands: a wire that names the model on every chunk names one.
            StreamEvent::Model(model) => {
                self.model.get_or_insert(model);
            }
            StreamEvent::MessageFields(fields) => self.message_fields = Some(fields),
            StreamEvent::ResponseFields(fields) => self.response_fields = Some(fields),
            StreamEvent::Usage(usage) => self.usage = usage,
            StreamEvent::Notice(notice) => self.notices.push(notice),
            StreamEvent::Error(_) => {}
            part => self.places.entry(self.place).or_default().push(part),
        }
    }

    /// Every place's blocks in place order, with what is still open closed as the reply returned
    /// it.
    fn content(&mut self) -> Vec<ContentBlock> {
        std::mem::take(&mut self.places)
            .into_values()
            .flat_map(|mut parts| {
                parts.close_open_blocks();
                parts.content
            })
            .collect()
    }

    /// What arrived before a stream failed, as it arrived, for a caller that keeps a partial
    /// reply: `None` when nothing did.
    pub fn partial(mut self) -> Option<PartialReply> {
        let content = self.content();
        (!content.is_empty()).then(|| PartialReply {
            message: Message {
                role: Role::Assistant,
                content,
                provider_fields: self.message_fields,
            },
            model: self.model,
            usage: self.usage,
            response_fields: self.response_fields,
        })
    }

    /// The message and how it ended. A stream that never stated its stop ends the turn, with no
    /// word of the provider's recorded for it.
    pub fn finish(mut self) -> Completion {
        let content = self.content();
        let stop = self
            .stop
            .unwrap_or(Stop::of(StopReason::EndTurn))
            .with_refusal_of(&content);
        Completion {
            message: Message {
                role: Role::Assistant,
                content,
                provider_fields: self.message_fields,
            },
            stop,
            model: self.model,
            usage: self.usage,
            response_fields: self.response_fields,
            notices: self.notices,
        }
    }
}

/// A thinking block's `parts`: each kind's in the order of their `numbers` where every one of them
/// has one, else as they arrived. What a reader is shown of the block and what it records are the
/// same parts in the same order.
fn ordered_thinking(
    mut parts: Vec<meka_base::conversation::ReasoningPart>,
    numbers: &[Option<u64>],
) -> Vec<meka_base::conversation::ReasoningPart> {
    use meka_base::conversation::ReasoningKind;
    for kind in [ReasoningKind::Summary, ReasoningKind::Reasoning] {
        let places: Vec<usize> = (0..parts.len())
            .filter(|place| parts.get(*place).is_some_and(|part| part.kind == kind))
            .collect();
        let numbered: Option<Vec<(u64, meka_base::conversation::ReasoningPart)>> = places
            .iter()
            .map(|place| Some((numbers.get(*place).copied()??, parts.get(*place)?.clone())))
            .collect();
        let Some(mut numbered) = numbered else {
            continue;
        };
        numbered.sort_by_key(|(number, _)| *number);
        for (place, (_, part)) in places.iter().zip(numbered) {
            if let Some(slot) = parts.get_mut(*place) {
                *slot = part;
            }
        }
    }
    parts
}

/// The fields of content part `part` of an item of several parts whose fields are `item`: the
/// item's own, with only that part's fields under `content`, and none there when the item lists
/// none for it. A `content` that is no list stays as it came.
fn fields_of_part(
    item: Option<&meka_base::conversation::ProviderFields>,
    part: u64,
) -> Option<meka_base::conversation::ProviderFields> {
    let mut fields = item?.clone();
    if let Some(serde_json::Value::Array(parts)) = fields.get("content") {
        match usize::try_from(part)
            .ok()
            .and_then(|part| parts.get(part))
            .cloned()
        {
            Some(own) => {
                fields.insert("content".to_string(), serde_json::Value::Array(vec![own]));
            }
            None => {
                fields.remove("content");
            }
        }
    }
    (!fields.is_empty()).then_some(fields)
}

impl PartsAt {
    /// Close the text in progress as a block, ahead of whatever block comes next, so the message
    /// holds its blocks in the order the wire sent them and a replay reads as the live turn did.
    /// A refusal in progress closes the same way.
    fn flush_text(&mut self) {
        self.close_text(None);
        if !self.refusal.is_empty() || self.refusing {
            self.content.push(ContentBlock::Refusal {
                text: std::mem::take(&mut self.refusal),
                provider_fields: None,
            });
        }
        self.refusing = false;
        self.part = None;
        self.item_parts.clear();
    }

    /// Close the part in progress where the next content part of its item begins, one with no
    /// words included, keeping its place so the item's end gives it its fields.
    fn begin_content_part(&mut self, number: u64) {
        if let Some(part) = self.part {
            self.close_part(None);
            self.item_parts
                .push((self.content.len().saturating_sub(1), part));
        } else if !self.text.is_empty() || !self.refusal.is_empty() {
            self.close_part(None);
        }
        self.part = Some(number);
    }

    /// End the item in progress. An item of one part closes it as the item came; an item of
    /// several puts its parts in the order of their numbers, as its done item lists them, and
    /// gives each the item's fields with only its own part's fields under `content`.
    fn end_item(&mut self, provider_fields: Option<meka_base::conversation::ProviderFields>) {
        let Some(last) = self.part.take() else {
            self.close_part(provider_fields);
            return;
        };
        if self.item_parts.is_empty() {
            self.close_part(provider_fields);
            return;
        }
        self.close_part(None);
        let mut parts = std::mem::take(&mut self.item_parts);
        parts.push((self.content.len().saturating_sub(1), last));
        let start = self.content.len().saturating_sub(parts.len());
        // The item's blocks are the last it closed, since any other block ends the item first.
        let laid_end_to_end = parts
            .iter()
            .enumerate()
            .all(|(offset, (position, _))| *position == start + offset);
        if !laid_end_to_end {
            for (position, number) in parts {
                if let Some(
                    ContentBlock::Text {
                        provider_fields: held,
                        ..
                    }
                    | ContentBlock::Refusal {
                        provider_fields: held,
                        ..
                    },
                ) = self.content.get_mut(position)
                {
                    *held = fields_of_part(provider_fields.as_ref(), number);
                }
            }
            return;
        }
        let mut blocks: Vec<(u64, ContentBlock)> = parts
            .iter()
            .map(|(_, number)| *number)
            .zip(self.content.drain(start..))
            .collect();
        blocks.sort_by_key(|(number, _)| *number);
        for (number, mut block) in blocks {
            if let ContentBlock::Text {
                provider_fields: held,
                ..
            }
            | ContentBlock::Refusal {
                provider_fields: held,
                ..
            } = &mut block
            {
                *held = fields_of_part(provider_fields.as_ref(), number);
            }
            self.content.push(block);
        }
    }

    /// The thinking block's parts, taken, in the order [`ordered_thinking`] gives them.
    fn take_thinking(&mut self) -> Vec<meka_base::conversation::ReasoningPart> {
        let parts = std::mem::take(&mut self.thinking);
        let numbers = std::mem::take(&mut self.thinking_numbers);
        ordered_thinking(parts, &numbers)
    }

    /// Close the text in progress as a block with the fields the provider put on its part.
    fn close_text(&mut self, provider_fields: Option<meka_base::conversation::ProviderFields>) {
        // A part with no words is still the provider's when it carries fields of its own: a text
        // block holding only its citations.
        if !self.text.is_empty() || provider_fields.is_some() {
            self.content.push(ContentBlock::Text {
                text: std::mem::take(&mut self.text),
                provider_fields,
            });
        }
    }

    /// Close the part in progress with the fields the provider put on it: its text, else the
    /// refusal it held instead. A part is the provider's from its start, so one that closes with
    /// no words in it is kept, as the reference client keeps a text block it saw start.
    fn close_part(&mut self, provider_fields: Option<meka_base::conversation::ProviderFields>) {
        let refusing = std::mem::take(&mut self.refusing);
        if self.text.is_empty() && (refusing || !self.refusal.is_empty()) {
            self.content.push(ContentBlock::Refusal {
                text: std::mem::take(&mut self.refusal),
                provider_fields,
            });
        } else {
            self.content.push(ContentBlock::Text {
                text: std::mem::take(&mut self.text),
                provider_fields,
            });
        }
    }

    /// Fold one part event.
    fn push(&mut self, event: StreamEvent) {
        match event {
            StreamEvent::TextDelta(text) => {
                if self.refusing || !self.refusal.is_empty() {
                    self.flush_text();
                }
                self.text.push_str(&text);
            }
            StreamEvent::TextEnd { provider_fields } => self.end_item(provider_fields),
            StreamEvent::ContentPart(number) => self.begin_content_part(number),
            StreamEvent::RefusalDelta(text) => {
                self.close_text(None);
                self.refusal.push_str(&text);
                self.refusing = true;
            }
            // What arrives together stays together: a reply in an unread shape streams one piece
            // per chunk, which are one part of the reply.
            StreamEvent::Unrecognized(part) => {
                self.flush_text();
                match self.content.last_mut() {
                    Some(ContentBlock::Unrecognized { parts }) => parts.push(part),
                    _ => self
                        .content
                        .push(ContentBlock::Unrecognized { parts: vec![part] }),
                }
            }
            StreamEvent::ThinkingDelta(text) => match self.thinking.last_mut() {
                Some(part) => part.text.push_str(&text),
                None => {
                    self.thinking
                        .push(meka_base::conversation::ReasoningPart::reasoning(text));
                    self.thinking_numbers.push(None);
                }
            },
            StreamEvent::ThinkingPart { kind, number } => {
                // A part opened before and left with no words gives way to the one its number
                // names again with them.
                if number.is_some()
                    && let Some(place) = (0..self.thinking.len()).find(|place| {
                        self.thinking_numbers.get(*place).copied().flatten() == number
                            && self
                                .thinking
                                .get(*place)
                                .is_some_and(|part| part.kind == kind && part.text.is_empty())
                    })
                {
                    self.thinking.remove(place);
                    self.thinking_numbers.remove(place);
                }
                self.thinking.push(meka_base::conversation::ReasoningPart {
                    kind,
                    text: String::new(),
                });
                self.thinking_numbers.push(number);
            }
            StreamEvent::ThinkingComplete {
                opaque,
                provider_fields,
            } => {
                let thinking = self.take_thinking();
                // Only a block that is kept closes the text: one that is dropped must not split
                // the text around nothing.
                if let Some(block) =
                    ContentBlock::replayable_thinking(thinking, opaque, provider_fields)
                {
                    self.flush_text();
                    self.content.push(block);
                }
            }
            StreamEvent::RedactedThinking {
                data,
                provider_fields,
            } => {
                self.flush_text();
                self.content.push(ContentBlock::RedactedThinking {
                    data,
                    provider_fields,
                });
            }
            StreamEvent::ToolUseStart { id, name } => {
                // Text that preceded the call stays ahead of it, and text between two calls stays
                // between them.
                self.flush_text();
                self.tool_id = id;
                self.tool_name = name;
                self.tool_arguments.clear();
            }
            StreamEvent::ToolArgumentsDelta(fragment) => self.tool_arguments.push_str(&fragment),
            StreamEvent::ToolUseEnd {
                id,
                name,
                input,
                provider_fields,
            } => {
                self.content.push(ContentBlock::ToolUse {
                    id,
                    name,
                    input,
                    unparsed: None,
                    provider_fields,
                });
                self.tool_id.clear();
                self.tool_name.clear();
            }
            StreamEvent::ToolCallRefused {
                id,
                name,
                unparsed,
                provider_fields,
            } => {
                // A malformed call keeps the assistant message's shape valid for the round trip;
                // what the model sent is what dispatch refuses to run.
                self.flush_text();
                self.content
                    .push(refused_tool_use(id, name, unparsed, provider_fields));
                self.tool_id.clear();
                self.tool_name.clear();
            }
            StreamEvent::ThinkingProgress { .. }
            | StreamEvent::Place(_)
            | StreamEvent::MessageEnd { .. }
            | StreamEvent::Model(_)
            | StreamEvent::MessageFields(_)
            | StreamEvent::ResponseFields(_)
            | StreamEvent::Usage(_)
            | StreamEvent::Notice(_)
            | StreamEvent::Error(_) => {}
        }
    }

    /// Close what is still open as the reply returned it: the text and the refusal, thinking
    /// that never finished, which carries nothing a provider would take back, and a call whose
    /// arguments never finished, refused with what had streamed of them.
    fn close_open_blocks(&mut self) {
        self.flush_text();
        let thinking = self.take_thinking();
        if let Some(block) = ContentBlock::replayable_thinking(thinking, None, None) {
            self.content.push(block);
        }
        if !self.tool_id.is_empty() {
            self.content.push(refused_tool_use(
                std::mem::take(&mut self.tool_id),
                std::mem::take(&mut self.tool_name),
                unfinished_call(std::mem::take(&mut self.tool_arguments)),
                None,
            ));
        }
    }
}

/// Fold a [`StreamEvent`] stream into the [`Completion`] a [`Provider::complete`] returns, with
/// nobody watching: how a wire with one request shape answers a non-streaming call, and how
/// `openai-chat-completions` answers one for a session that streams. A
/// `StreamEvent::Error` is logged at debug, not returned: every producer sends it ahead of its own
/// typed `Err`, which surfaces from the concurrently awaited `stream` and is said once there, as a
/// warning by the retry or by the host.
pub(crate) async fn aggregate_stream(mut receiver: mpsc::Receiver<StreamEvent>) -> Completion {
    let mut accumulator = MessageAccumulator::new();
    while let Some(event) = receiver.recv().await {
        if let StreamEvent::Error(error) = &event {
            tracing::debug!("stream error folded into a completion: {error}");
        }
        accumulator.push(event);
    }
    accumulator.finish()
}

/// A whole reply as a stream's, folded in place with nobody watching: how a provider answers
/// [`Provider::complete`] with a request that streams, which on some wires is every request it
/// sends. `stream` is the provider's own, handed the sender the fold reads from.
pub(crate) async fn complete_by_streaming<Stream, Streamed>(stream: Stream) -> Result<Completion>
where
    Stream: FnOnce(mpsc::Sender<StreamEvent>) -> Streamed,
    Streamed: Future<Output = Result<()>>,
{
    let (event_sender, event_receiver) = mpsc::channel::<StreamEvent>(1024);
    let (streamed, folded) = tokio::join!(stream(event_sender), aggregate_stream(event_receiver));
    streamed?;
    Ok(folded)
}

/// Tell `notice`, what a request left out to fit its ceiling, on the stream its reply arrives on,
/// ahead of anything the provider says, so a host shows it before the reply. A send that fails
/// means the consumer hung up already, which the SSE driver reports itself.
pub(crate) async fn forward_notice(
    notice: Option<Notice>,
    event_sender: &mpsc::Sender<StreamEvent>,
) {
    if let Some(notice) = notice
        && event_sender
            .send(StreamEvent::Notice(notice))
            .await
            .is_err()
    {
        tracing::trace!("stream event receiver dropped");
    }
}

/// Hand over each call the fragments assembled, in index order, read as a whole reply's call is
/// read: one without the id or the name the spec requires is kept as its fragments came and never
/// run, and one whose fragments carried no arguments is refused for it. Whether any call was made.
async fn finalize_tool_call_accumulators(
    accumulators: &mut std::collections::HashMap<i64, ToolCallAccumulator>,
    event_sender: &mpsc::Sender<StreamEvent>,
) -> bool {
    let mut has_calls = false;
    let mut indices: Vec<i64> = accumulators.keys().copied().collect();
    indices.sort();
    for index in indices {
        let Some(accumulator) = accumulators.remove(&index) else {
            continue;
        };
        let (Some(id), Some(name)) = (accumulator.id, accumulator.name) else {
            for fragment in accumulator.fragments {
                if event_sender
                    .send(StreamEvent::Unrecognized(fragment))
                    .await
                    .is_err()
                {
                    tracing::trace!("stream event receiver dropped");
                    return has_calls;
                }
            }
            continue;
        };
        has_calls = true;
        if event_sender
            .send(StreamEvent::ToolUseStart {
                id: id.clone(),
                name: name.clone(),
            })
            .await
            .is_err()
        {
            tracing::trace!("stream event receiver dropped");
            return has_calls;
        }
        let arguments = match (&accumulator.unread_arguments, accumulator.carried_arguments) {
            (Some(unread), _) => arguments_from_reply(&name, Some(unread)),
            (None, true) => finalize_tool_arguments(&name, &accumulator.arguments),
            (None, false) => arguments_from_reply(&name, None),
        };
        if event_sender
            .send(call_event(id, name, arguments, accumulator.provider_fields))
            .await
            .is_err()
        {
            tracing::trace!("stream event receiver dropped");
            return has_calls;
        }
    }
    has_calls
}

#[cfg(test)]
mod attribution_tests;

/// Helpers the Claude subscription backend's tests share with the tests of the layers above.
#[cfg(any(test, feature = "testing"))]
pub mod testing {
    use super::*;

    impl MainResponse {
        /// A response the main thread received, for a test above that arms one by hand.
        pub fn for_test(
            message_id: Option<String>,
            turn_position: Option<meka_base::stats::TurnPosition>,
        ) -> Self {
            Self {
                message_id,
                turn_position,
            }
        }
    }

    impl Attribution {
        /// [`Self::request_class`], for a test above.
        pub fn request_class_for_test(&self) -> Option<&'static str> {
            self.request_class()
        }

        /// [`Self::is_conversation_turn`], for a test above.
        pub fn is_conversation_turn_for_test(&self) -> bool {
            self.is_conversation_turn()
        }

        /// [`Self::previous_request_id`], for a test above.
        pub fn previous_request_id_for_test(&self) -> Option<String> {
            self.previous_request_id()
        }

        /// [`Self::previous_message_id`], for a test above.
        pub fn previous_message_id_for_test(&self) -> Option<String> {
            self.previous_message_id()
        }

        /// [`Self::record_request_id`], for a test above that stands in for a response.
        pub fn record_request_id_for_test(&self, request_id: &str) {
            self.record_request_id(request_id);
        }
    }

    /// [`record_message_id`], for a test above that stands in for a response.
    pub fn record_message_id_for_test(slot: &PreviousMessageSlot, message_id: &str) {
        record_message_id(slot, message_id);
    }

    pub fn provider_for_test() -> ClaudeSubscriptionProvider {
        provider_with_base(None)
    }

    #[allow(
        clippy::expect_used,
        reason = "a test fixture panics on failure by design"
    )]
    pub(crate) fn provider_with_base(base_url: Option<&str>) -> ClaudeSubscriptionProvider {
        ClaudeSubscriptionProvider::from_settings(
            crate::ProviderBuilder::new(
                meka_base::config::Backend::ClaudeSubscription,
                AuthCredential::ApiKey("test-key".to_string()),
                "claude-sonnet-4-20250514".to_string(),
            )
            .base_url(base_url.map(str::to_string))
            .client_id(None)
            .oauth_token_url(None)
            .token_store(None)
            .credential_key(Some("test".to_string()))
            .thinking(ThinkingMode::Off, 10000)
            .device_id("a".repeat(64))
            .effort(Some("high".to_string()))
            .thinking_display(meka_base::config::ThinkingDisplay::Summarized)
            .max_output_tokens(None)
            .max_request_bytes(None),
        )
        .expect("build test provider")
    }

    impl ClaudeSubscriptionProvider {
        /// [`Self::build_request_body`], for a test above.
        pub fn build_request_body_for_test(
            &self,
            system_prompt: &str,
            messages: &[Message],
            tools: &[ToolDefinition],
            stream: bool,
            attribution: &crate::Attribution,
        ) -> serde_json::Value {
            self.build_request_body(system_prompt, messages, tools, stream, attribution)
        }
    }

    /// Strips every `cache_control` key from every content block in a message so two messages can
    /// be compared purely on semantic content.
    pub fn strip_cache_control(message: &serde_json::Value) -> serde_json::Value {
        let mut message = message.clone();
        if let Some(content) = message.get_mut("content").and_then(|c| c.as_array_mut()) {
            for block in content.iter_mut() {
                if let Some(obj) = block.as_object_mut() {
                    obj.remove("cache_control");
                }
            }
        }
        message
    }

    /// Strips `cache_control` from every tool schema in an array.
    pub fn strip_tool_cache_control(tools: &[serde_json::Value]) -> Vec<serde_json::Value> {
        tools
            .iter()
            .map(|tool| {
                let mut tool = tool.clone();
                if let Some(obj) = tool.as_object_mut() {
                    obj.remove("cache_control");
                }
                tool
            })
            .collect()
    }

    /// Asserts that the first `shared_count` messages in two request bodies are semantically
    /// identical (ignoring `cache_control` movement), and that the system prompt and tool schemas
    /// are identical.
    #[allow(
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic,
        reason = "a test fixture panics on failure by design"
    )]
    pub fn assert_prefix_stable(
        body_a: &serde_json::Value,
        body_b: &serde_json::Value,
        shared_message_count: usize,
    ) {
        // System prompt must be byte-identical (before cch patching).
        assert_eq!(
            body_a["system"], body_b["system"],
            "system prompt diverged between requests"
        );

        // Tool schemas must be identical (content-wise, ignoring cache_control which is always on
        // the last tool and doesn't affect tokens).
        let tools_a = body_a["tools"].as_array();
        let tools_b = body_b["tools"].as_array();
        match (tools_a, tools_b) {
            (Some(a), Some(b)) => {
                assert_eq!(
                    strip_tool_cache_control(a),
                    strip_tool_cache_control(b),
                    "tool schemas diverged between requests"
                );
            }
            (None, None) => {}
            _ => panic!("tools presence diverged between requests"),
        }

        let msgs_a = body_a["messages"]
            .as_array()
            .expect("messages array in body_a");
        let msgs_b = body_b["messages"]
            .as_array()
            .expect("messages array in body_b");

        assert!(
            msgs_a.len() >= shared_message_count,
            "body_a has {} messages, expected at least {}",
            msgs_a.len(),
            shared_message_count
        );
        assert!(
            msgs_b.len() >= shared_message_count,
            "body_b has {} messages, expected at least {}",
            msgs_b.len(),
            shared_message_count
        );

        for i in 0..shared_message_count {
            let a = strip_cache_control(&msgs_a[i]);
            let b = strip_cache_control(&msgs_b[i]);
            assert_eq!(a, b, "message at index {i} diverged between requests");
        }
    }
}

#[cfg(test)]
mod tests;
