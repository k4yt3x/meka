//! `meka acp` subcommand. Speaks the Agent Client Protocol (ACP) on stdio so editor / web /
//! messenger clients can drive a Meka turn end to end.
//!
//! The advertised capability surface, the delegation rules and the wire shapes are documented in
//! `docs/book/src/usage/acp.md`.
//!
//! **`shell_execute` is never delegated to the client's `terminal/*`**, whatever it advertises
//! and whatever the permission level. Meka owns the process so its Landlock / bwrap / sandbox-exec
//! / Low-Integrity jail, env scrub, cwd resolution and process-group kill keep applying; the
//! client's terminal offers no equivalent, so routing through it would run a command unsandboxed at
//! a level Meka treats as sandboxed.
//!
//! Any number of sessions coexist in one process, each with its own cwd, permission cell,
//! conversation, cancellation token, `Agent` and `AcpFrontend`, over process-wide dependencies held
//! by `Arc`. Nothing serializes turns, so two `session/prompt` calls run in parallel. A sub-agent
//! reaches the parent's client through [`meka_base::frontend::PermissionForwardingFrontend`], so
//! its approval prompts and fs delegates surface in the parent session's editor UI.

mod elicitation;
pub(crate) mod frontend;
#[allow(
    dead_code,
    reason = "nothing serves an editor on the runtime until step 4.5d builds the request layer on it"
)]
mod next;
mod prompt;
mod schedule;
mod session;

use std::{
    path::PathBuf,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

use agent_client_protocol::{
    Agent as AcpAgentRole, ByteStreams, Client,
    v1::{
        ConnectionTo,
        schema::{
            AgentCapabilities, AvailableCommand, AvailableCommandInput, AvailableCommandsUpdate,
            CancelNotification, ClientCapabilities, CloseSessionRequest, CloseSessionResponse,
            CompactionStatus, CompactionUpdate, ConfigOptionUpdate, ContentBlock, ContentChunk,
            CurrentModeUpdate, Diff, EmbeddedResource, EmbeddedResourceResource,
            ForkSessionRequest, ForkSessionResponse, ImageContent, Implementation,
            InitializeRequest, InitializeResponse, ListSessionsRequest, ListSessionsResponse,
            LoadSessionRequest, LoadSessionResponse, NewSessionRequest, NewSessionResponse,
            NoticeSeverity, PermissionOption, PermissionOptionKind, Plan, PlanEntry,
            PlanEntryPriority, PlanEntryStatus, PromptCapabilities, PromptRequest, PromptResponse,
            ReadTextFileRequest, RequestPermissionOutcome, RequestPermissionRequest, ResourceLink,
            ResumeSessionRequest, ResumeSessionResponse, SessionAdditionalDirectoriesCapabilities,
            SessionCapabilities, SessionCloseCapabilities, SessionConfigOption,
            SessionConfigOptionCategory, SessionConfigSelectOption, SessionConfigValueId,
            SessionForkCapabilities, SessionId, SessionInfo, SessionInfoUpdate,
            SessionListCapabilities, SessionMode, SessionModeId, SessionModeState,
            SessionNotification, SessionResumeCapabilities, SessionUpdate,
            SetSessionConfigOptionRequest, SetSessionConfigOptionResponse, SetSessionModeRequest,
            SetSessionModeResponse, StopReason, ToolCall, ToolCallContent, ToolCallLocation,
            ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields, ToolKind,
            UnstructuredCommandInput, Usage, UsageUpdate, WriteTextFileRequest,
        },
    },
};
use async_trait::async_trait;
use futures::io::AsyncRead;
use meka_base::{
    checklist::{ChecklistItem, ChecklistStatus},
    config::ResolvedConfig,
    conversation::{ContentBlock as MekaContentBlock, Role, ToolResultContent},
    error::MekaError,
    frontend::{
        Frontend, FrontendError, FrontendEvent, PermissionOutcome, PermissionRequest,
        ToolOutputMetadata,
    },
    permission::{Permission, SharedPermission},
    skills::SkillCache,
    workspace::{SharedCwd, SharedRoots, resolve_against_cwd},
};
use meka_store::Store;
use tokio_util::{
    compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt},
    sync::CancellationToken,
};

use self::{frontend::*, prompt::*, session::*};

/// An internal error (`-32603`) whose data is `message`.
pub(super) fn internal_error(message: impl ToString) -> agent_client_protocol::Error {
    agent_client_protocol::Error::internal_error().data(message.to_string())
}

/// Build a JSON-RPC `InvalidParams` error (`-32602`) with a free-form human-readable message in the
/// `data` field. Mirrors [`internal_error`] but for the input-validation cases (unknown sessionId,
/// malformed UUID, unsupported level, non-text content). Clients can rely on the JSON-RPC code to
/// distinguish "bad input" from "server failure".
fn invalid_params_error(message: impl ToString) -> agent_client_protocol::Error {
    agent_client_protocol::Error::invalid_params().data(message.to_string())
}

/// The JSON-RPC error a [`MekaError`] becomes on this host, decided once for every handler.
///
/// A refusal the caller can act on is `InvalidParams`: a session that is not there, a turn already
/// holding it, a level or profile this configuration does not have, an empty prompt, a sub-agent's
/// id, a session another process holds, a request over the profile's own size ceiling, and the
/// configuration and usage refusals that name their remedy. Their `Display` is the `data`, so no
/// handler rewrites the sentence, except a login that must be redone, whose `Display` quotes the
/// upstream: its `data` is its sentence, and the quote travels as an upstream's text does.
///
/// **Everything else is withheld on the same terms `ProblemDetail::for_error` withholds it**, which
/// is why this takes `relay_provider_errors` rather than reading it: a `.into()` that silently
/// picked a policy is how one surface of a deployment configured to withhold goes on publishing.
/// The three classes and why each is what it is:
///
/// - An upstream's own response body, and the `format_reqwest_error` chain that stands in for one
///   when nothing answered, travel only when the operator said so. That text can name the
///   *operator's* account with the provider and its rate-limit posture, and an editor is a client
///   like any other. Bounded by [`meka_base::error::bounded_upstream_body`], the same bound the
///   HTTP host applies, since a misconfigured `base_url` can answer with megabytes.
/// - An MCP connector's reason never travels. It is Meka's own subprocess text and has carried a
///   spawn failure complete with its command line and path; the server *names* do travel, which is
///   the part an operator acts on.
/// - `Database` and `Io` never travel: they name Meka's own store path or the operator's
///   filesystem. Logged, and answered with the sentence that says where the detail went.
///
/// Every arm logs what it withholds, so nothing is lost, only moved.
fn acp_error_for(error: &MekaError, relay_provider_errors: bool) -> agent_client_protocol::Error {
    // Closured rather than repeated per arm, for the reason `for_error`'s `attach` is: the arms
    // must not drift into disagreeing about what relaying means. `sentence` is Meka's own and is
    // identical either way, so a client reading only the message is unaffected by the switch.
    let withhold_or_relay = |sentence: &str, upstream: &str| {
        tracing::warn!("{sentence}: {upstream}");
        if relay_provider_errors {
            format!(
                "{sentence}: {}",
                meka_base::error::bounded_upstream_body(upstream)
            )
        } else {
            sentence.to_string()
        }
    };
    // Ahead of the kind match, whose refusal arm sends the `Display`, upstream quote and all.
    if let MekaError::AccountLoginSpent { message, .. } = error {
        return invalid_params_error(withhold_or_relay(&error.sentence(), message));
    }
    // Classified by the kind every surface reads, so a refusal added to `MekaError` lands where
    // its kind says rather than in a catch-all here.
    match error.kind() {
        meka_base::error::ErrorKind::InvalidBody
        | meka_base::error::ErrorKind::RequestTooLarge
        | meka_base::error::ErrorKind::SessionNotDrivable
        | meka_base::error::ErrorKind::SessionLocked
        | meka_base::error::ErrorKind::SessionNotFound
        | meka_base::error::ErrorKind::TurnInFlight
        | meka_base::error::ErrorKind::AccountInUse => invalid_params_error(error),
        meka_base::error::ErrorKind::Provider
        | meka_base::error::ErrorKind::ProviderUnavailable
        | meka_base::error::ErrorKind::ProviderExhausted
        | meka_base::error::ErrorKind::ContextOverflow
        | meka_base::error::ErrorKind::OutputCapTooLarge => internal_error(withhold_or_relay(
            &error.sentence(),
            error.upstream_body().unwrap_or_default(),
        )),
        // The names travel and the reasons do not: a connector's reason has carried a spawn
        // failure complete with the command line and its path.
        meka_base::error::ErrorKind::McpUnavailable => {
            tracing::warn!("an MCP server kept the request from running: {error}");
            internal_error(error.sentence())
        }
        // The operator's `ca_cert_file`, proxy or `base_url`. Its own words are for the terminal
        // `meka acp` was started from, not for the editor on the other end of the pipe, which can
        // do nothing with a path in someone else's configuration file.
        _ if matches!(error, MekaError::Installation(_)) => {
            tracing::error!("installation error: {error}");
            internal_error("Meka is misconfigured; the detail is in the Meka log")
        }
        // A store path, a filesystem path, or a fault nobody classified. The `Display` names
        // Meka's own directories either way.
        _ => {
            tracing::error!("agent error reported to the client: {error}");
            internal_error("Meka could not complete this request; the detail is in the Meka log")
        }
    }
}

/// The words of a [`MekaError`] a notice may carry: what [`acp_error_for`] would have given a
/// request, read back out of the error it builds, since the ACP helpers keep the sentence in
/// `data` and leave `message` to JSON-RPC's own "Internal error". One accessor, so a notice and a
/// response never say different things about one failure.
fn acp_error_text(error: &MekaError, relay_provider_errors: bool) -> String {
    let error = acp_error_for(error, relay_provider_errors);
    error
        .data
        .as_ref()
        .and_then(|data| data.as_str())
        .map(str::to_string)
        .unwrap_or(error.message)
}

/// [`acp_error_for`] for a builder or a door that answers in `anyhow`: a [`MekaError`] inside is
/// mapped as itself, and anything else is an `InternalError` naming neither, since an `anyhow`
/// chain from a builder ends in whatever the provider registry or the store said. `context` goes to
/// the log with it. The twin of the HTTP host's `agent_build_problem`.
fn build_failure_error(
    context: &str,
    error: &anyhow::Error,
    relay_provider_errors: bool,
) -> agent_client_protocol::Error {
    match error.downcast_ref::<MekaError>() {
        Some(error) => acp_error_for(error, relay_provider_errors),
        None => {
            tracing::error!("{context}: {error:#}");
            internal_error(format!("{context}; the detail is in the Meka log"))
        }
    }
}

/// Run Meka as an ACP agent over stdio. Returns (and the process then exits) when the client
/// disconnects (stdin EOF) or a termination signal arrives.
pub(crate) async fn run_acp(
    config: ResolvedConfig,
    store: Store,
    mcp_manager: Option<Arc<meka_mcp::McpClientManager>>,
) -> anyhow::Result<()> {
    // The process default profile's vision flag, for the `image` prompt capability `initialize`
    // advertises before any session exists. Whether a `session/prompt` admits an image is the
    // session's own answer, `ResidentSession::accepts_images`, asked on the prompt.
    let vision = config.vision;

    // Build process-wide shared deps once. Sessions hold an `Arc<SharedDeps>` and read fields by
    // reference; no work happens here that needs to be re-run per session.
    let shared =
        Arc::new(crate::host::build_shared_deps(Arc::new(config), store, mcp_manager).await?);
    // A host that creates sessions on the operator's behalf needs a profile to create them on, and
    // is refused up front rather than at the first `session/new`. `-c` / `-r` are refused for both
    // hosts precisely so a resume cannot make this exception apply here.
    shared.default_profile()?;

    let client_state = SharedClientState::default();
    let transport_dead = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let state = Arc::new(ServerState::new(
        Arc::clone(&shared),
        client_state.clone(),
        transport_dead,
    ));

    // Fires schedules for whichever sessions the editor currently has open; see `acp::schedule`.
    // Aborted on the way out so a scheduled turn cannot outlive the connection it would report to.
    let scheduler_handle = schedule::spawn(Arc::clone(&state));
    let _scheduler_guard = AbortOnDrop(scheduler_handle);

    // Reports background-task outcomes into whichever sessions the editor has open, on the same
    // terms and with the same abort-on-drop lifetime.
    let background_handle = schedule::spawn_background_poller(Arc::clone(&state));
    let _background_guard = AbortOnDrop(background_handle);

    // Opens a turn for whichever open session has an item waiting in its inbox, on the same terms.
    let inbox_handle = schedule::spawn_inbox_driver(Arc::clone(&state));
    let _inbox_guard = AbortOnDrop(inbox_handle);

    // Releases sessions the editor opened and never closed; see `spawn_idle_session_sweep`.
    let idle_handle = spawn_idle_session_sweep(Arc::clone(&state));
    let _idle_guard = AbortOnDrop(idle_handle);

    // Re-applies the retention windows while the editor keeps the connection up.
    let expiry_handle = crate::host::spawn_expiry_sweeper(
        crate::host::RetentionWindows::from_config(&shared.config),
        shared.store.clone(),
    );
    let _expiry_guard = AbortOnDrop(expiry_handle);

    // Observe stdin EOF so the connection shuts down when the client disconnects (or the parent
    // dies). The connection future does not resolve on idle EOF by itself, so wrap the incoming
    // side; `acp_run_until_disconnect` (the `connect_with` closure below) waits on this token.
    // tokio stdio + `tokio_util::compat` provide the `futures::io` byte streams the transport wants
    // without pulling in the `blocking` crate.
    let stdin_eof = CancellationToken::new();
    let transport = ByteStreams::new(tokio::io::stdout().compat_write(), EofSignalingRead {
        inner: tokio::io::stdin().compat(),
        eof: stdin_eof.clone(),
    });

    let acp_result = AcpAgentRole
        .v1()
        .name("meka")
        .on_receive_request(
            {
                let client_state = client_state.clone();
                async move |request: InitializeRequest, responder, _cx| {
                    // Stash the client's advertised capabilities (so `AcpFrontend`'s delegate_*
                    // methods can gate on them) and the client's self-identifying `Implementation`
                    // (logged here, available for diagnostics elsewhere). Both are small clones.
                    let client = describe_client(request.client_info.as_ref());
                    tracing::info!("ACP client connected: {client}");
                    client_state.record_initialize(
                        request.client_capabilities.clone(),
                        request.client_info.clone(),
                    );

                    // Advertise the optional session methods. Each marker is an empty struct;
                    // presence signals support.
                    let session_caps = SessionCapabilities::new()
                        .additional_directories(Some(
                            SessionAdditionalDirectoriesCapabilities::new(),
                        ))
                        .list(Some(SessionListCapabilities::new()))
                        .resume(Some(SessionResumeCapabilities::new()))
                        .fork(Some(SessionForkCapabilities::new()))
                        .close(Some(SessionCloseCapabilities::new()));
                    // Meka accepts `text`, `resource_link`, and embedded `resource` (@-mention)
                    // blocks in `session/prompt`, so `embedded_context` is advertised true. `image`
                    // follows the process default profile's `vision` flag; a session on another
                    // profile answers for itself at `session/prompt`. `audio` stays false. Each
                    // field is set explicitly so the contract is visible in the initialize response
                    // and a future SDK default change cannot quietly flip it.
                    //
                    // `mcp_capabilities` is omitted: Meka sources MCP servers from its own config
                    // file and ignores `session/new`'s `mcpServers`, so advertising `{ http: true,
                    // sse: true }` would be false.
                    let capabilities = AgentCapabilities::new()
                        .load_session(true)
                        .session_capabilities(session_caps)
                        .prompt_capabilities(
                            PromptCapabilities::new()
                                .image(vision)
                                .audio(false)
                                .embedded_context(true),
                        );
                    // The SDK negotiates the version on the wire: a request for one this build
                    // does not speak arrives rewritten to the one it does, and the response is
                    // stamped with the same, so the handler echoes what it was handed.
                    let response = InitializeResponse::new(request.protocol_version)
                        .agent_capabilities(capabilities)
                        .agent_info(
                            Implementation::new("meka", env!("CARGO_PKG_VERSION")).title("Meka"),
                        );
                    responder.respond(response)
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = Arc::clone(&state);
                async move |request: NewSessionRequest, responder, cx: ConnectionTo<Client>| {
                    let cwd = match meka_base::workspace::accept_cwd(&request.cwd) {
                        Ok(cwd) => cwd,
                        Err(error) => {
                            return responder.respond_with_error(acp_error_for(&error, false));
                        }
                    };
                    if let Err(error) = validate_additional_roots(&request.additional_directories) {
                        return responder.respond_with_error(error);
                    }
                    // A new session runs on the host's default. `session/load` reads the one the
                    // session recorded instead, which is what stops a resume moving the
                    // conversation to another provider.
                    let profile = match state.shared.default_profile() {
                        Ok(profile) => profile,
                        // In the shell's words: an editor's user has a terminal beside it.
                        Err(refusal) => {
                            return responder.respond_with_error(build_failure_error(
                                "no default profile",
                                &anyhow::Error::from(refusal),
                                state.shared.relay_provider_errors(),
                            ));
                        }
                    };
                    // Created and locked in one step, the lock taken *before* the row exists: a
                    // row committed ahead of its lock is one `meka session remove --all` can
                    // enumerate and sweep out from under this handler. See
                    // `Store::create_session_locked`.
                    let (session_uuid, session_lock) = match state
                        .shared
                        .store
                        .create_session_locked(
                            Some(cwd.clone()),
                            // The level and switch the runtime below is seeded with, on the row
                            // from the start so a scheduled gate and a resume read them there.
                            state.shared.config.permission.to_string(),
                            state.shared.config.approvals,
                            None,
                            None,
                            profile,
                            // No project until the client selects one through the config
                            // option; the row is moved then.
                            String::new(),
                        )
                        .await
                    {
                        Ok((created, lock)) => (created.id, lock),
                        Err(error) => {
                            return responder.respond_with_error(acp_error_for(&error, false));
                        }
                    };
                    // Persist the roots so `session/list` can report the workspace shape this
                    // session was opened with. Only when there are any: the row starts with none.
                    if !request.additional_directories.is_empty()
                        && let Err(error) = crate::host::record_session_change(
                            &state.shared.store,
                            session_uuid,
                            meka_store::SessionPatch {
                                roots: Some(request.additional_directories.clone()),
                                ..Default::default()
                            },
                        )
                        .await
                    {
                        return responder.respond_with_error(acp_error_for(&error, false));
                    }

                    // The lock taken above, which a second `meka acp` process (or a screen) needs
                    // to be unable to take. `None` means the claim could not be
                    // made at all -- an unwritable lock directory -- and an
                    // editor session that cannot be held alone is one this host
                    // must not open.
                    let session_lock = match session_lock {
                        Ok(lock) => lock,
                        Err(error) => {
                            // The row was committed a moment ago; the HTTP twin rolls its own back
                            // with `SessionRollback`, and a fork with `discard_failed_fork`.
                            discard_unusable_session(&state, session_uuid, "session/new").await;
                            return responder.respond_with_error(acp_error_for(&error, false));
                        }
                    };
                    let session_id_str = session_uuid.to_string();
                    let session_id: SessionId = session_id_str.clone().into();

                    let runtime = match build_session_runtime(
                        &state.shared,
                        state.link(cx.clone(), session_id.clone()),
                        session_uuid,
                        cwd,
                        request.additional_directories.clone(),
                        state.shared.config.permission,
                        state.shared.config.approvals,
                        crate::host::Opening::Fresh,
                        frontend::EditorThread::Empty,
                        session_lock,
                        Arc::clone(&state.inbox_wake),
                    )
                    .await
                    {
                        Ok(runtime) => runtime,
                        Err(error) => {
                            // The lock went into the builder and is already released.
                            discard_unusable_session(&state, session_uuid, "session/new").await;
                            return responder.respond_with_error(build_failure_error(
                                "failed to build session runtime",
                                &error,
                                state.shared.relay_provider_errors(),
                            ));
                        }
                    };

                    let permission = runtime.resident.cells().permission.clone();
                    let frontend = Arc::clone(&runtime.frontend);
                    let seed = context_seed(runtime.resident.cells());
                    let entry = SessionEntry {
                        resident: runtime.resident,
                        title_sent: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                        frontend: Arc::clone(&frontend),
                    };
                    state.sessions.write().await.insert(session_id_str, entry);

                    if !request.mcp_servers.is_empty() {
                        let provided = request.mcp_servers.len();
                        tracing::warn!(
                            "session/new: ignoring {provided} client-provided mcpServers; MCP \
                             servers come from config.toml"
                        );
                    }

                    // The mode picker rides the response; the skill palette and the context seed
                    // follow it, since a client registers the session only once the response
                    // names its id and drops a notification for an id it does not know yet.
                    let modes = build_mode_state(&permission);
                    let config_options =
                        build_config_options(&state.shared, &permission, Some(session_uuid)).await;
                    let responded = responder.respond(
                        NewSessionResponse::new(session_id.clone())
                            .modes(modes)
                            .config_options(config_options),
                    );
                    emit_available_commands(&cx, &session_id, &state.shared.skills).await;
                    frontend.emit(seed).await;
                    responded
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = Arc::clone(&state);
                async move |request: PromptRequest, responder, cx: ConnectionTo<Client>| {
                    // Counted before the spawn, so a `session/cancel` sent straight after this
                    // prompt finds it pending. Both run on this dispatch loop, so the count is up
                    // before the cancel can look, which is not true of anything the turn itself
                    // does. `None` for an unknown session, which the turn refuses below anyway.
                    let pending = {
                        let sessions = state.sessions.read().await;
                        sessions
                            .get(request.session_id.0.as_ref())
                            .and_then(|entry| entry.admit_turn(None).ok())
                    };
                    let state_for_spawn = Arc::clone(&state);
                    let connection = cx.clone();
                    cx.spawn(async move {
                        run_prompt_turn(state_for_spawn, request, responder, pending, connection)
                            .await
                    })?;
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = Arc::clone(&state);
                async move |request: LoadSessionRequest, responder, cx: ConnectionTo<Client>| {
                    handle_load_session(Arc::clone(&state), request, responder, cx).await
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = Arc::clone(&state);
                async move |request: ListSessionsRequest, responder, _cx: ConnectionTo<Client>| {
                    handle_list_sessions(Arc::clone(&state), request, responder).await
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = Arc::clone(&state);
                async move |request: ResumeSessionRequest, responder, cx: ConnectionTo<Client>| {
                    handle_resume_session(Arc::clone(&state), request, responder, cx).await
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = Arc::clone(&state);
                async move |request: ForkSessionRequest, responder, cx: ConnectionTo<Client>| {
                    handle_fork_session(Arc::clone(&state), request, responder, cx).await
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = Arc::clone(&state);
                async move |request: CloseSessionRequest, responder, cx: ConnectionTo<Client>| {
                    // Spawned, exactly like the prompt handler above, because this one waits on a
                    // lock an in-flight turn holds.
                    //
                    // Handler callbacks run on the SDK's dispatch loop, and that loop is also what
                    // routes *responses to Meka's own outgoing requests*. A turn blocked on
                    // `fs/read_text_file` cannot release the runtime mutex until its response
                    // arrives, and the response cannot arrive while the loop is parked inside this
                    // handler waiting for that same mutex. Running inline deadlocked every session
                    // in the process, recoverable only by killing the client.
                    let state_for_spawn = Arc::clone(&state);
                    cx.spawn(async move {
                        handle_close_session(state_for_spawn, request, responder).await
                    })?;
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = Arc::clone(&state);
                async move |request: SetSessionModeRequest, responder, cx: ConnectionTo<Client>| {
                    handle_set_session_mode(Arc::clone(&state), request, responder, cx).await
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = Arc::clone(&state);
                async move |request: SetSessionConfigOptionRequest,
                            responder,
                            cx: ConnectionTo<Client>| {
                    // Spawned rather than run inline for the reason `session/close` spells out:
                    // this one reaches the session runtime, and parking the dispatch loop on
                    // anything a turn holds deadlocks every session in the process.
                    let state_for_spawn = Arc::clone(&state);
                    let connection = cx.clone();
                    cx.spawn(async move {
                        handle_set_session_config_option(
                            state_for_spawn,
                            request,
                            responder,
                            connection,
                        )
                        .await
                    })?;
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            {
                let state = Arc::clone(&state);
                async move |notif: CancelNotification, _cx: ConnectionTo<Client>| {
                    // Cancel fires through the sibling `cancellation` cell on the `SessionEntry`;
                    // we never touch the per-session runtime mutex, which the prompt handler
                    // holds for the duration of the turn.
                    //
                    // A live token takes the cancel and that is the end of it. An empty cell with a
                    // prompt still on its way means the editor canceled a `session/prompt` that
                    // has not reached its handler yet, so latch the signal for that prompt to
                    // apply to its own token. An empty cell with nothing pending has nothing to
                    // stop, and latching there would arm the cancel against whatever the user
                    // submitted next instead.
                    let entry = {
                        let sessions = state.sessions.read().await;
                        sessions.get(notif.session_id.0.as_ref()).cloned()
                    };
                    if let Some(entry) = entry {
                        entry.cancel.cancel(meka_base::turn::CancelReason::Client);
                    }
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .connect_with(transport, {
            let state = Arc::clone(&state);
            async move |_cx: ConnectionTo<Client>| acp_run_until_disconnect(state, stdin_eof).await
        })
        .await;

    // The connection has unwound, so nothing will issue another tool call. An editor that quits
    // takes Meka's stdio with it but not the grandchildren Meka spawned, which is what this closes.
    if let Some(manager) = &state.shared.mcp_manager {
        manager.shutdown_within(meka_mcp::SHUTDOWN_BUDGET).await;
    }

    acp_result.map_err(|error| anyhow::anyhow!("ACP server error: {error}"))
}

#[cfg(test)]
mod tests;
