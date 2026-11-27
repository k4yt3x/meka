//! Resident ACP sessions: the per-connection state, the session lifecycle handlers, the idle
//! sweep, and shutdown.

use super::*;

/// Validate a client's `additionalDirectories`, rejecting any relative entry.
///
/// The spec requires each to be absolute, and Meka has no defensible base to resolve a relative one
/// against: joining to `cwd` would invent a root the client never named. Failing the request is the
/// honest answer, and it matches how `cwd` itself is validated.
pub(super) fn validate_additional_roots(
    roots: &[PathBuf],
) -> Result<(), agent_client_protocol::Error> {
    for root in roots {
        if !root.is_absolute() {
            return Err(invalid_params_error(format!(
                "additionalDirectories entries must be absolute paths; got '{}'",
                root.display()
            )));
        }
    }
    Ok(())
}
/// The `sessionId` a request names, as the id every session this host serves is keyed by.
/// Anything that is not a UUID names nothing this process could have handed out, so it is refused
/// as malformed rather than looked up.
pub(super) fn parse_session_id(
    session_id: &str,
) -> Result<uuid::Uuid, agent_client_protocol::Error> {
    uuid::Uuid::parse_str(session_id)
        .map_err(|_| invalid_params_error(format!("malformed sessionId: {session_id}")))
}
/// Aborts a background task when the value is dropped. `run_acp` has several exit paths, and a
/// scheduler that outlived them would keep running turns against a connection nobody is reading.
pub(super) struct AbortOnDrop(pub(super) tokio::task::JoinHandle<()>);
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}
/// Process-wide ACP server state. The outer `sessions` `RwLock` is held only for map insert /
/// lookup / remove; per-session mutable state lives behind each entry's inner `Mutex` so a
/// long-running prompt on one session never blocks operations on another.
pub(super) struct ServerState {
    pub(super) shared: Arc<crate::host::SharedDeps>,
    pub(super) client_state: SharedClientState,
    pub(super) sessions: crate::host::Sessions<String, SessionEntry>,
    /// Shared with every per-session `AcpFrontend`; see the field on `AcpFrontend` for the
    /// stdio-level rationale.
    pub(super) transport_dead: Arc<std::sync::atomic::AtomicBool>,
    /// The sessions the idle sweep released, which the editor still holds open: the next request
    /// naming one reopens it rather than failing, since an editor keeps a thread and sends to it,
    /// and has no reason to load what it never closed.
    pub(super) released: std::sync::Mutex<std::collections::HashSet<String>>,
    /// Set once the editor has disconnected or a signal has arrived, ahead of the turns being
    /// stopped, so nothing starts an out-of-band turn in the drain that follows.
    pub(super) leaving: std::sync::atomic::AtomicBool,
    /// Woken when any turn ends, the moment a session may have become able to take a turn on what
    /// waits in its inbox; the inbox driver listens on it.
    pub(super) inbox_wake: Arc<tokio::sync::Notify>,
}

impl ServerState {
    /// A server with no sessions yet.
    pub(super) fn new(
        shared: Arc<crate::host::SharedDeps>,
        client_state: SharedClientState,
        transport_dead: Arc<std::sync::atomic::AtomicBool>,
    ) -> Self {
        Self {
            shared,
            client_state,
            sessions: crate::host::Sessions::new(),
            transport_dead,
            released: std::sync::Mutex::default(),
            leaving: std::sync::atomic::AtomicBool::new(false),
            inbox_wake: Arc::new(tokio::sync::Notify::new()),
        }
    }

    /// The resident entry for `session_id_str`, reopening one the idle sweep released, as
    /// `session/resume` would with the directory and roots the row records. `None` for an id this
    /// process never held, or one the editor closed.
    pub(super) async fn resident_or_reopened(
        self: &Arc<Self>,
        cx: &ConnectionTo<Client>,
        session_id_str: &str,
        session_uuid: uuid::Uuid,
    ) -> Option<Result<SessionEntry, agent_client_protocol::Error>> {
        if let Some(entry) = self.sessions.read().await.get(session_id_str) {
            entry.touch();
            return Some(Ok(entry.clone()));
        }
        if !meka_base::sync::lock(&self.released).remove(session_id_str) {
            return None;
        }
        Some(reopen_released(self, cx, session_id_str, session_uuid).await)
    }

    /// The link a new session's frontend talks over.
    pub(super) fn link(
        &self,
        connection: ConnectionTo<Client>,
        session_id: SessionId,
    ) -> super::frontend::AcpClientLink {
        super::frontend::AcpClientLink {
            connection,
            session_id,
            client_state: self.client_state.clone(),
            client_filesystem: self.shared.config.acp.client_filesystem,
            transport_dead: Arc::clone(&self.transport_dead),
        }
    }
}
/// One session `meka acp` holds open: the shared [`crate::host::ResidentSession`] plus what only
/// the ACP host tracks. Derefs to the resident part.
#[derive(Clone)]
pub(super) struct SessionEntry {
    pub(super) resident: crate::host::ResidentSession,
    /// Whether `session/update` with the title has been sent for this session yet.
    pub(super) title_sent: Arc<std::sync::atomic::AtomicBool>,
    pub(super) frontend: Arc<AcpFrontend>,
}

impl std::ops::Deref for SessionEntry {
    type Target = crate::host::ResidentSession;

    fn deref(&self) -> &Self::Target {
        &self.resident
    }
}

/// What [`build_session_runtime`] opens for a session: the resident session, and the frontend the
/// client is reached through.
pub(super) struct BuiltSession {
    pub(super) resident: crate::host::ResidentSession,
    pub(super) frontend: Arc<AcpFrontend>,
}

/// `futures::io::AsyncRead` wrapper over the ACP stdin transport that fires `eof` (a
/// `CancellationToken`) when the underlying reader reports end-of-stream. The
/// `agent-client-protocol` connection future does not resolve on idle stdin EOF by itself (its
/// outgoing actor stays alive while we hold `ConnectionTo` handles), so we observe EOF here and let
/// `acp_run_until_disconnect` use it to shut down. Without this, a `meka acp` whose client
/// disconnected lingers forever holding its session `flock`, and reopening that session later fails
/// with `SessionLocked`.
pub(super) struct EofSignalingRead<R> {
    pub(super) inner: R,
    pub(super) eof: CancellationToken,
}
impl<R: AsyncRead + Unpin> AsyncRead for EofSignalingRead<R> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut [u8],
    ) -> Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        let result = Pin::new(&mut this.inner).poll_read(cx, buffer);
        // A zero-length read into a non-empty buffer is end-of-stream: the client closed stdio (or
        // the parent died, closing the pipe). Fire the shutdown token; `cancel()` is idempotent so
        // repeated EOF reads are harmless.
        if matches!(result, Poll::Ready(Ok(0))) && !buffer.is_empty() {
            this.eof.cancel();
        }
        result
    }
}
/// Max time to wait for in-flight turns to unwind during ACP shutdown before abandoning them. They
/// are abandoned safely regardless (the OS releases the session `flock` when the process exits),
/// but the grace window lets a running turn reach its interrupt path and persist its partial output
/// first.
pub(super) const ACP_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);
/// `connect_with` `main_fn`: resolve (shutting the connection down) when the ACP client disconnects
/// (stdin EOF, signaled via `stdin_eof`) or a termination signal arrives. Before returning it
/// cancels every in-flight turn and waits briefly so a running turn can persist its partial output.
/// The connection's spawned turns run inside the `background` future this return races against, so
/// the drain must happen here, before we return and that future is dropped.
pub(super) async fn acp_run_until_disconnect(
    state: Arc<ServerState>,
    stdin_eof: CancellationToken,
) -> std::result::Result<(), agent_client_protocol::Error> {
    tokio::select! {
        _ = stdin_eof.cancelled() => {
            tracing::info!("ACP client disconnected (stdin EOF); shutting down");
        }
        _ = crate::host::wait_for_shutdown_signal() => {
            tracing::info!("shutting down the ACP server");
        }
    }
    state
        .leaving
        .store(true, std::sync::atomic::Ordering::SeqCst);
    state.sessions.cancel_every_turn().await;
    if tokio::time::timeout(
        ACP_DRAIN_TIMEOUT,
        state.sessions.wait_for_turns_to_unwind(|| false),
    )
    .await
    .is_err()
    {
        tracing::warn!("ACP shutdown drain timed out; abandoning in-flight turn(s)");
    }

    // Reclaim every session the client never closed.
    //
    // `session/close` is an *optional* capability, so a client that simply exits leaves each entry
    // resident: an `Agent`, a `ToolRegistry` subscribed to the MCP manager, and an open file lock.
    // Releasing them here lets the flock go -- which is what lets the same session be reopened by
    // the next `meka` without a `SessionLocked` error -- and the registry, so `tools/list_changed`
    // stops fanning out to sessions that no longer exist.
    let released = state
        .sessions
        .release_every(state.shared.mcp_manager.as_ref())
        .await;
    if released > 0 {
        tracing::info!("released {released} session(s) the client did not close");
    }

    Ok(())
}
/// How long an ACP session may sit untouched before it is released.
///
/// Matches `[serve].idle_timeout`'s default. Not configurable, deliberately: a day is long past the
/// point where an editor still means to use a session, and a knob here would be a setting nobody
/// sets for a mechanism nobody should notice.
pub(super) const ACP_SESSION_IDLE_TIMEOUT: std::time::Duration =
    crate::host::session::DEFAULT_IDLE_TIMEOUT;
/// How often the idle sweep runs. Matches `[serve].gc_scan_interval`'s default.
pub(super) const ACP_IDLE_SCAN_INTERVAL: std::time::Duration =
    crate::host::session::DEFAULT_GC_SCAN_INTERVAL;
/// Release sessions the editor opened and stopped using.
///
/// `session/close` is an *optional* ACP capability, so an editor is entitled never to send one, and
/// several do not. Each session it opens holds an `Agent`, a `ToolRegistry` subscribed to the MCP
/// manager, and an open file lock; over a long editing session that is a descriptor per file the
/// user glanced at, none of them released, and the session cannot be reopened from anywhere else
/// meanwhile.
///
/// Only the in-memory entry goes. The row stays, so `session/load` brings the conversation back
/// exactly as it does for a session from a previous run -- which is the same trade `meka serve`
/// makes with `delete_on_idle = false`.
pub(super) fn spawn_idle_session_sweep(state: Arc<ServerState>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(ACP_IDLE_SCAN_INTERVAL);
        ticker.tick().await;
        loop {
            ticker.tick().await;
            for (id, entry) in state
                .sessions
                .sweep_idle(ACP_SESSION_IDLE_TIMEOUT, |_| false)
                .await
            {
                // Same teardown `session/close` does: the background work the session left is
                // stopped and recorded, and its registry leaves the manager's list.
                entry.release(state.shared.mcp_manager.as_ref()).await;
                meka_base::sync::lock(&state.released).insert(id.clone());
                tracing::info!(
                    "released idle ACP session {id} after {ACP_SESSION_IDLE_TIMEOUT:?}; the next request naming it reopens it"
                );
                drop(entry);
            }
        }
    })
}

/// Reopen a session the idle sweep released, through the doors `session/resume` takes: refused for
/// a sub-agent's session, locked before its row is read, at the level the row records clamped to
/// this configuration, in the directory and roots the row records, and with no replay, since the
/// editor still shows the thread.
async fn reopen_released(
    state: &Arc<ServerState>,
    cx: &ConnectionTo<Client>,
    session_id_str: &str,
    session_uuid: uuid::Uuid,
) -> Result<SessionEntry, agent_client_protocol::Error> {
    let relay = state.shared.relay_provider_errors();
    crate::host::refuse_a_spawned_session(&state.shared.store, Some(session_uuid))
        .await
        .map_err(|error| {
            build_failure_error("failed to read session", &anyhow::Error::from(error), relay)
        })?;
    let (session_lock, summary) = state
        .shared
        .store
        .open_session_row(session_uuid)
        .await
        .map_err(|error| acp_error_for(&error, false))?;
    let cwd = summary
        .cwd
        .clone()
        .ok_or_else(|| acp_error_for(&MekaError::SessionNotFound(session_uuid), false))
        .and_then(|cwd| {
            meka_base::workspace::accept_cwd(&cwd).map_err(|error| acp_error_for(&error, false))
        })?;
    let permission = state
        .shared
        .config
        .enabled_permissions
        .admit_recorded(summary.permission, &format!("session {session_uuid}"))
        .unwrap_or(state.shared.config.permission);
    let session_id: SessionId = session_id_str.to_string().into();
    let runtime = build_session_runtime(
        &state.shared,
        state.link(cx.clone(), session_id),
        session_uuid,
        cwd,
        summary.additional_roots.clone(),
        permission,
        summary.approvals,
        crate::host::Opening::Hydrate,
        super::frontend::EditorThread::Inherited,
        session_lock,
        Arc::clone(&state.inbox_wake),
    )
    .await
    .map_err(|error| build_failure_error("failed to build session runtime", &error, relay))?;
    let entry = SessionEntry {
        resident: runtime.resident,
        title_sent: Arc::new(std::sync::atomic::AtomicBool::new(true)),
        frontend: runtime.frontend,
    };
    state
        .sessions
        .write()
        .await
        .insert(session_id_str.to_string(), entry.clone());
    tracing::info!("reopened ACP session {session_uuid} the idle sweep had released");
    Ok(entry)
}

/// What a reopening client's workspace changes on the row: its `cwd` wins (consistent with
/// `session/new`'s captured cwd), and its `additionalDirectories` are the complete resulting list,
/// so an empty one clears the column. Only what differs is named, so a reopen that changes nothing
/// writes nothing and does not bump `updated_at`, which would reorder the client's own listing on
/// every load.
fn reopened_workspace(
    summary: &meka_store::SessionSummary,
    cwd: &std::path::Path,
    additional_roots: &[PathBuf],
) -> meka_store::SessionPatch {
    meka_store::SessionPatch {
        cwd: (summary.cwd.as_deref() != Some(cwd)).then(|| cwd.to_path_buf()),
        roots: (summary.additional_roots != additional_roots).then(|| additional_roots.to_vec()),
        ..Default::default()
    }
}
/// The gauge a session was built with: the occupancy its row recorded, against its profile's
/// window, for the editor's gauge to show before any turn measures it. The seed goes into the cell
/// rather than through the agent's own recording, so no event says it unless a door does. A door
/// that names a new id (`session/new`, `session/fork`) emits it after its response: a notification
/// about an id the client has not been given yet is one it cannot route.
pub(super) fn context_seed(cells: &meka_tools::session::SessionCells) -> FrontendEvent {
    FrontendEvent::ContextMeasured {
        used: cells
            .context_tokens
            .load(std::sync::atomic::Ordering::Relaxed),
        window: cells.profile.context_window(),
    }
}
/// The refusal of a load or a resume of a session the editor has open.
pub(super) fn already_loaded() -> agent_client_protocol::Error {
    invalid_params_error("session is already loaded; call session/close first")
}
/// `session/load`: reopen a previously persisted session and add it to the active sessions map.
/// Replays the persisted history as `session/update` notifications so the client's UI rebuilds the
/// conversation before the response goes out.
pub(super) async fn handle_load_session(
    state: Arc<ServerState>,
    request: LoadSessionRequest,
    responder: agent_client_protocol::v1::Responder<LoadSessionResponse>,
    cx: ConnectionTo<Client>,
) -> Result<(), agent_client_protocol::Error> {
    let session_id_str = request.session_id.0.as_ref().to_string();
    let session_uuid = match parse_session_id(&session_id_str) {
        Ok(uuid) => uuid,
        Err(error) => return responder.respond_with_error(error),
    };

    // Refuse if a session with the same id is already loaded. Collisions between different
    // connections aren't possible (one process serves one ACP client) but a re-load of the same
    // session would discard in-flight state.
    meka_base::sync::lock(&state.released).remove(&session_id_str);
    if state.sessions.read().await.contains_key(&session_id_str) {
        return responder.respond_with_error(already_loaded());
    }

    let cwd = match meka_base::workspace::accept_cwd(&request.cwd) {
        Ok(cwd) => cwd,
        Err(error) => return responder.respond_with_error(acp_error_for(&error, false)),
    };
    if let Err(error) = validate_additional_roots(&request.additional_directories) {
        return responder.respond_with_error(error);
    }

    // Before the lock, and before the writes below. `build_session_runtime` refuses a sub-agent at
    // the end of this handler, but by then it has taken the sub-agent's file lock, rewritten its
    // `working_directory` and replaced its `additional_workspace_directories_json`: durable writes
    // to a session the caller may not drive, followed by an *internal* error for something the
    // caller got wrong. The working directory is the writable boundary at `workspace` and the
    // directory a scheduled gate is re-checked in, so moving it is not cosmetic.
    //
    // The `claim_session` call in between is *not* part of the harm, though it looks like it: its
    // sweep is keyed on this id, and a sub-agent has no `background_tasks` rows because
    // `Agent::new_subagent` never enables them.
    //
    // Through the shared predicate rather than `summary.parent_id`, so the load doors cannot drift
    // and an imported sub-agent with no surviving parent is refused here too.
    if let Err(error) =
        crate::host::refuse_a_spawned_session(&state.shared.store, Some(session_uuid)).await
    {
        return responder.respond_with_error(build_failure_error(
            "failed to read session",
            &anyhow::Error::from(error),
            state.shared.relay_provider_errors(),
        ));
    }

    // Locked, then read, so the row this session reopens from is the one this process now owns,
    // and no concurrent process can write events while history is replayed.
    let (session_lock, summary) = match state.shared.store.open_session_row(session_uuid).await {
        Ok(opened) => opened,
        Err(error) => return responder.respond_with_error(acp_error_for(&error, false)),
    };

    let session_id: SessionId = session_id_str.clone().into();

    // The level this session was last set to, not the one this process starts at: the row carries
    // what the user last chose via `session/set_mode`, and the scheduler's live gate re-check reads
    // that row, so a session whose row said `unrestricted` while its live cell sat at the config
    // default would have its gates evaluated against authority the session is not running at. A
    // level this configuration no longer enables drops to the default, as on every other host.
    let permission = state
        .shared
        .config
        .enabled_permissions
        .admit_recorded(summary.permission, &format!("session {session_uuid}"))
        .unwrap_or(state.shared.config.permission);
    let runtime = match build_session_runtime(
        &state.shared,
        state.link(cx.clone(), session_id.clone()),
        session_uuid,
        cwd.clone(),
        request.additional_directories.clone(),
        permission,
        summary.approvals,
        crate::host::Opening::Hydrate,
        super::frontend::EditorThread::Empty,
        session_lock,
        Arc::clone(&state.inbox_wake),
    )
    .await
    {
        Ok(runtime) => runtime,
        Err(error) => {
            return responder.respond_with_error(build_failure_error(
                "failed to build session runtime",
                &error,
                state.shared.relay_provider_errors(),
            ));
        }
    };

    // The client's cwd wins (consistent with `session/new`'s captured cwd), and the roots it names
    // are the complete resulting list, so `session/list` reflects the live state. Only what differs
    // is written: a reopen that changes nothing must not bump `updated_at` and reorder the client's
    // own listing.
    //
    // After the build, not before. The sub-agent refusal above is the only refusal this handler can
    // make on its own; the builder makes the rest -- a profile that has left `config.toml`, an
    // account with no stored credential -- and a load refused for one of those had already
    // rewritten the session's `cwd` and roots on its way to saying so. `cwd` is the writable
    // boundary at `workspace` and the directory a scheduled gate is re-checked in, so a session
    // this handler declined to open must not come away pointing somewhere else.
    //
    // A write that fails is not a refusal: `record_session_change` warns and returns `Ok`, so the
    // load goes on in the client's directory with the row still naming the old one, as the screen's
    // `/cd` does. The error arm is for whatever that function decides a door must refuse (today a
    // profile, which this patch never carries), and it releases the runtime for the reason a failed
    // build does: it holds the session's lock and an MCP-attached registry.
    if let Err(error) = crate::host::record_session_change(
        &state.shared.store,
        session_uuid,
        reopened_workspace(&summary, &cwd, &request.additional_directories),
    )
    .await
    {
        runtime
            .resident
            .release(state.shared.mcp_manager.as_ref())
            .await;
        return responder.respond_with_error(acp_error_for(&error, false));
    }

    runtime
        .frontend
        .emit(context_seed(runtime.resident.cells()))
        .await;
    // Replay before inserting so the client sees the rebuild stream before any new turn-related
    // update could race in. From the log, not the resident view, which begins at the last
    // compaction: an editor reopening a thread is owed the turns before it, with each compaction
    // said where it happened.
    let (rows, rewound, first_generation) = replay_log(&state.shared.store, session_uuid).await;
    // The rows are read for a log with a report to say, not on every load.
    let holds_report = rows.iter().any(|row| {
        matches!(&row.event, meka_base::conversation::Event::Append(message)
        if message.content.iter().any(|block| matches!(
            block,
            meka_base::conversation::ContentBlock::BackgroundReport { .. }
        )))
    });
    let tasks = if holds_report {
        match state
            .shared
            .store
            .background_store()
            .list_background_tasks(session_uuid)
            .await
        {
            Ok(tasks) => tasks,
            Err(error) => {
                tracing::warn!("failed to read the background tasks for the replay: {error}");
                Vec::new()
            }
        }
    } else {
        Vec::new()
    };
    replay_session_updates(
        &cx,
        &runtime.frontend.client_state,
        &session_id,
        &runtime.resident.cells().cwd,
        &replay_entries(&rows, &rewound, first_generation),
        &tasks,
        &runtime.frontend.call_ids,
    );

    let permission = runtime.resident.cells().permission.clone();
    let frontend = Arc::clone(&runtime.frontend);
    // The row already knows the session's first words, so the title is pushed once now, sharing
    // the flag with the entry so a later prompt won't re-emit it. From the store, not the resident
    // log: hydration starts at the last compaction boundary, and the first prompt is usually
    // behind it, so a resident log would title a compacted session by some later prompt while
    // `session/list` names the first.
    let title_sent = Arc::new(std::sync::atomic::AtomicBool::new(false));
    maybe_emit_session_title(&cx, &session_id, &title_sent, summary.title.clone());
    let entry = SessionEntry {
        resident: runtime.resident,
        title_sent,
        frontend,
    };
    state.sessions.write().await.insert(session_id_str, entry);

    // Refresh the palette + advertise the current mode set: the editor was reopened, so its UI
    // starts blank.
    let modes = build_mode_state(&permission);
    let config_options = build_config_options(&state.shared, &permission, Some(session_uuid)).await;
    emit_available_commands(&cx, &session_id, &state.shared.skills).await;

    responder.respond(
        LoadSessionResponse::new()
            .modes(modes)
            .config_options(config_options),
    )
}
/// How many sessions one `session/list` page holds.
pub(super) const SESSION_LIST_PAGE: u32 = 50;

/// Where `session/list` says a session is when its row records no directory.
pub(super) fn listing_fallback_cwd() -> PathBuf {
    // Fallback for a row carrying no `cwd`, which an import produces when the archive omits it or
    // names one that is not a directory here. The process cwd matches what the agent would use for
    // relative-path resolution if the client picked one of these to load. That is better than
    // refusing to surface them. One whose path is not valid Unicode cannot be sent, and falls back
    // as one that cannot be read does.
    std::env::current_dir()
        .ok()
        .filter(|directory| meka_base::workspace::is_unicode(directory))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// One row of `session/list`, in `fallback_cwd` when the row records no directory.
pub(super) fn session_info(
    summary: meka_store::SessionSummary,
    fallback_cwd: &std::path::Path,
) -> SessionInfo {
    let cwd = summary.cwd.unwrap_or_else(|| fallback_cwd.to_path_buf());
    let mut info = SessionInfo::new(summary.id.to_string(), cwd).updated_at(summary.updated_at);
    if !summary.additional_roots.is_empty() {
        info = info.additional_directories(summary.additional_roots);
    }
    if !summary.title.is_empty() {
        info = info.title(summary.title);
    }
    info
}
/// `session/list`: paginated index of persisted sessions, filtered by cwd when the client asks.
/// Sub-agent sessions are excluded; they're internal audit rows, not user-facing conversations.
pub(super) async fn handle_list_sessions(
    state: Arc<ServerState>,
    request: ListSessionsRequest,
    responder: agent_client_protocol::v1::Responder<ListSessionsResponse>,
) -> Result<(), agent_client_protocol::Error> {
    let cwd_filter = request.cwd.as_deref().map(meka_base::workspace::cwd_filter);
    let cursor = request.cursor.as_deref();
    let (rows, next_cursor) = match state
        .shared
        .store
        .list_sessions(SESSION_LIST_PAGE, cursor, &meka_store::SessionFilter {
            cwd: cwd_filter.clone(),
            ..Default::default()
        })
        .await
    {
        Ok(pair) => pair,
        // Through the classifier: a `Database` failure's `Display` names the store's own path,
        // which is the operator's to read in the log rather than the editor's.
        Err(error) => {
            return responder
                .respond_with_error(acp_error_for(&error, state.shared.relay_provider_errors()));
        }
    };
    let fallback_cwd = listing_fallback_cwd();
    let sessions = rows
        .into_iter()
        .map(|summary| session_info(summary, &fallback_cwd))
        .collect::<Vec<_>>();

    let mut response = ListSessionsResponse::new(sessions);
    if let Some(token) = next_cursor {
        response = response.next_cursor(token);
    }
    responder.respond(response)
}
/// `session/resume`: adopt an existing session as active without replaying. Used when the client
/// already has the history in its UI and just wants the agent to pick up the conversation context.
pub(super) async fn handle_resume_session(
    state: Arc<ServerState>,
    request: ResumeSessionRequest,
    responder: agent_client_protocol::v1::Responder<ResumeSessionResponse>,
    cx: ConnectionTo<Client>,
) -> Result<(), agent_client_protocol::Error> {
    let session_id_str = request.session_id.0.as_ref().to_string();
    let session_uuid = match parse_session_id(&session_id_str) {
        Ok(uuid) => uuid,
        Err(error) => return responder.respond_with_error(error),
    };

    meka_base::sync::lock(&state.released).remove(&session_id_str);
    if state.sessions.read().await.contains_key(&session_id_str) {
        return responder.respond_with_error(already_loaded());
    }

    let cwd = match meka_base::workspace::accept_cwd(&request.cwd) {
        Ok(cwd) => cwd,
        Err(error) => return responder.respond_with_error(acp_error_for(&error, false)),
    };
    if let Err(error) = validate_additional_roots(&request.additional_directories) {
        return responder.respond_with_error(error);
    }

    // Before the lock, and before any of the writes below, for the reason `session/load` gives:
    // the builder's refusal arrives after the side effects on a session the caller may not drive.
    //
    // Through the shared predicate rather than `summary.parent_id`, so the two doors cannot drift
    // and so an imported sub-agent with no surviving parent is refused here too.
    if let Err(error) =
        crate::host::refuse_a_spawned_session(&state.shared.store, Some(session_uuid)).await
    {
        return responder.respond_with_error(build_failure_error(
            "failed to read session",
            &anyhow::Error::from(error),
            state.shared.relay_provider_errors(),
        ));
    }

    // Locked, then read, as `session/load` does and for the same reason.
    let (session_lock, summary) = match state.shared.store.open_session_row(session_uuid).await {
        Ok(opened) => opened,
        Err(error) => return responder.respond_with_error(acp_error_for(&error, false)),
    };

    let session_id: SessionId = session_id_str.clone().into();

    // The level and switch the row records, clamped to this configuration, as `session/load`
    // reads them and for the same reason.
    let permission = state
        .shared
        .config
        .enabled_permissions
        .admit_recorded(summary.permission, &format!("session {session_uuid}"))
        .unwrap_or(state.shared.config.permission);
    let runtime = match build_session_runtime(
        &state.shared,
        state.link(cx.clone(), session_id.clone()),
        session_uuid,
        cwd.clone(),
        request.additional_directories.clone(),
        permission,
        summary.approvals,
        crate::host::Opening::Hydrate,
        super::frontend::EditorThread::Inherited,
        session_lock,
        Arc::clone(&state.inbox_wake),
    )
    .await
    {
        Ok(runtime) => runtime,
        Err(error) => {
            return responder.respond_with_error(build_failure_error(
                "failed to build session runtime",
                &error,
                state.shared.relay_provider_errors(),
            ));
        }
    };

    // Written after the build, for the reason `session/load` gives at length: the builder's own
    // refusals arrive after this handler's, and a resume refused for one of them had already moved
    // the session's `cwd` and roots. As there, a failed `cwd` or roots write is warned about and
    // the resume goes on; the error arm answers only what `record_session_change` refuses.
    if let Err(error) = crate::host::record_session_change(
        &state.shared.store,
        session_uuid,
        reopened_workspace(&summary, &cwd, &request.additional_directories),
    )
    .await
    {
        runtime
            .resident
            .release(state.shared.mcp_manager.as_ref())
            .await;
        return responder.respond_with_error(acp_error_for(&error, false));
    }

    let permission = runtime.resident.cells().permission.clone();
    let frontend = Arc::clone(&runtime.frontend);
    // The row already knows the session's first words, so the title is pushed once now, sharing
    // the flag with the entry so a later prompt won't re-emit it. From the store, not the resident
    // log: hydration starts at the last compaction boundary, and the first prompt is usually
    // behind it, so a resident log would title a compacted session by some later prompt while
    // `session/list` names the first.
    let title_sent = Arc::new(std::sync::atomic::AtomicBool::new(false));
    maybe_emit_session_title(&cx, &session_id, &title_sent, summary.title.clone());
    let seed = context_seed(runtime.resident.cells());
    let entry = SessionEntry {
        resident: runtime.resident,
        title_sent,
        frontend: Arc::clone(&frontend),
    };
    state.sessions.write().await.insert(session_id_str, entry);

    let modes = build_mode_state(&permission);
    let config_options = build_config_options(&state.shared, &permission, Some(session_uuid)).await;
    emit_available_commands(&cx, &session_id, &state.shared.skills).await;
    frontend.emit(seed).await;

    responder.respond(
        ResumeSessionResponse::new()
            .modes(modes)
            .config_options(config_options),
    )
}
/// Delete a fork whose runtime could not be built, so a failed `session/fork` doesn't leave a full
/// copy of the conversation in the database under an id the client was never told.
///
/// `session/new` has the same failure shape but leaves its row behind; there the orphan is an empty
/// session, whereas a fork's is an entire transcript, and an auto-retrying client would multiply it
/// on every attempt. Best-effort: a failed cleanup is worth a warning, not a second error replacing
/// the one the client needs to see.
pub(super) async fn discard_failed_fork(state: &Arc<ServerState>, session_uuid: uuid::Uuid) {
    discard_unusable_session(state, session_uuid, "session/fork").await;
}

/// Delete a row this door created and then could not put a session behind. Left standing, it
/// shows in every listing forever with no conversation and no way to have been used.
///
/// Through the guarded door. The row's lock has gone by the time this runs, into the builder that
/// dropped it or never taken at all, and `meka -c` in another process can take the newest root in
/// that gap; the plain door would then cascade the row away under a session that process is
/// running. The guarded one refuses, and the row stays with whoever holds it.
pub(super) async fn discard_unusable_session(
    state: &Arc<ServerState>,
    session_uuid: uuid::Uuid,
    door: &str,
) {
    match state
        .shared
        .store
        .delete_session_unless_attached(session_uuid)
        .await
    {
        Ok(_) => tracing::info!("{door}: discarded unusable session {session_uuid}"),
        Err(error) => {
            tracing::warn!("{door}: failed to discard unusable session {session_uuid}: {error}")
        }
    }
}
/// The refusal of a fork of `source`, a sub-agent's session as `terms` say, whose copy would be
/// a sub-agent's too.
pub(super) fn fork_of_a_sub_agent(
    terms: &meka_store::SpawnTerms,
    source: uuid::Uuid,
) -> agent_client_protocol::Error {
    let remedy = match terms.parent {
        Some(_) => ", so a copy of it cannot be driven; continue it with `agent_followup` there",
        None => ", so a copy of it cannot be driven",
    };
    invalid_params_error(format!("{}{remedy}", terms.describe(source)))
}
/// Say in the log that the `mcpServers` a `door` was sent are not used: MCP servers come from
/// `config.toml`.
pub(super) fn ignore_client_mcp_servers(
    door: &str,
    servers: &[agent_client_protocol::v1::schema::McpServer],
) {
    if !servers.is_empty() {
        let provided = servers.len();
        tracing::warn!(
            "{door}: ignoring {provided} client-provided mcpServers; MCP servers come from \
             config.toml"
        );
    }
}
/// `session/fork`: copy an existing session's conversation into a new session and adopt the copy as
/// active. The source is left open and untouched.
///
/// **UNSTABLE** in the protocol: gated behind the SDK's `unstable_session_fork` feature and subject
/// to change.
///
/// Shaped like [`handle_resume_session`], with one difference that matters: ACP models fork as a
/// session-*creation* request, so `cwd` and `additionalDirectories` come from the request rather
/// than the source session, and may legitimately differ from it.
pub(super) async fn handle_fork_session(
    state: Arc<ServerState>,
    request: ForkSessionRequest,
    responder: agent_client_protocol::v1::Responder<ForkSessionResponse>,
    cx: ConnectionTo<Client>,
) -> Result<(), agent_client_protocol::Error> {
    let source_uuid = match parse_session_id(request.session_id.0.as_ref()) {
        Ok(uuid) => uuid,
        Err(error) => return responder.respond_with_error(error),
    };

    let cwd = match meka_base::workspace::accept_cwd(&request.cwd) {
        Ok(cwd) => cwd,
        Err(error) => return responder.respond_with_error(acp_error_for(&error, false)),
    };
    if let Err(error) = validate_additional_roots(&request.additional_directories) {
        return responder.respond_with_error(error);
    }

    // Before the copy, for the reason `crate::host::http::handlers::sessions::fork_session` refuses
    // there: a fork of a sub-agent is a sibling under the same parent, so the copy is a sub-agent
    // too and `build_session_runtime` below refuses to build it. That refusal is correct but
    // arrives far too late to say anything useful: it is reported as an *internal* error, for
    // something the caller got wrong, and it names the copy's id, which the client has never seen
    // and which `discard_failed_fork` has already deleted by the time it reads it.
    //
    // `spawn_terms` and not the parent link, so the same rows the builders refuse are refused
    // here, an imported sub-agent among them.
    match state.shared.store.spawn_terms(source_uuid).await {
        Ok(Some(terms)) => {
            return responder.respond_with_error(fork_of_a_sub_agent(&terms, source_uuid));
        }
        // Not this door's refusal to make: `fork_session_locked` answers an unknown id below.
        Ok(None) => {}
        Err(error) => return responder.respond_with_error(acp_error_for(&error, false)),
    }

    // Locked before the copy's row exists. Otherwise a sweep between the two takes the copy, this
    // handler locks the vanished id successfully, `load_events` returns empty, and the editor is
    // handed a silently blank fork. See `Store::fork_session_locked`, which also holds the source
    // still: a source this editor has open is this process's own, so the store is told rather than
    // asked, and one it does not have open is probed, so a session another process is mid-turn on
    // is refused rather than copied half-written.
    //
    // Told only once it stands still. A turn persists its prompt before the provider answers, so
    // a source this editor is prompting, copied mid-turn, ends on a prompt nothing answered: the
    // very copy the probe refuses another process. `try_lock` as the profile option does, since
    // blocking on a turn here is the deadlock `session/close` documents. Held across the copy, so
    // the idle sweep cannot release the entry, and its file lock with it, between this answer and
    // the copy.
    let resident = state
        .sessions
        .read()
        .await
        .get(request.session_id.0.as_ref())
        .cloned();
    let (source_still, source_lock) = match &resident {
        Some(entry) => match entry.conversation.try_lock() {
            Ok(still) => (Some(still), meka_store::SourceLock::HeldByCaller),
            Err(_) => {
                return responder.respond_with_error(acp_error_for(
                    &MekaError::TurnInFlight {
                        doing: "fork the session",
                    },
                    false,
                ));
            }
        },
        None => (None, meka_store::SourceLock::Probe),
    };
    let (forked, forked_lock) = match state
        .shared
        .store
        .fork_session_locked(
            source_uuid,
            meka_store::ForkOverrides {
                cwd: Some(cwd.clone()),
                // Always `Some`: per the spec an omitted or empty list means "no additional roots
                // are activated", which is an override to none rather than a request to inherit.
                additional_roots: Some(request.additional_directories.clone()),
                token_id: None,
            },
            source_lock,
        )
        .await
    {
        Ok(Some(pair)) => pair,
        Ok(None) => {
            return responder.respond_with_error(acp_error_for(
                &MekaError::SessionNotFound(source_uuid),
                false,
            ));
        }
        Err(error) => return responder.respond_with_error(acp_error_for(&error, false)),
    };
    // The copy has committed, so the source is free to move again while the copy's runtime is
    // built below.
    drop(source_still);

    let session_uuid = forked.id;
    let session_id_str = session_uuid.to_string();
    let session_id: SessionId = session_id_str.clone().into();

    let session_lock = match forked_lock {
        Ok(lock) => lock,
        Err(error) => {
            discard_failed_fork(&state, session_uuid).await;
            return responder.respond_with_error(acp_error_for(&error, false));
        }
    };

    // The copy's row carries the source's level and switch; the runtime is seeded from them so the
    // fork runs under what it copied, with a level this configuration no longer enables dropping to
    // the default as on every other door.
    let (permission, approvals, title) = match state.shared.store.session_info(session_uuid).await {
        Ok(Some(copied)) => (
            state
                .shared
                .config
                .enabled_permissions
                .admit_recorded(copied.permission, &format!("session {session_uuid}"))
                .unwrap_or(state.shared.config.permission),
            copied.approvals,
            Some(copied.title),
        ),
        Ok(None) => {
            tracing::warn!("session/fork: the copy {session_uuid} has no row to read");
            (
                state.shared.config.permission,
                state.shared.config.approvals,
                None,
            )
        }
        Err(error) => {
            tracing::warn!("session/fork: failed to read the copy's row {session_uuid}: {error}");
            (
                state.shared.config.permission,
                state.shared.config.approvals,
                None,
            )
        }
    };
    let runtime = match build_session_runtime(
        &state.shared,
        state.link(cx.clone(), session_id.clone()),
        session_uuid,
        cwd,
        request.additional_directories.clone(),
        permission,
        approvals,
        crate::host::Opening::Hydrate,
        super::frontend::EditorThread::Inherited,
        session_lock,
        Arc::clone(&state.inbox_wake),
    )
    .await
    {
        Ok(runtime) => runtime,
        Err(error) => {
            discard_failed_fork(&state, session_uuid).await;
            return responder.respond_with_error(build_failure_error(
                "failed to build session runtime",
                &error,
                state.shared.relay_provider_errors(),
            ));
        }
    };

    ignore_client_mcp_servers("session/fork", &request.mcp_servers);

    let permission = runtime.resident.cells().permission.clone();
    let frontend = Arc::clone(&runtime.frontend);
    // The copied history already carries the first user message, so the title is known now.
    // The copy's row names the source's first words; see `session/load` for why the row and not
    // the resident log. A row that could not be read above leaves the resident log as the only
    // holder, and the words it has are better than none.
    let title = match title {
        Some(title) => title,
        None => runtime.resident.conversation.lock().await.title(),
    };
    let title_sent = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let seed = context_seed(runtime.resident.cells());
    let checklist = runtime.resident.cells().checklist.get();
    let entry = SessionEntry {
        resident: runtime.resident,
        title_sent: Arc::clone(&title_sent),
        frontend: Arc::clone(&frontend),
    };
    state.sessions.write().await.insert(session_id_str, entry);

    tracing::info!("session/fork: {source_uuid} forked into {session_uuid}");

    // Everything about the copy follows the response, which is what tells the client its id: a
    // notification for an id it does not know yet is dropped. The checklist the build announced
    // went out before it, so it is said again here.
    let modes = build_mode_state(&permission);
    let config_options = build_config_options(&state.shared, &permission, Some(session_uuid)).await;
    let responded = responder.respond(
        ForkSessionResponse::new(session_id.clone())
            .modes(modes)
            .config_options(config_options),
    );
    maybe_emit_session_title(&cx, &session_id, &title_sent, title);
    emit_available_commands(&cx, &session_id, &state.shared.skills).await;
    if !checklist.items.is_empty() {
        frontend
            .emit(meka_base::frontend::FrontendEvent::ChecklistUpdated {
                items: checklist.items,
            })
            .await;
    }
    frontend.emit(seed).await;
    responded
}
/// How many of a session's newest log rows `session/load` replays: an editor renders what it is
/// handed whole, with no paging back for more.
const REPLAY_ROWS: usize = 2_000;

/// The log `session/load` replays: its newest rows with images inlined, the session's stretches
/// that say what a rewind took back ([`meka_store::Store::rewound`]), and the place the first
/// compaction among the rows has in the session's count of them. A failed read replays nothing
/// rather than failing the load, which the resident session has already passed.
async fn replay_log(
    store: &meka_store::Store,
    session: uuid::Uuid,
) -> (Vec<meka_store::LogRow>, Vec<meka_store::Rewound>, u64) {
    let page = match store.log_page_before(session, None, REPLAY_ROWS).await {
        Ok(page) => page,
        Err(error) => {
            tracing::warn!("failed to read the log for the replay: {error}");
            return (Vec::new(), Vec::new(), 1);
        }
    };
    let rewound = store.rewound(session).await.unwrap_or_else(|error| {
        tracing::warn!("failed to read what rewinds took back, for the replay: {error}");
        Vec::new()
    });
    let mut rows = page.rows;
    let mut events: Vec<meka_base::conversation::Event> =
        rows.iter().map(|row| row.event.clone()).collect();
    match store.inline_blobs(&mut events).await {
        Ok(()) => {
            for (row, event) in rows.iter_mut().zip(events) {
                row.event = event;
            }
        }
        Err(error) => tracing::warn!("failed to read the images for the replay: {error}"),
    }
    let shown = rows
        .iter()
        .filter(|row| {
            matches!(
                row.event,
                meka_base::conversation::Event::CompactBoundary { .. }
            )
        })
        .count() as u64;
    let total = store.count_compactions(session).await.unwrap_or(shown);
    (rows, rewound, total.saturating_sub(shown).saturating_add(1))
}

/// `session/close`: remove a session from the active map. Cancels any in-flight prompt for that
/// session before removing it from the map so the agent loop unwinds. Detaches the session's tool
/// registry from the MCP manager so live `tools/list_changed` updates stop targeting it.
pub(super) async fn handle_close_session(
    state: Arc<ServerState>,
    request: CloseSessionRequest,
    responder: agent_client_protocol::v1::Responder<CloseSessionResponse>,
) -> Result<(), agent_client_protocol::Error> {
    let session_id_str = request.session_id.0.as_ref().to_string();
    let session_uuid = match parse_session_id(&session_id_str) {
        Ok(uuid) => uuid,
        Err(error) => return responder.respond_with_error(error),
    };
    let was_released = meka_base::sync::lock(&state.released).remove(&session_id_str);
    let removed = state.sessions.write().await.remove(&session_id_str);
    let Some(entry) = removed else {
        // Released by the idle sweep, and now closed: nothing is left to tear down.
        if was_released {
            return responder.respond(CloseSessionResponse::new());
        }
        return responder.respond_with_error(acp_error_for(
            &MekaError::SessionNotFound(session_uuid),
            false,
        ));
    };
    // Fire cancel via the sibling cell first; it never blocks on the conversation mutex (which an
    // in-flight prompt may hold for the whole turn).
    entry.cancel.cancel(meka_base::turn::CancelReason::Client);
    // Waits on the conversation mutex, which an in-flight prompt holds for the whole turn. That is
    // safe only because the handler is `cx.spawn`ed: on the dispatch loop it would starve the very
    // response the turn is waiting for. The cancel above does not make the wait short either --
    // `file_read` and the `fs/*` delegates do not observe the token -- so this genuinely blocks
    // until the turn ends, off the loop, which is the correct place to do it.
    drop(entry.conversation.lock().await);
    let stopped = entry.release(state.shared.mcp_manager.as_ref()).await;
    if stopped > 0 {
        tracing::info!("session/close signaled {stopped} running background task(s) to stop");
    }
    // The inner Arcs live until any in-flight prompt's lock guard drops; the agent loop sees the
    // cancel and returns. The map entry is gone, so further requests for this session id error.
    drop(entry);
    responder.respond(CloseSessionResponse::new())
}
/// The refusal for a mode id naming no enabled level, listing the levels the picker offers.
pub(super) fn unknown_level(
    given: &str,
    permission: &meka_base::permission::SharedPermission,
) -> String {
    meka_base::text::unknown_name(
        "permission level",
        given,
        permission.enabled().iter().map(|level| level.to_string()),
    )
}
/// `session/set_mode`: switch the active session to a different permission level. Validates against
/// the configured enabled set; levels outside it become JSON-RPC errors rather than silently
/// failing. On success, emit `current_mode_update` so every connected client (the picker UI)
/// reflects the new state.
pub(super) async fn handle_set_session_mode(
    state: Arc<ServerState>,
    request: SetSessionModeRequest,
    responder: agent_client_protocol::v1::Responder<SetSessionModeResponse>,
    cx: ConnectionTo<Client>,
) -> Result<(), agent_client_protocol::Error> {
    let session_id_str = request.session_id.0.as_ref().to_string();
    let session_uuid = match parse_session_id(&session_id_str) {
        Ok(uuid) => uuid,
        Err(error) => return responder.respond_with_error(error),
    };
    let entry = match state
        .resident_or_reopened(&cx, &session_id_str, session_uuid)
        .await
    {
        Some(Ok(entry)) => entry,
        Some(Err(error)) => return responder.respond_with_error(error),
        None => {
            return responder.respond_with_error(acp_error_for(
                &MekaError::SessionNotFound(session_uuid),
                false,
            ));
        }
    };
    let permission = match parse_mode_id(request.mode_id.0.as_ref()) {
        Some(permission) => permission,
        None => {
            return responder.respond_with_error(invalid_params_error(unknown_level(
                request.mode_id.0.as_ref(),
                &entry.cells().permission,
            )));
        }
    };
    // No runtime mutex acquired: `SharedPermission` is `Arc<AtomicU8>` and the frontend cell holds
    // the connection. A user's mid-turn level change takes effect on the next tool-call permission
    // probe without waiting for the in-flight turn to finish.
    if let Err(error) = entry.cells().permission.try_set(permission) {
        return responder.respond_with_error(acp_error_for(&error, false));
    }
    // Persisted alongside the in-memory cell, as `PATCH /v1/sessions/{id}` does: the scheduler's
    // live gate re-check reads the session *row* and nothing else, and `session/list` reports it.
    //
    // In-memory first: the change the user asked for has already taken effect on the next tool
    // call, and what a failed write costs is `record_session_change`'s to decide.
    if let Err(error) = crate::host::record_session_change(
        &state.shared.store,
        session_uuid,
        meka_store::SessionPatch {
            permission: Some(permission),
            ..Default::default()
        },
    )
    .await
    {
        return responder.respond_with_error(acp_error_for(&error, false));
    }
    // The canonical id for the level that was set, not the string the client sent: an editor ticks
    // its mode picker by comparing `currentMode` against the ids advertised in `availableModes`.
    send_session_update(
        &entry.frontend.connection,
        &entry.frontend.session_id,
        SessionUpdate::CurrentModeUpdate(CurrentModeUpdate::new(mode_id_for(permission))),
    );
    // The same change again for clients reading `configOptions` rather than `modes`. Both are
    // advertised, so both have to be kept current or the two pickers disagree about the level the
    // session is at.
    emit_config_options(&state, &entry, Some(session_uuid)).await;
    responder.respond(SetSessionModeResponse::new())
}
/// The approvals switch `value` sets, refused when it is not a boolean.
pub(super) fn approvals_value(
    value: &agent_client_protocol::v1::schema::SessionConfigOptionValue,
) -> Result<bool, agent_client_protocol::Error> {
    value
        .as_bool()
        .ok_or_else(|| invalid_params_error("the approvals option takes a boolean value"))
}
/// The value id a picker's `value` names, refused when it is not one.
pub(super) fn option_value(
    value: &agent_client_protocol::v1::schema::SessionConfigOptionValue,
) -> Result<String, agent_client_protocol::Error> {
    value
        .as_value_id()
        .map(|value| value.0.as_ref().to_string())
        .ok_or_else(|| {
            invalid_params_error("the permission, profile and project options take a string value")
        })
}
/// The refusal of a configuration option named `unknown`, which is none of the session's.
pub(super) fn unknown_option(unknown: &str) -> agent_client_protocol::Error {
    invalid_params_error(meka_base::text::unknown_name(
        "configuration option",
        unknown,
        [
            PERMISSION_CONFIG_ID,
            PROFILE_CONFIG_ID,
            PROJECT_CONFIG_ID,
            APPROVALS_CONFIG_ID,
        ],
    ))
}
/// `session/set_config_option`: the `configOptions` counterpart to `session/set_mode`, which is how
/// a client changes the session's profile or its approvals switch.
///
/// The permission option does the same three things `session/set_mode` does -- set the cell, record
/// the row, push a `current_mode_update` -- so a client driving either one gets the same result and
/// both pickers agree. It does not *call* that handler: this one answers with the refreshed
/// `configOptions` list rather than pushing it, which is the response shape the method has.
pub(super) async fn handle_set_session_config_option(
    state: Arc<ServerState>,
    request: SetSessionConfigOptionRequest,
    responder: agent_client_protocol::v1::Responder<SetSessionConfigOptionResponse>,
    cx: ConnectionTo<Client>,
) -> Result<(), agent_client_protocol::Error> {
    let session_id_str = request.session_id.0.as_ref().to_string();
    let session_uuid = match parse_session_id(&session_id_str) {
        Ok(uuid) => uuid,
        Err(error) => return responder.respond_with_error(error),
    };
    let entry = match state
        .resident_or_reopened(&cx, &session_id_str, session_uuid)
        .await
    {
        Some(Ok(entry)) => entry,
        Some(Err(error)) => return responder.respond_with_error(error),
        None => {
            return responder.respond_with_error(acp_error_for(
                &MekaError::SessionNotFound(session_uuid),
                false,
            ));
        }
    };
    // The switch is a boolean where the two pickers take a value id, so it is read first and on
    // its own.
    if request.config_id.0.as_ref() == APPROVALS_CONFIG_ID {
        let approvals = match approvals_value(&request.value) {
            Ok(approvals) => approvals,
            Err(error) => return responder.respond_with_error(error),
        };
        entry.cells().permission.set_approvals(approvals);
        // The row, for the same readers as the level: a resume from any surface.
        if let Err(error) = crate::host::record_session_change(
            &state.shared.store,
            session_uuid,
            meka_store::SessionPatch {
                approvals: Some(approvals),
                ..Default::default()
            },
        )
        .await
        {
            return responder.respond_with_error(acp_error_for(&error, false));
        }
        let options =
            build_config_options(&state.shared, &entry.cells().permission, Some(session_uuid))
                .await;
        return responder.respond(SetSessionConfigOptionResponse::new(options));
    }
    let value = match option_value(&request.value) {
        Ok(value) => value,
        Err(error) => return responder.respond_with_error(error),
    };

    match request.config_id.0.as_ref() {
        PERMISSION_CONFIG_ID => {
            let Some(permission) = parse_mode_id(&value) else {
                return responder.respond_with_error(invalid_params_error(unknown_level(
                    &value,
                    &entry.cells().permission,
                )));
            };
            if let Err(error) = entry.cells().permission.try_set(permission) {
                return responder.respond_with_error(acp_error_for(&error, false));
            }
            // The row matters here for the same reason it does in `session/set_mode`: a scheduled
            // gate is re-checked against it, and `session/list` reports it.
            if let Err(error) = crate::host::record_session_change(
                &state.shared.store,
                session_uuid,
                meka_store::SessionPatch {
                    permission: Some(permission),
                    ..Default::default()
                },
            )
            .await
            {
                return responder.respond_with_error(acp_error_for(&error, false));
            }
            // `modes` is still advertised, so its picker has to hear about a change made through
            // the other one.
            send_session_update(
                &entry.frontend.connection,
                &entry.frontend.session_id,
                SessionUpdate::CurrentModeUpdate(CurrentModeUpdate::new(mode_id_for(permission))),
            );
        }
        PROFILE_CONFIG_ID => {
            // The profile as configured. Picking one through the picker moves the session to that
            // bundle entire, which is the only thing a provider selection can mean now that a
            // profile is indivisible.
            let resolved = match crate::host::resolve_profile_switch(&state.shared, &value).await {
                Ok(resolved) => resolved,
                Err(error) => {
                    return responder.respond_with_error(build_failure_error(
                        "failed to resolve the profile",
                        &anyhow::Error::from(error),
                        state.shared.relay_provider_errors(),
                    ));
                }
            };
            // Unlike permission, which lives in an atomic the tool-call path reads live, the
            // provider is owned by the `Agent` behind the runtime mutex. An in-flight prompt holds
            // that mutex for the whole turn, and blocking the dispatch loop on it is the deadlock
            // `session/close` documents; `try_lock` turns the wait into a refusal, the one the
            // prompt handler gives a second prompt. Taken ahead of the row write, so a switch
            // refused for a turn in flight leaves the row where it was.
            let Ok(_turn_exclusive) = entry.conversation.try_lock() else {
                return responder.respond_with_error(acp_error_for(
                    &MekaError::TurnInFlight {
                        doing: "switch profile",
                    },
                    false,
                ));
            };
            // The row first, so a write that fails leaves the session on the profile it was
            // already recorded against rather than on one no later resume would resolve.
            if let Err(error) =
                crate::host::record_profile_switch(&state.shared.store, session_uuid, &resolved)
                    .await
            {
                return responder.respond_with_error(build_failure_error(
                    "failed to record the profile",
                    &error,
                    state.shared.relay_provider_errors(),
                ));
            }
            entry.agent.set_provider(resolved);
        }
        PROJECT_CONFIG_ID => {
            // The empty id is the "No project" entry; a name is checked against the file before
            // anything moves.
            let project = if value.is_empty() {
                None
            } else {
                match crate::host::resolve_project_switch(&state.shared, &value).await {
                    Ok(project) => Some(project),
                    Err(error) => {
                        return responder.respond_with_error(build_failure_error(
                            "failed to resolve the project",
                            &error,
                            state.shared.relay_provider_errors(),
                        ));
                    }
                }
            };
            // Refused under a running turn for the reason the profile is: the memories a turn
            // sees are read at its start, and moving the tier under it would file what it writes
            // somewhere its context does not show.
            let Ok(_turn_exclusive) = entry.conversation.try_lock() else {
                return responder.respond_with_error(acp_error_for(
                    &MekaError::TurnInFlight {
                        doing: "switch project",
                    },
                    false,
                ));
            };
            if let Err(error) = crate::host::record_project_switch(
                &state.shared.store,
                session_uuid,
                project.as_deref(),
            )
            .await
            {
                return responder.respond_with_error(build_failure_error(
                    "failed to record the project",
                    &error,
                    state.shared.relay_provider_errors(),
                ));
            }
            entry.agent.set_project(project);
        }
        unknown => return responder.respond_with_error(unknown_option(unknown)),
    }

    let options =
        build_config_options(&state.shared, &entry.cells().permission, Some(session_uuid)).await;
    responder.respond(SetSessionConfigOptionResponse::new(options))
}
/// Build a fresh [`BuiltSession`] from the process-wide [`crate::host::SharedDeps`]. Called from
/// `session/new`, `session/load`, `session/resume` and `session/fork`. Each follows the same shape:
/// 1. Construct the per-session `AcpFrontend` bound to this connection + session id.
/// 2. Build a per-session `SharedPermission` cell seeded from config defaults.
/// 3. Build the per-session `Agent` via [`crate::host::build_session_agent`], which also attaches
///    its registry to the MCP manager.
/// 4. Bundle the agent, the conversation and the frontend.
#[allow(
    clippy::too_many_arguments,
    reason = "each door passes what it alone knows; a parameter struct would be built once per door"
)]
pub(super) async fn build_session_runtime(
    shared: &Arc<crate::host::SharedDeps>,
    link: super::frontend::AcpClientLink,
    session_uuid: uuid::Uuid,
    cwd_path: PathBuf,
    additional_roots: Vec<PathBuf>,
    // The level and switch the session starts at: the configured defaults for `session/new`, and
    // what the row records for a session reopened or copied, so the runtime is seeded with the
    // level it runs at rather than corrected after the fact.
    permission: Permission,
    approvals: bool,
    opening: crate::host::Opening,
    // What the editor already shows of the session, which decides the ids its tool calls go
    // under.
    thread: super::frontend::EditorThread,
    session_lock: meka_base::fs::FileLock,
    inbox_wake: Arc<tokio::sync::Notify>,
) -> anyhow::Result<BuiltSession> {
    let cwd = SharedCwd::new(cwd_path);
    // `--additional-workspace-directory` is a flag on the process the editor launched, so it
    // belongs to every session that process serves, not only the screen's. Merged into the live
    // handle and deliberately not into the persisted row: the row is what `session/load` hands back
    // to the client as its `additionalDirectories`, and reporting a folder the client never asked
    // for would misdescribe its own request to it.
    let roots = SharedRoots::new(
        additional_roots
            .into_iter()
            .chain(
                shared
                    .config
                    .request
                    .additional_workspace_directories
                    .iter()
                    .cloned(),
            )
            .collect(),
    );
    let permission = SharedPermission::new(permission, shared.config.enabled_permissions)
        .with_approvals(approvals);

    // Created here rather than beside the `SessionEntry` so the frontend and the entry share one
    // cell: the entry's cancel handler writes it, the frontend's client round-trips read it.
    let cancel = crate::host::CancelCell::notifying(inbox_wake);
    let acp_frontend = Arc::new(AcpFrontend::new(link, cwd.clone(), cancel.clone(), thread));
    let frontend: Arc<dyn Frontend> = acp_frontend.clone();

    let resident = crate::host::open_session(
        shared,
        session_uuid,
        crate::host::SessionSpec {
            session_id: Some(session_uuid),
            permission: permission.clone(),
            frontend,
            cwd: cwd.clone(),
            roots: roots.clone(),
            read_only_roots: SharedRoots::new(
                shared
                    .config
                    .request
                    .additional_readable_directories
                    .clone(),
            ),
            context_tokens: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            context_overhead: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            context_window: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            project: None,
            resolved: None,
        },
        opening,
        session_lock,
        cancel.clone(),
    )
    .await?;

    Ok(BuiltSession {
        resident,
        frontend: acp_frontend,
    })
}

#[cfg(test)]
mod tests;
