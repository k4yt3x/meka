//! Assembling a session: the dependencies every session on this process shares, building an agent
//! for a fresh or resumed session, opening and releasing it, switching its provider, and the
//! resume-time reconciliation of what its row recorded.

use super::*;
#[cfg(test)]
pub(crate) use crate::runtime::assembly::{
    EXPIRY_SWEEP_INTERVAL, assemble_agent, session_stats_for,
};
#[cfg(feature = "serve")]
#[allow(
    unused_imports,
    reason = "no host names `InstallationFailure`, `InstructionsFailure`, `ServeFailure` or \
              `ServedServers` through this module; step 5.1 removes them with the old path"
)]
pub(crate) use crate::runtime::assembly::{
    HostServing, InstallationFailure, InstructionsFailure, ServeFailure, ServedServers, Unservable,
};
#[allow(
    unused_imports,
    reason = "no host names `resume_working_directory` or `shutdown_mcp_manager` through this \
              module; step 5.1 removes them with the old path"
)]
pub(crate) use crate::runtime::assembly::{
    RetentionWindows, SessionSpec, SharedDeps, build_session_agent, build_shared_deps,
    hydrate_conversation, refuse_a_spawned_session, resolve_profile_switch,
    resume_working_directory, shutdown_mcp_manager, spawn_expiry_sweeper, sweep_expired,
};

/// Whether a host may repeat an upstream's own response text to its caller: `[serve]
/// relay_provider_errors`, on unless the operator turned it off.
///
/// One reading of the key for both hosts that answer a caller over a wire. `meka serve` resolves it
/// once into [`crate::host::http::config::ResolvedServeConfig`] and `meka acp` asks per failure, so
/// stating the default in each of them is how the two came to be able to disagree about what a
/// deployment configured to withhold actually withholds. The screen and `--oneshot` never consult
/// it: their reader is the operator.
pub(crate) fn relay_provider_errors(serve: Option<&meka_base::config::ServeConfig>) -> bool {
    serve
        .and_then(|serve| serve.relay_provider_errors)
        .unwrap_or(true)
}
/// Move a session's agent onto whatever its row currently names, before a turn runs on it.
///
/// **The row is the carrier, and the only one.** A host's own profile switch moves the agent
/// itself, but the row is the billing record, and a turn that ran on another profile than the
/// row names would bill an account the record does not. Another Meka process may move a resident
/// row without its lock, as `meka profile rename` moves every row on the name, and a hand-edit may
/// too, so the row is read where the data is read, on every host's turn doors, the out-of-band
/// ones included, and a turn cannot run on, and bill, a profile the row has left.
///
/// Cheap when nothing has changed: one indexed row read and a comparison, with no resolution at
/// all unless the two differ. Must be called under the conversation lock, which is what makes
/// "the agent this turn is about to use" the thing being moved.
#[allow(
    dead_code,
    reason = "no host on the old path calls it; step 5.1 removes it with the old path"
)]
pub(crate) async fn apply_recorded_profile(
    shared: &SharedDeps,
    agent: &meka_agent::Agent,
    session_id: uuid::Uuid,
) -> anyhow::Result<()> {
    let Some(recorded) = shared.store.recorded_profile(session_id).await? else {
        // No row, so nothing names a profile to move to. Reachable only for a session deleted
        // from under a live entry; its turn is going to fail on the write either way.
        return Ok(());
    };
    if recorded == agent.profile() {
        return Ok(());
    }
    let profile = recorded.clone();
    let resolved = meka_provider::resolved_profile(&shared.providers, recorded).await?;
    agent.set_provider(resolved);
    tracing::info!("moved session {session_id} onto profile '{profile}'");
    Ok(())
}
/// Move a session's agent onto the project its row currently names, before a turn runs on it,
/// for the reason [`apply_recorded_profile`] gives: the row is the carrier, and a turn that ran
/// under another project would file its memories in a tier the record does not name. A project
/// the store no longer has is refused by name, as a profile the file lacks is.
#[allow(
    dead_code,
    reason = "no host on the old path calls it; step 5.1 removes it with the old path"
)]
pub(crate) async fn apply_recorded_project(
    shared: &SharedDeps,
    agent: &meka_agent::Agent,
    session_id: uuid::Uuid,
) -> anyhow::Result<()> {
    let Some(recorded) = shared.store.recorded_project(session_id).await? else {
        return Ok(());
    };
    let recorded = (!recorded.is_empty()).then_some(recorded);
    if recorded == agent.project() {
        return Ok(());
    }
    if let Some(name) = &recorded {
        shared.store.require_project(name).await?;
    }
    agent.set_project(recorded.clone());
    match recorded {
        Some(project) => tracing::info!("moved session {session_id} onto project '{project}'"),
        None => tracing::info!("moved session {session_id} off its project"),
    }
    Ok(())
}
/// Both of a row's bindings, applied ahead of a turn: the one call every turn door makes, so no
/// door applies the profile and forgets the project.
#[allow(
    dead_code,
    reason = "no host on the old path calls it; step 5.1 removes it with the old path"
)]
pub(crate) async fn apply_recorded_bindings(
    shared: &SharedDeps,
    agent: &meka_agent::Agent,
    session_id: uuid::Uuid,
) -> anyhow::Result<()> {
    apply_recorded_profile(shared, agent, session_id).await?;
    apply_recorded_project(shared, agent, session_id).await
}

/// What [`ResidentSession::release`] does, for an agent that never became a session: a screen that
/// exits before its first turn has a lock slot, a registry and a cancel cell to let go of, and no
/// id.
#[allow(
    dead_code,
    reason = "no host on the old path calls it; step 5.1 removes it with the old path"
)]
pub(crate) async fn release_agent(
    agent: &Agent,
    cancel: &CancelCell,
    mcp_manager: Option<&Arc<meka_mcp::McpClientManager>>,
) -> usize {
    // A release that still finds a turn is one a client asked for (`session/close`, a screen
    // leaving); a shutdown stops every turn as the server's own ahead of releasing anything.
    cancel.cancel(meka_base::turn::CancelReason::Client);
    // Recorded as the session let go of, ahead of the signal, as every bulk stop does: the work
    // would otherwise record its own interruption as a failure.
    let stopped = agent
        .background_tasks()
        .stop_all(
            &agent.store().background_store(),
            meka_base::task::TaskStatus::Interrupted,
        )
        .await;
    if let Some(manager) = mcp_manager {
        meka_tools::mcp_adapter::detach_session_registry(manager, agent.tool_registry()).await;
    }
    stopped
}
/// Where a session's conversation comes from when it is opened.
#[derive(Clone, Copy, PartialEq, Eq)]
#[allow(
    dead_code,
    reason = "no host on the old path calls it; step 5.1 removes it with the old path"
)]
pub(crate) enum Opening {
    /// A row that was just created: nothing to load.
    Fresh,
    /// A row with history: hydrate it, retire what the last owner left running, and drop an
    /// orphaned tool call the provider would reject.
    Hydrate,
}
/// Open session `id` in this process: hydrate its conversation, build its agent and hold its lock.
/// Every host that makes a persisted session resident goes through here, so what it takes to reopen
/// one is decided once: `session/load`, `session/resume` and `session/fork` for ACP, re-attach and
/// `POST /v1/sessions` for HTTP, the screen's `/resume`, and a fresh row through
/// [`Opening::Fresh`].
#[allow(
    dead_code,
    reason = "no host on the old path calls it; step 5.1 removes it with the old path"
)]
pub(crate) async fn open_session(
    shared: &SharedDeps,
    id: uuid::Uuid,
    spec: SessionSpec,
    opening: Opening,
    session_lock: meka_base::fs::FileLock,
    cancel: CancelCell,
) -> anyhow::Result<ResidentSession> {
    let conversation = match opening {
        Opening::Fresh => meka_base::conversation::Conversation::new(),
        Opening::Hydrate => hydrate_conversation(&shared.store, id).await?,
    };
    // Every door that opens a row names its id in the spec it hands over; the row id and the
    // spec's id are one fact, so a caller that lets them drift is a bug, not a case to paper over.
    debug_assert_eq!(
        spec.session_id,
        Some(id),
        "open_session was handed a spec for another id"
    );
    let agent = build_session_agent(shared, spec).await?;
    // The record a client reads next carries the checklist from the agent's cell, which starts
    // empty; the conversation just loaded is what the list is, so the cell reads it now rather
    // than at the first turn.
    agent.hydrate_checklist(&conversation).await;
    Ok(ResidentSession::new(
        id,
        agent,
        conversation,
        cancel,
        session_lock,
    ))
}
/// The project a live session is asked to move onto, refused by name when the store has no such
/// project. The mid-session moves ask this: `/project open`, a resident `PATCH
/// /v1/sessions/{id}` and ACP's `session/set_config_option`; moving off a project needs no
/// resolution.
#[allow(
    dead_code,
    reason = "no host on the old path calls it; step 5.1 removes it with the old path"
)]
pub(crate) async fn resolve_project_switch(
    shared: &SharedDeps,
    name: &str,
) -> anyhow::Result<String> {
    shared.store.require_project(name).await?;
    Ok(name.to_string())
}
/// Record a change a host has already applied to a live session on its row, and decide what a
/// failed write costs.
///
/// The persist-failure policy, applied once for every host; [`Store::update_session`] states it.
/// The level, the approvals switch, the working directory and the roots have moved in this process
/// by the time this runs, so failing the user's command over the write would be worse than a stale
/// row: the failure is warned about, loudly, because another process may still read the old value
/// (a scheduled gate is re-checked against the row, and the next resume opens from it), and the
/// caller continues. The profile is different: the row is the billing record, and a session running
/// on a profile its row does not name bills an account no reader can see. The project is different
/// for a like reason: the row says which tier the session's memories are filed in, and every
/// other process reads it there. The title and the pin are different for the opposite reason: they
/// live on the row and nowhere else, so a write that failed is the whole command failing. A patch
/// carrying any of the four returns the failure, so the door refuses.
///
/// Every door handles the result the same way, surfacing whatever comes back; which patches can
/// fail is this function's to know, not theirs.
pub(crate) async fn record_session_change(
    store: &Store,
    session_id: uuid::Uuid,
    patch: meka_store::SessionPatch,
) -> meka_base::error::Result<()> {
    let must_land = patch.profile.is_some()
        || patch.project.is_some()
        || patch.title.is_some()
        || patch.pinned.is_some();
    let described = patch.to_string();
    match store.update_session(session_id, patch).await {
        Ok(()) => Ok(()),
        Err(error) if must_land => Err(error),
        Err(error) => {
            tracing::warn!("failed to record {described} for session '{session_id}': {error}");
            Ok(())
        }
    }
}
/// Record a switch on the session's row, which is what the next resume and every other process
/// read. Writing what the row already says is skipped: each write bumps `updated_at`, which idle
/// sweeps read, so a client re-sending its current value could keep a session resident forever.
pub(crate) async fn record_profile_switch(
    store: &Store,
    session_id: uuid::Uuid,
    resolved: &meka_provider::ResolvedProfile,
) -> anyhow::Result<()> {
    let recorded = store.recorded_profile(session_id).await?;
    if recorded.as_deref() == Some(resolved.profile.as_str()) {
        return Ok(());
    }
    record_session_change(store, session_id, meka_store::SessionPatch {
        profile: Some(resolved.profile.clone()),
        ..Default::default()
    })
    .await?;
    Ok(())
}
/// Record a project move on the session's row, `None` for off its project, skipping a write of
/// what the row already says for the reason [`record_profile_switch`] gives.
pub(crate) async fn record_project_switch(
    store: &Store,
    session_id: uuid::Uuid,
    project: Option<&str>,
) -> anyhow::Result<()> {
    let recorded = store.recorded_project(session_id).await?;
    if recorded.as_deref() == Some(project.unwrap_or_default()) {
        return Ok(());
    }
    record_session_change(store, session_id, meka_store::SessionPatch {
        project: Some(project.unwrap_or_default().to_string()),
        ..Default::default()
    })
    .await?;
    match project {
        Some(project) => tracing::info!("recorded project '{project}' on session {session_id}"),
        None => tracing::info!("recorded no project on session {session_id}"),
    }
    Ok(())
}
/// [`crate::host::claim_undelivered_outcomes`] for the screen, which reaches these paths before
/// it has a session to claim against.
///
/// Stamped delivered *before* the turn runs, matching the scheduler's own claim and for the same
/// reason: an outcome that reliably wedges the process would otherwise be redelivered on every
/// restart, turning one bad result into a boot loop. Losing one report is the cheaper failure.
#[allow(
    dead_code,
    reason = "no host on the old path calls it; step 5.1 removes it with the old path"
)]
pub(crate) async fn collect_background_outcomes(
    agent: &meka_agent::Agent,
    store: &Store,
    session_id: Option<uuid::Uuid>,
) -> Vec<meka_base::task::BackgroundTask> {
    let Some(session_id) = session_id else {
        return Vec::new();
    };
    crate::host::claim_undelivered_outcomes(agent, store, session_id).await
}
/// What `meka -c` / `-r` resolved to, and the settings the resumed session brings with it.
#[allow(
    dead_code,
    reason = "no host on the old path calls it; step 5.1 removes it with the old path"
)]
pub(crate) struct ResumedSession {
    pub(crate) session_id: Option<uuid::Uuid>,
    pub(crate) messages: meka_base::conversation::Conversation,
    pub(crate) lock: Option<meka_base::fs::FileLock>,
    /// The level this run starts at: the session's recorded one, unless `--permission` asked for
    /// something else, and the configured default for a run that resumed nothing.
    pub(crate) permission: meka_base::permission::Permission,
    /// The approvals switch this run starts with: the row's for a resume, the configured default
    /// for a run that resumed nothing.
    pub(crate) approvals: bool,
    /// The profile `--profile` asked this session to move to, still uncommitted. Carried out
    /// rather than written here because the row must not move until the profile is known to
    /// produce a provider, and that needs a registry this runs before.
    pub(crate) repin: Option<String>,
    /// The level `--permission` asked this session to run at, when it differs from the row's, also
    /// uncommitted and for the same reason: written here, a run that then failed to start left
    /// the row at a level it never ran at, for every other reader of it.
    pub(crate) permission_to_record: Option<meka_base::permission::Permission>,
    /// The project the session of this run is on: `--project` for a fresh session, checked
    /// against the store; a resumed row's own, moved by `--project` where `-r <id>` named it.
    /// What the banner shows and the opening skill is checked against; the build reads a row's
    /// project off the row.
    pub(crate) project: Option<String>,
    /// The project `--project` asked a named session to move onto, still uncommitted like the
    /// profile's repin and written beside it.
    pub(crate) project_repin: Option<String>,
    /// The directory the session recorded, which is where it reopens.
    ///
    /// Carried out rather than applied here because the caller owns the
    /// [`meka_base::workspace::SharedCwd`] and the fallback: `None` here means the row carried no
    /// directory (an imported archive may omit it) and the launch directory decides.
    ///
    /// **A resume never writes this column back.** The recorded directory is the session's, and at
    /// `workspace` it is also the writable boundary; correcting it to whatever shell happened to
    /// start the process would silently widen that boundary to, say, `$HOME`, and would let an
    /// unattended `--oneshot -c` from a unit at `/` repoint a session and every gate it holds.
    /// `meka serve` reads the column this way too ([`crate::runtime::process`]); ACP is
    /// the deliberate exception, because its client passes an authoritative project root per
    /// request.
    pub(crate) cwd: Option<std::path::PathBuf>,
    /// The session to announce as resumed, when `[display].show_session_id_on_resume` asks for
    /// it. The caller prints it, since where a banner goes is the host's business: ahead of the
    /// first prompt on a stream, or as the first item on a screen.
    pub(crate) announce: Option<uuid::Uuid>,
}
#[allow(
    dead_code,
    reason = "no host on the old path calls it; step 5.1 removes it with the old path"
)]
pub(crate) async fn resolve_session_resume(
    store: &Store,
    config: &ResolvedConfig,
) -> anyhow::Result<ResumedSession> {
    // Checked first, whatever the run resumes: a name the store lacks is refused before a lock is
    // taken or a row touched.
    let requested_project = config.request.requested_project.as_deref();
    if let Some(name) = requested_project {
        if name.is_empty() {
            anyhow::bail!("`--project` needs a project name; leave it out for a session on none");
        }
        store.require_project(name).await?;
    }
    let fresh = || ResumedSession {
        permission_to_record: None,
        session_id: None,
        messages: meka_base::conversation::Conversation::new(),
        lock: None,
        permission: config.permission,
        approvals: config.approvals,
        // A run that resumed nothing has no row to repin: the flags become this session's profile
        // when `resolve_session_profile` builds it, and are recorded when the row is created.
        repin: None,
        // The project likewise: the session opens on it and the row records it at creation.
        project: requested_project.map(str::to_string),
        project_repin: None,
        // Nor a directory to reopen: a fresh session starts where the shell is, and records that.
        cwd: None,
        announce: None,
    };
    let resolved = match &config.request.session_resume {
        None => return Ok(fresh()),
        // `--continue` on a store with no sessions yet is not an error: there is simply nothing to
        // pick up, so the run starts fresh. With `--project`, the latest session on that project,
        // or a fresh one on it.
        Some(meka_base::config::SessionResume::Last) => {
            store.last_session_id(requested_project).await?
        }
        Some(meka_base::config::SessionResume::Id(value)) => {
            Some(store.resolve_session_id(value).await?)
        }
        // The pick is made on the screen once it is up; until then there is nothing to resume.
        Some(meka_base::config::SessionResume::Pick) => return Ok(fresh()),
    };
    let Some(id) = resolved else {
        return Ok(fresh());
    };

    // Before the lock, the repin and the permission write. Refusing *after* this function returns
    // covers `--profile`, computed here and committed there, and misses `--permission`, which is
    // committed a few lines down: a run that declines to touch a session would rewrite its recorded
    // level on the way to saying so.
    refuse_a_spawned_session(store, Some(id)).await?;

    // Locked, then read, so the row this run resumes from is the one it now owns.
    let (lock, recorded) = store.open_session_row(id).await?;
    // `--profile` on a resume repins the session rather than applying for this run alone. A
    // per-run override would leave the row disagreeing with the conversation it describes, and the
    // next resume would silently move back; rewriting it keeps the row the answer to "what does
    // this session run on".
    //
    // Only computed here. `apply_session_repin` commits it, once the profile is known to produce a
    // provider.
    let repin = if let Some(requested) = &config.request.requested_profile {
        meka_base::config::require_profile(requested, &config.profiles)?;
        Some(requested.clone())
    } else {
        None
    };
    // `--project` moves a session the user named, and filters a selection Meka made: with `-r
    // <id>` the row is repinned, with `-c` the project chose the session above and the row
    // already says so.
    let project_repin = match &config.request.session_resume {
        Some(meka_base::config::SessionResume::Id(_)) => requested_project.map(str::to_string),
        _ => None,
    };

    // The level the session recorded, unless this run asked for a different one. Every surface
    // resolves permission this way, through one admitter: ACP, the HTTP API, the scheduler's fire
    // door and `meka schedule` read the row and clamp it to `[permissions].enabled`, so a level the
    // operator has since withdrawn drops the session to the configured default rather than granting
    // authority the configuration no longer does. This function is what the screen and `--oneshot`
    // share, so both read the row here; `--oneshot` is the half that matters most, a scripted run
    // whose level silently differing from the one the session was created with has nobody
    // watching it.
    let permission = config.request.requested_permission.or_else(|| {
        config
            .enabled_permissions
            .admit_recorded(recorded.permission, &format!("session {id}"))
    });
    // `--permission` rewrites the row for the reason `/permission` already does: a scheduled gate
    // is re-checked against it, and leaving it stale means another process acts on a level the user
    // has moved away from. Carried out to `record_resume_permission` rather than written here.
    let permission_to_record = config
        .request
        .requested_permission
        .filter(|requested| recorded.permission != Some(*requested));

    let messages = hydrate_conversation(store, id).await?;
    let project = project_repin
        .clone()
        .or_else(|| (!recorded.project.is_empty()).then(|| recorded.project.clone()));
    Ok(ResumedSession {
        session_id: Some(id),
        messages,
        lock: Some(lock),
        permission: permission.unwrap_or(config.permission),
        approvals: recorded.approvals,
        repin,
        permission_to_record,
        project,
        project_repin,
        // Read off the row already loaded above, not fetched again.
        cwd: recorded.cwd,
        announce: config.show_session_id_on_resume.then_some(id),
    })
}
/// Record where `/cd` moved the session, so the row keeps saying where the session is.
///
/// A free function rather than a block inside the host loop because the loop is reachable from a
/// test only through a pseudo-terminal: the screen refuses a piped stdin outright, so what is
/// inline there is verified through `tests/tui_pty.rs` alone.
///
/// The directory has already moved in this process, so a failed write is warned about and the
/// screen continues; [`record_session_change`] states the policy. The consequence is real: this
/// session's next resume, and any scheduled gate it holds, still read the old directory.
#[allow(
    dead_code,
    reason = "no host on the old path calls it; step 5.1 removes it with the old path"
)]
pub(crate) async fn record_session_cwd(
    store: &Store,
    session_id: Option<uuid::Uuid>,
    path: &std::path::Path,
) {
    // No row yet: the directory the first turn creates the session with is read from the same cell
    // `/cd` has already written, so there is nothing to correct.
    let Some(id) = session_id else {
        return;
    };
    if let Err(error) = record_session_change(store, id, meka_store::SessionPatch {
        cwd: Some(path.to_path_buf()),
        ..Default::default()
    })
    .await
    {
        tracing::warn!("{error}");
    }
}
/// Commit a resume's `--profile` repin, ahead of building the agent, which resolves the row.
///
/// The repin and the level a resume asks for are written on opposite sides of the build. The repin
/// goes first, or the agent would be built on the profile the session is leaving; the level goes
/// after, through [`record_resume_permission`], or a start that then fails leaves the row at a
/// level it never ran at. Written together ahead of the build, a resume whose own profile could
/// not produce a provider had moved the level while refusing to run, and a `meka serve` sharing the
/// store authorized the session's gates at the new level.
#[allow(
    dead_code,
    reason = "no host on the old path calls it; step 5.1 removes it with the old path"
)]
pub(crate) async fn commit_resume_repin(
    store: &Store,
    providers: &meka_provider::ProviderRegistry,
    session_id: Option<uuid::Uuid>,
    repin: Option<String>,
    project_repin: Option<String>,
) -> anyhow::Result<()> {
    if let (Some(session_id), Some(profile)) = (session_id, repin) {
        apply_session_repin(store, providers, session_id, profile).await?;
    }
    if let (Some(session_id), Some(project)) = (session_id, project_repin) {
        record_project_switch(store, session_id, Some(&project)).await?;
    }
    Ok(())
}

/// Record a resume's `--permission` on the row, once the agent has been built and the run is
/// known to start. See [`commit_resume_repin`] for why the two halves are split.
#[allow(
    dead_code,
    reason = "no host on the old path calls it; step 5.1 removes it with the old path"
)]
pub(crate) async fn record_resume_permission(
    store: &Store,
    session_id: Option<uuid::Uuid>,
    permission_to_record: Option<meka_base::permission::Permission>,
) {
    let (Some(session_id), Some(requested)) = (session_id, permission_to_record) else {
        return;
    };
    if let Err(error) = record_session_change(store, session_id, meka_store::SessionPatch {
        permission: Some(requested),
        ..Default::default()
    })
    .await
    {
        tracing::warn!("{error}");
    }
}

/// Commit a `--profile` repin, once the profile it names is known to produce a provider.
///
/// The row moves last, deliberately. Writing it first and only then discovering that the profile
/// has no stored credential leaves the session pinned to something that cannot run, and the profile
/// it had is nowhere in the output, so the next plain resume fails the same way with nothing left
/// to name the previous profile. Both other surfaces that offer this switch build the provider
/// before they write: `PATCH /v1/sessions/{id}` and ACP's `session/set_config_option`.
#[allow(
    dead_code,
    reason = "no host on the old path calls it; step 5.1 removes it with the old path"
)]
pub(crate) async fn apply_session_repin(
    store: &Store,
    providers: &meka_provider::ProviderRegistry,
    session_id: uuid::Uuid,
    profile: String,
) -> anyhow::Result<()> {
    let resolved = meka_provider::resolved_profile(providers, profile).await?;
    record_profile_switch(store, session_id, &resolved).await?;
    tracing::info!(
        "moved session {session_id} onto profile '{profile}'",
        profile = resolved.profile
    );
    Ok(())
}

impl SharedDeps {
    /// Whether this host may repeat an upstream's own response text to whoever it is answering.
    ///
    /// [`crate::host::relay_provider_errors`] states the key and its default; this is the reading
    /// every session-facing door takes, since the two long-lived hosts both hold a `SharedDeps` and
    /// the answer must not differ between them.
    #[allow(
        dead_code,
        reason = "no host on the old path asks it; step 5.1 removes it"
    )]
    pub(crate) fn relay_provider_errors(&self) -> bool {
        crate::host::relay_provider_errors(self.config.serve.as_ref())
    }

    /// The default profile, or why there is none, for the host to word. `meka acp` asks this
    /// once at startup; `meka serve` asks it for each session that names no profile, of the
    /// catalog as it stands then.
    #[allow(
        dead_code,
        reason = "no host on the old path calls it; step 5.1 removes it with the old path"
    )]
    pub(crate) fn default_profile(
        &self,
    ) -> std::result::Result<String, meka_base::config::ProfileRefusal> {
        self.providers.catalog().default_profile.clone()
    }
}

#[cfg(test)]
mod tests;
