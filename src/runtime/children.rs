//! Child sessions as agents their parent's call builds and runs: a worker is created, built
//! and run inside the `agent_spawn` or `agent_followup` call that asked for it.

use std::sync::Arc;

use async_trait::async_trait;
use futures::future::BoxFuture;
use meka_agent::Agent;
use meka_base::{
    config::InstructionAccess,
    conversation::Conversation,
    error::{MekaError, Result},
};
use meka_tools::{
    ToolRegistry,
    session::AgentOptions,
    subagent::{
        AgentSpawnTool, ChildEnding, ChildSessions, ChildTerms, SUBAGENT_ABSOLUTE_MAX_DEPTH,
        StartedChild, SubagentSpec, ToolBuilderParams, WorkerWorkspace, register_subagent_tools,
        worker_binding,
    },
};
use uuid::Uuid;

/// [`ChildSessions`] as workers built by [`build_subagent`] and run inside the call that asked for
/// them.
pub(crate) struct ChildAgents;

#[async_trait]
impl ChildSessions for ChildAgents {
    async fn start(
        &self,
        parent: &ToolBuilderParams,
        parent_session: Uuid,
        terms: ChildTerms,
        task: meka_base::conversation::ContentBlock,
        call: &meka_tools::ToolContext,
    ) -> Result<StartedChild> {
        let turn = spawn_turn(task)?;

        // Resolved before the row is written, so a name this installation does not configure, or a
        // profile whose provider cannot be built, refuses the spawn and leaves nothing behind.
        let binding = worker_binding(parent, terms.spec.profile.as_deref(), "agent_spawn").await?;
        let spec_json = encoded_spec(&terms.spec)?;

        let (sub_session_id, sub_session_lock) =
            create_worker_session(parent, parent_session, &terms, spec_json, &binding).await?;
        let built = build_subagent(
            parent,
            &terms.spec,
            WorkerPlacement {
                workspace: terms.workspace,
                binding,
            },
            parent_session,
            sub_session_id,
            "agent_spawn",
            call,
        )
        .await;
        let sub_agent = unless_built(&parent.materials.store, sub_session_id, built).await?;
        // Registered for the whole of the run, lock or no lock: a sub-agent is never a resident
        // session of any host, so this is what a session record answers `turn_in_flight` from.
        // Taken after the build, which installs the worker's feed, so a record that says the
        // worker is running never names a feed that is not yet there to read, and here rather
        // than in the run, so a listing made the moment a detached call returns says so too.
        let running = parent.materials.core.running_subagents.run(
            sub_session_id,
            meka_tools::session::SubagentRun::Spawned,
            &sub_agent.cells().profile,
        );
        Ok(StartedChild {
            id: sub_session_id,
            run: Box::new(
                move |context: meka_tools::ToolContext| -> BoxFuture<'static, ChildEnding> {
                    Box::pin(async move {
                        // Bound rather than discarded, so they last the whole of the worker's turn.
                        let _sub_session_lock = sub_session_lock;
                        let _running = running;
                        // Run the sub-agent's single turn via the shared `Agent::run_turn` path.
                        // Conversation persistence (user message, assistant messages, tool results)
                        // happens inside `run_turn` against the sub-session, so the audit trail is
                        // identical to the root agent's. Silent rendering and the omitted MCP gate
                        // are baked into the options via `new_subagent`. Every request the
                        // sub-agent makes is attributed as one (`Attribution::subagent`, from its
                        // role), which the Claude OAuth billing header reports as
                        // `cc_is_subagent=true;`.
                        let mut messages = Conversation::new();
                        let outcome = sub_agent
                            .run_turn(
                                &mut messages,
                                turn,
                                meka_agent::TurnCancellation::child_of(
                                    &context.cancellation,
                                    meka_base::turn::CancelReason::Parent,
                                ),
                            )
                            .await;
                        ChildEnding {
                            outcome: outcome.map(|outcome| outcome.stop_reason),
                            last_text: messages.last_assistant_text(),
                        }
                    })
                },
            ),
        })
    }

    async fn follow_up(
        &self,
        parent: &ToolBuilderParams,
        parent_session: Uuid,
        child: Uuid,
        terms: ChildTerms,
        prompt: String,
        call: &meka_tools::ToolContext,
    ) -> Result<StartedChild> {
        let turn = follow_up_turn(prompt)?;

        let pinned = pinned_profile(parent, child, &terms.spec).await?;
        let worker_lock = lock_worker(parent, child)?;
        let binding = worker_binding(parent, pinned.as_deref(), "agent_followup").await?;
        let sub_agent = build_subagent(
            parent,
            &terms.spec,
            WorkerPlacement {
                workspace: terms.workspace,
                binding,
            },
            parent_session,
            child,
            "agent_followup",
            call,
        )
        .await?;
        // After the build, for the reason `agent_spawn` registers after its own.
        let running = parent.materials.core.running_subagents.run(
            child,
            meka_tools::session::SubagentRun::Resumed,
            &sub_agent.cells().profile,
        );

        let mut messages = worker_conversation(parent, child).await?;
        record_follow_up(parent, child, &sub_agent, terms.permission).await?;

        Ok(StartedChild {
            id: child,
            run: Box::new(
                move |context: meka_tools::ToolContext| -> BoxFuture<'static, ChildEnding> {
                    Box::pin(async move {
                        // Bound rather than discarded, so they last the whole of the worker's turn.
                        let _worker_lock = worker_lock;
                        let _running = running;
                        let outcome = sub_agent
                            .run_turn(
                                &mut messages,
                                turn,
                                meka_agent::TurnCancellation::child_of(
                                    &context.cancellation,
                                    meka_base::turn::CancelReason::Parent,
                                ),
                            )
                            .await;
                        ChildEnding {
                            outcome: outcome.map(|outcome| outcome.stop_reason),
                            last_text: messages.last_assistant_text(),
                        }
                    })
                },
            ),
        })
    }
}

// The steps of a spawn and a follow-up, one function each.

/// The first turn of a spawned worker, which says `task`.
pub(super) fn spawn_turn(
    task: meka_base::conversation::ContentBlock,
) -> Result<meka_agent::TurnInput> {
    meka_agent::TurnInput::sent(vec![task], Vec::new()).map_err(|empty| MekaError::ToolExecution {
        tool_name: "agent_spawn".to_string(),
        message: empty.to_string(),
    })
}

/// The turn of a follow-up, which says `prompt`.
pub(super) fn follow_up_turn(prompt: String) -> Result<meka_agent::TurnInput> {
    meka_agent::TurnInput::from_parts(prompt, Vec::new()).map_err(|empty| {
        MekaError::ToolExecution {
            tool_name: "agent_followup".to_string(),
            message: empty.to_string(),
        }
    })
}

/// A spawn's terms as the worker's row records them.
pub(super) fn encoded_spec(spec: &SubagentSpec) -> Result<String> {
    serde_json::to_string(spec).map_err(|error| MekaError::ToolExecution {
        tool_name: "agent_spawn".to_string(),
        message: format!("failed to encode sub-agent spec: {error}"),
    })
}

/// The spawned worker's own session: its row, written under `terms` and the spec they encode as
/// `spec_json`, on the profile `binding` names, and its lock, which is none when it could not be
/// taken.
pub(super) async fn create_worker_session(
    parent: &ToolBuilderParams,
    parent_session: Uuid,
    terms: &ChildTerms,
    spec_json: String,
    binding: &meka_provider::ResolvedProfile,
) -> Result<(Uuid, Option<meka_base::fs::FileLock>)> {
    // Create the sub-agent's own DB session, linked back to the parent via `parent_session_id`.
    // Cascade-on-delete in `delete_session` sweeps it when the parent is removed.
    let (sub_session_id, sub_session_lock) = parent
        .materials
        .store
        .create_child_session(
            parent_session,
            Some(terms.workspace.cwd.get()),
            terms.spec.additional_workspace_directories.clone(),
            Some(spec_json),
            // The level the worker runs at, on the row like every other session's, so the row
            // answers for it wherever a row is read.
            terms.permission.to_string(),
            // The same binding `build_subagent` is handed a moment later, so the row this
            // writes and the provider the worker is built on cannot come apart.
            binding.profile.clone(),
            // The parent's live project, which the worker's own cell is seeded from.
            parent.cells.project.get().unwrap_or_default(),
        )
        .await
        .map_err(|error| MekaError::ToolExecution {
            tool_name: "agent_spawn".to_string(),
            message: format!("failed to create sub-agent session: {error}"),
        })?;
    // Held for the whole of the worker's run, which takes it over. Unlocked, a
    // sub-agent's row can be taken by a concurrent `meka session remove --all` and its
    // conversation cascaded away mid-turn. A failure to claim is a warning rather than a
    // refusal, matching the root agent's own creation path: the id is one nobody else can be
    // holding, so the only way here is a filesystem problem, and refusing to spawn over that
    // would break installations that work today.
    let sub_session_lock = match sub_session_lock {
        Ok(lock) => Some(lock),
        Err(error) => {
            tracing::warn!("sub-agent session {sub_session_id} is running unlocked: {error}");
            None
        }
    };
    tracing::info!("spawning sub-agent {sub_session_id} for parent {parent_session}");
    Ok((sub_session_id, sub_session_lock))
}

/// The spawned worker `built` on the row `sub_session_id`, or the error its build failed with once
/// that row is rolled back.
pub(super) async fn unless_built(
    store: &meka_store::Store,
    sub_session_id: Uuid,
    built: Result<Agent>,
) -> Result<Agent> {
    // The last step that can fail before the worker exists in its own right. Nothing here is
    // reachable in practice (the web client is built from config the root already used, and a
    // fresh registry cannot collide), but the row is already on disk, so a failure would leave
    // a childless session that `agent_list` advertises and `agent_followup` would resume into
    // an empty conversation. Roll it back rather than rely on the failure staying unreachable.
    //
    // Deliberately *not* extended to the worker's turn, which comes after: once the worker has
    // started, a provider error or a cancellation leaves a real conversation the parent may still
    // want to read or follow up on, and deleting that would discard work.
    match built {
        Ok(agent) => Ok(agent),
        Err(error) => {
            if let Err(cleanup) = store.delete_session(sub_session_id).await {
                tracing::warn!(
                    "failed to build sub-agent {sub_session_id} and then failed to remove its \
                     session row: {cleanup}"
                );
            }
            Err(error)
        }
    }
}

/// The profile a followed-up worker's row names when its spawn pinned one, `None` when it follows
/// its parent.
pub(super) async fn pinned_profile(
    parent: &ToolBuilderParams,
    child: Uuid,
    spec: &SubagentSpec,
) -> Result<Option<String>> {
    // A pinned worker runs on what its row names, which its spawn wrote and only an explicit
    // act has moved since. Read here rather than off the spec so such an act is
    // honored.
    if !spec.is_pinned() {
        return Ok(None);
    }
    Ok(Some(
        parent
            .materials
            .store
            .recorded_profile(child)
            .await
            .map_err(|error| MekaError::ToolExecution {
                tool_name: "agent_followup".to_string(),
                message: format!("failed to read the profile of sub-agent '{child}': {error}"),
            })?
            .ok_or_else(|| MekaError::ToolExecution {
                tool_name: "agent_followup".to_string(),
                message: format!(
                    "sub-agent '{child}' records no profile, so it cannot be resumed \
                     safely. Spawn a new one."
                ),
            })?,
    ))
}

/// The followed-up worker's lock, refused while another turn holds it.
pub(super) fn lock_worker(
    parent: &ToolBuilderParams,
    child: Uuid,
) -> Result<meka_base::fs::FileLock> {
    // Held for this turn, as `agent_spawn` holds it for the spawn. A follow-up runs a full turn
    // against a row nothing else claims, so without this the worker would sit unlocked for
    // seconds to minutes and a concurrent `meka session remove --all` could take it and cascade
    // the conversation away mid-run.
    //
    // Taken ahead of the build and the hydration, so the conversation this turn loads is
    // the one the lock protects: a spawn still finishing would otherwise commit its last events
    // between the load and the lock, and the follow-up would continue from a copy without them.
    //
    // A refusal here, where spawn only warns, and the asymmetry is the point: spawn's id is
    // brand new, so a failure can only be a filesystem problem, while this id already exists
    // and a refusal genuinely means somebody else is running a turn on this worker. Two turns
    // interleaved into one conversation is the thing the lock is for.
    parent
        .materials
        .store
        .lock_session(child)
        .map_err(|error| match error {
            // The holder is a turn on this worker: its spawn or follow-up detached with
            // `background: true`, still running. The model wants to reach it, and the door for
            // that is the inbox, not a second turn.
            MekaError::SessionLocked(_) => still_running(child),
            error => MekaError::ToolExecution {
                tool_name: "agent_followup".to_string(),
                message: format!("cannot follow up on sub-agent {child}: {error}"),
            },
        })
}

/// What a follow-up on `child` is refused with while a turn of it runs.
pub(super) fn still_running(child: Uuid) -> MekaError {
    MekaError::ToolExecution {
        tool_name: "agent_followup".to_string(),
        message: format!(
            "sub-agent '{child}' is still running; reach it with `agent_steer` until it finishes."
        ),
    }
}

/// The followed-up worker's recorded conversation.
pub(super) async fn worker_conversation(
    parent: &ToolBuilderParams,
    child: Uuid,
) -> Result<Conversation> {
    // Rehydrate the worker's own conversation through the door every resume uses.
    // `from_events` arms the resume notice, and it is left armed deliberately: every
    // follow-up really is a fresh registry and a fresh read tracker, so the
    // worker is being told something true each time rather than a stale banner.
    parent
        .materials
        .store
        .load_conversation(child)
        .await
        .map_err(|error| MekaError::ToolExecution {
            tool_name: "agent_followup".to_string(),
            message: format!("failed to load sub-agent conversation: {error}"),
        })
}

/// Bring the followed-up worker's row up to what `sub_agent`, its build for this turn, runs on, at
/// `permission`.
pub(super) async fn record_follow_up(
    parent: &ToolBuilderParams,
    child: Uuid,
    sub_agent: &Agent,
    permission: meka_base::permission::Permission,
) -> Result<()> {
    // The row has to follow the build, for the reason `agent_spawn` writes it from the same
    // binding: an unpinned worker runs on the parent's profile now, and a follow-up after a
    // `/profile` switch would otherwise bill an account the worker's row does not
    // name, so every reader (`meka session list`, `GET /v1/sessions`, `session export`, a
    // later resume) would disagree with what ran.
    //
    // And it has to follow the lock and the hydration, immediately ahead of the turn: written
    // earlier, a follow-up the lock then refused, or whose conversation could not be loaded,
    // would have moved the row onto a profile the worker never ran on.
    //
    // Read off the built agent rather than the live cell a second time. The cell is what
    // `build_subagent` consulted, but a repin landing in the gap (`/profile`, `PATCH
    // /v1/sessions/{id}`, ACP's `session/set_config_option`) would make the second read a
    // different answer, and the row would name a profile this turn is not running on.
    //
    // The row is the billing record, so a write that fails fails the call: the policy every
    // host applies to a profile through `record_session_change`, which nothing below the hosts
    // can reach.
    //
    // The level rides along for the reason `agent_spawn` writes it: the row answers for the
    // worker wherever a row is read, and `effective_permission` reads the spec, not the row, so
    // the row can follow the live answer without the recorded grant moving.
    let ran_on = sub_agent.profile();
    parent
        .materials
        .store
        .update_session(child, meka_store::SessionPatch {
            profile: Some(ran_on.clone()),
            // The project the same way: the worker reads it off its parent's cell at each
            // follow-up, as it reads the profile, so the row says which tier this turn's
            // memories were filed in.
            project: Some(sub_agent.project().unwrap_or_default()),
            permission: Some(permission),
            ..Default::default()
        })
        .await
        .map_err(|error| MekaError::ToolExecution {
            tool_name: "agent_followup".to_string(),
            message: format!("failed to record that sub-agent {child} runs on '{ran_on}': {error}"),
        })?;
    Ok(())
}

/// Where a worker runs: the workspace its door resolved and the profile it is bound to, from
/// [`worker_binding`]. One value because the door decides both before the build, and they describe
/// the same worker.
pub(super) struct WorkerPlacement {
    pub(super) workspace: WorkerWorkspace,
    pub(super) binding: meka_provider::ResolvedProfile,
}

/// [`build_worker`] under what a worker its parent's call runs is given: the parent's frontend
/// wrapped for a sub-agent, and the parent's own port for the workers it spawns in turn.
async fn build_subagent(
    params: &ToolBuilderParams,
    spec: &SubagentSpec,
    placement: WorkerPlacement,
    parent_session_id: Uuid,
    sub_session_id: Uuid,
    tool_name: &'static str,
    // The call that spawns the worker: its tool-use id, so the worker's own tool calls roll up
    // into that call's display, and the prompt it answers, so the worker's requests bill to it.
    call: &meka_tools::ToolContext,
) -> Result<Agent> {
    // Wrap so approval prompts surface in the parent's UI while emits stay silent (the sub-agent's
    // output flows back as the result of the call that asked for it, not as live notifications).
    // The one exception is the sub-agent's tool calls, which are rolled up into that call's own
    // display so a long run is not an opaque spinner, hence the tool-call id, while that display is
    // live.
    let sub_frontend: Arc<dyn meka_base::frontend::Frontend> = params.cells.frontend.for_subagent(
        Arc::clone(&params.cells.frontend),
        sub_session_id,
        call.tool_call_id.clone(),
        call.live_call_id().is_some(),
    );
    build_worker(
        params,
        spec,
        placement,
        parent_session_id,
        sub_session_id,
        tool_name,
        call,
        sub_frontend,
        params.children.clone(),
    )
    .await
}

/// Build the worker described by `spec`: its tool registry, its inherited MCP toolset, its own
/// `agent_spawn` when the recursion budget allows, its system prompt, and the `Agent` over all of
/// it.
///
/// Shared by `agent_spawn` and `agent_followup` on purpose. The two differ only in where the spec
/// comes from (freshly built vs. read off the session row) and what conversation the agent is
/// handed (empty vs. rehydrated). Anything that drifted between two copies of this would be a
/// follow-up that quietly runs under different terms than the spawn did, which is the exact failure
/// the spec exists to prevent.
///
/// `params` supplies the *ambient* collaborators (provider, caches, store), `sub_frontend` and
/// `children` where the worker's events and its own workers go, and `spec` supplies every
/// restriction. `params.memory_access` is deliberately not read here: the
/// spec's copy is authoritative, because config may have changed since the spawn.
#[allow(
    clippy::too_many_arguments,
    reason = "`build_subagent`'s seven, and the two it decides for a worker of its own"
)]
pub(super) async fn build_worker(
    params: &ToolBuilderParams,
    spec: &SubagentSpec,
    placement: WorkerPlacement,
    parent_session_id: Uuid,
    sub_session_id: Uuid,
    tool_name: &'static str,
    // The call that spawns the worker: the prompt it answers, so the worker's requests bill to it.
    call: &meka_tools::ToolContext,
    // Where the worker's prompts, progress and every other event go.
    sub_frontend: Arc<dyn meka_base::frontend::Frontend>,
    // The port the worker's own `agent_spawn` and `agent_followup` start their workers through.
    children: Arc<dyn ChildSessions>,
) -> Result<Agent> {
    let WorkerPlacement { workspace, binding } = placement;
    // The parent's live handle, not a snapshot of its level. Taking a `Permission` here is what
    // let a worker outlive its parent's downgrade: the value was read once and frozen into a fresh
    // atomic, so nothing the user did afterwards could reach the running child.
    let parent_permission = &params.cells.permission;
    // A worker's window comes off `binding` inside `Agent::new_subagent`, not from
    // `params.parent_options`, which was cloned when the session was assembled and cannot hear
    // about a switch. Taking the provider from one and the window from the other would have a
    // worker talk to a 32k profile while auto-compacting against the 1M one the session had left.
    let parent_options = params.parent_options.clone();
    let sub_shared_perm = spec.shared_permission_bounded(parent_permission);
    let tool_scope = spec.tool_scope();
    // Resolved once: it feeds both this worker's system prompt and what its own children can be
    // given. `None` here is what makes nesting self-enforcing: a worker that was not granted the
    // instructions has no copy to pass on, so the restriction propagates through the data rather
    // than through a check every future call site has to remember.
    let memory_access = spec.granted_memory();
    let granted_instructions = match spec.instructions {
        InstructionAccess::Inherit => params.parent_options.user_instructions.clone(),
        InstructionAccess::None => None,
    };
    // A fresh, private checklist so the worker's `checklist_*` calls don't touch the parent's.
    // Empty here; the worker's first turn reads it back from its own conversation, so a
    // follow-up still owes what the worker left open.
    let sub_checklist = meka_base::checklist::SharedChecklist::default();
    let sub_shared_session_id = meka_tools::session::SharedSessionId::new(Some(sub_session_id));
    // The worker's own cells: its clamped permission, the directory and roots it was handed, a
    // session of its own, fresh gauges, and a profile seeded from its binding. A
    // worker has no prompt gauge and no session entry watching it, and it never switches, so
    // nothing outside needs the handle. The write fence and the shell sandbox are both built from
    // `roots` by `register_core_tools`, so a bounded worker's boundary is what these cells say.
    let sub_cells = meka_tools::session::SessionCells {
        permission: sub_shared_perm.clone(),
        cwd: workspace.cwd,
        roots: workspace.roots,
        read_only_roots: workspace.read_only_roots,
        read_boundary: workspace.read_boundary,
        network: workspace.network,
        session_id: sub_shared_session_id,
        project: meka_tools::session::SharedProject::new(params.cells.project.get()),
        checklist: sub_checklist,
        profile: meka_provider::PublishedProfile::detached(&binding),
        context_tokens: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        context_reserved: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        context_overhead: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        background_tasks: meka_tools::background::BackgroundTasks::default(),
        frontend: sub_frontend,
        // Fresh per worker for the same reason the id is: a lock belongs to the session that
        // was created, and every agent creates at most its own.
        session_lock: meka_store::SessionLockSlot::default(),
        pending_compaction: meka_tools::session::PendingCompaction::default(),
    };

    // A follow-up rebuilds the worker over a row that recorded what the provider last measured
    // for it; a spawn's row recorded nothing yet and leaves the fresh gauge alone.
    sub_cells
        .seed_context_tokens(&params.materials.store, sub_session_id)
        .await;

    let sub_registry = ToolRegistry::build_for_subagent(
        &params.materials,
        &sub_cells,
        meka_tools::RegistryScope {
            tool_scope: tool_scope.clone(),
            memory_access,
            parent_session_id: if spec.inherited_scratchpad.is_empty() {
                None
            } else {
                Some(parent_session_id)
            },
            inherited_scratchpad_names: spec.inherited_scratchpad.clone(),
            // The worker's own options inherit both (`Agent::new_subagent`), so its reads are sized
            // against the same line its compaction fires at.
            context_ceiling_percent: params.parent_options.context_ceiling_percent,
            auto_compact: params.parent_options.auto_compact,
        },
    )
    .map_err(|error| MekaError::ToolExecution {
        tool_name: tool_name.to_string(),
        message: format!("failed to build sub-agent tool registry: {error}"),
    })?;

    // Inherit the parent's MCP toolset, minus anything the spec denies (the install reads the
    // denials back off the registry). Skipped silently when no MCP manager is attached (no servers
    // configured) or when the parent's servers are still Pending / Failed. Non-spawning and
    // idempotent.
    if let Some(weak) = params.materials.mcp_manager.as_ref() {
        // Upgrade only if the manager is still alive. If the parent's `meka acp` process is
        // mid-shutdown, the Arc may already be gone. Skip silently.
        if let Some(manager) = weak.upgrade() {
            meka_tools::mcp_adapter::install_on_worker_registry(&manager, &sub_registry).await;
        }
    }

    // Grant the sub-agent its own `agent_spawn` when its recursion budget allows, so it can
    // orchestrate a team of its own. Registered here (before the tool catalog is snapshotted for
    // the system prompt below) and outside `build_for_subagent`, mirroring the root registration in
    // `assemble_agent_with`. Two counters bound nesting: `remaining_depth` is the soft,
    // `max_depth`-tunable budget; `absolute_depth` is the hard cap that guarantees termination.
    // The three lifecycle tools ride the same gate: a worker that cannot spawn has no children to
    // list, follow up on, or delete.
    let allow_nested_spawn =
        spec.remaining_depth >= 1 && spec.absolute_depth < SUBAGENT_ABSOLUTE_MAX_DEPTH;
    if allow_nested_spawn {
        let child_params = ToolBuilderParams {
            materials: params.materials.clone(),
            cells: meka_tools::session::SessionCells {
                // A pinned worker's children default to its pinned profile, so the choice holds
                // through the subtree. Otherwise the *parent's* handle, not a snapshot of what it
                // currently holds: a switch the user makes later must reach the whole subtree's
                // future spawns, not just its first level.
                profile: if spec.is_pinned() {
                    sub_cells.profile.clone()
                } else {
                    params.cells.profile.clone()
                },
                ..sub_cells.clone()
            },
            root_session: params.root_session.clone(),
            // The worker's own granted level, not its parent's. `params.memory_access` is what the
            // spawning agent holds, so letting the spread supply it would let a worker grant its
            // children up to its parent's level rather than its own, reaching through a child
            // what it was denied directly. The deny lists come from `spec` for the same reason.
            memory_access,
            config_scope: params.config_scope.clone(),
            // Both ceilings for whatever this worker spawns in turn. `parent_options` carries the
            // instruction text, so overwriting it with the grant is what stops a worker handing a
            // grandchild something it was not given itself.
            parent_options: AgentOptions {
                user_instructions: granted_instructions.clone(),
                ..parent_options.clone()
            },
            children,
        };
        register_subagent_tools(&sub_registry, AgentSpawnTool {
            // The worker's own (already clamped) permission is the ceiling for anything it spawns,
            // so a downgrade the parent made reaches the whole subtree.
            parent_permission: sub_shared_perm.clone(),
            tool_builder_params: child_params,
            inherited_scope: tool_scope,
            remaining_depth: spec.remaining_depth,
            absolute_depth: spec.absolute_depth,
        })?;
    }

    let available = meka_agent::prompt::AvailableTools::new(sub_registry.registered_tool_names());
    let sub_system_prompt = build_subagent_system_prompt(
        meka_agent::prompt::SystemPromptInputs {
            sandboxed_shell: parent_options.sandboxed_shell,
            user_instructions: granted_instructions.as_deref(),
            one_shot: parent_options.one_shot,
            background: sub_registry.background_enabled().then(|| {
                meka_agent::prompt::BackgroundTools {
                    task_list: available.is_available("task_list"),
                    task_cancel: available.is_available("task_cancel"),
                }
            }),
            scheduling: available.is_available("schedule_create"),
            auto_compact: parent_options.auto_compact,
            turn_retention: parent_options.turn_retention,
            conversation_search: available.is_available("conversation_search"),
            conversation_read: available.is_available("conversation_read"),
            memory_write: available.is_available("memory_write"),
        },
        &available,
        &spec.inherited_scratchpad,
    );

    // A worker two levels down names the worker that spawned it, the way Claude Code's nested
    // sub-agent names its parent; the root is no agent in that sense and is not named.
    let parent_agent_id = (spec.absolute_depth >= 2)
        .then(|| params.cells.session_id.get())
        .flatten()
        .map(meka_provider::WorkerIdentity::agent_id_for);
    Ok(Agent::new_subagent(
        &params.materials,
        sub_cells,
        sub_registry,
        &parent_options,
        sub_system_prompt,
        meka_agent::WorkerLineage {
            prompt_id: call.prompt_id,
            parent_agent_id,
            root_session_id: params.root_session.get(),
        },
    ))
}

/// A worker's role and granted standing instructions. Live state uses the same per-turn renderer as
/// the root.
fn build_subagent_system_prompt(
    inputs: meka_agent::prompt::SystemPromptInputs<'_>,
    available: &meka_agent::prompt::AvailableTools,
    inherited_scratchpad: &[String],
) -> String {
    let has_instructions = inputs
        .user_instructions
        .map(str::trim)
        .is_some_and(|text| !text.is_empty());
    let mut prompt = meka_agent::prompt::build_system_prompt(inputs);
    prompt.push_str(
        "\n## Assignment\n\n\
         You were spawned by a parent agent, which receives your final reply as a report; nothing \
         you ask is answered before then. Your conversation, checklist and scratchpad entries are \
         private; filesystem changes are shared within your granted workspace.",
    );
    if has_instructions {
        prompt.push_str(" The standing instructions above address the parent's user.");
    }
    prompt.push('\n');
    if !inherited_scratchpad.is_empty() {
        prompt.push_str("\n## Inherited scratchpad entries\n\n");
        prompt.push_str(
            "These parent entries are read-only; use different names for your own entries.\n",
        );
        if available.is_available("scratchpad_read") {
            prompt
                .push_str("Use `scratchpad_read` to read their contents before relying on them.\n");
        }
        for name in inherited_scratchpad {
            prompt.push_str(&format!("- {name}\n"));
        }
    }
    prompt
}

#[cfg(test)]
mod tests;
