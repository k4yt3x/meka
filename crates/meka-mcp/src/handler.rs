//! Client-side MCP handler: dispatches server-initiated `elicitation/create` requests to the rest
//! of the agent, forwards `tools/list_changed` notifications through the manager, and adapts the
//! remote tool list into the `meka_tools` trait so the provider loop can call them like any other
//! tool.
//!
//! Meka does not implement the MCP sampling / roots / logging handlers: those features are
//! deprecated by SEP-2577 and slated for removal from the protocol, so the rmcp defaults apply
//! (sampling → `method_not_found`, roots → empty, logging → ignored).

use std::sync::Arc;

use meka_base::{
    error::{MekaError, Result},
    permission::Permission,
    ports::{Asks, ElicitationResponse, Events},
};
use rmcp::{
    ClientLifecycleMode, ErrorData as McpError, RoleClient,
    handler::client::ClientHandler,
    model::{
        CallToolRequest, CallToolRequestParams, CancelledNotificationParam, ClientRequest,
        ConstString, CustomNotification, DEFAULT_MRTR_MAX_ROUNDS, ElicitRequestParams,
        ElicitResult, ElicitationAction, ElicitationResponseNotificationMethod, InputRequest,
        InputRequests, InputRequiredResult, InputResponses, ProgressNotificationParam,
        ProtocolVersion, RequestMetaObject, ServerResult,
    },
    service::{NotificationContext, PeerRequestOptions, RequestContext, ServiceError},
};

use super::{
    CloseReason, LiveConnection, MAX_MCP_IMAGE_BYTES, McpClientContext, ServerEntry, ServerState,
    progress::ConnectionId,
};

/// A trait rather than an inherent method because `ElicitationResponse` is `meka_base`'s and the
/// result is rmcp's, which the base crate does not depend on.
trait IntoElicitResult {
    /// The answer in the shape the server's `elicitation/create` request is completed with.
    fn into_result(self) -> ElicitResult;
}

impl IntoElicitResult for ElicitationResponse {
    fn into_result(self) -> ElicitResult {
        match self {
            ElicitationResponse::Accept {
                content: Some(content),
            } => ElicitResult::new(ElicitationAction::Accept).with_content(content),
            ElicitationResponse::Accept { content: None } => {
                ElicitResult::new(ElicitationAction::Accept)
            }
            ElicitationResponse::Decline => ElicitResult::new(ElicitationAction::Decline),
            ElicitationResponse::Cancel => ElicitResult::new(ElicitationAction::Cancel),
        }
    }
}

/// The protocol version the probe asks for first: the one with `server/discover`, per-request
/// `_meta` and `subscriptions/listen`.
pub(super) const MODERN_PROTOCOL_VERSION: ProtocolVersion = ProtocolVersion::V_2026_07_28;

/// The version `initialize` names when the probe finds a server from before the handshake went:
/// the newest one that still has an `initialize`.
pub(super) const LEGACY_PROTOCOL_VERSION: ProtocolVersion = ProtocolVersion::V_2025_11_25;

/// How an HTTP connect opens: probe with `server/discover` and fall back to `initialize` on the
/// same connection, the dual-era client the spec's compatibility matrix describes. A server of
/// either era is served, and the version a connection speaks is the server's answer rather than
/// Meka's assumption. An HTTP server answers an unknown method one way or another, so the
/// fallback can ride the probe's connection; a stdio server may not, see [`stdio_probe`].
pub(super) fn http_lifecycle() -> ClientLifecycleMode {
    ClientLifecycleMode::Auto {
        preferred_versions: vec![MODERN_PROTOCOL_VERSION],
        legacy_version: Some(LEGACY_PROTOCOL_VERSION),
    }
}

/// How a stdio connect probes: `server/discover` alone, on a child of its own, which the connector
/// keeps when the child answers as a modern server and discards otherwise. The legacy handshake
/// gets a fresh child, because a server from before the probe existed may swallow a method it does
/// not know and answer nothing afterwards, `initialize` included.
pub(super) fn stdio_probe() -> ClientLifecycleMode {
    ClientLifecycleMode::Discover {
        preferred_versions: vec![MODERN_PROTOCOL_VERSION],
    }
}

/// Client-side MCP handler. Dispatches server-initiated `elicitation/create` requests and
/// notifications (`tools/list_changed`, progress, etc.) to the rest of the agent via the shared
/// [`McpClientContext`]. Sampling / roots / logging are intentionally not handled (SEP-2577).
#[derive(Clone)]
pub struct MekaClientHandler {
    server_name: Arc<str>,
    context: Arc<McpClientContext>,
    /// Which connection this handler serves, the key its calls are registered under in the
    /// progress registry: what a notification or a request the server sends on it is matched
    /// against, since rmcp's tokens repeat from one connection to the next.
    connection: ConnectionId,
    /// The process id of the stdio child the connection runs over, `None` over HTTP. Held here,
    /// where every door that closes a connection reads it from the connection itself, because the
    /// transport that owns the child is out of reach inside rmcp's task.
    child_process_id: Option<u32>,
}

impl MekaClientHandler {
    pub(crate) fn new(server_name: String, context: Arc<McpClientContext>) -> Self {
        let connection = context.progress.open_connection();
        Self {
            server_name: Arc::from(server_name),
            context,
            connection,
            child_process_id: None,
        }
    }

    /// This handler for a connection over the stdio child `process_id`. Each child gets its own,
    /// with a connection of its own, so a probe's child and the legacy handshake's are never
    /// confused.
    pub(crate) fn with_child_process_id(mut self, process_id: Option<u32>) -> Self {
        self.connection = self.context.progress.open_connection();
        self.child_process_id = process_id;
        self
    }

    /// Which connection this handler serves; see [`ProgressRegistry::register`].
    ///
    /// [`ProgressRegistry::register`]: crate::progress::ProgressRegistry::register
    pub(crate) fn connection(&self) -> ConnectionId {
        self.connection
    }

    /// The process id of the stdio child the connection runs over, `None` over HTTP.
    pub(crate) fn child_process_id(&self) -> Option<u32> {
        self.child_process_id
    }
}

impl ClientHandler for MekaClientHandler {
    /// What this client says about itself: on `initialize` to a legacy server, and in every
    /// request's `_meta` to a modern one. Left to rmcp's default, it names the SDK as the client,
    /// floats the protocol version with the SDK's release, and declares no capabilities at all, so
    /// a server that checks before it elicits never does. The version here is the one a bare
    /// `initialize` names; [`http_lifecycle`] and [`stdio_probe`] decide which era a connection
    /// ends in.
    fn get_info(&self) -> rmcp::model::ClientConfig {
        use rmcp::model::{
            ClientCapabilities, ElicitationCapability, FormElicitationCapability, Implementation,
            UrlElicitationCapability,
        };
        let mut capabilities = ClientCapabilities::default();
        capabilities.elicitation = Some(
            ElicitationCapability::new()
                .with_form(FormElicitationCapability::new())
                .with_url(UrlElicitationCapability::new()),
        );
        rmcp::model::ClientConfig::new(
            capabilities,
            Implementation::new("meka", env!("CARGO_PKG_VERSION")).with_title("Meka"),
        )
        .with_protocol_version(LEGACY_PROTOCOL_VERSION)
    }

    fn on_tool_list_changed(
        &self,
        _context: NotificationContext<RoleClient>,
    ) -> impl Future<Output = ()> + Send + '_ {
        let server = Arc::clone(&self.server_name);
        let context = Arc::clone(&self.context);
        async move { refresh_tools_after_list_changed(&server, &context).await }
    }

    fn on_resource_list_changed(
        &self,
        _context: NotificationContext<RoleClient>,
    ) -> impl Future<Output = ()> + Send + '_ {
        let server = Arc::clone(&self.server_name);
        async move {
            tracing::debug!("MCP server '{server}' sent resources/list_changed");
        }
    }

    fn on_prompt_list_changed(
        &self,
        _context: NotificationContext<RoleClient>,
    ) -> impl Future<Output = ()> + Send + '_ {
        let server = Arc::clone(&self.server_name);
        async move {
            tracing::debug!("MCP server '{server}' sent prompts/list_changed");
        }
    }

    fn on_resource_updated(
        &self,
        params: rmcp::model::ResourceUpdatedNotificationParam,
        _context: NotificationContext<RoleClient>,
    ) -> impl Future<Output = ()> + Send + '_ {
        let server = Arc::clone(&self.server_name);
        let context = Arc::clone(&self.context);
        async move { record_resource_update(&server, &context, &params.uri) }
    }

    #[allow(
        clippy::manual_async_fn,
        reason = "every handler in this impl spells the `impl Future` signature out; one `async fn` among them would read as a different kind of method"
    )]
    fn on_progress(
        &self,
        params: ProgressNotificationParam,
        _context: NotificationContext<RoleClient>,
    ) -> impl Future<Output = ()> + Send + '_ {
        let server = Arc::clone(&self.server_name);
        let context = Arc::clone(&self.context);
        let connection = self.connection;
        async move {
            context
                .progress
                .dispatch(connection, server.as_ref(), params)
                .await;
        }
    }

    /// Notification that a server-side URL elicitation the user was sent to complete has finished.
    /// rmcp 3.1 has no typed hook for this, so it arrives as an unrecognized method: the wire
    /// notification exists, but the SDK routes it nowhere specific. Meka's
    /// [`Self::create_elicitation`] already returned its response synchronously, so nothing needs
    /// to drive here; log it for observability.
    fn on_custom_notification(
        &self,
        notification: CustomNotification,
        _context: NotificationContext<RoleClient>,
    ) -> impl Future<Output = ()> + Send + '_ {
        let server = Arc::clone(&self.server_name);
        async move {
            if notification.method != ElicitationResponseNotificationMethod::VALUE {
                return;
            }
            let elicitation_id = notification
                .params
                .as_ref()
                .and_then(|params| params.get("elicitationId"))
                .and_then(|id| id.as_str())
                .unwrap_or("<unknown>");
            tracing::debug!("MCP server '{server}' completed URL elicitation '{elicitation_id}'");
        }
    }

    fn create_elicitation(
        &self,
        request: ElicitRequestParams,
        request_context: RequestContext<RoleClient>,
    ) -> impl Future<Output = std::result::Result<ElicitResult, McpError>> + Send + '_ {
        let server = Arc::clone(&self.server_name);
        let context = Arc::clone(&self.context);
        let connection = self.connection;
        async move {
            // The caller is the in-flight call's on the connection the request came on, found
            // through the progress registry. With no call in flight on it (the server elicited
            // outside a tool call, or the progress guard already dropped) there is no human to
            // ask, and with calls from two sessions in flight on it there is no telling which
            // human, so declining is the answer in both cases rather than a guess that lands the
            // prompt in the wrong session.
            let (caller, deadline) = match context.progress.elicitation_route(connection) {
                crate::progress::ElicitationRoute::To { caller, deadline } => (caller, deadline),
                crate::progress::ElicitationRoute::Nobody => {
                    tracing::warn!(
                        "MCP server '{server}' requested elicitation with no tool call in flight; \
                         declining"
                    );
                    return Ok(ElicitationResponse::Decline.into_result());
                }
                crate::progress::ElicitationRoute::Ambiguous => {
                    tracing::warn!(
                        "MCP server '{server}' requested elicitation while calls from more than \
                         one session are in flight on its connection; declining"
                    );
                    return Ok(ElicitationResponse::Decline.into_result());
                }
            };
            // Bounded by the calls it was routed by, and withdrawn when the server cancels its
            // request (`notifications/cancelled`), as it does once the call that asked is cut: a
            // prompt left standing would take an answer nothing reads.
            tokio::select! {
                result = elicit(server.as_ref(), &caller, request, Some(deadline)) => {
                    Ok(result)
                }
                () = request_context.ct.cancelled() => {
                    tracing::info!("MCP server '{server}' canceled its elicitation");
                    Ok(ElicitationResponse::Cancel.into_result())
                }
            }
        }
    }
}

/// Re-list a server's tools after it said they changed, whichever way it said so: a legacy
/// server's unsolicited notification reaches [`ClientHandler::on_tool_list_changed`], a modern
/// one's arrives on the listen stream `subscriptions.rs` drains, and both end here.
pub(super) async fn refresh_tools_after_list_changed(
    server_name: &str,
    context: &McpClientContext,
) {
    tracing::debug!("MCP server '{server_name}' sent tools/list_changed");
    let Some(manager) = context.manager().and_then(|weak| weak.upgrade()) else {
        tracing::debug!("tool list refresh skipped: manager not yet wired for '{server_name}'");
        return;
    };

    let Some(entry) = manager.server_entry(server_name) else {
        tracing::debug!("tool list refresh skipped: '{server_name}' is not configured");
        return;
    };
    // The same door the initial registration goes through, so a refresh cannot classify a tool
    // differently from the listing it replaces, and every attached registry sees the new set.
    match manager.refresh_server_tools(&entry).await {
        Ok(_) => {
            tracing::info!("MCP server '{server_name}' tool registry refreshed");
        }
        Err(error) => {
            tracing::warn!("failed to refresh tools for MCP server '{server_name}': {error}");
        }
    }
}

/// Record that `uri` on `server_name` changed, for `mcp_resource_updates_list`; the counterpart
/// of [`refresh_tools_after_list_changed`] for `resources/updated`, reached from both eras too.
pub(super) fn record_resource_update(server_name: &str, context: &McpClientContext, uri: &str) {
    let uri = context.resource_updates.record(server_name, uri);
    tracing::info!("MCP server '{server_name}' reported resource updated: {uri}");
}

/// A URL a server names for a browser, as the one string every surface shows, relays and opens,
/// or `None` for one that is not an `http` or `https` URL: a URL elicitation's and an OAuth
/// authorization endpoint's.
///
/// `http` and `https` alone, because the system's opener takes any string: a `file:` URL, a UNC
/// path or an application's own scheme would run a local handler on a consent that says
/// "browser". The parsed form rather than the server's own string, because its serialization is
/// ASCII: nothing in it is a character a display drops and an opener keeps, so what a person
/// reads is what is opened.
pub(super) fn browser_url(raw: &str) -> Option<String> {
    let parsed = url::Url::parse(raw).ok()?;
    matches!(parsed.scheme(), "http" | "https").then(|| parsed.into())
}

/// Put a server's elicitation to `caller` and answer with what the user said, or a decline when the
/// user did not answer in time.
///
/// One body for both eras: a legacy server sends `elicitation/create` as a request of its own,
/// which [`ClientHandler::create_elicitation`] routes here, and a modern one embeds it in an
/// `input_required` result, which [`fulfill_input_requests`] routes here.
pub(super) async fn elicit(
    server: &str,
    caller: &Caller,
    request: ElicitRequestParams,
    call_deadline: Option<tokio::time::Instant>,
) -> ElicitResult {
    use meka_base::ports::{ElicitationKind, ElicitationPrompt};

    let (kind, message) = match &request {
        ElicitRequestParams::FormElicitationParams {
            message,
            requested_schema,
            ..
        } => {
            let schema = serde_json::to_value(requested_schema)
                .unwrap_or(serde_json::json!({"type": "object", "properties": {}}));
            (ElicitationKind::Form { schema }, message.clone())
        }
        ElicitRequestParams::UrlElicitationParams { message, url, .. } => {
            let Some(url) = browser_url(url) else {
                caller
                    .events
                    .emit(meka_base::ports::EngineEvent::Notice(
                        meka_base::ports::Notice::elicitation_declined(
                            server,
                            "its URL is not an http or https URL",
                        ),
                    ))
                    .await;
                return ElicitationResponse::Decline.into_result();
            };
            (ElicitationKind::Url { url }, message.clone())
        }
        // Forward-compat: an elicitation kind this build doesn't recognize falls back to a
        // generic form prompt rather than failing the request.
        _ => (
            ElicitationKind::Form {
                schema: serde_json::json!({"type": "object", "properties": {}}),
            },
            "unsupported elicitation request".to_string(),
        ),
    };

    // Bounded so an unanswered prompt cannot stall an MCP tool call forever, by its asker's own
    // patience: a minute, or an approval's half hour where the host knows its client comes back. An
    // elicitation is an MCP *request*, so a `Decline` is how the server learns the user did not
    // answer; `notifications/cancelled` is for requests Meka started. The asker is handed the same
    // instant, so one that waits it out itself reports the expiry rather than a cut. Never past the
    // call that asked: the call is cut at its own bound and the prompt canceled with it, so a
    // longer wait would be advertised and not kept.
    let opens_a_url = matches!(kind, ElicitationKind::Url { .. });
    let asked_at = tokio::time::Instant::now();
    let patience = asked_at + caller.asks.elicitation_timeout();
    let deadline = call_deadline.map_or(patience, |call| call.min(patience));
    let prompt = ElicitationPrompt {
        server_name: server.to_string(),
        kind,
        message,
        deadline,
        subagent_id: None,
    };
    let response = match tokio::time::timeout_at(deadline, caller.asks.elicit(prompt)).await {
        Ok(response) => response,
        Err(_) => {
            tracing::warn!(
                "MCP server '{server}' elicitation timed out after {seconds}s; declining",
                seconds = deadline.saturating_duration_since(asked_at).as_secs()
            );
            ElicitationResponse::Decline
        }
    };
    // A URL prompt's acceptance carries no content (MCP elicitation, URL mode): what the person
    // gives goes to the server's page, never through its client, whatever an asker sent back.
    let response = match response {
        ElicitationResponse::Accept { .. } if opens_a_url => {
            ElicitationResponse::Accept { content: None }
        }
        response => response,
    };

    response.into_result()
}

/// Answer the input requests an `input_required` result carried, for the retry that follows.
///
/// Only an elicitation can be answered, and only when the call has a caller to put it to. Meka
/// declares no sampling or roots capability, and a server may not ask for what the client did not
/// declare, so one that does has left the protocol and the call fails naming what it asked rather
/// than retrying with a hole the server would ask to fill again.
pub(super) async fn fulfill_input_requests(
    server: &str,
    caller: Option<&Caller>,
    requests: InputRequests,
    call_deadline: Option<tokio::time::Instant>,
) -> std::result::Result<InputResponses, ServiceError> {
    let mut responses = InputResponses::new();
    for (key, request) in requests {
        let asked = match request {
            InputRequest::Elicitation(request) => match caller {
                Some(caller) => elicit(server, caller, request.params, call_deadline).await,
                None => {
                    tracing::warn!(
                        "MCP server '{server}' requested elicitation on a call with no prompt to \
                         show it in; declining"
                    );
                    ElicitationResponse::Decline.into_result()
                }
            },
            InputRequest::CreateMessage(_) => return Err(undeclared_input(server, "sampling")),
            InputRequest::ListRoots(_) => return Err(undeclared_input(server, "roots")),
            _ => return Err(undeclared_input(server, "an input of an unknown kind")),
        };
        let answer = serde_json::to_value(asked).map_err(|error| {
            ServiceError::McpError(McpError::internal_error(
                format!("failed to serialize the elicitation's answer: {error}"),
                None,
            ))
        })?;
        responses.insert(key, answer);
    }
    Ok(responses)
}

fn undeclared_input(server: &str, what: &str) -> ServiceError {
    ServiceError::McpError(McpError::invalid_request(
        format!("MCP server '{server}' asked for {what}, which this client does not declare"),
        None,
    ))
}

/// A round that carried no request is the server waiting on something out of band, a URL the
/// user is still at; retrying at once would spend the round cap in a millisecond.
const STATE_ONLY_ROUND_PAUSE: std::time::Duration = std::time::Duration::from_millis(250);

/// The rounds one request goes through on a modern server: each `input_required` answer is
/// fulfilled through the caller and the request sent again with the answers and the server's
/// opaque `requestState`, until a result arrives or [`DEFAULT_MRTR_MAX_ROUNDS`] requests have
/// gone. A legacy server, which never answers `input_required`, costs one round.
///
/// The caller owns the request and the sending: it takes [`Self::carry`] into the request before
/// each send and hands an `input_required` answer to [`Self::absorb`] after it.
pub(super) struct Rounds<'a> {
    server: &'a str,
    caller: Option<&'a Caller>,
    /// The call's own bound, which an elicitation it raises cannot outlive.
    deadline: tokio::time::Instant,
    input_responses: Option<InputResponses>,
    request_state: Option<String>,
    sent: usize,
}

impl<'a> Rounds<'a> {
    pub(super) fn new(
        server: &'a str,
        caller: Option<&'a Caller>,
        deadline: tokio::time::Instant,
    ) -> Self {
        Self {
            server,
            caller,
            deadline,
            input_responses: None,
            request_state: None,
            sent: 0,
        }
    }

    /// What the next send carries: the answers to the last round's requests, and the server's
    /// state exactly as it gave it.
    pub(super) fn carry(&mut self) -> (Option<InputResponses>, Option<String>) {
        self.sent += 1;
        (self.input_responses.take(), self.request_state.take())
    }

    /// Take in an `input_required` answer so the next [`Self::carry`] has what the retry needs.
    /// An error when the server asked for what Meka cannot give, sent an answer a retry could
    /// carry nothing of, or has asked on every round the cap allows.
    pub(super) async fn absorb(
        &mut self,
        result: InputRequiredResult,
    ) -> std::result::Result<(), ServiceError> {
        if self.sent >= DEFAULT_MRTR_MAX_ROUNDS {
            return Err(ServiceError::InputRequiredRoundsExceeded {
                max_rounds: DEFAULT_MRTR_MAX_ROUNDS,
            });
        }
        // rmcp refuses to parse a result carrying neither, so one with no requests has state.
        let requests = result.input_requests.unwrap_or_default();
        if requests.is_empty() {
            tokio::time::sleep(STATE_ONLY_ROUND_PAUSE).await;
        } else {
            self.input_responses = Some(
                fulfill_input_requests(self.server, self.caller, requests, Some(self.deadline))
                    .await?,
            );
        }
        self.request_state = result.request_state;
        Ok(())
    }
}

/// One tool a server advertised, as the client knows it: what to send, what to call it, and the
/// permission its listing resolved to. `meka_tools::mcp_adapter` is what makes one callable by
/// the model.
pub struct McpTool {
    pub namespaced_name: String,
    /// Raw, server-advertised tool name (not the `mcp__<server>__<tool>` namespaced form). Used to
    /// look the tool up in per-server config fields like `eager_load_tools`.
    pub(crate) remote_tool_name: String,
    pub description: String,
    pub parameters: serde_json::Value,
    pub permission: Permission,
    pub(crate) entry: Arc<ServerEntry>,
    /// `tool.annotations` and `tool.meta` captured from the remote server. Surfaced to the
    /// provider as hints (read-only / destructive) and round-tripped back in `_meta` so the
    /// MCP server can correlate client-side context.
    pub annotations: Option<serde_json::Value>,
    pub meta: Option<serde_json::Value>,
    pub title: Option<String>,
}

/// What one remote call carries besides its arguments: the ids the server may correlate on, where
/// its progress goes, and what stops it.
pub struct CallContext {
    pub session_id: Option<uuid::Uuid>,
    pub tool_call_id: Option<String>,
    /// The call's id while a live view is open on it, which its progress is drawn under; see
    /// `meka_tools::ToolContext::live_call_id`.
    pub live_call_id: Option<String>,
    /// Where the call's progress and the notices about its elicitations are told.
    pub events: Arc<dyn Events>,
    /// Who the call's elicitations are put to.
    pub asks: Arc<dyn Asks>,
    pub cancellation: tokio_util::sync::CancellationToken,
}

/// The session a call came from, as the MCP client reaches it: where its progress and the notices
/// about its elicitations are told, and who answers its elicitations.
#[derive(Clone)]
pub(crate) struct Caller {
    pub(crate) events: Arc<dyn Events>,
    pub(crate) asks: Arc<dyn Asks>,
}

impl Caller {
    /// The session `context`'s call came from.
    pub(crate) fn of(context: &CallContext) -> Self {
        Self {
            events: Arc::clone(&context.events),
            asks: Arc::clone(&context.asks),
        }
    }
}

impl McpTool {
    /// The remote name; see [`Self::remote_tool_name`].
    pub fn raw_name(&self) -> &str {
        &self.remote_tool_name
    }

    /// The server config that produced this adapter. Used to read per-server policy (eager-load,
    /// permission overrides, …) without rediscovering the manager.
    pub(crate) fn server_config(&self) -> Arc<meka_base::config::McpServerConfig> {
        self.entry.config()
    }

    pub fn server_name(&self) -> &str {
        self.entry.server_name()
    }

    /// The tool a call through this one goes to: the tool of its name its server lists now, and
    /// this one while the server has listed nothing or its restart is under way. A registry takes a
    /// listing at a round's top, and a sub-agent's follows none, so a call can come through a tool
    /// listed before its server's tools were listed again, under a policy put in place since or a
    /// list the server changed, or before the manager restarted the server under a new entry, where
    /// a call through this one would meet the entry taken out and be told to make the call again.
    ///
    /// Followed only where the tool the manager holds is the same tool of the server, by the name
    /// the server gives it, and needs no more than this one, whose level admitted the call: one
    /// that needs more is refused rather than run under the old level, one of another raw name is
    /// no tool the call was made for, and a listing with no tool of the name leaves none to call.
    pub async fn callee(self: &Arc<Self>) -> Result<Arc<McpTool>> {
        let Some((current, restarted)) = self.listed_now().await? else {
            return Ok(Arc::clone(self));
        };
        let name = &self.namespaced_name;
        let since = if restarted { "was restarted, and " } else { "" };
        let reason = if current.remote_tool_name != self.remote_tool_name {
            format!("{since}no longer offers '{name}'")
        } else if !current.permission.is_within(self.permission) {
            format!("{since}'{name}' now requires `{}`", current.permission)
        } else {
            return Ok(current);
        };
        Err(current.entry.unavailable(Some(reason)))
    }

    /// The tool of this one's name the manager holds now, and whether the manager has restarted
    /// the server since this one was listed. `None` while the server has listed nothing, and while
    /// a restart is still under way, the new entry not yet in place, connecting or listing, when
    /// the call meets the restart's own words, true then. Refused once the server has settled
    /// without a tool of the name, in the words of its state (disabled, failed) or that it no
    /// longer offers the tool, and once no entry is in place since the server was removed: a call
    /// made again through this tool would meet the entry taken out, and could never be made.
    async fn listed_now(&self) -> Result<Option<(Arc<McpTool>, bool)>> {
        let Some(manager) = self
            .entry
            .client_context
            .manager()
            .and_then(|manager| manager.upgrade())
        else {
            return Ok(None);
        };
        let (server_name, name) = (self.entry.server_name(), &self.namespaced_name);
        if manager.holds(&self.entry) {
            return match manager.listed_tool(server_name, name).await {
                None => Ok(None),
                Some(Some(tool)) => Ok(Some((tool, false))),
                Some(None) => Err(self
                    .entry
                    .unavailable(Some(format!("no longer offers '{name}'")))),
            };
        }
        let Some(current) = manager.entry(server_name) else {
            if manager.was_removed(server_name) {
                return Err(self.entry.closed_refusal(CloseReason::Removed));
            }
            return Ok(None);
        };
        // Read once: a listing that landed between two reads would be told as one without the tool.
        let listed = manager.listed_tool(server_name, name).await;
        if let Some(tool) = listed
            .as_ref()
            .and_then(Option::as_ref)
            .filter(|tool| Arc::ptr_eq(&tool.entry, &current))
        {
            return Ok(Some((Arc::clone(tool), true)));
        }
        // Still connecting, or connected and not yet listed, it may yet list the tool, and the
        // restart's words are true: the call made again once it has listed goes to it.
        let reason = match current.state().await {
            ServerState::Pending => return Ok(None),
            ServerState::Connected { .. } if listed.is_none() => return Ok(None),
            ServerState::Connected { .. } => {
                Some(format!("was restarted, and no longer offers '{name}'"))
            }
            settled => settled.unavailable_reason(),
        };
        Err(current.unavailable(reason))
    }

    /// One attempt at the call on the connection as it stands: every round the server asks for,
    /// under one deadline. A transport that was closed before the call's first request went out
    /// is the caller's to reopen and call again on; one that closes once a request has gone is
    /// [`Attempt::Unanswered`], since the server may have run the call.
    async fn call_tool_once(
        &self,
        connection: LiveConnection,
        mut params: CallToolRequestParams,
        context: &CallContext,
    ) -> std::result::Result<Attempt<rmcp::model::CallToolResult>, ServiceError> {
        let mut meta = RequestMetaObject::new();
        if let Some(id) = &context.tool_call_id {
            meta.0
                .insert("meka/toolUseId".to_string(), serde_json::json!(id));
        }
        // Lets a server scope per-session state (a cache, a workspace, a connection pool, an audit
        // trail) to the conversation the call came from. `_meta` is the spec's extension point and
        // already carries `meka/toolUseId`, so this adds no new wire contract.
        if let Some(session_id) = context.session_id {
            meta.0.insert(
                "meka/sessionId".to_string(),
                serde_json::json!(session_id.to_string()),
            );
        }
        params.meta = Some(meta);

        // One deadline for every round: a server that asks and asks again is still one tool call
        // to the turn, and the model's wait is what the timeout bounds.
        let deadline = tokio::time::Instant::now() + self.entry.tool_call_timeout;
        let caller = Caller::of(context);
        let mut rounds = Rounds::new(self.entry.server_name(), Some(&caller), deadline);
        loop {
            (params.input_responses, params.request_state) = rounds.carry();
            let request = ClientRequest::CallToolRequest(CallToolRequest::new(params.clone()));
            let answer = match self
                .send_bounded(&connection, request, context, deadline)
                .await
            {
                Ok(Attempt::Answered(answer)) => answer,
                Ok(Attempt::Stopped(stopped)) => return Ok(Attempt::Stopped(stopped)),
                Ok(Attempt::Unanswered) => return Ok(Attempt::Unanswered),
                // Never sent, but an earlier round of this call was, and answered by asking for
                // input: the server has seen the call, so it is not started over.
                Err(ServiceError::TransportClosed) if rounds.sent > 1 => {
                    return Ok(Attempt::Unanswered);
                }
                Err(error) => return Err(error),
            };
            match answer {
                ServerResult::CallToolResult(result) => return Ok(Attempt::Answered(result)),
                // The wait for the user's answer is the call's too: an interrupt or the deadline
                // ends it, and the asker's end dropping is what withdraws the question from the
                // screen.
                ServerResult::InputRequiredResult(result) => tokio::select! {
                    biased;
                    _ = context.cancellation.cancelled() => {
                        return Ok(Attempt::Stopped(Stopped::Interrupted));
                    }
                    _ = tokio::time::sleep_until(deadline) => {
                        return Ok(Attempt::Stopped(Stopped::TimedOut));
                    }
                    absorbed = rounds.absorb(result) => absorbed?,
                },
                _ => return Err(ServiceError::UnexpectedResponse),
            }
        }
    }

    /// Send one request and wait for its answer under the call's cancellation and `deadline`;
    /// whichever of the two fires first tells the server to stop before this returns.
    ///
    /// A closed transport is two different facts here, which rmcp reports as one error. From the
    /// send it is the error: the request never left, and may be sent on another connection. From
    /// the wait it is [`Attempt::Unanswered`]: the request went out and its answer did not come
    /// back, whether the server exited under it or a proxy cut the response stream of a
    /// connection that still stands.
    async fn send_bounded(
        &self,
        connection: &LiveConnection,
        request: ClientRequest,
        context: &CallContext,
        deadline: tokio::time::Instant,
    ) -> std::result::Result<Attempt<ServerResult>, ServiceError> {
        let peer = &connection.peer;
        let handle = peer
            .send_cancellable_request(request, PeerRequestOptions::no_options())
            .await?;
        let request_id = handle.id.clone();
        // The call's entry in the progress registry, under the connection it was sent on and the
        // token rmcp minted for the request: rmcp stamps its own `progressToken` over anything
        // `_meta` carried, so that token is the one the server echoes and the only one a
        // notification can be found by, and it exists only once the request is sent. The caller
        // is the calling session, kept on the entry because the rmcp notification handler runs on
        // a separately-spawned task (see `rmcp::service::spawn_service_task`) and cannot read the
        // caller's task-local.
        let _progress_guard = self.entry.client_context.progress.register(
            &handle.progress_token,
            connection.connection,
            self.remote_tool_name.clone(),
            context.live_call_id.clone(),
            Some(Caller::of(context)),
            deadline,
        );

        // Cap how long we wait on the best-effort cancellation notification so a hung transport
        // can't block Ctrl-C handling or shutdown.
        const CANCEL_NOTIFY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);
        let notify_cancel = |reason: &'static str| {
            let peer = peer.clone();
            let request_id = request_id.clone();
            let server_name = self.entry.server_name().to_string();
            async move {
                let send = peer.notify_cancelled(CancelledNotificationParam::new(
                    Some(request_id),
                    Some(reason.to_string()),
                ));
                match tokio::time::timeout(CANCEL_NOTIFY_TIMEOUT, send).await {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        tracing::debug!(
                            "failed to send cancellation notification to '{server_name}': {error}"
                        );
                    }
                    Err(_) => {
                        tracing::debug!(
                            "cancellation notification to '{server_name}' timed out after {seconds}s",
                            seconds = CANCEL_NOTIFY_TIMEOUT.as_secs()
                        );
                    }
                }
            }
        };

        tokio::select! {
            response = handle.await_response() => match response {
                Err(ServiceError::TransportClosed) => Ok(Attempt::Unanswered),
                answered => answered.map(Attempt::Answered),
            },
            _ = context.cancellation.cancelled() => {
                notify_cancel("user interrupt").await;
                Ok(Attempt::Stopped(Stopped::Interrupted))
            }
            _ = tokio::time::sleep_until(deadline) => {
                notify_cancel("timeout").await;
                Ok(Attempt::Stopped(Stopped::TimedOut))
            }
        }
    }
}

impl McpTool {
    /// Make the call, on a fresh connection when the one it found had closed before the call
    /// could be sent. A call that was sent is never sent again: a server may have run it, a
    /// disconnection cancels nothing, and nothing in the protocol licenses a second send. One
    /// whose answer was lost mends the connection for the next call and fails saying so.
    ///
    /// Cancellation and timeout both notify the server before returning, so it can stop work it
    /// would otherwise finish for nobody. An interrupt is [`MekaError::Interrupted`]; every other
    /// failure is [`MekaError::McpToolExecution`] naming the server and tool.
    pub async fn call(
        &self,
        arguments: Option<serde_json::Map<String, serde_json::Value>>,
        context: &CallContext,
    ) -> Result<rmcp::model::CallToolResult> {
        let params = {
            let mut p = CallToolRequestParams::new(self.remote_tool_name.clone());
            p.arguments = arguments;
            p
        };

        // Refused in the state's own words when the server is not connected: a server still
        // connecting, disabled or refused is not a closed transport, and the reconnect the retry
        // below makes for one is a no-op for these that would then report "transport closed" for
        // a server somebody shut down.
        self.entry.require_connected().await?;

        let failed = |message: String| MekaError::McpToolExecution {
            server_name: self.entry.server_name().to_string(),
            tool_name: self.remote_tool_name.clone(),
            message,
        };
        let result = match self
            .entry
            .on_a_connection(&context.cancellation, |connection| {
                self.call_tool_once(connection, params.clone(), context)
            })
            .await?
        {
            Ok(Attempt::Answered(result)) => result,
            Ok(Attempt::Stopped(Stopped::Interrupted)) => return Err(MekaError::Interrupted),
            Ok(Attempt::Stopped(Stopped::TimedOut)) => {
                return Err(failed(format!(
                    "timed out after {}s",
                    self.entry.tool_call_timeout.as_secs()
                )));
            }
            Ok(Attempt::Unanswered) => {
                // Reopened here rather than left to the next call, as for every call that meets a
                // closed transport; a no-op for a connection that still stands. What the
                // reopening comes to is the entry's own state to say, to the next call.
                match self.entry.reconnect(&context.cancellation).await {
                    Ok(()) => {}
                    Err(MekaError::Interrupted) => return Err(MekaError::Interrupted),
                    Err(error) => tracing::debug!(
                        "MCP server '{server_name}' was not reconnected after it left a call \
                         unanswered: {error}",
                        server_name = self.entry.server_name()
                    ),
                }
                return Err(failed(
                    "the connection closed before the server answered; the call may have run"
                        .to_string(),
                ));
            }
            Err(error) => {
                if crate::rejected_as_unauthorized(&error) {
                    let server_name = self.entry.server_name();
                    if self.entry.config().headers_helper.is_some() {
                        tracing::warn!(
                            "MCP server '{server_name}' rejected the call as unauthorized with the \
                             headers `headers_helper` printed"
                        );
                    } else {
                        tracing::warn!(
                            "MCP server '{server_name}' rejected the call as unauthorized; run \
                             `meka mcp login {server_name}` to re-authenticate"
                        );
                    }
                }
                return Err(failed(meka_base::text::redact_urls(&error.to_string())));
            }
        };

        Ok(result)
    }
}

/// How a call's wait on its server ended short of an answer: Meka's own stop, the user's
/// interrupt or the call's deadline, rather than anything the server or the transport said.
enum Stopped {
    Interrupted,
    TimedOut,
}

/// What one attempt at a request came to: the server's answer, Meka's own stop, or a request
/// that went out and was never answered. A failure the server or the transport reported is the
/// attempt's error, which a reconnect may answer.
enum Attempt<T> {
    Answered(T),
    Stopped(Stopped),
    /// The request was sent and the connection closed before its answer arrived, so whether the
    /// server acted on it is unknown.
    Unanswered,
}

/// The most text one tool result keeps: every byte the conversion writes, a text block's, an
/// embedded resource's, a placeholder's and the structured content's alike. The one unbounded
/// thing a server controls in a tool result: every byte of text goes into the session and back to
/// the provider on every later turn. Generous enough that no real result reaches it; four
/// megabytes is roughly a million tokens.
///
/// Past it the excess is *dropped*, not spilled, which is a weaker guarantee than the one
/// `tools::shell` gives. The conversion is a pure transform over content blocks with no session
/// to spill into, and `scratchpad::persist_oversized_results` runs on the `ToolOutput` *after*
/// `execute` returns, so it never sees what was cut. Threading the scratchpad through the
/// conversion is worth doing once a real server is observed hitting four megabytes. The loss is
/// disclosed either way, so the model never answers from a silent truncation.
const MAX_MCP_TEXT_BYTES: usize = 4 * meka_base::text::MIB;

/// The text a conversion has written so far, held to [`MAX_MCP_TEXT_BYTES`] across the whole
/// result rather than per block: an accepted image flushes the buffer into a block of its own, so
/// a ceiling compared against the buffer alone lets a result shaped
/// `[4 MiB text][small PNG][4 MiB text][PNG]...` pass on every round. The resident total is the
/// sum of the flushed blocks, which is what the model is sent.
#[derive(Default)]
struct KeptText {
    buffer: String,
    kept: usize,
    dropped: usize,
}

impl KeptText {
    /// Write `piece` on a line of its own, as much of it as the ceiling leaves room for.
    fn push(&mut self, piece: &str) {
        if self.kept >= MAX_MCP_TEXT_BYTES {
            self.dropped += piece.len();
            return;
        }
        if !self.buffer.is_empty() {
            self.buffer.push('\n');
            self.kept += 1;
        }
        let room = MAX_MCP_TEXT_BYTES.saturating_sub(self.kept);
        let cut = if piece.len() <= room {
            piece.len()
        } else {
            piece.floor_char_boundary(room)
        };
        self.buffer.push_str(piece.get(..cut).unwrap_or_default());
        self.kept += cut;
        self.dropped += piece.len() - cut;
    }

    /// Move what is written into a text block of its own, ahead of a block that is not text.
    fn flush(&mut self, out: &mut Vec<meka_base::conversation::ToolResultContent>) {
        if !self.buffer.is_empty() {
            out.push(meka_base::conversation::ToolResultContent::Text {
                text: std::mem::take(&mut self.buffer),
            });
        }
    }
}

/// Map an MCP `CallToolResult`'s content items, and its structured content, to Meka's
/// provider-layer `ToolResultContent` blocks. Text stays text and images pass through as image
/// blocks; audio, embedded resources and resource links collapse to text placeholders, because no
/// provider accepts them as tool-result blocks. Every text written is held to
/// [`MAX_MCP_TEXT_BYTES`].
///
/// `structured` is appended as a fenced JSON block for the model to read, unless a text block
/// already states it. A gate's `at` predicate computes on the structured value itself; its
/// `changed` and `matches` predicates read this text, so what is appended here is part of what
/// such a gate judges.
pub fn convert_tool_result_content(
    items: &[rmcp::model::ContentBlock],
    structured: Option<&serde_json::Value>,
) -> Vec<meka_base::conversation::ToolResultContent> {
    use meka_base::conversation::ToolResultContent;

    let mut blocks: Vec<ToolResultContent> = Vec::new();
    let mut text = KeptText::default();

    for item in items {
        match item {
            rmcp::model::ContentBlock::Text(text_content) => text.push(&text_content.text),
            rmcp::model::ContentBlock::Image(image) => {
                // Two ceilings, and both matter, checked on the base64 so a payload past either
                // costs no decode. `MAX_MCP_IMAGE_BYTES` is Meka's own memory and quota guard. The
                // second is the providers' limit, past which an image is forwarded only for the
                // provider to answer 400. Base64 carries 3 bytes per 4 characters, which is exact
                // enough to compare against a cap.
                let decoded_len = image.data.len() / 4 * 3;
                let oversize = if image.data.len() > MAX_MCP_IMAGE_BYTES {
                    Some(format!(
                        "{} base64 bytes exceeds {} byte limit",
                        image.data.len(),
                        MAX_MCP_IMAGE_BYTES
                    ))
                } else if decoded_len > meka_base::image::MAX_IMAGE_RAW_BYTES {
                    Some(format!(
                        "~{} decoded bytes exceeds the {} byte ceiling providers accept",
                        decoded_len,
                        meka_base::image::MAX_IMAGE_RAW_BYTES
                    ))
                } else {
                    None
                };
                // Through the check every other image door applies, since a broken image lands in
                // a `tool_result` already committed to the session and fails every later request:
                // the bytes decide the format whatever the server declared, one providers do not
                // take is converted to PNG, and one that does not decode is refused.
                let prepared = match oversize {
                    Some(reason) => Err(reason),
                    None => meka_base::image::decode_base64_image(&image.data, &image.mime_type)
                        .map_err(|error| format!("declared '{}': {error}", image.mime_type)),
                };
                match prepared {
                    Ok(source) => {
                        text.flush(&mut blocks);
                        blocks.push(ToolResultContent::Image { source });
                    }
                    Err(reason) => text.push(&format!("[image suppressed: {reason}]")),
                }
            }
            rmcp::model::ContentBlock::Audio(audio) => text.push(&format!(
                "[audio content: {}, {} base64 bytes; Meka does not yet pass audio to the provider]",
                audio.mime_type,
                audio.data.len()
            )),
            rmcp::model::ContentBlock::Resource(resource) => match &resource.resource {
                rmcp::model::ResourceContents::TextResourceContents { uri, text: body, .. } => {
                    text.push(&format!("--- {uri}\n{body}"));
                }
                rmcp::model::ResourceContents::BlobResourceContents {
                    uri,
                    mime_type,
                    blob,
                    ..
                } => text.push(&format!(
                    "[embedded blob resource: {} ({}), {} base64 bytes]",
                    uri,
                    mime_type.as_deref().unwrap_or("application/octet-stream"),
                    blob.len()
                )),
                _ => text.push("[embedded resource omitted]"),
            },
            rmcp::model::ContentBlock::ResourceLink(link) => {
                text.push(&format!("[resource link: {}]", link.uri));
            }
            // `ContentBlock` is non-exhaustive; a block kind this build doesn't recognize collapses
            // to a placeholder rather than being dropped silently.
            _ => text.push("[unsupported content omitted]"),
        }
    }

    if let Some(structured) = structured
        && !restated_as_text(structured, items)
    {
        let pretty = serde_json::to_string_pretty(structured).unwrap_or_default();
        if !pretty.is_empty() {
            text.flush(&mut blocks);
            text.push(&format!(
                "\n\n---\n**Structured content:**\n```json\n{pretty}\n```"
            ));
        }
    }

    if text.dropped > 0 {
        if !text.buffer.is_empty() {
            text.buffer.push('\n');
        }
        text.buffer.push_str(&format!(
            "\n... ({dropped} further bytes of text were dropped; this server's result exceeded the {MAX_MCP_TEXT_BYTES} \
             byte ceiling)",
            dropped = text.dropped
        ));
    }
    text.flush(&mut blocks);
    if blocks.is_empty() {
        blocks.push(ToolResultContent::Text {
            text: String::new(),
        });
    }
    blocks
}

/// Whether a text block of `content` is `structured` as JSON on its own: the specification asks a
/// server that returns `structuredContent` to return the same JSON in a text block, and the model
/// is sent it once.
fn restated_as_text(structured: &serde_json::Value, content: &[rmcp::model::ContentBlock]) -> bool {
    content.iter().any(|block| match block {
        rmcp::model::ContentBlock::Text(text) => {
            serde_json::from_str::<serde_json::Value>(&text.text)
                .is_ok_and(|parsed| parsed == *structured)
        }
        _ => false,
    })
}

#[cfg(test)]
mod tests;
