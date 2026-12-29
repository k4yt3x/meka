//! `agent_spawn` tool: delegates a self-contained research/exploration task to a fresh sub-agent
//! with its own conversation, returning the sub-agent's final report as a single tool result.

use std::{path::PathBuf, sync::Arc};

use async_trait::async_trait;
use meka_base::{
    config::{BuiltinToolFilter, InstructionAccess, MemoryAccess},
    error::{MekaError, Result},
    permission::{EnabledPermissions, Permission, SharedPermission},
    workspace::{
        ParentReach, SharedCwd, SharedRoots, WorkerScope, accept_recorded_worker_scope,
        accept_worker_scope, admit_within_parent_reach,
    },
};
use meka_provider::ToolDefinition;
use uuid::Uuid;

use super::{
    RegistryHandle, ServerListings, Tool, ToolOutput, ToolRegistry, ToolScope,
    util::{optional_str, string_or_list},
};
use crate::session::AgentOptions;

/// Hard ceiling on sub-agent nesting depth, independent of the tunable `[subagents].max_depth`
/// budget. Guarantees recursion always terminates even if an agent re-grants `max_depth` at every
/// level: no agent nested deeper than this is given a `agent_spawn` tool, so the tree can never
/// exceed this height.
pub const SUBAGENT_ABSOLUTE_MAX_DEPTH: usize = 16;

/// What starts and resumes a worker for `agent_spawn` and `agent_followup`, and steers and deletes
/// one for `agent_steer` and `agent_delete`. Implemented by the layer above the agent, which owns
/// sessions, so the tools name neither the agent nor the system prompt. A start or a resume
/// answers once the child is ready to run and before its turn starts: the call that asked records
/// the child's id first.
#[async_trait]
pub trait ChildSessions: Send + Sync {
    /// A new child of `parent_session` under `terms`, whose first turn says `task`: bound to its
    /// profile, its row written and locked, built, and registered as running.
    async fn start(
        &self,
        parent: &ToolBuilderParams,
        parent_session: Uuid,
        terms: ChildTerms,
        task: meka_base::conversation::ContentBlock,
        call: &crate::ToolContext,
    ) -> Result<StartedChild>;

    /// The child `child` over its recorded conversation, under `terms`, whose turn says `prompt`:
    /// locked, bound, built, registered as running, its conversation loaded and its row brought up
    /// to what it runs on now.
    async fn follow_up(
        &self,
        parent: &ToolBuilderParams,
        parent_session: Uuid,
        child: Uuid,
        terms: ChildTerms,
        prompt: String,
        call: &crate::ToolContext,
    ) -> Result<StartedChild>;

    /// Leave `body` in the inbox of the child `child`, from its parent, as `class`: answered with
    /// the item as the store has it. Stored and told to nobody; the child reads it at its next
    /// step or its next follow-up.
    async fn steer(
        &self,
        parent: &ToolBuilderParams,
        child: Uuid,
        class: meka_base::conversation::InboxClass,
        body: String,
    ) -> Result<Option<meka_base::inbox::InboxItem>> {
        let item = steered(child, class, body)?;
        let enqueued = parent.materials.store.inbox_store().enqueue(item).await?;
        Ok(enqueued.item)
    }

    /// Delete the child `child` with its tree, through the store's door, which refuses one someone
    /// holds as [`MekaError::SessionLocked`].
    async fn delete(&self, parent: &ToolBuilderParams, child: Uuid) -> Result<()> {
        // One statement; `sessions.parent_session_id`, `messages.session_id` and
        // `scratchpad_entries.session_id` all carry `ON DELETE CASCADE`, so the worker's messages,
        // its scratchpad entries and its own descendants go with it.
        let store = &parent.materials.store;
        store.delete_session_unless_attached(child).await.map(drop)
    }
}

/// Who an item a parent leaves its child is from, as the child's model is shown.
pub const STEERED_BY: &str = "your parent agent";

/// `body` as the inbox item a parent leaves its child `child` as `class`.
pub fn steered(
    child: Uuid,
    class: meka_base::conversation::InboxClass,
    body: String,
) -> Result<meka_store::inbox::NewInboxItem> {
    let source = Some(STEERED_BY.to_string());
    meka_store::inbox::NewInboxItem::from_parts(child, class, source, body)
}

/// The terms a child runs under, as the door that asked settled them.
pub struct ChildTerms {
    /// What the child was granted: the spawn's own terms, or on a follow-up the recorded terms as
    /// narrowed by what applies now.
    pub spec: SubagentSpec,
    /// Where the child works.
    pub workspace: WorkerWorkspace,
    /// The level the child runs at now, which its row records: the spec's own on a spawn, and on a
    /// follow-up the lower of that and what the parent holds.
    pub permission: Permission,
    /// The servers' listings the parent held as the door judged the child's scope, which the
    /// child's registry is built from.
    pub listings: ServerListings,
}

/// A child that is ready to run.
pub struct StartedChild {
    /// The child's session id.
    pub id: Uuid,
    /// The child's turn, which holds its lock and its running registration until it ends.
    pub run: Box<
        dyn FnOnce(crate::ToolContext) -> futures::future::BoxFuture<'static, ChildEnding> + Send,
    >,
}

/// How a child's turn ended, as the call that ran it reports it.
pub struct ChildEnding {
    /// How the turn stopped, or the error it failed with.
    pub outcome: Result<ChildStop>,
    /// The last words the child said, when it said any.
    pub last_text: Option<String>,
}

/// How a child's turn stopped.
pub struct ChildStop {
    /// The class of its last reply's stop.
    pub reason: meka_base::conversation::StopReason,
    /// What the child's provider said about that stop, as a surface says it; see
    /// [`meka_base::conversation::Stop::said_explanation`].
    pub explanation: Option<String>,
}

/// A port with no child sessions behind it, for a test whose agent never spawns: a start and a
/// resume refuse.
#[cfg(any(test, feature = "testing"))]
pub fn no_children_for_test() -> Arc<dyn ChildSessions> {
    struct NoChildren;

    #[async_trait]
    impl ChildSessions for NoChildren {
        async fn start(
            &self,
            _parent: &ToolBuilderParams,
            _parent_session: Uuid,
            _terms: ChildTerms,
            _task: meka_base::conversation::ContentBlock,
            _call: &crate::ToolContext,
        ) -> Result<StartedChild> {
            Err(MekaError::ToolExecution {
                tool_name: "agent_spawn".to_string(),
                message: "no child sessions exist in this test".to_string(),
            })
        }

        async fn follow_up(
            &self,
            _parent: &ToolBuilderParams,
            _parent_session: Uuid,
            _child: Uuid,
            _terms: ChildTerms,
            _prompt: String,
            _call: &crate::ToolContext,
        ) -> Result<StartedChild> {
            Err(MekaError::ToolExecution {
                tool_name: "agent_followup".to_string(),
                message: "no child sessions exist in this test".to_string(),
            })
        }
    }

    Arc::new(NoChildren)
}

/// What a spawning agent hands its workers: the session's materials, its own live cells, and the
/// ceilings a worker may not exceed.
#[derive(Clone)]
pub struct ToolBuilderParams {
    pub materials: crate::session::SessionMaterials,
    /// The spawning agent's own cells. `cells.profile` is the profile the parent names *now*,
    /// which is what a worker whose spawn named no profile runs on; read at spawn time rather
    /// than at registration, because read then, a worker spawned after a `/profile` switch would
    /// go to the profile the user had just left, billing that account, while its own row recorded
    /// the new one. `cells.cwd` is snapshotted per spawn so a parent `/cd` mid-turn cannot move a
    /// running worker; the roots are shared, because nothing mutates them after construction. A
    /// worker whose spawn stated a scope takes neither: its directory and roots are its own.
    pub cells: crate::session::SessionCells,
    /// The session at the root of the family: the root agent's own id, handed down unchanged, so
    /// a worker at any depth names the conversation it belongs to.
    pub root_session: crate::session::SharedSessionId,
    /// How much of the memory store the agent doing the spawning holds, which is the ceiling on
    /// what it can grant. `Write` for the root agent; for a worker, whatever its own spawn call
    /// granted. A grant is clamped against this, so authority only ever narrows going down the
    /// tree.
    pub memory_access: MemoryAccess,
    /// `[subagents].disabled_servers` / `disabled_tools` as config reads *now*.
    ///
    /// Distinct from `AgentSpawnTool::inherited_denials`, which is the accumulated set for this
    /// agent's children. This one exists for the follow-up path: a worker is rebuilt from the
    /// terms it was spawned under, so without re-applying current config, an operator who adds
    /// a denial and resumes a session would find their existing workers still reaching what
    /// they just took away. Restrictions are combined, never replaced, so this can only ever
    /// narrow.
    pub config_scope: ToolScope,
    /// The spawning agent's options, from which a worker inherits `sandboxed_shell` and the
    /// auto-compaction settings when its agent is made (`Agent::new_subagent`).
    /// `user_instructions` is deliberately *not* among them: a worker's system prompt carries them
    /// only when its spawn granted them.
    pub parent_options: AgentOptions,
    /// The port the agent holding these params spawns through, handed down unchanged to every
    /// nested worker.
    pub children: Arc<dyn ChildSessions>,
}

/// The terms a sub-agent was spawned under, persisted as JSON on its session row
/// (`sessions.subagent_spec_json`).
///
/// **A follow-up rebuilds the worker from this, never from the parent's current state.** That is
/// the whole reason it exists. Rebuilding from the parent would mean `agent_spawn({permission:
/// "read"})` followed by `agent_followup` runs the same worker at whatever the parent is now,
/// turning a second question into a one-call privilege escalation. The same holds for the deny
/// lists and the memory level: every restriction the spawn call chose has to outlive the call.
///
/// Read only whole: every term the writer writes is required, so a spec that lost one, by hand
/// or in an archive, is a decode error that `agent_followup` turns into a refusal rather than a
/// term filled in for a worker its spawn call never described. The migration module gives a spec
/// an older build wrote every term before any reader sees it.
///
/// What is deliberately *not* here: the task (already in the event log), and the cwd of a bare
/// worker, which works where its parent did (already on the session row). A worker whose spawn
/// stated a scope records the scope here as well as on the row, because the row cannot say
/// whether an empty directory list means "the parent's scope" or "the working directory alone".
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SubagentSpec {
    /// The level the worker ran at, already clamped against its parent at spawn time.
    pub(crate) permission: Permission,
    /// The clamped enabled-permission set, so a rebuilt worker cannot climb past the ceiling its
    /// spawn call set even if a future runtime switch path appears.
    pub(crate) enabled_permissions: Vec<Permission>,
    pub(crate) denied_servers: Vec<String>,
    pub(crate) denied_tools: Vec<String>,
    /// The allow-lists in force, sorted, or `None` for a side the spawn left unrestricted.
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) allowed_servers: Option<Vec<String>>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) allowed_tools: Option<Vec<String>>,
    /// What of the memory store the worker holds. [`MemoryAccess`] has no `Default`: the only
    /// sensible one would be `Write`, which is the root agent's level and the wrong answer
    /// everywhere else.
    pub(crate) memory: MemoryAccess,
    /// Whether the worker was handed the installation's instructions file.
    pub instructions: InstructionAccess,
    /// Parent scratchpad names the worker may read. Persisted because it is baked into both the
    /// registry and the system prompt at spawn; without it a follow-up would silently lose the
    /// entries the first turn was working from.
    pub inherited_scratchpad: Vec<String>,
    /// The worker's own recursion budgets, so a followed-up worker can spawn exactly what it could
    /// have spawned on its first turn.
    pub remaining_depth: usize,
    pub absolute_depth: usize,
    /// Where the worker works, when its spawn stated a scope: the working directory the call
    /// named, canonical. `None` for a bare worker, which works where its parent did and follows
    /// the parent's scope on every follow-up. Not a restrictive default, and the one field where
    /// none exists: a spec that lost it is a bare worker, which is the scope its spawn call gave
    /// it when it stated nothing, and a list left behind without it is refused by
    /// [`Self::stated_scope`] rather than read as bare. Absent on the wire for a bare worker, as
    /// `profile` is, so the document does not say a choice was made when none was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) working_directory: Option<PathBuf>,
    /// The rest of a stated scope's workspace, canonical and merged; empty for a bare worker and
    /// for a scope that named none, which is the restrictive reading of a lost field.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub additional_workspace_directories: Vec<PathBuf>,
    /// What a stated scope reads beyond its workspace, canonical and merged; empty for a bare
    /// worker and for a scope that named none, the restrictive reading of a lost field.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) additional_readable_directories: Vec<PathBuf>,
    /// What the worker's shell and `web_fetch` may reach, never wider than its parent's at the
    /// spawn, and narrowed to the parent's setting now on a follow-up.
    pub(crate) network: meka_base::config::Network,
    /// The profile the spawn call chose, when it chose one. Absent for a worker that runs on what
    /// its parent runs on now and follows it across a switch; named, it pins the worker to that
    /// profile on every follow-up. Absent on the wire too, so the document does not say whether
    /// the choice was open when nothing was chosen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
}

impl SubagentSpec {
    /// Whether the spawn call named a profile. The one predicate for "does this worker hold to a
    /// profile of its own", read by the follow-up that rebuilds it and by the cells its children
    /// follow, so the two cannot answer differently.
    pub fn is_pinned(&self) -> bool {
        self.profile.is_some()
    }

    /// The scope the spawn call stated, or `None` for a bare worker that follows its parent's,
    /// by the one rule the call itself is judged by ([`WorkerScope::from_fields`]): a spec that
    /// lost its working directory beside a list is refused rather than read as bare, since a lost
    /// field must cost authority rather than grant it.
    pub(crate) fn stated_scope(&self) -> std::result::Result<Option<WorkerScope>, String> {
        WorkerScope::from_fields(
            self.working_directory.clone(),
            self.additional_workspace_directories.clone(),
            self.additional_readable_directories.clone(),
        )
        .map_err(|_| "the spec names directories without a working directory".to_string())
    }

    /// The tool scope the spec records: its deny lists, and its allow-lists where it holds any.
    pub fn tool_scope(&self) -> ToolScope {
        ToolScope::new(self.denied_servers.clone(), self.denied_tools.clone())
            .allowing(self.allowed_servers.clone(), self.allowed_tools.clone())
    }

    /// The worker's `SharedPermission`, clamped to `ceiling` on top of what the spec recorded.
    ///
    /// Two ceilings, because there are two ways a worker could end up with authority it should not
    /// have. The spec stops a follow-up escalating a worker its spawn call deliberately
    /// restricted. `ceiling` (the parent's level right now) stops a worker outliving a
    /// restriction: spawn at `unrestricted`, switch the session to `read`, and without this the
    /// worker would still run at `unrestricted` on the next follow-up. The effective level is the
    /// lower of the two.
    ///
    /// Falls back to a singleton set when the persisted list is empty or invalid, rather than to
    /// `EnabledPermissions::ALL`: an unreadable spec must not widen what the worker can do.
    ///
    /// Test-only. Production goes through [`Self::shared_permission_bounded`], which applies this
    /// same clamp and then stays bound to the parent; this one is kept because the clamp is worth
    /// asserting in isolation from the tracking.
    #[cfg(test)]
    fn shared_permission(&self, ceiling: Permission) -> SharedPermission {
        let effective = self.effective_permission(ceiling);
        SharedPermission::new(effective, self.clamped_enabled(effective))
    }

    /// Same, but bounded by the parent's *live* level rather than a snapshot of it.
    ///
    /// This is what production uses. The spawn-time clamp is still applied (a worker granted `read`
    /// under a `write` parent stays at `read`), and the ceiling then tracks the parent afterwards,
    /// so cycling the parent down to `none` stops the worker on its next tool call instead of
    /// letting it run to completion at the level it started with.
    pub fn shared_permission_bounded(&self, parent: &SharedPermission) -> SharedPermission {
        let effective = self.effective_permission(parent.get());
        SharedPermission::with_ceiling(effective, self.clamped_enabled(effective), parent)
    }

    fn clamped_enabled(&self, effective: Permission) -> EnabledPermissions {
        let enabled = EnabledPermissions::from_levels(self.enabled_permissions.iter().copied())
            .unwrap_or_else(|| {
                EnabledPermissions::from_levels([effective]).unwrap_or(EnabledPermissions::DEFAULT)
            });
        clamp_enabled_permissions(enabled, effective)
    }

    /// The memory level this worker actually gets, capped at `Read`.
    ///
    /// `MemoryAccess::parse_grant` refuses `"write"` at the `agent_spawn` boundary, but a spec is
    /// persisted JSON and `meka session import` writes `subagent_spec_json` verbatim from a
    /// user-supplied archive, where `Write` deserializes fine. The documented guarantee is that no
    /// sub-agent can write to the store, so it is enforced where the level is consumed rather
    /// than resting on every writer having validated first, the same shape as
    /// [`clamp_enabled_permissions`], which bounds a persisted permission set for the same reason.
    pub fn granted_memory(&self) -> MemoryAccess {
        self.memory.min(MemoryAccess::Read)
    }

    /// The level this worker actually runs at, given the parent's current ceiling. What a
    /// **replayed** grant resolves to under the parent's current level.
    ///
    /// `greatest_within_both`, not `clamp_to`: a follow-up must never run the worker at more than
    /// the spawn call asked for. On the ladder `none` < `read` < `workspace` < `unrestricted`,
    /// `clamp_to` answers the *spawn* question (the request when the parent holds it, else the
    /// parent's own level), so a parent that has since been raised would hand a recorded `read`
    /// its new rung. A later parent change may narrow a recorded grant and never widen it, which
    /// is the minimum of the two. See the helper for why spawn and replay are different questions.
    fn effective_permission(&self, ceiling: Permission) -> Permission {
        let own = if self.additional_workspace_directories.is_empty()
            && self.additional_readable_directories.is_empty()
        {
            self.permission
        } else {
            // A list confines, and `workspace` is the highest level that is confined: `agent_spawn`
            // refuses a list beside `unrestricted`, but a spec is persisted JSON that `meka session
            // import` writes verbatim, so the cap is applied where the level is consumed, as
            // `granted_memory` does for the store.
            self.permission.greatest_within_both(Permission::Workspace)
        };
        own.greatest_within_both(ceiling)
    }
}

/// Whether a call to the tool named `tool_name` runs a worker of its own.
pub fn runs_a_worker(tool_name: &str) -> bool {
    matches!(tool_name, "agent_spawn" | "agent_followup")
}

pub struct AgentSpawnTool {
    pub parent_permission: SharedPermission,
    pub tool_builder_params: ToolBuilderParams,
    /// The registry this tool is in, the spawning agent's own, which says what that agent can
    /// reach and so what it may give a worker.
    pub registry: RegistryHandle,
    /// Everything a sub-agent spawned by *this* tool is denied. Seeded from `[subagents]` at the
    /// root and, for a nested `agent_spawn`, from its own parent's effective set unioned with what
    /// that spawn call added.
    ///
    /// Carried on the tool rather than looked up per call because it has to accumulate: a worker
    /// that could spawn a grandchild free of its own denials would make every restriction one
    /// `agent_spawn` deep.
    pub inherited_scope: ToolScope,
    /// Soft, agent-tunable recursion budget for sub-agents spawned by this tool. The root tool is
    /// seeded from `[subagents].max_depth`; each level hands the child `remaining_depth - 1`
    /// unless the caller overrides it via the `max_depth` param. A nested `agent_spawn` is granted
    /// only while the child's budget is `>= 1`.
    pub remaining_depth: usize,
    /// Monotonic absolute nesting depth of the agent holding this tool (root = 0). Unlike
    /// `remaining_depth` it can't be reset by `max_depth`, so it bounds real recursion at
    /// [`SUBAGENT_ABSOLUTE_MAX_DEPTH`] regardless of what the agent requests.
    pub absolute_depth: usize,
}

/// The profiles `agent_spawn` offers under `materials`: every configured one when
/// `[subagents].agent_chosen_profile` is on, none otherwise. One definition for the root's tool
/// and every nested one, so the rule is the same at every depth.
pub(crate) fn profile_choices(materials: &crate::session::SessionMaterials) -> Vec<String> {
    if materials.subagents.agent_chosen_profile {
        materials.providers.profile_names()
    } else {
        Vec::new()
    }
}

/// `agent_spawn`'s schema, as a free function so a caller holding no tool can still name it.
/// `profile_choices` is what the `profile` parameter offers; empty, the parameter is absent.
pub(crate) fn agent_spawn_definition(profile_choices: &[String]) -> ToolDefinition {
    let mut description = "Assign a self-contained task to a sub-agent and receive its report, \
        which opens with its id and the scope it holds. It has a private conversation, checklist \
        and scratchpad; filesystem changes are shared. Supply `prompt`, `skill`, or both. Grant \
        context explicitly with `inherit_scratchpad`, `memory` or `instructions`. Independent \
        calls run concurrently; assign separate work to avoid conflicting edits. Omit \
        `working_directory` for your whole scope. Nothing here can exceed your own level, scope, \
        network or tools."
        .to_string();
    let mut parameters = serde_json::json!({
        "type": "object",
        "properties": {
            "prompt": {
                "type": "string",
                "description": "Self-contained task, scope, and expected result. The parent conversation is not copied. Optional when `skill` is given."
            },
            "skill": {
                "type": "string",
                "description": "Name of an installed skill to run in the sub-agent. The \
                                skill's instructions become the sub-agent's task; \
                                `prompt`, if also given, is prepended as extra direction."
            },
            "scratchpad": {
                "type": "string",
                "description": "If provided, save the sub-agent's final report to the \
                                parent's scratchpad under this name instead of returning \
                                it inline."
            },
            "inherit_scratchpad": {
                "type": "array",
                "items": { "type": "string" },
                "description": "Parent scratchpad entry names to grant read-only. Missing names are skipped; inherited names cannot be overwritten."
            },
            "permission": {
                "type": "string",
                "enum": ["none", "read", "workspace", "unrestricted"],
                "description": "Permission level for the sub-agent, not its scope, which \
                                `working_directory` states. Defaults to yours; a lower one \
                                narrows it, one above yours is refused."
            },
            "network": {
                "type": "string",
                "enum": meka_base::config::Network::ALL.map(meka_base::config::Network::name),
                "description": "What the sub-agent's shell and `web_fetch` may reach. Defaults \
                                to your own; `remote` (other machines, not this one) and `none` \
                                narrow it and need a sandboxed level. An MCP server keeps its \
                                own network: withhold it with `allow_servers` or `deny_servers`."
            },
            "working_directory": {
                "type": "string",
                "description": "Where the sub-agent works: its shell's directory and the base \
                                of its relative paths; writable at `workspace`, read-only at \
                                `read`. Relative to your working directory; \".\" is yours. \
                                Omitted, the sub-agent has your whole scope. Named, the call \
                                states its whole scope: this directory, the two lists below, \
                                and nothing else of yours. Required beside either list."
            },
            "additional_workspace_directories": {
                "type": "array",
                "items": { "type": "string" },
                "description": "More of the sub-agent's workspace, with the working directory's \
                                rights, searched by default. Relative to your working \
                                directory. Needs `working_directory`."
            },
            "additional_readable_directories": {
                "type": "array",
                "items": { "type": "string" },
                "description": "Directories the sub-agent may read beyond its workspace, never \
                                write, searched only when named. Relative to your working \
                                directory. Needs `working_directory`."
            },
            "memory": {
                "type": "string",
                "enum": ["none", "read"],
                "default": "none",
                "description": "Read access to saved memories. Default none. Sub-agents cannot write memories."
            },
            "instructions": {
                "type": "string",
                "enum": ["none", "inherit"],
                "default": "none",
                "description": "`inherit` gives the sub-agent the installation's standing instructions. Default none."
            },
            "allow_servers": {
                "type": "array",
                "items": { "type": "string" },
                "description": "MCP servers the sub-agent may see, and no other; one outside \
                                the list is withheld whole, its tools, resources and prompts. \
                                Built-in tools are unaffected. A server `deny_servers` names \
                                is withheld even if listed here. An empty list is refused; \
                                omit it to withhold no server."
            },
            "allow_tools": {
                "type": "array",
                "items": { "type": "string" },
                "description": "Exactly the tools the sub-agent sees, named as in your own tool \
                                list; every other tool, built-in or MCP, is withheld. A tool \
                                `deny_tools` names, or one from a server outside \
                                `allow_servers`, is withheld even if listed here. An empty \
                                list is refused; omit it to withhold no tool."
            },
            "deny_servers": {
                "type": "array",
                "items": { "type": "string" },
                "description": "MCP servers the sub-agent must not see; each is withheld \
                                whole, its tools, resources and prompts."
            },
            "deny_tools": {
                "type": "array",
                "items": { "type": "string" },
                "description": "Tools the sub-agent must not see, named as in your own tool \
                                list. For a whole server, use `deny_servers`."
            },
            "max_depth": {
                "type": "integer",
                "minimum": 0,
                "description": "How many further levels of sub-agents this one may spawn. \
                                Defaults to one less than your own remaining budget; 0 forbids \
                                spawning; a built-in cap still bounds it."
            }
        }
    });
    if !profile_choices.is_empty() {
        description.push_str(
            " Pass `profile` to run the sub-agent on another configured profile; it keeps that \
             profile on every follow-up.",
        );
        if let Some(properties) = parameters
            .get_mut("properties")
            .and_then(serde_json::Value::as_object_mut)
        {
            properties.insert(
                "profile".into(),
                serde_json::json!({
                    "type": "string",
                    "enum": profile_choices,
                    "description": "The profile the sub-agent runs on. Defaults to your own."
                }),
            );
        }
    }
    ToolDefinition {
        name: "agent_spawn".to_string(),
        description,
        parameters,
        ..Default::default()
    }
}

#[async_trait]
impl Tool for AgentSpawnTool {
    fn definition(&self) -> ToolDefinition {
        agent_spawn_definition(&profile_choices(&self.tool_builder_params.materials))
    }

    fn required_permission(&self) -> Permission {
        Permission::Read
    }

    fn as_detachable(&self) -> Option<&dyn crate::Detachable> {
        Some(self)
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        context: crate::ToolContext,
    ) -> Result<ToolOutput> {
        crate::start_and_run(self, input, context).await
    }
}

#[async_trait]
impl crate::Detachable for AgentSpawnTool {
    /// Everything up to a built worker whose session is recorded, locked and running: every
    /// refusal, the row, and the build with its rollback. The run is the worker's turn.
    async fn start(
        &self,
        input: serde_json::Value,
        context: &crate::ToolContext,
    ) -> Result<crate::Started> {
        // Both `prompt` and `skill` are optional, but at least one must be present. This mirrors
        // the CLI's `--oneshot` guard in `crates/meka/src/main.rs`. An empty/whitespace `prompt`
        // counts as absent.
        let prompt =
            optional_str(&input, "prompt", "agent_spawn")?.map(|text| text.trim().to_string());
        let skill_name =
            optional_str(&input, "skill", "agent_spawn")?.map(|text| text.trim().to_string());
        if prompt.is_none() && skill_name.is_none() {
            return Err(MekaError::ToolExecution {
                tool_name: "agent_spawn".to_string(),
                message: "agent_spawn requires 'prompt', 'skill', or both".to_string(),
            });
        }

        // Resolve the skill against the shared cache up front, before any session is created, so a
        // bad name fails fast without leaving an orphan child session behind.
        let skill = match &skill_name {
            Some(name) => {
                let installed = self.tool_builder_params.materials.skills.current().await;
                match installed.find(name) {
                    Some(skill) => Some(skill.clone()),
                    // A skill whose `SKILL.md` will not parse is in no index, so listing what *is*
                    // available answers a question the caller did not ask and invites it to pick a
                    // substitute. Name the file instead, the way `skill_read` does.
                    None if installed.skip_reason(name).is_some() => {
                        return Ok(crate::Started::Answered(ToolOutput::failed(format!(
                            "{}. Tell the user; they need to fix that file. Do not delegate a \
                             procedure you invented in its place.",
                            installed.unavailable(name)
                        ))));
                    }
                    None => {
                        let available: Vec<&str> = installed
                            .skills
                            .iter()
                            .map(|skill| skill.name.as_str())
                            .collect();
                        let hint = if available.is_empty() {
                            "No skills are installed.".to_string()
                        } else {
                            format!("Available skills: {}", available.join(", "))
                        };
                        return Err(MekaError::ToolExecution {
                            tool_name: "agent_spawn".to_string(),
                            message: format!("skill '{name}' not found. {hint}"),
                        });
                    }
                }
            }
            None => None,
        };

        // `inherit_scratchpad`: optional array of parent-scratchpad names.
        let inherited_scratchpad = name_list(&input, "inherit_scratchpad")?.unwrap_or_default();

        // Resolve the sub-agent's permission: an optional `permission` param clamped to the
        // parent's level as a ceiling (restrict-only, never escalate); absent keeps the parent's
        // level. Its approval prompts are put to its root's observers, naming it.
        let requested_permission = parse_subagent_permission(
            optional_str(&input, "permission", "agent_spawn")?.map(str::trim),
        )?;
        let parent_level = self.parent_permission.get();

        // The profile the worker runs on, when the call names one. Judged here, ahead of every side
        // effect: with the choice closed the parameter is not in the schema, so a value is a model
        // reaching for something it was not offered, and it is refused rather than read as absent.
        // Whether the name resolves is asked by `worker_binding` once the spec exists, still ahead
        // of the row.
        let chosen_profile = optional_str(&input, "profile", "agent_spawn")?.map(str::to_string);
        if let Some(name) = &chosen_profile
            && !self
                .tool_builder_params
                .materials
                .subagents
                .agent_chosen_profile
        {
            return Err(MekaError::ToolExecution {
                tool_name: "agent_spawn".to_string(),
                message: format!(
                    "`profile` ('{name}') is refused while `[subagents].agent_chosen_profile` is \
                     off; spawn without it to run the sub-agent on this session's profile"
                ),
            });
        }

        // The scope the call states, parsed ahead of every side effect and refused whole when a
        // list stands beside no working directory: a list is a shaped scope, and a shaped scope
        // says where the worker works. Absent, the worker has this agent's whole scope.
        let requested_scope = requested_worker_scope(&input)?;
        let sub_perm = resolve_subagent_permission(requested_permission, parent_level)?;
        let network = resolve_subagent_network(
            optional_str(&input, "network", "agent_spawn")?.map(str::trim),
            self.tool_builder_params.cells.network,
            sub_perm,
        )?;
        // Judged by the one acceptor `agent_followup` also uses, at the level the worker will run
        // and against this agent's reach now, so a refusal here leaves nothing behind.
        let scope = match &requested_scope {
            Some(requested) => {
                let cells = &self.tool_builder_params.cells;
                let reads = cells.site().read_scope();
                let parent = ParentReach {
                    level: parent_level,
                    cwd: &cells.cwd,
                    roots: &cells.roots,
                    reads: &reads,
                };
                Some(
                    accept_worker_scope(&parent, sub_perm, requested).map_err(|error| {
                        MekaError::ToolExecution {
                            tool_name: "agent_spawn".to_string(),
                            message: error.to_string(),
                        }
                    })?,
                )
            }
            None => None,
        };

        // Narrow, never replace: the call site's allow-lists intersect with, and its deny lists
        // add to, what config (and, when nested, this agent's own parent) already set, so neither
        // kind of list can hand a worker something the installation or an ancestor took away. An
        // allow-list is a present list accepted whole or refused whole: `[]` is refused rather
        // than read as "everything", which is what config reads an empty one as, or as "nothing",
        // which a model emitting `[]` for "nothing to add" never meant.
        let allow_list = |key: &'static str, noun: &str| -> Result<Option<Vec<String>>> {
            match name_list(&input, key)? {
                None => Ok(None),
                Some(names) if names.is_empty() => Err(MekaError::ToolExecution {
                    tool_name: "agent_spawn".to_string(),
                    message: format!("{key} names no {noun}; leave it out to withhold none"),
                }),
                Some(names) => Ok(Some(names)),
            }
        };
        let call_site_scope = ToolScope::new(
            name_list(&input, "deny_servers")?.unwrap_or_default(),
            name_list(&input, "deny_tools")?.unwrap_or_default(),
        )
        .allowing(
            allow_list("allow_servers", "server")?,
            allow_list("allow_tools", "tool")?,
        );
        // A name that matches nothing restricts nothing, and the model gets no signal either way:
        // it asked for a narrowed worker and would receive a wider one believing otherwise. Warned
        // rather than refused, because "deny it if it is there" is a legitimate thing to write
        // against a server list that varies by machine.
        // With no MCP manager attached no server is configured, so every namespaced name is stale
        // and a built-in name is still checked against the built-ins.
        let configured_servers = self
            .tool_builder_params
            .materials
            .mcp_manager
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
            .map(|manager| manager.server_names())
            .unwrap_or_default();
        {
            for (list, name) in
                super::registry::stale_scope_entries(&call_site_scope, &configured_servers)
            {
                let (key, what) = match list {
                    super::registry::ScopeList::AllowedServers => {
                        ("allow_servers", "no configured MCP server")
                    }
                    super::registry::ScopeList::DeniedServers => {
                        ("deny_servers", "no configured MCP server")
                    }
                    super::registry::ScopeList::AllowedTools => (
                        "allow_tools",
                        "no built-in tool and no configured MCP server",
                    ),
                    super::registry::ScopeList::DeniedTools => (
                        "deny_tools",
                        "no built-in tool and no configured MCP server",
                    ),
                };
                tracing::warn!(
                    "agent_spawn {key} entry '{name}' matches {what}, so it restricts nothing"
                );
            }
        }
        // Held to what this agent can reach itself. A name it cannot reach gives the worker
        // nothing, as one that matches no tool does, and nothing says so. As denials they are
        // recorded with the terms, so every worker below holds to them too. With approvals on a
        // load above the level is one this agent makes by asking, and not one out of its reach.
        let crate::Given {
            scope: effective_scope,
            listings,
        } = given(
            &self.registry,
            &self.inherited_scope.narrow(&call_site_scope),
            parent_level,
            self.parent_permission.approvals(),
            "agent_spawn",
        )?;

        // Context grants. Both default to nothing and are clamped against what this agent itself
        // holds, so a worker can never hand a grandchild more than it was given. Unlike the deny
        // lists, these are grants rather than restrictions: config cannot meaningfully withhold
        // them (a parent holding the text can copy it into the prompt), so the decision is the
        // parent's, and the safe state is the default.
        let memory_access = match optional_str(&input, "memory", "agent_spawn")?.map(str::trim) {
            Some(text) => {
                let requested = MemoryAccess::parse_grant(text).map_err(|message| {
                    MekaError::ToolExecution {
                        tool_name: "agent_spawn".to_string(),
                        message,
                    }
                })?;
                requested.min(self.tool_builder_params.memory_access)
            }
            None => MemoryAccess::None,
        };
        // The clamp for instructions is the text itself: a worker spawned without them has `None`
        // here (see `build_worker`), so asking to pass them on is silently a no-op rather than a
        // hole. An installation with no instructions file behaves the same way.
        let parent_has_instructions = self
            .tool_builder_params
            .parent_options
            .user_instructions
            .as_deref()
            .is_some_and(|text| !text.trim().is_empty());
        let instructions = match optional_str(&input, "instructions", "agent_spawn")?.map(str::trim)
        {
            Some(text) => {
                let requested = InstructionAccess::parse_grant(text).map_err(|message| {
                    MekaError::ToolExecution {
                        tool_name: "agent_spawn".to_string(),
                        message,
                    }
                })?;
                if parent_has_instructions {
                    requested
                } else {
                    InstructionAccess::None
                }
            }
            None => InstructionAccess::None,
        };

        // Optional `max_depth`: the caller's override for how deep this sub-agent's own subtree may
        // recurse. Consumed by `child_spawn_depth` when deciding whether to grant a nested
        // `agent_spawn` below.
        let max_depth_override = super::util::optional_count(&input, "max_depth", "agent_spawn")?;

        // Resolve parent session ID. By the time a tool runs, `Agent::run_turn` has already written
        // `shared_session_id` before dispatching tools. A missing value here means an agent ran a
        // tool without first creating its session, an internal invariant break worth surfacing
        // rather than silently producing an orphan.
        let parent_sid = self
            .tool_builder_params
            .cells
            .session_id
            .get()
            .ok_or_else(|| MekaError::ToolExecution {
                tool_name: "agent_spawn".to_string(),
                message: "parent session ID not yet assigned (run_turn invariant)".to_string(),
            })?;

        // Read the skill body before any row is written, for the same reason the name was resolved
        // up front: an unreadable or oversized skill file fails here, and failing after
        // `create_child_session` would leave a childless session row that `agent_list` then
        // advertises as a worker you can follow up on.
        //
        // `load_skill_body` prepends the base-directory header so the skill's relative references
        // resolve against the skill rather than the sub-agent's working directory.
        let skill_body = match &skill {
            Some(skill) => {
                let body = meka_base::skills::load_skill_body(
                    skill,
                    self.tool_builder_params.materials.skills.root(),
                )
                .await
                .map_err(|error| MekaError::ToolExecution {
                    tool_name: "agent_spawn".to_string(),
                    message: format!("failed to load skill: {error}"),
                })?;
                Some((skill.name.as_str(), body))
            }
            None => None,
        };

        // Compose the first-turn task: parent directive first, skill body second. The at-least-one
        // check above guarantees a `Some`, but it is resolved here, before the row exists, so that
        // every fallible step of a spawn happens while there is still nothing to clean up.
        let task = compose_subagent_task(prompt.as_deref(), skill_body).ok_or_else(|| {
            MekaError::ToolExecution {
                tool_name: "agent_spawn".to_string(),
                message: "agent_spawn requires 'prompt', 'skill', or both".to_string(),
            }
        })?;

        // Bound the sub-agent's own recursion budget before the spec is written:
        // `child_spawn_depth` turns this tool's counters plus the optional `max_depth`
        // override into the counters the *child* holds, and the spec has to carry those so
        // a followed-up worker can spawn exactly what it could have spawned on its first
        // turn.
        let (child_remaining_depth, child_absolute_depth, _allow_nested_spawn) = child_spawn_depth(
            self.remaining_depth,
            self.absolute_depth,
            max_depth_override,
        );

        // Snapshot the parent's cwd once, here, so a parent `/cd` mid-sub-agent execution can't
        // shift a bare worker's path resolution mid-flight. The same value is written to the
        // child's session row and handed to its cells, which its tool registry and its turn's
        // environment context read; a follow-up reads it back off the row. A worker with a stated
        // scope takes its directory and roots from the scope instead, and nothing of the parent's:
        // what it holds is exactly what its row and its spec record.
        let workspace = worker_workspace(
            &self.tool_builder_params.cells,
            scope.as_ref(),
            self.tool_builder_params.cells.cwd.get(),
            network,
        );
        let scope_lines = scope_report(
            &workspace,
            sub_perm,
            meka_base::sandbox::held_network(
                &self.tool_builder_params.materials.core.sandbox_capability,
                workspace.network,
            ),
        );

        let spec = SubagentSpec {
            permission: sub_perm,
            enabled_permissions: clamp_enabled_permissions(
                self.parent_permission.enabled(),
                sub_perm,
            )
            .iter()
            .collect(),
            denied_servers: effective_scope.denied_server_list(),
            denied_tools: effective_scope.denied_tool_list(),
            allowed_servers: effective_scope.allowed_server_list(),
            allowed_tools: effective_scope.allowed_tool_list(),
            memory: memory_access,
            instructions,
            inherited_scratchpad: inherited_scratchpad.clone(),
            remaining_depth: child_remaining_depth,
            absolute_depth: child_absolute_depth,
            working_directory: scope.as_ref().map(|scope| scope.working_directory.clone()),
            additional_workspace_directories: scope
                .as_ref()
                .map(|scope| scope.additional_workspace_directories.clone())
                .unwrap_or_default(),
            additional_readable_directories: scope
                .as_ref()
                .map(|scope| scope.additional_readable_directories.clone())
                .unwrap_or_default(),
            network,
            profile: chosen_profile,
        };
        let started = self
            .tool_builder_params
            .children
            .start(
                &self.tool_builder_params,
                parent_sid,
                ChildTerms {
                    spec,
                    workspace,
                    permission: sub_perm,
                    listings,
                },
                task,
                context,
            )
            .await?;
        let redirected = super::util::redirects_to_scratchpad(&input);
        let id = started.id;
        Ok(crate::Started::running(
            Some(id),
            move |context| async move {
                let ending = (started.run)(context).await;
                worker_report(id, &scope_lines, ending, redirected)
            },
        ))
    }
}

/// What a worker's turn comes back to its parent as: its last words under the id and the scope it
/// holds, with how it stopped when that was not its own choice. A turn that failed comes back under
/// the same header, its failure under the failure label beneath it, so the parent can follow up on
/// the conversation the worker kept rather than spawn another to repeat its work; an interrupt is
/// the parent's own and goes back up as one.
///
/// The header leads, so the report stays the tail of the output, where a model reading a long
/// result looks for the conclusion. It is left off when the caller redirected the report to a
/// scratchpad: that redirect is universal (`scratchpad::save_explicit_scratchpad_results` keys off
/// the `scratchpad` argument, not the tool) and stores the whole result text, so a header would be
/// written into the entry and handed to whatever later reads it, while the model, which sees only a
/// reference, would not get the id anyway; `agent_list` is where to find it.
fn worker_report(
    agent_id: Uuid,
    scope_lines: &str,
    ending: ChildEnding,
    redirected: bool,
) -> Result<ToolOutput> {
    let stopped = match ending.outcome {
        Err(MekaError::Interrupted) => return Err(MekaError::Interrupted),
        Err(error) => {
            return Ok(ToolOutput::text(
                format!(
                    "Agent: {agent_id}\n{scope_lines}\n{}",
                    crate::failure_text(format!("its turn failed: {error}"))
                ),
                true,
            ));
        }
        Ok(stop) => stopped_lines(stop.reason, stop.explanation.as_deref()),
    };
    let report = ending
        .last_text
        .unwrap_or_else(|| "(sub-agent produced no final text)".to_string());
    let output = if redirected {
        report
    } else {
        format!("Agent: {agent_id}\n{scope_lines}\n{stopped}{report}")
    };
    Ok(ToolOutput::text(output, false))
}

/// What a report opens with when the sub-agent's last reply did not end as an answer: how it
/// stopped, then what its provider said about that, when it said.
fn stopped_lines(
    stop_reason: meka_base::conversation::StopReason,
    explanation: Option<&str>,
) -> String {
    let Some(line) = stop_line(stop_reason) else {
        return String::new();
    };
    match explanation {
        Some(explanation) => format!("{line}Its provider said: {explanation}\n"),
        None => line.to_string(),
    }
}

/// The line a report opens with when the sub-agent's last reply did not end as an answer.
fn stop_line(stop_reason: meka_base::conversation::StopReason) -> Option<&'static str> {
    use meka_base::conversation::StopReason;
    match stop_reason {
        StopReason::EndTurn | StopReason::ToolUse => None,
        StopReason::MaxTokens => {
            Some("It stopped at its output limit, so this may be cut short.\n")
        }
        StopReason::ContextWindow => {
            Some("It stopped at its context window, so this may be cut short.\n")
        }
        StopReason::Refusal => Some("It refused the task.\n"),
        StopReason::ContentFilter => {
            Some("A content filter stopped it, so this may be cut short.\n")
        }
        StopReason::Unknown => Some("It stopped for a reason Meka does not recognize.\n"),
    }
}

/// Register `agent_spawn` and the three lifecycle tools that operate on what it produced.
///
/// One function so the four always arrive together. `agent_followup` and `agent_delete` are useless
/// without `agent_spawn`, and `agent_spawn` without them is a one-shot worker: a registry with
/// three of the four is a shape nobody wants.
///
/// Filtering goes through `registry.admits`, which asks the registry *being written to* rather than
/// the tool being written. The distinction is the whole point: `AgentSpawnTool::inherited_denials`
/// is what this agent's future *children* are denied, and on the root agent that is the
/// `[subagents]` config. Reading it here would make `[subagents] disabled_tools = ["agent_spawn"]`
/// (the natural way to write "workers may not spawn workers") delete `agent_spawn` from the root
/// agent and turn delegation off entirely.
///
/// Takes the already-built `AgentSpawnTool` because its depth counters differ between the root
/// (seeded from config) and a nested level (derived from the parent's).
pub fn register_subagent_tools(registry: &ToolRegistry, spawn: AgentSpawnTool) -> Result<()> {
    let params = spawn.tool_builder_params.clone();
    // The permission of the agent this registry belongs to. `AgentSpawnTool` clamps new workers
    // against it; `AgentFollowupTool` clamps rehydrated ones against it too.
    let spawn_permission = spawn.parent_permission.clone();
    let spawn_registry = spawn.registry.clone();
    // One shared map per registry, so two parallel `agent_followup` calls on the same worker see
    // each other. A map per tool would make the guard a no-op.
    let in_flight: InFlightFollowups =
        Arc::new(std::sync::Mutex::new(std::collections::HashSet::new()));
    let delete_in_flight = Arc::clone(&in_flight);

    let mut tools: Vec<(&str, Arc<dyn Tool>)> = vec![("agent_spawn", Arc::new(spawn))];
    tools.push((
        "agent_list",
        Arc::new(AgentListTool {
            tool_builder_params: params.clone(),
        }),
    ));
    tools.push((
        "agent_followup",
        Arc::new(AgentFollowupTool {
            parent_permission: spawn_permission,
            tool_builder_params: params.clone(),
            registry: spawn_registry,
            in_flight,
        }),
    ));
    tools.push((
        "agent_steer",
        Arc::new(AgentSteerTool {
            tool_builder_params: params.clone(),
        }),
    ));
    tools.push((
        "agent_delete",
        Arc::new(AgentDeleteTool {
            tool_builder_params: params,
            in_flight: delete_in_flight,
        }),
    ));

    // All five or none, gated on `agent_spawn`. The four lifecycle tools only ever operate on what
    // `agent_spawn` produced, so an agent that cannot delegate has nothing for them to act on, and
    // `disabled_tools = ["agent_spawn"]` means "no delegation", not "no new delegation while
    // keeping the ability to drive workers a previous run left behind".
    if !registry.admits("agent_spawn") {
        return Ok(());
    }
    for (name, tool) in tools {
        if !registry.admits(name) {
            continue;
        }
        registry.register(tool)?;
    }
    Ok(())
}

/// Whether a session assembled with these settings gets the `agent_*` family at all.
///
/// The two all-or-nothing conditions [`register_subagent_tools`] and `assemble_agent_with` between
/// them impose, named once so `meka tool list` can answer the question without assembling a
/// session. Per-tool `[tools]` entries are *not* here: denying `agent_list` alone removes only that
/// one, and the caller applies [`BuiltinToolFilter::admits`] per name on top of this.
///
/// Takes the filter rather than a [`ToolRegistry`] because the listing builds its reference
/// registry unfiltered on purpose, to read every tool's hardcoded permission level; asking that
/// registry would answer "yes" no matter what the user configured.
pub fn agent_tools_registered(filter: &BuiltinToolFilter, max_depth: usize) -> bool {
    max_depth >= 1 && filter.admits("agent_spawn")
}

/// The family [`agent_tools_registered`] decides about, for a listing that shows it as denied.
pub const AGENT_TOOL_NAMES: [&str; 5] = [
    "agent_spawn",
    "agent_list",
    "agent_followup",
    "agent_steer",
    "agent_delete",
];

/// The sub-agents this session spawned: the rows of its tree that name it as their parent.
/// Grandchildren belong to the worker that spawned them and are left out, so a row this returns is
/// always one the session may drive.
async fn direct_children(
    params: &ToolBuilderParams,
    tool_name: &'static str,
) -> Result<(Uuid, Vec<meka_store::SessionMetaRow>)> {
    let parent_sid = current_session_id(params, tool_name)?;
    let rows = params
        .materials
        .store
        .load_session_tree(parent_sid)
        .await
        .map_err(|error| MekaError::ToolExecution {
            tool_name: tool_name.to_string(),
            message: format!("failed to list sub-agents: {error}"),
        })?;
    Ok((
        parent_sid,
        rows.into_iter()
            .filter(|row| row.parent_id == Some(parent_sid))
            .collect(),
    ))
}

/// Pick the one of `children` that `wanted` names: its full id, or a prefix no other child shares.
///
/// Matching among this session's own sub-agents and nowhere else is what makes the lookup the
/// ownership check. An id that was never a sub-agent (a fabricated or mistyped UUID), a sub-agent
/// belonging to a *different* parent, and a fork holding ids it does not own (`fork_session` copies
/// the conversation, which names the children, but not the children themselves, so a forked
/// parent's log advertises sessions that are still linked to the original) all come out as no such
/// sub-agent, and letting any of them through would let one session drive or delete another's
/// workers. The same scope keeps a prefix honest: another session's worker can neither make it
/// ambiguous nor be what it resolves to.
fn match_child(
    children: Vec<meka_store::SessionMetaRow>,
    wanted: &str,
    tool_name: &'static str,
) -> Result<meka_store::SessionMetaRow> {
    let wanted = wanted.trim();
    let mut matches: Vec<meka_store::SessionMetaRow> = if let Ok(id) = Uuid::parse_str(wanted) {
        children.into_iter().filter(|row| row.id == id).collect()
    } else if meka_base::text::is_usable_id_prefix(wanted) {
        let prefix = meka_base::text::id_prefix_for_matching(wanted);
        children
            .into_iter()
            .filter(|row| row.id.to_string().starts_with(&prefix))
            .collect()
    } else {
        Vec::new()
    };
    if matches.len() > 1 {
        let listing: Vec<String> = matches.iter().map(|row| row.id.to_string()).collect();
        return Err(MekaError::ToolExecution {
            tool_name: tool_name.to_string(),
            message: format!(
                "'{wanted}' names {} of this session's sub-agents: {}. Pass more of the id.",
                matches.len(),
                listing.join(", ")
            ),
        });
    }
    matches.pop().ok_or_else(|| MekaError::ToolExecution {
        tool_name: tool_name.to_string(),
        message: format!(
            "no sub-agent '{wanted}' belongs to this session. Use `agent_list` to see the ones that \
             do."
        ),
    })
}

/// Resolve `wanted` to one of this session's sub-agents, refusing anything else.
async fn resolve_child_session(
    params: &ToolBuilderParams,
    tool_name: &'static str,
    wanted: &str,
) -> Result<(Uuid, meka_store::SessionMetaRow)> {
    let (parent_sid, children) = direct_children(params, tool_name).await?;
    Ok((parent_sid, match_child(children, wanted, tool_name)?))
}

/// [`resolve_child_session`] for the `id` argument.
async fn require_child_session(
    params: &ToolBuilderParams,
    tool_name: &'static str,
    input: &serde_json::Value,
) -> Result<(Uuid, meka_store::SessionMetaRow)> {
    let raw = super::util::require_str(input, "id", tool_name)?;
    resolve_child_session(params, tool_name, &raw).await
}

/// The session id of the agent running the tool. By the time a tool runs, `Agent::run_turn` has
/// written `shared_session_id`; a missing value means an agent ran a tool without first creating
/// its session, an internal invariant break worth surfacing rather than papering over.
fn current_session_id(params: &ToolBuilderParams, tool_name: &'static str) -> Result<Uuid> {
    params
        .cells
        .session_id
        .get()
        .ok_or_else(|| MekaError::ToolExecution {
            tool_name: tool_name.to_string(),
            message: "session ID not yet assigned (run_turn invariant)".to_string(),
        })
}

/// Lists the sub-agents this session has spawned and can still follow up on.
pub(crate) struct AgentListTool {
    pub(crate) tool_builder_params: ToolBuilderParams,
}

/// `agent_list`'s schema. Free-standing for the reason [`agent_spawn_definition`] is.
pub(crate) fn agent_list_definition() -> ToolDefinition {
    ToolDefinition {
        name: "agent_list".to_string(),
        description: "List the sub-agents you have spawned in this session: each one's id, \
                      whether it is running and the background task running it, turn count, \
                      last activity, working directory, and what it was asked. Pass an id to \
                      `agent_followup` to ask it another question, to `agent_steer` to send it \
                      a message without waiting, or to `agent_delete` to discard it and free \
                      what it held."
            .to_string(),
        parameters: serde_json::json!({ "type": "object", "properties": {} }),
        ..Default::default()
    }
}

#[async_trait]
impl Tool for AgentListTool {
    fn definition(&self) -> ToolDefinition {
        agent_list_definition()
    }

    fn required_permission(&self) -> Permission {
        Permission::Read
    }

    async fn execute(
        &self,
        _input: serde_json::Value,
        _context: crate::ToolContext,
    ) -> Result<ToolOutput> {
        let session_id = current_session_id(&self.tool_builder_params, "agent_list")?;
        let rows_of_tree = self
            .tool_builder_params
            .materials
            .store
            .load_session_tree(session_id)
            .await
            .map_err(|error| MekaError::ToolExecution {
                tool_name: "agent_list".to_string(),
                message: format!("failed to list sub-agents: {error}"),
            })?;

        // The tasks running a worker, so a row names the one a backgrounded call started, and
        // says what it was asked before the worker's own first prompt is saved.
        let tasks = self
            .tool_builder_params
            .materials
            .store
            .background_store()
            .list_running_background_tasks(session_id)
            .await
            .unwrap_or_else(|error| {
                tracing::warn!("failed to read the background tasks for agent_list: {error}");
                Vec::new()
            });
        let running = &self.tool_builder_params.materials.core.running_subagents;

        // Direct children only. Grandchildren belong to the worker that spawned them and are
        // reachable through *its* `agent_list`; listing them here would advertise ids this session
        // cannot follow up on.
        let mut rows = Vec::new();
        for row in rows_of_tree
            .iter()
            .filter(|row| row.parent_id == Some(session_id))
        {
            // A turn is a row of `turns`, the count the session's record carries: a task through
            // several tool rounds, or a prompt the turn took back to join a message to it, is one.
            let session = match self
                .tool_builder_params
                .materials
                .store
                .session_info(row.id)
                .await
            {
                Ok(session) => session,
                Err(error) => {
                    tracing::warn!(
                        "failed to read the record of sub-agent {id}: {error}",
                        id = row.id
                    );
                    None
                }
            };
            let task = tasks.iter().find(|task| task.subagent_id == Some(row.id));
            let asked = asked_excerpt(session.as_ref().map(|session| session.title.as_str()), task);
            rows.push(vec![
                row.id.to_string(),
                if running.is_running(row.id) {
                    "running"
                } else {
                    "idle"
                }
                .to_string(),
                task.map_or_else(|| "-".to_string(), |task| task.short_id().to_string()),
                session
                    .as_ref()
                    .map_or(0, |session| session.turn_count)
                    .to_string(),
                row.updated_at.clone(),
                row.cwd
                    .as_deref()
                    .map(|path| path.display().to_string())
                    .unwrap_or_default(),
                asked,
            ]);
        }

        if rows.is_empty() {
            return Ok(ToolOutput::text(
                "(no sub-agents spawned in this session)".to_string(),
                false,
            ));
        }
        Ok(ToolOutput::text(
            meka_base::text::format_columns(
                &[
                    "ID",
                    "Status",
                    "Task",
                    "Turns",
                    "Last active",
                    "Directory",
                    "Asked",
                ],
                &rows,
            ),
            false,
        ))
    }
}

/// What `agent_list` says a worker was asked: its first prompt as its row saved it, or until that
/// is saved, the label of the task running it as [`crate::background::shown_label`] words it.
/// Either is text a model wrote, shown on one line without control characters and cut to
/// [`ASKED_EXCERPT_CHARS`].
fn asked_excerpt(title: Option<&str>, task: Option<&meka_base::task::BackgroundTask>) -> String {
    match title.filter(|title| !title.is_empty()) {
        Some(title) => {
            meka_base::text::excerpt(&meka_base::text::sanitize_text(title), ASKED_EXCERPT_CHARS)
        }
        None => task
            .map(|task| crate::background::shown_label_within(task, ASKED_EXCERPT_CHARS))
            .unwrap_or_default(),
    }
}

/// How much of what a worker was asked `agent_list` shows: enough to tell two workers apart, not
/// the task itself, which the worker's own conversation holds.
const ASKED_EXCERPT_CHARS: usize = 80;

/// Puts a message in a sub-agent's inbox without waiting on it.
///
/// The child runs the same loop as its parent, so the message is read where any inbox item is:
/// at the child's next round boundary while it runs, or at the opening of its next follow-up
/// once it has finished. Which of the two happens is not this tool's to know, and it does not
/// need to: nothing is stranded either way.
pub(crate) struct AgentSteerTool {
    pub(crate) tool_builder_params: ToolBuilderParams,
}

/// `agent_steer`'s schema. Free-standing for the reason [`agent_spawn_definition`] is.
pub(crate) fn agent_steer_definition() -> ToolDefinition {
    ToolDefinition {
        name: "agent_steer".to_string(),
        description: "Send a message to a sub-agent you already spawned, without waiting for it: \
                      a correction, a change of course, something it should know. A sub-agent \
                      that is running reads it at its next step, or at once with `interrupt`; \
                      one that has finished reads it at the start of your next `agent_followup` \
                      to it. Returns at once, with no answer. Use `agent_followup` when you want \
                      the sub-agent's reply."
            .to_string(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "id": {
                    "type": "string",
                    "description": "The sub-agent's id, as returned by `agent_spawn` or \
                                    `agent_list`; a unique prefix is enough."
                },
                "message": {
                    "type": "string",
                    "description": "What to tell it."
                },
                "interrupt": {
                    "type": "boolean",
                    "description": "Cut the answer the sub-agent is writing so it reads this \
                                    now rather than after its current step; a tool it is running \
                                    still finishes first. Default false."
                }
            },
            "required": ["id", "message"]
        }),
        ..Default::default()
    }
}

#[async_trait]
impl Tool for AgentSteerTool {
    fn definition(&self) -> ToolDefinition {
        agent_steer_definition()
    }

    fn required_permission(&self) -> Permission {
        Permission::Read
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        _context: crate::ToolContext,
    ) -> Result<ToolOutput> {
        let message = super::util::require_str(&input, "message", "agent_steer")?;
        let interrupt =
            super::util::optional_bool(&input, "interrupt", "agent_steer")?.unwrap_or(false);
        let (_parent_sid, row) =
            require_child_session(&self.tool_builder_params, "agent_steer", &input).await?;
        let class = if interrupt {
            meka_base::conversation::InboxClass::Interrupt
        } else {
            meka_base::conversation::InboxClass::Steer
        };
        let params = &self.tool_builder_params;
        params
            .children
            .steer(params, row.id, class, message)
            .await
            .map_err(|error| MekaError::ToolExecution {
                tool_name: "agent_steer".to_string(),
                message: format!("failed to record the message: {error}"),
            })?;
        let when = if interrupt {
            "It stops the answer it is writing to read this, finishes a tool it is running first, \
             or reads it at the start of your next `agent_followup` to it if it has finished."
        } else {
            "It reads this at its next step if it is running, or at the start of your next \
             `agent_followup` to it."
        };
        Ok(ToolOutput::text(
            format!("Queued for sub-agent {}. {when}", row.id),
            false,
        ))
    }
}

/// Asks a sub-agent another question, on top of everything it already did.
pub(crate) struct AgentFollowupTool {
    /// The level of the agent holding this tool, read live at each call. A worker never runs above
    /// it, so switching the session down to `read` reaches workers spawned while it was at
    /// `unrestricted`.
    pub(crate) parent_permission: SharedPermission,
    pub(crate) tool_builder_params: ToolBuilderParams,
    /// As [`AgentSpawnTool::registry`], read at each follow-up: an agent that has lost the tool
    /// that loads since the spawn no longer gives a worker what it loads.
    pub(crate) registry: RegistryHandle,
    /// Sub-agents currently running a follow-up, keyed by session id. Shared with every other
    /// `agent_followup` on this registry.
    pub(crate) in_flight: InFlightFollowups,
}

/// Sub-agent sessions with a follow-up in progress.
///
/// Parallel tool calls in one turn run concurrently, so two follow-ups on the same worker would
/// interleave: both hydrate the same event log, both append to it, and the second overwrites the
/// first's view of what happened. A `std::sync::Mutex` over a set is enough because every critical
/// section is a set insert or removal, never an await.
pub(crate) type InFlightFollowups = Arc<std::sync::Mutex<std::collections::HashSet<Uuid>>>;

/// Claims a sub-agent for the duration of one follow-up, releasing it on drop so an error or a
/// cancellation mid-turn cannot leave the worker permanently marked busy.
pub(crate) struct FollowupGuard {
    in_flight: InFlightFollowups,
    agent_id: Uuid,
}

impl FollowupGuard {
    pub(crate) fn claim(in_flight: &InFlightFollowups, agent_id: Uuid) -> Option<Self> {
        let mut guard = meka_base::sync::lock(in_flight);
        if !guard.insert(agent_id) {
            return None;
        }
        drop(guard);
        Some(Self {
            in_flight: Arc::clone(in_flight),
            agent_id,
        })
    }
}

impl Drop for FollowupGuard {
    fn drop(&mut self) {
        meka_base::sync::lock(&self.in_flight).remove(&self.agent_id);
    }
}

/// What the agent of `registry`, at `level` with `approvals` on or off now, gives a worker of its
/// tools under `scope` ([`RegistryHandle::gives`]), at the door of the tool `tool_name`.
fn given(
    registry: &RegistryHandle,
    scope: &ToolScope,
    level: Permission,
    approvals: bool,
    tool_name: &'static str,
) -> Result<crate::Given> {
    registry
        .gives(scope, level, approvals)
        .ok_or_else(|| MekaError::ToolExecution {
            tool_name: tool_name.to_string(),
            message: "tool registry is no longer available.".to_string(),
        })
}

/// The spec a follow-up actually runs under: the recorded grant, narrowed by whatever the operator
/// has denied since and by what the parent, whose registry is `parent`, can reach now, at `level`
/// with `approvals` on or off; with the servers' listings the parent holds now, which the worker's
/// registry is built from for this run.
///
/// Named rather than inlined at the call site because the narrowing is the security property and it
/// is not observable there: the stored spec is deliberately left alone, so the only assertion a
/// test could make against the call site is that the recording did not change, which is true
/// whether or not the narrowing happened.
///
/// The spec is a floor on restriction, never a license: config can only narrow it, and `..spec`
/// carries everything config has no opinion about.
fn combined_for_followup(
    spec: SubagentSpec,
    config_scope: &ToolScope,
    parent: &RegistryHandle,
    level: Permission,
    approvals: bool,
    memory_access: MemoryAccess,
) -> Result<(SubagentSpec, ServerListings)> {
    let crate::Given { scope, listings } = given(
        parent,
        &spec.tool_scope().narrow(config_scope),
        level,
        approvals,
        "agent_followup",
    )?;
    let combined = SubagentSpec {
        denied_servers: scope.denied_server_list(),
        denied_tools: scope.denied_tool_list(),
        allowed_servers: scope.allowed_server_list(),
        allowed_tools: scope.allowed_tool_list(),
        memory: spec.memory.min(memory_access),
        ..spec
    };
    Ok((combined, listings))
}

/// `agent_followup`'s schema. Free-standing for the reason [`agent_spawn_definition`] is.
pub(crate) fn agent_followup_definition() -> ToolDefinition {
    ToolDefinition {
        name: "agent_followup".to_string(),
        description: "Ask a sub-agent you already spawned another question. It keeps its own \
                      conversation, so it still remembers what it found and can build on it \
                      rather than starting over from a summary. Returns its new report. The \
                      sub-agent runs under the terms it was spawned with (same permission \
                      level, same scope, same restrictions), which your current settings \
                      cannot widen. \
                      Get ids from `agent_spawn`'s result or from `agent_list`."
            .to_string(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "id": {
                    "type": "string",
                    "description": "The sub-agent's id, as returned by `agent_spawn` or \
                                    `agent_list`; a unique prefix is enough."
                },
                "prompt": {
                    "type": "string",
                    "description": "The follow-up question or task."
                },
                "scratchpad": {
                    "type": "string",
                    "description": "If provided, save the sub-agent's new report to your \
                                    scratchpad under this name instead of returning it inline."
                }
            },
            "required": ["id", "prompt"]
        }),
        ..Default::default()
    }
}

#[async_trait]
impl Tool for AgentFollowupTool {
    fn definition(&self) -> ToolDefinition {
        agent_followup_definition()
    }

    fn required_permission(&self) -> Permission {
        Permission::Read
    }

    fn as_detachable(&self) -> Option<&dyn crate::Detachable> {
        Some(self)
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        context: crate::ToolContext,
    ) -> Result<ToolOutput> {
        crate::start_and_run(self, input, context).await
    }
}

#[async_trait]
impl crate::Detachable for AgentFollowupTool {
    /// Everything up to a built worker that is claimed, locked, hydrated, running and recorded on
    /// its row: every refusal and every write. The run is the worker's turn.
    async fn start(
        &self,
        input: serde_json::Value,
        context: &crate::ToolContext,
    ) -> Result<crate::Started> {
        let prompt = super::util::require_str(&input, "prompt", "agent_followup")?;
        let agent_id = require_child_session(&self.tool_builder_params, "agent_followup", &input)
            .await?
            .1
            .id;
        let Some(claim) = FollowupGuard::claim(&self.in_flight, agent_id) else {
            return Err(MekaError::ToolExecution {
                tool_name: "agent_followup".to_string(),
                message: format!(
                    "sub-agent '{agent_id}' is busy. Wait for the call already running against it to \
                     return before asking again."
                ),
            });
        };
        // Resolving the id awaited, and a concurrent `agent_delete` finishing inside that window
        // would leave this turn writing to a session that no longer exists. Asked again under the
        // guard, by the full id, the row is either still there or the refusal is honest.
        let (parent_sid, row) = resolve_child_session(
            &self.tool_builder_params,
            "agent_followup",
            &agent_id.to_string(),
        )
        .await?;

        // The terms come off the session row, never from this agent's current state. See
        // `SubagentSpec`.
        let spec_json = self
            .tool_builder_params
            .materials
            .store
            .load_subagent_spec(agent_id)
            .await
            .map_err(|error| MekaError::ToolExecution {
                tool_name: "agent_followup".to_string(),
                message: format!("failed to load sub-agent spec: {error}"),
            })?
            .ok_or_else(|| MekaError::ToolExecution {
                tool_name: "agent_followup".to_string(),
                message: format!(
                    "sub-agent '{agent_id}' has no recorded spawn terms, so it cannot be resumed \
                     safely. Spawn a new one."
                ),
            })?;
        let spec: SubagentSpec =
            serde_json::from_str(&spec_json).map_err(|error| MekaError::ToolExecution {
                tool_name: "agent_followup".to_string(),
                message: format!("sub-agent '{agent_id}' has an unreadable spec: {error}"),
            })?;
        // The spec records what the worker was granted; it is not a license to ignore what applies
        // now. Config may have gained deny lists since the spawn (most likely across the restart
        // an old worker had to survive to be here), and the memory grant is re-clamped against
        // what this agent currently holds, so a worker cannot outlive its granter's own limits.
        // Both combines take the more restrictive side, so neither can widen the worker.
        let ceiling = self.parent_permission.get();
        let (spec, listings) = combined_for_followup(
            spec,
            &self.tool_builder_params.config_scope,
            &self.registry,
            ceiling,
            // As at the spawn: with approvals on, a load above the level is asked about and not
            // out of this agent's reach.
            self.parent_permission.approvals(),
            self.tool_builder_params.memory_access,
        )?;

        let effective_permission = spec.effective_permission(ceiling);
        // Narrowed to the parent's setting now, as the level is: a `none` the installation has
        // since adopted reaches a worker spawned under `host`, and never the other way.
        let network = spec
            .network
            .narrowest(self.tool_builder_params.cells.network);
        // The worker's own cwd, as recorded when it was spawned, not the parent's current one: a
        // `/cd` between the spawn and the follow-up must not move a worker mid-task. A worker
        // with a stated scope takes its directory and roots off its spawn terms instead, each held
        // to the directory those terms name rather than to where a link standing there now leads.
        // Either way what it holds goes back through the acceptor against the parent's reach *now*,
        // at the level the worker runs at now: a parent that has moved to a directory that no
        // longer contains it is refused rather than resuming a writer it could not spawn today, the
        // way `effective_permission` narrows the worker to what the parent currently holds. One
        // rule for both doors, or a bare worker keeps writing under the very directory a shaped one
        // is refused.
        let cells = &self.tool_builder_params.cells;
        let reads = cells.site().read_scope();
        let parent = ParentReach {
            level: ceiling,
            cwd: &cells.cwd,
            roots: &cells.roots,
            reads: &reads,
        };
        let recorded = spec
            .stated_scope()
            .map_err(|reason| MekaError::ToolExecution {
                tool_name: "agent_followup".to_string(),
                message: format!(
                    "sub-agent '{agent_id}' has spawn terms this Meka cannot read: {reason}"
                ),
            })?;
        let workspace = match &recorded {
            None => {
                let cwd = row
                    .cwd
                    .as_deref()
                    .map(PathBuf::from)
                    .unwrap_or_else(|| cells.cwd.get());
                admit_within_parent_reach(
                    &parent,
                    effective_permission == Permission::Workspace,
                    &cwd,
                    &cwd,
                )
                .map_err(|error| MekaError::ToolExecution {
                    tool_name: "agent_followup".to_string(),
                    message: format!(
                        "sub-agent '{agent_id}' works in a directory this session can no longer \
                         grant: {error}"
                    ),
                })?;
                worker_workspace(cells, None, cwd, network)
            }
            Some(recorded) => {
                let accepted =
                    accept_recorded_worker_scope(&parent, effective_permission, recorded).map_err(
                        |error| MekaError::ToolExecution {
                            tool_name: "agent_followup".to_string(),
                            message: format!(
                                "sub-agent '{agent_id}' was spawned with a scope this session can \
                                 no longer grant: {error}"
                            ),
                        },
                    )?;
                let cwd = accepted.working_directory.clone();
                worker_workspace(cells, Some(&accepted), cwd, network)
            }
        };
        let scope_lines = scope_report(
            &workspace,
            effective_permission,
            meka_base::sandbox::held_network(
                &self.tool_builder_params.materials.core.sandbox_capability,
                workspace.network,
            ),
        );

        // `!=`, not `<`. The derived `Ord` is display order, which the enum doc says must not
        // decide authority. `greatest_within_both` never resolves above the recorded rung, so any
        // difference is a narrowing, and every one is worth saying out loud.
        if effective_permission != spec.permission {
            let recorded = spec.permission;
            tracing::info!(
                "sub-agent {agent_id} runs at `{effective_permission}` rather than its recorded \
                 `{recorded}`: this session has since been restricted"
            );
        }

        let started = self
            .tool_builder_params
            .children
            .follow_up(
                &self.tool_builder_params,
                parent_sid,
                agent_id,
                ChildTerms {
                    spec,
                    workspace,
                    permission: effective_permission,
                    listings,
                },
                prompt,
                context,
            )
            .await?;
        let redirected = super::util::redirects_to_scratchpad(&input);
        let id = started.id;
        Ok(crate::Started::running(
            Some(id),
            move |context| async move {
                // Bound rather than discarded, so it lasts the whole of the worker's turn.
                let _claim = claim;
                let ending = (started.run)(context).await;
                worker_report(id, &scope_lines, ending, redirected)
            },
        ))
    }
}

/// Discards a sub-agent and everything it accumulated.
pub(crate) struct AgentDeleteTool {
    pub(crate) tool_builder_params: ToolBuilderParams,
    /// Shared with this registry's `agent_followup`, so the two cannot run on one worker at once.
    pub(crate) in_flight: InFlightFollowups,
}

/// `agent_delete`'s schema. Free-standing for the reason [`agent_spawn_definition`] is.
pub(crate) fn agent_delete_definition() -> ToolDefinition {
    ToolDefinition {
        name: "agent_delete".to_string(),
        description: "Delete a sub-agent you spawned, discarding its conversation, its \
                      scratchpad entries and any sub-agents it spawned in turn. Files it wrote, \
                      and your own conversation and scratchpad, are untouched."
            .to_string(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "id": {
                    "type": "string",
                    "description": "The sub-agent's id, as returned by `agent_spawn` or \
                                    `agent_list`; a unique prefix is enough."
                }
            },
            "required": ["id"]
        }),
        ..Default::default()
    }
}

#[async_trait]
impl Tool for AgentDeleteTool {
    fn definition(&self) -> ToolDefinition {
        agent_delete_definition()
    }

    fn required_permission(&self) -> Permission {
        Permission::Read
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        _context: crate::ToolContext,
    ) -> Result<ToolOutput> {
        // Claimed between resolving the id and confirming the row, mirroring `agent_followup`, so
        // the two serialize on one worker whichever arrives first. Parallel tool calls in a single
        // turn make this reachable: without it, a delete completing inside a follow-up's ownership
        // check leaves that follow-up writing to a deleted session and failing on a foreign-key
        // violation, a raw database error, on a path where the model did nothing wrong.
        let agent_id = require_child_session(&self.tool_builder_params, "agent_delete", &input)
            .await?
            .1
            .id;
        let Some(_guard) = FollowupGuard::claim(&self.in_flight, agent_id) else {
            return Err(MekaError::ToolExecution {
                tool_name: "agent_delete".to_string(),
                message: format!(
                    "sub-agent '{agent_id}' is busy. Wait for the call already running against it to \
                     return before deleting it."
                ),
            });
        };
        let (_parent_sid, row) = resolve_child_session(
            &self.tool_builder_params,
            "agent_delete",
            &agent_id.to_string(),
        )
        .await?;
        // Through a door that refuses a worker someone holds, because the guard above serializes
        // this against this registry's follow-ups only: a spawn detached with `background: true`
        // holds the worker's own lock while it runs and never enters the guard, and neither does a
        // sub-agent of the worker's own.
        let params = &self.tool_builder_params;
        params
            .children
            .delete(params, row.id)
            .await
            .map_err(|error| MekaError::ToolExecution {
                tool_name: "agent_delete".to_string(),
                message: match error {
                    // One another process holds is at work there, as one refusing here is.
                    MekaError::SessionLocked(_) | MekaError::SubagentAtWork { .. } => {
                        format!("{} before deleting it.", MekaError::SubagentAtWork {
                            id: agent_id
                        })
                    }
                    error => format!("failed to delete sub-agent: {error}"),
                },
            })?;
        let id = row.id;
        tracing::info!("deleted sub-agent session {id}");
        Ok(ToolOutput::text(format!("deleted agent {}", row.id), false))
    }
}

/// The workspace a worker is built on, resolved by the door that builds it: the parent's own
/// handles for a bare worker, a directory and roots of its own for one whose spawn stated a
/// scope. One value rather than two arguments because the pair is decided together and a worker
/// holding one door's directory with the other's roots is a boundary nobody granted.
pub struct WorkerWorkspace {
    pub cwd: SharedCwd,
    pub roots: SharedRoots,
    /// What the worker reads beyond `roots`; see
    /// [`SubagentSpec::additional_readable_directories`].
    pub read_only_roots: SharedRoots,
    /// Whether the worker's reads are confined, and to what beyond its roots: the parent's
    /// boundary, or one its scope switched on
    /// ([`meka_base::workspace::ReadBoundary::for_worker`]).
    pub read_boundary: meka_base::workspace::ReadBoundary,
    /// What the worker's shell and `web_fetch` may reach; see [`SubagentSpec::network`].
    pub network: meka_base::config::Network,
}

/// The workspace a worker holds: its own, from the `scope` its spawn stated, or its parent's
/// handles for a bare worker, with `bare_cwd` as the directory a bare worker works in, the
/// parent's as snapshotted at spawn or as read back off the row on a follow-up. One function for
/// both doors, so neither pairs one scope's directory with the other's roots.
fn worker_workspace(
    cells: &crate::session::SessionCells,
    scope: Option<&WorkerScope>,
    bare_cwd: PathBuf,
    network: meka_base::config::Network,
) -> WorkerWorkspace {
    match scope {
        Some(scope) => WorkerWorkspace {
            cwd: SharedCwd::new(scope.working_directory.clone()),
            roots: SharedRoots::new(scope.additional_workspace_directories.clone()),
            read_only_roots: SharedRoots::new(scope.additional_readable_directories.clone()),
            read_boundary: cells.read_boundary.for_worker(true),
            network,
        },
        None => WorkerWorkspace {
            cwd: SharedCwd::new(bare_cwd),
            roots: cells.roots.clone(),
            read_only_roots: cells.read_only_roots.clone(),
            read_boundary: cells.read_boundary.for_worker(false),
            network,
        },
    }
}

/// The scope a worker holds, as its parent reads it in the spawn and follow-up result: its level
/// and the environment block's own scope lines, so the parent reads the worker's scope in the
/// words it reads its own. `shell_network` is what the worker's shell holds for its setting.
fn scope_report(
    workspace: &WorkerWorkspace,
    level: Permission,
    shell_network: meka_base::config::Network,
) -> String {
    let cwd = workspace.cwd.get();
    let roots = workspace.roots.get();
    let readable = meka_base::workspace::additional_readable_directories(
        workspace.read_boundary.confined,
        level,
        &workspace.cwd,
        &workspace.roots,
        &workspace.read_only_roots,
        &workspace.read_boundary.directories,
    );
    format!(
        "Permission: {level}\n{}",
        meka_base::workspace::render_scope_lines(&meka_base::workspace::ScopeLines {
            permission: level,
            cwd: &cwd,
            roots: &roots,
            readable: readable.as_deref(),
            network: workspace.network,
            shell_network,
            directories: &workspace.read_boundary.directories,
        })
    )
}

/// What a worker runs on: `pinned`, or the profile its parent names now when there is none.
///
/// One door for `agent_spawn` and `agent_followup`. The spawn passes the profile its call chose;
/// the follow-up passes what a pinned worker's own row names, because a session runs on the profile
/// its row names and that row moves only by an explicit act (an import onto another profile),
/// which a follow-up honors rather than undoes. An unpinned worker's row is not
/// consulted: it is rewritten from the parent after every follow-up, so the parent's live cell is
/// the truth. A name that no longer resolves is refused by name, as resuming a root session on a
/// deleted profile is.
pub async fn worker_binding(
    params: &ToolBuilderParams,
    pinned: Option<&str>,
    tool_name: &'static str,
) -> Result<meka_provider::ResolvedProfile> {
    match pinned {
        Some(name) => {
            meka_provider::resolved_profile(&params.materials.providers, name.to_string())
                .await
                .map_err(|error| MekaError::ToolExecution {
                    tool_name: tool_name.to_string(),
                    message: format!("cannot run the sub-agent on profile '{name}': {error}"),
                })
        }
        // The named profile, not what serves the parent's turn now: a fallback is one turn's
        // substitution, and the worker's own turn routes by the breaker like any other, so its row
        // names the profile the parent's does and its turn's row says who served it.
        None => Ok(params.cells.profile.named()),
    }
}

/// The scope a spawn call states, as spelled, or `None` for a bare call, by the one rule the spec
/// is read by ([`WorkerScope::from_fields`]); a list beside no `working_directory` is refused with
/// the remedy. An empty list counts as absent, since a model emits `[]` for "nothing to add".
fn requested_worker_scope(input: &serde_json::Value) -> Result<Option<WorkerScope>> {
    WorkerScope::from_fields(
        optional_str(input, "working_directory", "agent_spawn")?.map(PathBuf::from),
        directory_array(input, "additional_workspace_directories")?,
        directory_array(input, "additional_readable_directories")?,
    )
    .map_err(|_| MekaError::ToolExecution {
        tool_name: "agent_spawn".to_string(),
        message: "name `working_directory` beside a directory list; \".\" is your working \
                  directory alone, so list your other directories to keep them"
            .to_string(),
    })
}

/// The directories a scope field names, by the one rule every list is read by. An entry that is
/// not a string refuses the call rather than being dropped: the list confines, so an entry
/// dropped from it would widen the scope the parent meant to state, and beside no
/// `working_directory` a dropped list would read as a bare spawn with the parent's whole scope. A
/// blank entry names nothing and is dropped; a missing or null field is an empty list.
fn directory_array(input: &serde_json::Value, key: &str) -> Result<Vec<PathBuf>> {
    Ok(string_or_list(input, key, "agent_spawn")?
        .unwrap_or_default()
        .into_iter()
        .map(PathBuf::from)
        .collect())
}

/// The names a list parameter gives, each trimmed, by the one rule every list is read by:
/// `None` when the parameter is not given. A bare string is the one name it gives; read as
/// nothing, `deny_tools: "file_write"` would spawn an unrestricted worker in place of the
/// restricted one the caller asked for.
fn name_list(input: &serde_json::Value, key: &str) -> Result<Option<Vec<String>>> {
    Ok(string_or_list(input, key, "agent_spawn")?.map(|names| {
        names
            .into_iter()
            .map(|name| name.trim().to_string())
            .collect()
    }))
}

/// Parse the caller's optional `permission` string. An unrecognized string is a hard error, not a
/// silent fallback.
fn parse_subagent_permission(requested: Option<&str>) -> Result<Option<Permission>> {
    requested
        .map(|text| {
            text.parse::<Permission>()
                .map_err(|message| MekaError::ToolExecution {
                    tool_name: "agent_spawn".to_string(),
                    message,
                })
        })
        .transpose()
}

/// What a sub-agent's shell and `web_fetch` may reach: the parent's setting when the call names
/// none, which at `unrestricted` is what the parent itself holds, `web_fetch` cut and a shell
/// nothing sandboxes; the named setting when it lies within the parent's; and a refusal for one
/// above the parent's, since a worker never reaches wider than its parent, and for a cut beside
/// `unrestricted`, which would state one the shell cannot hold.
fn resolve_subagent_network(
    requested: Option<&str>,
    parent: meka_base::config::Network,
    level: Permission,
) -> Result<meka_base::config::Network> {
    let refuse = |message: String| MekaError::ToolExecution {
        tool_name: "agent_spawn".to_string(),
        message,
    };
    let Some(requested) = requested else {
        return Ok(parent);
    };
    let requested: meka_base::config::Network = requested
        .parse()
        .map_err(|error: String| refuse(format!("`network`: {error}")))?;
    if requested.narrowest(parent) != requested {
        let within: Vec<String> = meka_base::config::Network::LADDER
            .iter()
            .skip_while(|value| **value != parent)
            .map(|value| format!("`{value}`"))
            .collect();
        let separator = if within.len() > 1 { "," } else { "" };
        return Err(refuse(format!(
            "`network: \"{requested}\"` is above your own `{parent}`; name {}{separator} or leave \
             it out",
            within.join(" or ")
        )));
    }
    if requested != meka_base::config::Network::Host && level == Permission::Unrestricted {
        return Err(refuse(format!(
            "`network: \"{requested}\"` cannot hold at `unrestricted`, whose shell is not \
             sandboxed; name a lower level"
        )));
    }
    Ok(requested)
}

/// The level a sub-agent runs at: the parent's when the call names none, the named level when
/// it lies within the parent's, and a refusal above it, named so the model can lower its ask.
/// Never a silent clamp: a worker at a level the call did not ask for is a worker whose scope
/// the parent misreads. `SharedPermission::with_ceiling` flattens a grandchild's ceiling to the
/// *root* cell on the precondition that what this returns never exceeds the parent.
fn resolve_subagent_permission(
    requested: Option<Permission>,
    parent: Permission,
) -> Result<Permission> {
    match requested {
        Some(requested) if !requested.is_within(parent) => Err(MekaError::ToolExecution {
            tool_name: "agent_spawn".to_string(),
            message: format!(
                "`permission: \"{requested}\"` is above your own level `{parent}`; name `{parent}` \
                 or lower, or leave it out"
            ),
        }),
        Some(requested) => Ok(requested),
        None => Ok(parent),
    }
}

/// Restrict an `EnabledPermissions` set to the levels *contained by* `ceiling`, through
/// [`Permission::is_within`] so this door asks the same question every other bound does.
///
/// Defense-in-depth for the permission clamp: sub-agents have no runtime permission-switch path
/// today, so their initial level is what governs, but bounding the enabled set means any future
/// switch path cannot climb a sub-agent back past the ceiling its parent set. Falls back to a
/// singleton `{ceiling}` set when the intersection is empty: a parent that enabled only
/// `unrestricted` and hands down a `read` ceiling leaves nothing behind.
fn clamp_enabled_permissions(
    enabled: EnabledPermissions,
    ceiling: Permission,
) -> EnabledPermissions {
    EnabledPermissions::from_levels(enabled.iter().filter(|level| level.is_within(ceiling)))
        .unwrap_or_else(|| {
            EnabledPermissions::from_levels([ceiling]).unwrap_or(EnabledPermissions::DEFAULT)
        })
}

/// Compute the recursion budget for a sub-agent one level below a `AgentSpawnTool` with the given
/// `remaining_depth` / `absolute_depth`, honoring an optional `max_depth` override.
///
/// Returns `(child_remaining, child_absolute, allow_nested)`. `remaining_depth` is the budget
/// seeded from `[subagents].max_depth`; `max_depth` may lower it but never raise it.
/// `absolute_depth` is the monotonic hard counter: it always increments and, once it reaches
/// [`SUBAGENT_ABSOLUTE_MAX_DEPTH`], no further `agent_spawn` is granted. A nested `agent_spawn` is
/// granted only when both budgets allow it.
///
/// The override is clamped because `[subagents].max_depth` is documented as a ceiling
/// ("`max_depth = 1` means sub-agents cannot spawn further sub-agents"), and an
/// unclamped override would make it merely a default that one `agent_spawn` passing `max_depth:
/// 15` re-grants at every level. Recursion is still bounded by [`SUBAGENT_ABSOLUTE_MAX_DEPTH`], so
/// this is about the config key meaning what it says rather than about termination.
fn child_spawn_depth(
    remaining_depth: usize,
    absolute_depth: usize,
    max_depth_override: Option<usize>,
) -> (usize, usize, bool) {
    let inherited = remaining_depth.saturating_sub(1);
    let child_remaining = match max_depth_override {
        Some(requested) => requested.min(inherited),
        None => inherited,
    };
    let child_absolute = absolute_depth + 1;
    let allow_nested = child_remaining >= 1 && child_absolute < SUBAGENT_ABSOLUTE_MAX_DEPTH;
    (child_remaining, child_absolute, allow_nested)
}

/// Compose the sub-agent's first-turn message from an optional parent directive and an optional
/// skill with its rendered body: the invocation [`meka_base::skills::invocation`] makes when there
/// is a skill, the directive as words when not. Returns `None` only when both inputs are absent;
/// the caller treats that as an error.
fn compose_subagent_task(
    prompt: Option<&str>,
    skill: Option<(&str, String)>,
) -> Option<meka_base::conversation::ContentBlock> {
    match (prompt, skill) {
        (prompt, Some((name, body))) => Some(meka_base::skills::invocation(
            name,
            prompt.unwrap_or_default().to_string(),
            body,
        )),
        (Some(prompt), None) => Some(meka_base::conversation::ContentBlock::Text {
            text: prompt.to_string(),
            provider_fields: None,
        }),
        (None, None) => None,
    }
}

/// Helpers the sub-agent tools' tests share with the tests of the runtime's port.
#[cfg(any(test, feature = "testing"))]
pub mod testing {
    use meka_provider::Provider;
    use meka_store::Store;

    use super::*;

    pub async fn store_for_test() -> Store {
        Store::for_test().await
    }

    pub fn spec_for_test(permission: Permission) -> SubagentSpec {
        SubagentSpec {
            permission,
            enabled_permissions: vec![Permission::None, permission],
            denied_servers: vec!["mekabridge".to_string()],
            denied_tools: vec!["file_write".to_string()],
            allowed_servers: None,
            allowed_tools: None,
            memory: MemoryAccess::None,
            instructions: InstructionAccess::Inherit,
            inherited_scratchpad: vec!["build_log".to_string()],
            remaining_depth: 2,
            absolute_depth: 1,
            working_directory: None,
            additional_workspace_directories: Vec::new(),
            additional_readable_directories: Vec::new(),
            network: meka_base::config::Network::Host,
            profile: None,
        }
    }

    pub fn binding_on(provider: Arc<dyn Provider>) -> meka_provider::PublishedProfile {
        binding_named(provider, "test-profile")
    }

    /// The same, with the profile *name* chosen, for a test that needs the parent's live profile to
    /// differ from what its row records.
    pub(crate) fn binding_named(
        provider: Arc<dyn Provider>,
        profile: &str,
    ) -> meka_provider::PublishedProfile {
        meka_provider::PublishedProfile::detached(&meka_provider::ResolvedProfile {
            provider,
            profile: profile.to_string(),
            context_window: 200_000,
            vision: true,
            max_output_tokens: None,
        })
    }

    /// The sub-agents' set of follow-ups in flight, which `agent_followup` and `agent_delete`
    /// share on one registry.
    pub type InFlightFollowups = super::InFlightFollowups;

    /// `agent_list` over `tool_builder_params`.
    pub fn agent_list_for_test(tool_builder_params: ToolBuilderParams) -> impl Tool {
        AgentListTool {
            tool_builder_params,
        }
    }

    /// `agent_steer` over `tool_builder_params`.
    pub fn agent_steer_for_test(tool_builder_params: ToolBuilderParams) -> impl Tool {
        AgentSteerTool {
            tool_builder_params,
        }
    }

    /// `agent_followup` for a parent at `parent_permission` holding `registry`, sharing
    /// `in_flight`.
    pub fn agent_followup_for_test(
        parent_permission: SharedPermission,
        tool_builder_params: ToolBuilderParams,
        registry: &crate::ToolRegistry,
        in_flight: InFlightFollowups,
    ) -> impl Tool + crate::Detachable {
        AgentFollowupTool {
            parent_permission,
            tool_builder_params,
            registry: registry.handle(),
            in_flight,
        }
    }

    /// `agent_delete`, sharing `in_flight` with a registry's `agent_followup`.
    pub fn agent_delete_for_test(
        tool_builder_params: ToolBuilderParams,
        in_flight: InFlightFollowups,
    ) -> impl Tool {
        AgentDeleteTool {
            tool_builder_params,
            in_flight,
        }
    }

    /// Claim `agent_id` in `in_flight` as a follow-up in progress does, until the returned guard
    /// drops; `None` when it is claimed already.
    pub fn claim_followup_for_test(
        in_flight: &InFlightFollowups,
        agent_id: Uuid,
    ) -> Option<impl Sized> {
        FollowupGuard::claim(in_flight, agent_id)
    }

    /// The `task_*` tools of the session `site` names, `task_cancel` reaching the store.
    pub fn task_tools_for_test(
        store: Store,
        site: crate::session::ToolSite,
        tasks: crate::background::BackgroundTasks,
    ) -> Vec<Arc<dyn Tool>> {
        crate::task_tools::build(
            store.clone(),
            site,
            Arc::new(crate::task_tools::StoreTasks::new(store, tasks)),
        )
    }

    /// A spec of a worker that stated no scope, denies and inherits nothing and may not spawn,
    /// at `permission` within `enabled_permissions` and with `memory`.
    pub fn bare_spec_for_test(
        permission: Permission,
        enabled_permissions: Vec<Permission>,
        memory: MemoryAccess,
    ) -> SubagentSpec {
        SubagentSpec {
            permission,
            enabled_permissions,
            denied_servers: Vec::new(),
            denied_tools: Vec::new(),
            allowed_servers: None,
            allowed_tools: None,
            memory,
            instructions: InstructionAccess::None,
            inherited_scratchpad: Vec::new(),
            remaining_depth: 0,
            absolute_depth: 1,
            working_directory: None,
            additional_workspace_directories: Vec::new(),
            additional_readable_directories: Vec::new(),
            network: meka_base::config::Network::Host,
            profile: None,
        }
    }

    /// What a test above asserts of a spawn's recorded terms, by the names the spec gives them.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct TermsForTest {
        pub permission: Permission,
        pub denied_servers: Vec<String>,
        pub denied_tools: Vec<String>,
        pub allowed_servers: Option<Vec<String>>,
        pub allowed_tools: Option<Vec<String>>,
        pub memory: MemoryAccess,
        pub network: meka_base::config::Network,
    }

    impl SubagentSpec {
        /// The terms a test above asserts of what a spawn recorded.
        pub fn terms_for_test(&self) -> TermsForTest {
            TermsForTest {
                permission: self.permission,
                denied_servers: self.denied_servers.clone(),
                denied_tools: self.denied_tools.clone(),
                allowed_servers: self.allowed_servers.clone(),
                allowed_tools: self.allowed_tools.clone(),
                memory: self.memory,
                network: self.network,
            }
        }

        /// [`Self::stated_scope`], for a test above.
        pub fn stated_scope_for_test(&self) -> std::result::Result<Option<WorkerScope>, String> {
            self.stated_scope()
        }

        /// The working directory the spawn stated, for a test above.
        pub fn working_directory_for_test(&self) -> &Option<PathBuf> {
            &self.working_directory
        }

        /// The readable directories the spawn stated, for a test above.
        pub fn additional_readable_directories_for_test(&self) -> &[PathBuf] {
            &self.additional_readable_directories
        }
    }

    impl crate::ToolRegistry {
        /// [`Self::new_with_filter`], for a test above.
        pub fn new_with_filter_for_test(filter: meka_base::config::BuiltinToolFilter) -> Self {
            Self::new_with_filter(filter)
        }
    }

    impl ToolBuilderParams {
        /// Point these params at one provider, the way `assemble_agent_with` points the real ones
        /// at the session's. A method rather than a field write so a test reads as "the parent is
        /// running on this", which is what the cells' profile means.
        pub fn on_provider(mut self, provider: Arc<dyn Provider>) -> Self {
            self.cells.profile = binding_on(provider);
            self
        }
    }
}

#[cfg(test)]
mod tests;
