//! The editor's requests as the runtime's commands. A request's command is sent as the request is
//! read, in the order the editor sent them; its answer is awaited off the connection's loop, by a
//! task of its own or by the session's reader when the answer has to follow the session's events.
//! What awaits on the loop is the decode of an image and the read of a skill ahead of a turn's
//! start, which a cancel sent behind the prompt must not overtake.

use std::{
    num::{NonZeroU32, NonZeroUsize},
    sync::Arc,
};

use agent_client_protocol::{
    Agent, Client, ConnectTo,
    v1::{
        ConnectionTo, Responder,
        schema::{
            CancelNotification, CloseSessionRequest, CloseSessionResponse, DeleteSessionRequest,
            DeleteSessionResponse, ForkSessionRequest, InitializeRequest, ListSessionsRequest,
            ListSessionsResponse, LoadSessionRequest, NewSessionRequest, PromptRequest,
            PromptResponse, ResumeSessionRequest, SetSessionConfigOptionRequest,
            SetSessionModeRequest, StopReason,
        },
    },
};
use meka_base::{
    conversation::PromptRetention, error::MekaError, permission::SharedPermission,
    schedule::Schedule, task::Canceled, turn::CancelReason,
};
use uuid::Uuid;

use super::{
    client::initialized,
    errors::{acp_error_for, build_failure_error, internal_error, invalid_params_error},
    options::{
        APPROVALS_CONFIG_ID, PERMISSION_CONFIG_ID, PROFILE_CONFIG_ID, PROJECT_CONFIG_ID,
        approvals_value, option_value, parse_mode_id, unknown_level, unknown_option,
    },
    params::{
        SESSION_LIST_PAGE, already_loaded, fork_of_a_sub_agent, ignore_client_mcp_servers,
        listing_fallback_cwd, parse_session_id, session_info, validate_additional_roots,
    },
    prompt::{
        LocalAnswer, LocalCommand, available_commands, images_refused, invocation_in, invoked,
        local_command, mcp_list_text, sent_prompt, sent_text, status_text, usage_text,
    },
    sessions::{ANSWERS, ChangeResponder, Host, Job, Opening, Session, no_id, nothing_spent},
    updates::{AskedBy, HostStop},
};
use crate::{
    cli::{background, schedule},
    host::{CommandWords, RewindWords, ScheduleWords, TaskWords},
    runtime::{
        catalog::{ContextView, Page, SessionCursor, SessionFilter},
        edits::{Compact, Fork, RewindTo},
        event::SessionState,
        handle::{
            NewTurn, Pending, SessionStatus, SettingChange, TurnInput, TurnOrigin, Undelivered,
        },
        process::{NewSession, WriteRow},
        tree::TaskFilter,
    },
};

/// Serve the editor on `transport` with `host`'s sessions until `main` ends.
pub(super) async fn serve<T>(
    host: Arc<Host>,
    transport: impl ConnectTo<Agent> + 'static,
    main: impl AsyncFnOnce(ConnectionTo<Client>) -> Result<T, agent_client_protocol::Error>,
) -> Result<T, agent_client_protocol::Error> {
    Agent
        .v1()
        .name("meka")
        .on_receive_request(
            {
                let host = Arc::clone(&host);
                async move |request: InitializeRequest, responder, _cx: ConnectionTo<Client>| {
                    responder.respond(initialized(&request, &host.client, host.serving.vision))
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let host = Arc::clone(&host);
                async move |request: NewSessionRequest, responder, cx: ConnectionTo<Client>| {
                    new_session(&host, request, responder, &cx)
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let host = Arc::clone(&host);
                async move |request: PromptRequest, responder, cx: ConnectionTo<Client>| {
                    prompt(&host, request, responder, &cx).await
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let host = Arc::clone(&host);
                async move |request: LoadSessionRequest, responder, cx: ConnectionTo<Client>| {
                    let (id, cwd, roots) = (
                        request.session_id,
                        request.cwd,
                        request.additional_directories,
                    );
                    reopen(&host, &id, &cwd, roots, &cx, Opening::Load, responder)
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let host = Arc::clone(&host);
                async move |request: ResumeSessionRequest, responder, cx: ConnectionTo<Client>| {
                    let (id, cwd, roots) = (
                        request.session_id,
                        request.cwd,
                        request.additional_directories,
                    );
                    reopen(&host, &id, &cwd, roots, &cx, Opening::Resume, responder)
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let host = Arc::clone(&host);
                async move |request: ForkSessionRequest, responder, cx: ConnectionTo<Client>| {
                    fork(&host, request, responder, &cx)
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let host = Arc::clone(&host);
                async move |request: ListSessionsRequest, responder, cx: ConnectionTo<Client>| {
                    list(&host, request, responder, &cx)
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let host = Arc::clone(&host);
                async move |request: CloseSessionRequest, responder, cx: ConnectionTo<Client>| {
                    close(&host, &request, responder, &cx)
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let host = Arc::clone(&host);
                async move |request: DeleteSessionRequest, responder, cx: ConnectionTo<Client>| {
                    delete(&host, &request, responder, &cx)
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let host = Arc::clone(&host);
                async move |request: SetSessionModeRequest, responder, cx: ConnectionTo<Client>| {
                    set_mode(&host, &request, responder, &cx)
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let host = Arc::clone(&host);
                async move |request: SetSessionConfigOptionRequest,
                            responder,
                            cx: ConnectionTo<Client>| {
                    set_config_option(&host, &request, responder, &cx)
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            {
                let host = Arc::clone(&host);
                async move |notification: CancelNotification, _cx: ConnectionTo<Client>| {
                    cancel(&host, &notification);
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .connect_with(transport, main)
        .await
}

/// `session/new`: a session created in the editor's directory, its row written at once.
fn new_session(
    host: &Arc<Host>,
    request: NewSessionRequest,
    responder: Responder<agent_client_protocol::v1::schema::NewSessionResponse>,
    cx: &ConnectionTo<Client>,
) -> Result<(), agent_client_protocol::Error> {
    let relay = host.serving.relay_provider_errors;
    let cwd = match meka_base::workspace::accept_cwd(&request.cwd) {
        Ok(cwd) => cwd,
        Err(error) => return responder.respond_with_error(acp_error_for(&error, false)),
    };
    if let Err(error) = validate_additional_roots(&request.additional_directories) {
        return responder.respond_with_error(error);
    }
    let installation = host.runtime.installation();
    // In the shell's words: an editor's user has a terminal beside it.
    if let Err(refusal) = installation.profiles().default_profile.clone() {
        return responder.respond_with_error(build_failure_error(
            "no default profile",
            &anyhow::Error::from(refusal),
            relay,
        ));
    }
    ignore_client_mcp_servers("session/new", &request.mcp_servers);
    let levels = installation.levels();
    let roots = request.additional_directories;
    let creating = host.runtime.create(NewSession {
        level: levels.default,
        approvals: levels.approvals,
        profile: None,
        project: None,
        directory: cwd.clone(),
        roots: roots.clone(),
        run_roots: host.serving.run_roots.clone(),
        readable_roots: host.serving.readable_roots.clone(),
        answers: ANSWERS,
        write_row: WriteRow::Now,
        token_id: None,
    });
    let reopen = host.opened_with(cwd, roots);
    cx.spawn({
        let host = Arc::clone(host);
        let connection = cx.clone();
        async move {
            let handle = match creating.await {
                Ok(handle) => handle,
                Err(error) => return responder.respond_with_error(acp_error_for(&error, relay)),
            };
            let Some(id) = handle.id() else {
                return responder.respond_with_error(no_id());
            };
            host.open(id, handle, reopen, Opening::New(responder), &connection);
            Ok(())
        }
    })
}

/// `session/load` and `session/resume`: session `session_id` opened in the editor's directory and
/// roots, `opening` saying what the editor is told of it. Refused in today's words for a session
/// the editor has open.
fn reopen<R>(
    host: &Arc<Host>,
    session_id: &agent_client_protocol::v1::schema::SessionId,
    cwd: &std::path::Path,
    roots: Vec<std::path::PathBuf>,
    cx: &ConnectionTo<Client>,
    opening: impl FnOnce(Responder<R>) -> Opening,
    responder: Responder<R>,
) -> Result<(), agent_client_protocol::Error>
where
    R: agent_client_protocol::JsonRpcResponse,
{
    let id = match parse_session_id(session_id.0.as_ref()) {
        Ok(id) => id,
        Err(error) => return responder.respond_with_error(error),
    };
    if host.is_open(id) {
        return responder.respond_with_error(already_loaded());
    }
    let cwd = match meka_base::workspace::accept_cwd(cwd) {
        Ok(cwd) => cwd,
        Err(error) => return responder.respond_with_error(acp_error_for(&error, false)),
    };
    if let Err(error) = validate_additional_roots(&roots) {
        return responder.respond_with_error(error);
    }
    let reopen = host.opened_with(cwd, roots);
    let handle = host.runtime.session_with(id, reopen.clone());
    host.open(id, handle, reopen, opening(responder), cx);
    Ok(())
}

/// `session/fork`: a copy of the source in the editor's directory and roots, opened; refused
/// before anything is copied for a sub-agent's session, whose copy could not be opened.
fn fork(
    host: &Arc<Host>,
    request: ForkSessionRequest,
    responder: Responder<agent_client_protocol::v1::schema::ForkSessionResponse>,
    cx: &ConnectionTo<Client>,
) -> Result<(), agent_client_protocol::Error> {
    let relay = host.serving.relay_provider_errors;
    let source = match parse_session_id(request.session_id.0.as_ref()) {
        Ok(source) => source,
        Err(error) => return responder.respond_with_error(error),
    };
    let cwd = match meka_base::workspace::accept_cwd(&request.cwd) {
        Ok(cwd) => cwd,
        Err(error) => return responder.respond_with_error(acp_error_for(&error, false)),
    };
    if let Err(error) = validate_additional_roots(&request.additional_directories) {
        return responder.respond_with_error(error);
    }
    ignore_client_mcp_servers("session/fork", &request.mcp_servers);
    let roots = request.additional_directories;
    let catalog = host.runtime.catalog();
    let spawned = catalog.spawn_terms(source);
    cx.spawn({
        let host = Arc::clone(host);
        let connection = cx.clone();
        async move {
            match spawned.await {
                Ok(Some(terms)) => {
                    return responder.respond_with_error(fork_of_a_sub_agent(&terms, source));
                }
                Ok(None) => {}
                Err(error) => return responder.respond_with_error(acp_error_for(&error, false)),
            }
            let copied = catalog
                .fork(source, Fork {
                    at_turn: None,
                    unless_changed: None,
                    directory: Some(cwd.clone()),
                    // Always given: per the spec an omitted or empty list activates no roots, an
                    // override to none rather than a request to inherit.
                    roots: Some(roots.clone()),
                    token_id: None,
                })
                .await;
            let copy = match copied {
                Ok(record) => record.id(),
                Err(error) => return responder.respond_with_error(acp_error_for(&error, relay)),
            };
            let Some(copy) = copy else {
                return responder.respond_with_error(no_id());
            };
            tracing::info!("session/fork: {source} forked into {copy}");
            let reopen = host.opened_with(cwd, roots);
            let handle = host.runtime.session_with(copy, reopen.clone());
            host.open(copy, handle, reopen, Opening::Fork(responder), &connection);
            Ok(())
        }
    })
}

/// `session/list`: a page of the stored sessions, in the editor's directory when it names one.
fn list(
    host: &Arc<Host>,
    request: ListSessionsRequest,
    responder: Responder<ListSessionsResponse>,
    cx: &ConnectionTo<Client>,
) -> Result<(), agent_client_protocol::Error> {
    let relay = host.serving.relay_provider_errors;
    let filter = SessionFilter {
        cwd: request.cwd.as_deref().map(meka_base::workspace::cwd_filter),
        ..SessionFilter::default()
    };
    let page = Page {
        limit: NonZeroU32::new(SESSION_LIST_PAGE),
        after: request.cursor.map(SessionCursor),
        title_chars: None,
    };
    let listing = host.runtime.catalog().list(filter, page);
    cx.spawn(async move {
        let page = match listing.await {
            Ok(page) => page,
            Err(error) => return responder.respond_with_error(acp_error_for(&error, relay)),
        };
        let fallback_cwd = listing_fallback_cwd();
        let sessions = page
            .sessions
            .into_iter()
            .filter_map(|listed| listed.record.row)
            .map(|row| session_info(row, &fallback_cwd))
            .collect::<Vec<_>>();
        let mut response = ListSessionsResponse::new(sessions);
        if let Some(next) = page.next {
            response = response.next_cursor(next.0);
        }
        responder.respond(response)
    })
}

/// `session/close`: the turn in flight stopped as the editor's, the session let go with what waits
/// left waiting, the prompt in flight answered by its reader, then the close.
fn close(
    host: &Arc<Host>,
    request: &CloseSessionRequest,
    responder: Responder<CloseSessionResponse>,
    cx: &ConnectionTo<Client>,
) -> Result<(), agent_client_protocol::Error> {
    let relay = host.serving.relay_provider_errors;
    let id = match parse_session_id(request.session_id.0.as_ref()) {
        Ok(id) => id,
        Err(error) => return responder.respond_with_error(error),
    };
    let Some(session) = host.take(id) else {
        return responder.respond_with_error(acp_error_for(&MekaError::SessionNotFound(id), false));
    };
    session.stop_and_settle(None, CancelReason::Client, HostStop::new());
    let releasing = session.handle.release(Undelivered::Stay);
    cx.spawn(async move {
        match releasing.await {
            Ok(released) if released.runs_stopped > 0 => tracing::info!(
                "session/close signaled {stopped} running background task(s) to stop",
                stopped = released.runs_stopped
            ),
            Ok(_) => {}
            Err(error) => tracing::debug!("session/close: the release was not served: {error}"),
        }
        session.ended().await;
        match session.failure() {
            Some(error) => responder.respond_with_error(acp_error_for(&error, relay)),
            None => responder.respond(CloseSessionResponse::new()),
        }
    })
}

/// `session/delete`: the session deleted with its tree by the runtime's delete, which refuses one
/// with a turn in flight or one another process holds; an id no session has, whatever its shape,
/// is answered as deleted, as the protocol asks of a session that never existed. One the editor
/// has open is forgotten, and answered once every reader it had here has ended, so nothing is sent
/// for it behind the answer.
fn delete(
    host: &Arc<Host>,
    request: &DeleteSessionRequest,
    responder: Responder<DeleteSessionResponse>,
    cx: &ConnectionTo<Client>,
) -> Result<(), agent_client_protocol::Error> {
    let relay = host.serving.relay_provider_errors;
    let named = request.session_id.0.as_ref();
    let id = match Uuid::parse_str(named) {
        Ok(id) => id,
        Err(error) => {
            never_existed(named, &error);
            return responder.respond(DeleteSessionResponse::new());
        }
    };
    // The reader open as the delete is sent: a request behind it, finding the session closed, puts
    // the reader of a session opened again in its place in the table.
    let open = host.resident(id);
    let deleting = host.runtime.catalog().delete(id);
    let host = Arc::clone(host);
    cx.spawn(async move {
        match deleting.await {
            Ok(()) => {}
            Err(error @ MekaError::SessionNotFound(_)) => never_existed(id, &error),
            Err(error) => return responder.respond_with_error(acp_error_for(&error, relay)),
        }
        #[cfg(test)]
        host.forgetting_for_test().await;
        for session in open.into_iter().chain(host.take(id)) {
            session.ended().await;
        }
        responder.respond(DeleteSessionResponse::new())
    })
}

/// Say in the log that `session/delete` of `named`, which names no session as `why` says, was
/// answered as deleted.
fn never_existed(named: impl std::fmt::Display, why: &dyn std::fmt::Display) {
    tracing::debug!("answered session/delete of session '{named}' as deleted: {why}");
}

/// `session/cancel`: the turn in flight stopped, or the one the prompt behind it starts. Dropped
/// for a session the editor has not open; for one let go it is sent to nobody, since nothing runs
/// there.
fn cancel(host: &Arc<Host>, notification: &CancelNotification) {
    let Ok(id) = Uuid::parse_str(notification.session_id.0.as_ref()) else {
        return;
    };
    if let Some(session) = host.resident(id) {
        session.stop_and_settle(None, CancelReason::Client, HostStop::on_cancel());
    }
}

/// `session/set_mode`: the session's level, answered by its reader with what it pushes.
fn set_mode(
    host: &Arc<Host>,
    request: &SetSessionModeRequest,
    responder: Responder<agent_client_protocol::v1::schema::SetSessionModeResponse>,
    cx: &ConnectionTo<Client>,
) -> Result<(), agent_client_protocol::Error> {
    let session = match session(host, &request.session_id, cx) {
        Ok(session) => session,
        Err(error) => return responder.respond_with_error(error),
    };
    let mode = request.mode_id.0.as_ref();
    let Some(level) = parse_mode_id(mode) else {
        return responder.respond_with_error(invalid_params_error(unknown_level(
            mode,
            &enabled_levels(host),
        )));
    };
    session.change(
        AskedBy::SetMode,
        SettingChange::Level(level),
        ChangeResponder::Mode(responder),
    );
    Ok(())
}

/// `session/set_config_option`: the session's level, approvals, profile or project, answered by
/// its reader with the options as they now stand.
fn set_config_option(
    host: &Arc<Host>,
    request: &SetSessionConfigOptionRequest,
    responder: Responder<agent_client_protocol::v1::schema::SetSessionConfigOptionResponse>,
    cx: &ConnectionTo<Client>,
) -> Result<(), agent_client_protocol::Error> {
    let session = match session(host, &request.session_id, cx) {
        Ok(session) => session,
        Err(error) => return responder.respond_with_error(error),
    };
    let change = match config_change(host, request) {
        Ok(change) => change,
        Err(error) => return responder.respond_with_error(error),
    };
    session.change(
        AskedBy::SetConfigOption,
        change,
        ChangeResponder::Option(responder),
    );
    Ok(())
}

/// The change `request` asks for, refused in the words an editor is told.
fn config_change(
    host: &Arc<Host>,
    request: &SetSessionConfigOptionRequest,
) -> Result<SettingChange, agent_client_protocol::Error> {
    // The switch is a boolean where the pickers take a value id, so it is read first and alone.
    if request.config_id.0.as_ref() == APPROVALS_CONFIG_ID {
        return approvals_value(&request.value).map(SettingChange::Approvals);
    }
    let value = option_value(&request.value)?;
    match request.config_id.0.as_ref() {
        PERMISSION_CONFIG_ID => parse_mode_id(&value)
            .map(SettingChange::Level)
            .ok_or_else(|| invalid_params_error(unknown_level(&value, &enabled_levels(host)))),
        PROFILE_CONFIG_ID => Ok(SettingChange::Profile(value)),
        // The empty id is the "No project" entry.
        PROJECT_CONFIG_ID => Ok(SettingChange::Project((!value.is_empty()).then_some(value))),
        unknown => Err(unknown_option(unknown)),
    }
}

/// The levels the installation enables, as the refusal of one it does not names them.
fn enabled_levels(host: &Host) -> SharedPermission {
    let levels = host.runtime.installation().levels();
    SharedPermission::new(levels.default, levels.enabled)
}

/// The session the editor names by `session_id`, opened again when it was let go.
fn session(
    host: &Arc<Host>,
    session_id: &agent_client_protocol::v1::schema::SessionId,
    cx: &ConnectionTo<Client>,
) -> Result<Session, agent_client_protocol::Error> {
    let id = parse_session_id(session_id.0.as_ref())?;
    host.session_for(id, cx)
        .ok_or_else(|| acp_error_for(&MekaError::SessionNotFound(id), false))
}

/// `session/prompt`: the editor's words, a local command answered at once, or a turn started,
/// answered by the session's reader at its end.
async fn prompt(
    host: &Arc<Host>,
    request: PromptRequest,
    responder: Responder<PromptResponse>,
    cx: &ConnectionTo<Client>,
) -> Result<(), agent_client_protocol::Error> {
    let (parts, images) = match sent_prompt(&request.prompt).await {
        Ok(sent) => sent,
        Err(error) => return responder.respond_with_error(error),
    };
    let has_images = !images.is_empty();
    // Ahead of the session, so a prompt with nothing in it never reaches it.
    if let Err(error) = TurnInput::sent(parts.clone(), images.clone()) {
        return responder.respond_with_error(acp_error_for(&error, false));
    }
    let prompt_text = sent_text(&parts);
    let session = match session(host, &request.session_id, cx) {
        Ok(session) => session,
        Err(error) => return responder.respond_with_error(error),
    };
    // Asked of the profile the session holds as the prompt arrives; one still opening has none
    // yet, and the engine's admission answers for it.
    if has_images && !reads_images(host, &session) {
        return responder.respond_with_error(images_refused());
    }
    let index = host.skill_index().await;
    host.tell(&session, available_commands(&index));
    if let Some(command) = local_command(&prompt_text) {
        return local(host, &session, command, responder, cx);
    }
    let skills = host.runtime.skills();
    let found = invocation_in(
        &parts,
        async || index,
        async |skill: &meka_base::skills::Skill| {
            skills
                .body(&skill.name)
                .await
                .map_err(|error| error.to_string())
        },
    )
    .await;
    let parts = match invoked(found, parts) {
        Ok(parts) => parts,
        Err(error) => return responder.respond_with_error(error),
    };
    let input = match TurnInput::sent(parts, images) {
        Ok(input) => input,
        Err(error) => return responder.respond_with_error(acp_error_for(&error, false)),
    };
    let admitted = session.handle.start(NewTurn {
        input,
        origin: TurnOrigin::Person,
        if_unanswered: PromptRetention::Keep,
        held: true,
    });
    session.hand(Job::Prompted {
        admitted,
        responder,
    });
    Ok(())
}

/// Whether the profile `session` holds reads images: yes when it holds none yet or the profile is
/// not configured, the engine's admission refusing then.
fn reads_images(host: &Host, session: &Session) -> bool {
    session.handle.live().settings.is_none_or(|settings| {
        !host
            .runtime
            .installation()
            .profile_settings(&settings.profile)
            .is_ok_and(|profile| !profile.vision)
    })
}

/// A local command, `command`, answered with what it renders and a turn's end that spent nothing;
/// refused while a turn holds the session, as a prompt is, and with the runtime's refusal of what
/// its words name.
fn local(
    host: &Arc<Host>,
    session: &Session,
    command: LocalCommand,
    responder: Responder<PromptResponse>,
    cx: &ConnectionTo<Client>,
) -> Result<(), agent_client_protocol::Error> {
    let relay = host.serving.relay_provider_errors;
    let status = session.handle.status();
    let context = match (command.name, session.handle.id()) {
        ("status", Some(id)) => Some(host.runtime.catalog().context(id)),
        _ => None,
    };
    let host = Arc::clone(host);
    let session = session.clone();
    cx.spawn(async move {
        let status = match status.await {
            Ok(status) => status,
            Err(error) => return responder.respond_with_error(start_refused(&error, relay)),
        };
        if matches!(status.state, SessionState::Busy(_)) {
            return responder.respond_with_error(start_refused(
                &MekaError::TurnInFlight { doing: "prompt" },
                relay,
            ));
        }
        let within = session.handle.id();
        let refused = |error: MekaError| acp_error_for(&error, relay);
        let answer = match command.words {
            Some(CommandWords::Task(words)) => {
                tasks_shown(&host, within, words).await.map_err(refused)
            }
            Some(CommandWords::Schedule(words)) => {
                schedules_shown(&host, within, words).await.map_err(refused)
            }
            Some(CommandWords::Rewind(words)) => rewound(&session, words, relay).await,
            // Shown by the translator as every compaction is, and answered by the session's
            // reader once it has said it.
            Some(CommandWords::Compact(instructions)) => {
                let compacted = session.handle.compact(Compact {
                    instructions,
                    ..Compact::default()
                });
                session.hand(Job::Compacted {
                    compacted,
                    responder,
                });
                return Ok(());
            }
            None => match command.name {
                "export" => exported(&host, &status, within, relay).await,
                "status" => Ok(LocalAnswer::Fenced(
                    status_shown(&host, &status, context).await,
                )),
                "usage" => Ok(LocalAnswer::Fenced(usage_shown(&host, &status).await)),
                _ => Ok(LocalAnswer::Fenced(mcp_shown(&host).await)),
            },
        };
        match answer {
            Ok(answer) => host.tell(&session, answer.update()),
            Err(error) => return responder.respond_with_error(error),
        }
        responder.respond(PromptResponse::new(StopReason::EndTurn).usage(nothing_spent()))
    })
}

/// `/rewind`: the last turn, or as many as its words count, taken out of what the model sees and
/// said as the screen says it; refused in the screen's words for no count, for nothing and for
/// more turns than the conversation holds.
async fn rewound(
    session: &Session,
    words: RewindWords,
    relay: bool,
) -> Result<LocalAnswer, agent_client_protocol::Error> {
    let turns = match words {
        RewindWords::Bare => 1,
        RewindWords::Count(turns) => turns,
        RewindWords::NotACount(word) => {
            return Err(invalid_params_error(crate::host::rewind_not_a_count(&word)));
        }
    };
    let Some(count) = NonZeroUsize::new(turns) else {
        return Err(invalid_params_error(crate::host::rewind_of_nothing()));
    };
    match session.handle.rewind(RewindTo::Turns(count), None).await {
        Ok(_) => Ok(LocalAnswer::Line(crate::host::rewound_note(turns))),
        Err(MekaError::TooFewTurns { .. } | MekaError::SessionNotStored) => Err(
            invalid_params_error(crate::host::rewind_past_the_turns(turns)),
        ),
        Err(error) => Err(acp_error_for(&error, relay)),
    }
}

/// `/export`: the session's transcript as Markdown in `session-<id>.md` in its directory, which
/// the host writes itself, as the person's command and no tool's call; refused as the screen's is.
async fn exported(
    host: &Host,
    status: &SessionStatus,
    within: Option<Uuid>,
    relay: bool,
) -> Result<LocalAnswer, agent_client_protocol::Error> {
    let Some(id) = within else {
        return Err(invalid_params_error(crate::host::no_session_to_export()));
    };
    let transcript = host
        .runtime
        .catalog()
        .transcript(id)
        .await
        .map_err(|error| acp_error_for(&error, relay))?;
    let path = status
        .record
        .settings
        .directory
        .join(format!("session-{id}.md"));
    // A directory a session is opened in is one whose path is valid Unicode.
    let Some(written) = path.to_str() else {
        return Err(internal_error(
            "the session's directory is not valid Unicode",
        ));
    };
    crate::cli::session::write_session_export(
        id,
        Some(written),
        crate::cli::SessionExportFormat::Markdown,
        &crate::cli::session::transcript_markdown(id, &transcript),
    )
    .map_err(|error| internal_error(error.to_string()))?;
    Ok(LocalAnswer::Line(crate::host::exported_note(&path)))
}

/// `/task`: the tasks of session `within`, one of them in full, or a cancel of one or of every
/// running one, each said as the screen says it. A session with no row yet is refused as the
/// runtime refuses what waits on one, since no listing of its tasks is narrowed to it.
async fn tasks_shown(
    host: &Host,
    within: Option<Uuid>,
    words: TaskWords,
) -> meka_base::error::Result<LocalAnswer> {
    let session = within.ok_or(MekaError::SessionNotStored)?;
    let tasks = host.runtime.tasks();
    Ok(match words {
        TaskWords::List => {
            let filter = TaskFilter {
                session: Some(session),
                status: None,
            };
            let listed = tasks.list(filter).await?;
            if listed.is_empty() {
                LocalAnswer::Line(background::no_tasks().to_string())
            } else {
                let resolvable = background::Resolvable::of(&listed);
                LocalAnswer::fenced(&background::table(
                    &listed,
                    &resolvable,
                    false,
                    chrono::Utc::now(),
                ))
            }
        }
        TaskWords::Show(prefix) => {
            let task = tasks.resolve(&prefix, Some(session)).await?;
            LocalAnswer::fenced(&background::show_lines(&task, chrono::Utc::now()))
        }
        TaskWords::Cancel(Some(prefix)) => {
            let task = tasks.resolve(&prefix, Some(session)).await?;
            LocalAnswer::Line(match tasks.cancel(&task.id).await? {
                Canceled::Finished(task) => background::already_finished(&task),
                Canceled::Stopping(_) | Canceled::Recorded(_) => background::canceling(1),
            })
        }
        TaskWords::Cancel(None) => LocalAnswer::Line(match tasks.cancel_every(session).await? {
            0 => background::none_running().to_string(),
            canceled => background::canceling(canceled),
        }),
    })
}

/// `/schedule`: the schedules of session `within`, one of them in full, or a cancel of one, each
/// said as the screen says it; a session with no row yet is refused as `/task` refuses it.
async fn schedules_shown(
    host: &Host,
    within: Option<Uuid>,
    words: ScheduleWords,
) -> meka_base::error::Result<LocalAnswer> {
    let session = within.ok_or(MekaError::SessionNotStored)?;
    let schedules = host.runtime.schedules();
    Ok(match words {
        ScheduleWords::List => {
            let listed = schedules.list(Some(session)).await?;
            if listed.is_empty() {
                LocalAnswer::Line(schedule::no_schedules().to_string())
            } else {
                let rows: Vec<&Schedule> = listed.iter().map(|listed| &listed.schedule).collect();
                LocalAnswer::fenced(&schedule::table(
                    &rows,
                    &schedule::Resolvable::of(&rows),
                    false,
                ))
            }
        }
        ScheduleWords::Show(prefix) => {
            let listed = schedules.show(&prefix, Some(session)).await?;
            LocalAnswer::fenced(&schedule::show_lines(
                &listed.schedule,
                schedule::withheld_words(&listed.withheld, listed.level),
            ))
        }
        ScheduleWords::Cancel(prefix) => {
            let canceled = schedules.cancel(&prefix, Some(session)).await?;
            LocalAnswer::Line(schedule::canceled(&canceled.id))
        }
    })
}

/// The profile and the project a session's row names, which its next turn runs on, or what it holds
/// before it has one.
fn recorded(status: &SessionStatus) -> (String, Option<String>) {
    match &status.record.row {
        Some(row) => (
            row.profile.clone(),
            (!row.project.is_empty()).then(|| row.project.clone()),
        ),
        None => (
            status.record.settings.profile.clone(),
            status.record.settings.project.clone(),
        ),
    }
}

/// `/status`: the session's level, the profile its row names and that profile's model, and what
/// it has spent and holds.
async fn status_shown(
    host: &Host,
    status: &SessionStatus,
    context: Option<Pending<ContextView>>,
) -> String {
    let (profile, project) = recorded(status);
    let settings = host.runtime.installation().profile_settings(&profile).ok();
    let (messages, used, window, compactions) = match context {
        Some(context) => match context.await {
            Ok(view) => (
                view.messages.len(),
                view.gauge.used.unwrap_or(0),
                view.gauge.window.unwrap_or(0),
                view.generation,
            ),
            Err(error) => {
                tracing::warn!("failed to read the session's context for /status: {error}");
                (0, 0, 0, 0)
            }
        },
        None => (0, 0, 0, 0),
    };
    let body = crate::render::format_session_status(
        &status.spend,
        &crate::render::ModelStatus {
            model: settings
                .as_ref()
                .and_then(|settings| settings.model.as_deref()),
            profile: Some(profile.as_str()),
            project: project.as_deref(),
            account: settings.as_ref().map(|settings| settings.account.as_str()),
            backend: settings.as_ref().map(|settings| settings.backend),
            effort: status.effort.as_deref(),
            thinking: settings
                .as_ref()
                .map(|settings| settings.thinking)
                .unwrap_or_default(),
        },
        messages,
        used,
        window,
        compactions,
    );
    status_text(status.record.settings.level, &body)
}

/// `/usage`: what the account of the profile the row names has spent, as its provider reports it.
async fn usage_shown(host: &Host, status: &SessionStatus) -> String {
    let (profile, _) = recorded(status);
    let fetched = match host.runtime.installation().profile_settings(&profile) {
        Ok(settings) => host.runtime.accounts().usage(&settings.account).await,
        Err(error) => Err(error),
    };
    usage_text(fetched, host.serving.relay_provider_errors)
}

/// `/mcp`: each server the client has and where its connection stands.
async fn mcp_shown(host: &Host) -> String {
    mcp_list_text(
        host.runtime
            .mcp()
            .servers()
            .await
            .into_iter()
            .map(|server| (server.name, server.state))
            .collect(),
    )
}

/// A start's refusal as `session/prompt` answers it: a turn in flight in today's words.
pub(super) fn start_refused(
    error: &MekaError,
    relay_provider_errors: bool,
) -> agent_client_protocol::Error {
    match error {
        MekaError::TurnInFlight { .. } => {
            acp_error_for(&MekaError::TurnInFlight { doing: "prompt" }, false)
        }
        error => acp_error_for(error, relay_provider_errors),
    }
}

/// A change's refusal as the editor's request answers it: a switch of the profile or the project
/// under a turn in flight in today's words.
pub(super) fn change_refused(
    change: &SettingChange,
    error: &MekaError,
    relay_provider_errors: bool,
) -> agent_client_protocol::Error {
    let doing = match change {
        SettingChange::Profile(_) => "switch profile",
        SettingChange::Project(_) => "switch project",
        _ => "",
    };
    match error {
        MekaError::TurnInFlight { .. } if !doing.is_empty() => {
            acp_error_for(&MekaError::TurnInFlight { doing }, false)
        }
        error => acp_error_for(error, relay_provider_errors),
    }
}
