//! The doors a host reaches what a process serves through, so it names nothing below the runtime:
//! the installation, the MCP client, memories, skills, accounts and the screen's recall. Each
//! operation is the function below the runtime that today's doors call, called at each call so it
//! follows an edit applied since, and a write is the one every door of its store converges on:
//! [`MemoryStore::put`], [`SkillCache::write`] and [`SkillCache::delete`]. The doors are made once,
//! as the process is opened, and handed out as clones.

use std::{path::PathBuf, sync::Arc};

use chrono::{DateTime, Utc};
use meka_base::{
    config::ResolvedConfig,
    conversation::{ContentBlock, InvocationKind},
    error::{MekaError, Result},
    memory::Memory,
    skills::{DeletedSkill, SavedSkill, Skill, SkillCache, SkillIndex, SkillWrite},
};
pub(crate) use meka_provider::{AccountIdentity, AccountUsage, UsageStats};
use meka_store::memory::MemoryStore;
pub(crate) use meka_store::memory::{BodyWrite, IfExists, MemoryFilter, MemoryView, MemoryWrite};

use super::assembly::{Assembly, SharedDeps};

/// The memories a process keeps, as the shell, HTTP and the screen read and write them.
#[derive(Clone)]
pub(crate) struct Memories {
    store: Arc<MemoryStore>,
}

/// A memory a search found, as the index lists it now, with the words of it the search was found
/// on.
#[derive(Debug, Clone)]
pub(crate) struct FoundMemory {
    pub(crate) memory: Memory,
    pub(crate) excerpt: String,
}

/// One memory with its body, and the memories whose references name it.
#[derive(Debug, Clone)]
pub(crate) struct ShownMemory {
    pub(crate) memory: Memory,
    pub(crate) referenced_by: Vec<String>,
}

/// One memory file of an export as read: where it lies, whose stem names the memory and which a
/// refusal about it names, and its text.
#[derive(Debug, Clone)]
pub(crate) struct ExportedMemoryFile {
    pub(crate) path: PathBuf,
    pub(crate) text: String,
}

impl Memories {
    /// The memories every session of `assembly` keeps. The store reads and writes whatever
    /// `[memory].enabled` says, since that switch decides whether an agent keeps memories and not
    /// whether the operator reaches what is stored.
    pub(crate) fn new(assembly: &Assembly) -> Self {
        Self {
            store: Arc::clone(&assembly.memories),
        }
    }

    /// The memories `filter` selects, in index order and without their bodies.
    pub(crate) async fn list(&self, filter: &MemoryFilter) -> Result<Vec<Memory>> {
        self.store.list(filter).await.map_err(as_refusal)
    }

    /// The memories a search for `words` finds within `filter`, best first and at most `limit`:
    /// the ladder the agent's `memory_search` climbs, so an operator and the model find the same
    /// memories for the same words. Each is read again from its own tier, and one deleted since the
    /// search is left out rather than invented. Words with nothing searchable in them find nothing.
    pub(crate) async fn search(
        &self,
        words: &str,
        filter: &MemoryFilter,
        limit: usize,
    ) -> Result<Vec<FoundMemory>> {
        let found = self
            .store
            .find(&[words.to_string()], filter, limit)
            .await
            .map_err(as_refusal)?;
        let mut listed = Vec::new();
        for hit in found.map(|found| found.results.hits).unwrap_or_default() {
            let view = MemoryView::for_operator(Some(&hit.project));
            if let Some(memory) = self.store.get(&hit.name, &view).await.map_err(as_refusal)? {
                listed.push(FoundMemory {
                    memory,
                    excerpt: hit.excerpt,
                });
            }
        }
        Ok(listed)
    }

    /// One memory within `view`, body included, with the names of the memories that cite it. An
    /// operator reading a memory is not the agent recalling it, so no read is recorded.
    pub(crate) async fn show(&self, name: &str, view: &MemoryView) -> Result<ShownMemory> {
        let memory = self
            .store
            .get(name, view)
            .await
            .map_err(as_refusal)?
            .ok_or_else(|| MekaError::MemoryNotFound {
                name: name.to_string(),
            })?;
        let referenced_by = self
            .store
            .referenced_by(&memory.name, &MemoryView::citing(&memory.project))
            .await
            .map_err(as_refusal)?
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        Ok(ShownMemory {
            memory,
            referenced_by,
        })
    }

    /// Create or update one memory: [`MemoryStore::put`], every door's rules in one transaction.
    pub(crate) async fn write(&self, write: MemoryWrite) -> Result<Memory> {
        self.store.put(write).await
    }

    /// Replace one memory's body with `body` while it still reads `expected`, as an editor saving
    /// what it was handed: whether it was saved, the memory is gone, or its body moved meanwhile.
    pub(crate) async fn write_body(
        &self,
        name: &str,
        view: &MemoryView,
        expected: &str,
        body: String,
        verified: bool,
    ) -> Result<BodyWrite> {
        meka_base::memory::validate_memory_lookup(name).map_err(MekaError::Usage)?;
        self.store
            .write_body(name, view, expected, body, verified)
            .await
            .map_err(as_refusal)
    }

    /// Delete one memory within `view` and answer it as it was. A name the lookup rule refuses is
    /// refused rather than looked for, and one no memory has is
    /// [`MekaError::MemoryNotFound`], from the statement's own answer.
    pub(crate) async fn delete(&self, name: &str, view: &MemoryView) -> Result<Memory> {
        meka_base::memory::validate_memory_lookup(name).map_err(MekaError::Usage)?;
        self.store
            .delete(name, view)
            .await
            .map_err(as_refusal)?
            .ok_or_else(|| MekaError::MemoryNotFound {
                name: name.to_string(),
            })
    }

    /// Every memory within `view`, bodies included, for an export.
    pub(crate) async fn export(&self, view: &MemoryView) -> Result<Vec<Memory>> {
        self.store.export_all(view).await.map_err(as_refusal)
    }

    /// Write every memory of an export whose manifest says `version`, all or none; `force`
    /// overwrites a name its tier holds. Answers how many were written.
    ///
    /// Each file is read in order, and one written at another version is brought forward by the
    /// migration module, the one place that knows what an older Meka wrote, or refused. A refusal
    /// about a file names it, and nothing is written unless every file reads.
    pub(crate) async fn import(
        &self,
        version: u32,
        files: Vec<ExportedMemoryFile>,
        force: bool,
    ) -> Result<usize> {
        let current = meka_base::memory::MEMORY_EXPORT_FORMAT_VERSION;
        let mut entries = Vec::with_capacity(files.len());
        for file in &files {
            let refusal =
                |reason: String| MekaError::Usage(format!("{}: {reason}", file.path.display()));
            let (frontmatter, body) =
                meka_base::memory::split_memory_file(&file.text).map_err(refusal)?;
            let mut frontmatter: yaml_serde::Value = yaml_serde::from_str(frontmatter)
                .map_err(|error| refusal(format!("the frontmatter is not YAML: {error}")))?;
            if version != current
                && !meka_store::migrations::bring_memory_file_forward(
                    &mut frontmatter,
                    version,
                    current,
                )
            {
                return Err(MekaError::Usage(format!(
                    "unsupported memory export format_version {version} (this build supports \
                     {current})"
                )));
            }
            let name = file
                .path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .ok_or_else(|| refusal("the file name is not a memory name".to_string()))?;
            entries.push(
                meka_base::memory::memory_from_export(name, frontmatter, body).map_err(refusal)?,
            );
        }
        self.store.import(entries, force).await
    }

    /// Check that the search index holds every stored memory, rebuilding it first when `rebuild`
    /// asks: a rebuild that still leaves the two disagreeing is worth hearing about.
    pub(crate) async fn verify(&self, rebuild: bool) -> Result<()> {
        if rebuild {
            self.store.rebuild_index().await?;
        }
        self.store.integrity_check().await
    }
}

/// A refusal of the memory store's own, as a door says it: [`MekaError::InvalidRequest`] is a
/// provider rejecting a body, and the store's reasons (a name in several tiers, the inline budget)
/// are the caller's to act on.
fn as_refusal(error: MekaError) -> MekaError {
    match error {
        MekaError::InvalidRequest(refusal) => MekaError::Usage(refusal),
        error => error,
    }
}

/// The skills a process reads, as the shell, HTTP, ACP and the screen list, show and write them.
#[derive(Clone)]
pub(crate) struct Skills {
    /// The cache the door reads and writes: the sessions' own when the assembly holds one, set as
    /// the door is made; otherwise one of the door's, built at the first call that reads it, since
    /// building one walks every skill root and warns of each skill that does not load.
    cache: Arc<std::sync::OnceLock<Arc<SkillCache>>>,
    /// The installation whose roots a cache of the door's own walks.
    directories: meka_base::paths::Directories,
    additional_directories: Vec<PathBuf>,
    /// `[skills].enabled`, read at startup alone.
    enabled: bool,
}

/// One skill and its body as stored, frontmatter stripped and nothing added.
#[derive(Debug, Clone)]
pub(crate) struct SourcedSkill {
    pub(crate) skill: Skill,
    pub(crate) text: String,
}

impl Skills {
    /// The skills every session of `assembly` reads, through the same cache, so a write here is
    /// what their next read sees. When the assembly holds no cache, as with `[skills].enabled`
    /// off, a cache of the door's own over the same roots: that switch decides whether an agent
    /// sees skills, not whether the operator's doors reach the store.
    pub(crate) fn new(assembly: &Assembly) -> Self {
        let cache = if assembly.skills.enabled() {
            std::sync::OnceLock::from(Arc::clone(&assembly.skills))
        } else {
            std::sync::OnceLock::new()
        };
        Self {
            cache: Arc::new(cache),
            directories: assembly.config.directories.clone(),
            additional_directories: assembly.config.skills_additional_directories.clone(),
            enabled: assembly.config.skills_enabled,
        }
    }

    /// The cache the door reads and writes, built once at the first call when it is the door's
    /// own.
    fn cache(&self) -> &Arc<SkillCache> {
        self.cache.get_or_init(|| {
            SkillCache::discover(&self.directories, self.additional_directories.clone())
        })
    }

    /// Whether `[skills].enabled` is on: whether the sessions' agents are offered skills. The
    /// door reaches the skills either way.
    pub(crate) fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Every skill the roots hold, and the directories that failed to load with why.
    pub(crate) async fn list(&self) -> Arc<SkillIndex> {
        self.cache().current().await
    }

    /// One skill and its body as stored, which an editing client reads and writes back unchanged:
    /// the agent's copy carries a header that a write would bake into the file.
    pub(crate) async fn source(&self, name: &str) -> Result<SourcedSkill> {
        let skill = self.find(name).await?;
        let text = meka_base::skills::load_skill_source(&skill)
            .await
            .map_err(MekaError::io)?;
        Ok(SourcedSkill { skill, text })
    }

    /// One skill's body as the agent receives it: the base-directory header, then the body.
    pub(crate) async fn body(&self, name: &str) -> Result<String> {
        let skill = self.find(name).await?;
        meka_base::skills::load_skill_body(&skill, self.cache().root())
            .await
            .map_err(MekaError::io)
    }

    /// Write one skill into Meka's own root: [`SkillCache::write`].
    pub(crate) async fn write(&self, write: SkillWrite) -> Result<SavedSkill> {
        self.cache().write(write).await
    }

    /// Delete one skill from Meka's own root: [`SkillCache::delete`].
    pub(crate) async fn delete(&self, name: &str) -> Result<DeletedSkill> {
        self.cache().delete(name).await
    }

    /// The skill `name` resolves to, or why none does: one that failed to load says so, in the
    /// one phrasing every reader of a skill uses, and one with no directory is
    /// [`MekaError::SkillNotFound`].
    async fn find(&self, name: &str) -> Result<Skill> {
        let installed = self.cache().current().await;
        if let Some(skill) = installed.find(name) {
            return Ok(skill.clone());
        }
        Err(match installed.skip_reason(name) {
            Some(_) => MekaError::Usage(installed.unavailable(name)),
            None => MekaError::SkillNotFound {
                name: name.to_string(),
            },
        })
    }
}

/// The doors of one process, made once from its [`Assembly`] as it is opened.
#[derive(Clone)]
pub(crate) struct Doors {
    installation: Installation,
    mcp: Mcp,
    memories: Memories,
    skills: Skills,
    accounts: Accounts,
    /// Opened at the first ask and kept, answer and all: only the screen and `meka recall` read
    /// it, and a host that cannot have it goes on without it, as the screen does.
    recall: Arc<std::sync::OnceLock<Result<Recall>>>,
    store: meka_store::Store,
}

impl Doors {
    /// Every door over `served`, the installation as the process serves it, and its assembly.
    pub(crate) fn new(served: &SharedDeps) -> Self {
        let assembly: &Assembly = served;
        Self {
            installation: Installation {
                config: Arc::clone(&assembly.config),
                store: assembly.store.clone(),
                providers: Arc::clone(&assembly.providers),
                mcp: assembly.mcp_manager.clone(),
                served: served.clone(),
            },
            mcp: Mcp {
                manager: assembly.mcp_manager.clone(),
                connect_timeout: assembly.config.mcp_connect_timeout,
            },
            memories: Memories::new(assembly),
            skills: Skills::new(assembly),
            accounts: Accounts {
                providers: Arc::clone(&assembly.providers),
                store: assembly.store.clone(),
            },
            recall: Arc::default(),
            store: assembly.store.clone(),
        }
    }
}

impl Doors {
    /// The recall, opened at the first ask.
    fn recall(&self) -> Result<Recall> {
        self.recall
            .get_or_init(|| Recall::open(&self.store))
            .clone()
    }
}

impl super::process::Runtime {
    /// What this process serves of the installation.
    pub(crate) fn installation(&self) -> Installation {
        self.doors().installation.clone()
    }

    /// The process's MCP client: its servers' states, their tools, a reconnect.
    pub(crate) fn mcp(&self) -> Mcp {
        self.doors().mcp.clone()
    }

    /// The memories every session of this process keeps, as the operator reads and writes them.
    pub(crate) fn memories(&self) -> Memories {
        self.doors().memories.clone()
    }

    /// The skills every session of this process reads, as the operator lists and writes them.
    pub(crate) fn skills(&self) -> Skills {
        self.doors().skills.clone()
    }

    /// An account's usage and identity as its provider reports them.
    pub(crate) fn accounts(&self) -> Accounts {
        self.doors().accounts.clone()
    }

    /// The lines typed on the screen, or why the process could not open them.
    pub(crate) fn recall(&self) -> Result<Recall> {
        self.doors().recall()
    }
}

/// What this process serves of the installation: its accounts, profiles, levels, projects and MCP
/// server entries, read where the serving of an edit writes them, so a read follows an edit applied
/// since the door was made.
#[derive(Clone)]
pub(crate) struct Installation {
    config: Arc<ResolvedConfig>,
    store: meka_store::Store,
    providers: Arc<meka_provider::ProviderRegistry>,
    mcp: Option<Arc<meka_mcp::McpClientManager>>,
    /// The serving of the file: when it was last read whole, and the standing instructions.
    served: SharedDeps,
}

/// The accounts this process serves, and the names a credential is stored under that no account
/// claims.
#[derive(Debug, Clone)]
pub(crate) struct AccountList {
    pub(crate) accounts: Vec<crate::view::AccountView>,
    pub(crate) orphaned_credentials: Vec<String>,
}

/// The permission levels a session may take, the one it starts at, and whether it starts with
/// approvals on.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Levels {
    pub(crate) default: meka_base::permission::Permission,
    pub(crate) enabled: meka_base::permission::EnabledPermissions,
    /// Whether a call above the level is put to a person rather than refused, for a session that
    /// says nothing of its own.
    pub(crate) approvals: bool,
}

/// `config.toml` as the process serves it: where it is, when it was last read whole and served,
/// whether it has changed since, and what of it only a restart applies.
#[derive(Debug, Clone)]
pub(crate) struct ServedFile {
    /// The file; none for an installation with no config directory.
    pub(crate) path: Option<PathBuf>,
    /// The data directory; none for an installation with none.
    pub(crate) data_directory: Option<PathBuf>,
    /// When the file served was read whole: as the process started, or at the last serving since.
    pub(crate) read_at: DateTime<Utc>,
    /// When the file was last modified, as it stands now; none when that cannot be told.
    pub(crate) modified_at: Option<DateTime<Utc>>,
    /// Whether the file has changed since it was read whole: an edit not served yet.
    pub(crate) changed: bool,
    /// The sections read at startup alone that now state something else than the file the process
    /// started on.
    pub(crate) restart_required: Vec<&'static str>,
}

/// The standing instructions as the process serves them, and where a write of them lands.
#[derive(Debug, Clone)]
pub(crate) struct ServedInstructions {
    /// The instructions served, with where they came from; none when there are none.
    pub(crate) found: Option<meka_base::instructions::Instructions>,
    /// The file a write lands in; none when another source decides what is served, so a write
    /// would change nothing.
    pub(crate) written_to: Option<PathBuf>,
}

/// The MCP server entries this process serves, each as it runs under the `[mcp]` defaults, and the
/// names a credential is stored under that no entry claims.
#[derive(Debug, Clone)]
pub(crate) struct McpServerList {
    pub(crate) servers: Vec<crate::view::McpServerView>,
    pub(crate) orphaned_credentials: Vec<String>,
}

impl Installation {
    /// Refused as [`ResolvedConfig::require_readable_config`] refuses the settings the process
    /// resolved: `config.toml` that does not load, or a level or backend no run can start under.
    /// A host's process does not open on those, so only a command's can be refused here, which
    /// answers out of the settings and would otherwise read what failed to load as nothing.
    pub(crate) fn require_readable_config(&self) -> Result<()> {
        self.config.require_readable_config()
    }

    /// The accounts as served, each with whether a credential is stored for it, and the credentials
    /// no account claims. Claimed by the file as well as by the catalog: an account added in a
    /// shell and not served yet is a configured account, not a stray secret.
    pub(crate) async fn accounts(&self) -> Result<AccountList> {
        let catalog = self.providers.catalog();
        let token_store = self.store.token_store();
        let accounts =
            crate::installation::account::account_views(&token_store, &catalog.accounts).await?;
        let mut claimed = catalog.accounts.clone();
        if let Ok(config_file) =
            meka_base::config::load_config_file_or_err(&self.config.directories)
        {
            claimed.extend(config_file.accounts);
        }
        let orphaned_credentials =
            crate::installation::account::orphaned_accounts(&token_store, &claimed).await?;
        Ok(AccountList {
            accounts,
            orphaned_credentials,
        })
    }

    /// The accounts, profiles and default profile as served.
    pub(crate) fn profiles(&self) -> Arc<meka_base::config::ProfileCatalog> {
        self.providers.catalog()
    }

    /// What `profile` runs on as served: its account, backend, model and model-tied settings.
    pub(crate) fn profile_settings(
        &self,
        profile: &str,
    ) -> Result<meka_base::config::ProfileSettings> {
        self.providers.settings(profile)
    }

    /// The levels `[permissions]` enables and starts a session at, and whether approvals start on,
    /// read at startup alone.
    pub(crate) fn levels(&self) -> Levels {
        Levels {
            default: self.config.permission,
            enabled: self.config.enabled_permissions,
            approvals: self.config.approvals,
        }
    }

    /// `config.toml` as served now: the last whole read of it against the file as it stands.
    pub(crate) fn file(&self) -> ServedFile {
        // The record ahead of the file: a serving that lands between the two then reads as a
        // change the record predates, where the other order would call a file just read whole
        // changed.
        let read = self.served.whole_read();
        let directories = &self.config.directories;
        let modified = meka_base::config::config_file_modified(directories);
        ServedFile {
            path: directories.config_file(),
            data_directory: directories.data_dir().map(PathBuf::from),
            read_at: read.at,
            modified_at: modified.map(DateTime::<Utc>::from),
            changed: modified != read.modified,
            restart_required: self.served.sections_awaiting_restart(),
        }
    }

    /// The standing instructions as served now, and where a write of them lands.
    pub(crate) fn instructions(&self) -> ServedInstructions {
        ServedInstructions {
            found: meka_base::sync::read(&self.served.instructions).clone(),
            written_to: crate::installation::instructions_target(&self.config).ok(),
        }
    }

    /// Every project, with what is on each.
    pub(crate) async fn projects(&self) -> Result<Vec<meka_store::projects::ProjectRecord>> {
        self.store.list_projects().await
    }

    /// The MCP server entries as the client serves them, and the credentials no entry claims,
    /// claimed by the file's entries as well as the client's, for the reason [`Self::accounts`]
    /// gives. A file that fails to parse claims nothing, which leaves the client's word.
    pub(crate) async fn mcp_servers(&self) -> Result<McpServerList> {
        let configured = self
            .mcp
            .as_ref()
            .map(|manager| manager.server_configs())
            .unwrap_or_default();
        let mut claimed = configured.clone();
        let (config_file, _) = meka_base::config::load_config_file(&self.config.directories);
        claimed.extend(
            config_file
                .mcp
                .and_then(|mcp| mcp.servers)
                .unwrap_or_default(),
        );
        let orphaned_credentials =
            crate::installation::mcp::orphaned_credentials(&claimed, &self.store.token_store())
                .await?;
        let servers = match &self.mcp {
            Some(manager) => configured
                .iter()
                .map(|configured| {
                    crate::view::McpServerView::from(&manager.overlay().settled(configured))
                })
                .collect(),
            None => Vec::new(),
        };
        Ok(McpServerList {
            servers,
            orphaned_credentials,
        })
    }

    /// One MCP server entry as the client serves it, what it inherits from `[mcp]`, and the kinds
    /// of credential stored for it; the keys of its environment and headers, never their values. A
    /// name the client lacks is [`MekaError::UnknownMcpServer`].
    pub(crate) async fn mcp_server(&self, name: &str) -> Result<crate::view::McpServerDetail> {
        let configured = self
            .mcp
            .as_ref()
            .map(|manager| manager.server_configs())
            .unwrap_or_default();
        let (Some(manager), Some(config)) = (
            self.mcp.as_ref(),
            configured.iter().find(|config| config.name == name),
        ) else {
            return Err(MekaError::UnknownMcpServer {
                name: name.to_string(),
                known: configured.into_iter().map(|config| config.name).collect(),
            });
        };
        crate::installation::mcp::server_detail(
            config,
            manager.overlay(),
            &self.store.token_store(),
        )
        .await
    }
}

/// The process's MCP client, as hosts show its servers and act on them, and render a server's
/// prompt into a turn's input. A server's resources and its listings of prompts are not here: only
/// the tools read them.
#[derive(Clone)]
pub(crate) struct Mcp {
    manager: Option<Arc<meka_mcp::McpClientManager>>,
    connect_timeout: std::time::Duration,
}

/// One server of the client and where its connection stands.
#[derive(Clone)]
pub(crate) struct McpServer {
    pub(crate) name: String,
    /// `None` for a name whose entry went between the listing and the read.
    pub(crate) state: Option<meka_mcp::ServerState>,
    /// The MCP version a connected server's connection speaks.
    pub(crate) protocol_version: Option<String>,
}

impl Mcp {
    /// Every server the client has, in its order, with its state now.
    pub(crate) async fn servers(&self) -> Vec<McpServer> {
        let Some(manager) = &self.manager else {
            return Vec::new();
        };
        let mut servers = Vec::new();
        for name in manager.server_names() {
            let (state, protocol_version) = match manager.server_entry(&name) {
                Some(entry) => (
                    Some(entry.state().await),
                    entry
                        .protocol_version()
                        .await
                        .map(|version| version.to_string()),
                ),
                None => (None, None),
            };
            servers.push(McpServer {
                name,
                state,
                protocol_version,
            });
        }
        servers
    }

    /// What one server advertises, asked of it live, with each tool's resolved permission and
    /// whether the configuration lets it through.
    ///
    /// A listing that fails is [`MekaError::McpToolsFailed`]: a server pending, failed or
    /// disabled, a timeout or a `tools/list` error is upstream, not a fault of Meka's own.
    pub(crate) async fn tools(&self, name: &str) -> Result<Vec<meka_mcp::AdvertisedTool>> {
        let manager = self.known(name)?;
        manager.list_advertised_tools(name).await.map_err(|error| {
            tracing::warn!("failed to list the tools of MCP server '{name}': {error}");
            MekaError::McpToolsFailed {
                name: name.to_string(),
                reason: error.to_string(),
            }
        })
    }

    /// Replace one server's connection now, and answer where it stands. A server still pending is
    /// answered as it is with nothing attempted: the connector owns it and is connecting it, and a
    /// second attempt would race it. A disabled one is [`MekaError::McpServerDisabled`], and an
    /// attempt that failed [`MekaError::McpReconnectFailed`].
    pub(crate) async fn reconnect(&self, name: &str) -> Result<meka_mcp::ServerState> {
        let manager = self.known(name)?;
        let Some(entry) = manager.server_entry(name) else {
            return Err(self.unknown(name));
        };
        // Read once, before the attempt, and the outcome told by it rather than by the wording
        // of the client's refusal, which an upstream server could also produce.
        let before = entry.state().await;
        if matches!(before, meka_mcp::ServerState::Pending) {
            return Ok(before);
        }
        manager
            .reconnect_server(name, self.connect_timeout)
            .await
            .map_err(|error| reconnect_refusal(name, &before, error))
    }

    /// Prompt `name` of server `server`, rendered with `arguments` and answered as the invocation a
    /// turn is opened on. The arguments are given in the order the prompt declares its own, and
    /// those past the last it declares are dropped. A server that cannot list its prompts is
    /// refused with the listing's own error before the prompt is asked for; a rendering with no
    /// text is [`MekaError::EmptyPrompt`].
    pub(crate) async fn prompt(
        &self,
        server: &str,
        name: &str,
        arguments: &[String],
    ) -> Result<ContentBlock> {
        let manager = self.known(server)?;
        let Some(entry) = manager.server_entry(server) else {
            return Err(self.unknown(server));
        };
        // Bounded by the client's own request timeout, as every request of it is.
        let unstopped = tokio_util::sync::CancellationToken::new();
        let declared: Vec<String> = meka_mcp::list_prompts(&entry, &unstopped)
            .await?
            .into_iter()
            .find(|prompt| prompt.name == name)
            .and_then(|prompt| prompt.arguments)
            .map(|declared| declared.into_iter().map(|argument| argument.name).collect())
            .unwrap_or_default();
        let rendered = meka_mcp::get_prompt(
            &entry,
            name.to_string(),
            named_arguments(&declared, arguments),
            &unstopped,
        )
        .await?;
        prompt_invocation(server, name, arguments, &rendered)
    }

    /// The client, when it has an entry for `name`.
    fn known(&self, name: &str) -> Result<&Arc<meka_mcp::McpClientManager>> {
        match &self.manager {
            Some(manager) if manager.server_entry(name).is_some() => Ok(manager),
            _ => Err(self.unknown(name)),
        }
    }

    fn unknown(&self, name: &str) -> MekaError {
        MekaError::UnknownMcpServer {
            name: name.to_string(),
            known: self
                .manager
                .as_ref()
                .map(|manager| manager.server_names())
                .unwrap_or_default(),
        }
    }
}

/// `given`, in order, under the names `declared` gives the prompt's arguments, those past the last
/// declared dropped: none for a prompt that declares no argument.
fn named_arguments(
    declared: &[String],
    given: &[String],
) -> Option<serde_json::Map<String, serde_json::Value>> {
    if declared.is_empty() {
        return None;
    }
    Some(
        declared
            .iter()
            .zip(given)
            .map(|(name, value)| (name.clone(), serde_json::Value::String(value.clone())))
            .collect(),
    )
}

/// The invocation of prompt `name` of server `server` that `rendered` is, `arguments` its
/// directive: each text message a line of its role's, what is not text left out. Refused as
/// [`MekaError::EmptyPrompt`] when no message says anything.
fn prompt_invocation(
    server: &str,
    name: &str,
    arguments: &[String],
    rendered: &rmcp::model::GetPromptResult,
) -> Result<ContentBlock> {
    let mut text = String::new();
    for message in &rendered.messages {
        let role = match message.role {
            rmcp::model::Role::User => "user",
            rmcp::model::Role::Assistant => "assistant",
        };
        if let rmcp::model::ContentBlock::Text(said) = &message.content {
            text.push_str(&format!("{role}: {}\n", said.text));
        }
    }
    let text = text.trim();
    if text.is_empty() {
        return Err(MekaError::EmptyPrompt);
    }
    Ok(ContentBlock::Invocation {
        kind: InvocationKind::McpPrompt,
        name: format!("{server}:{name}"),
        directive: arguments.join(" "),
        text: text.to_string(),
    })
}

/// What a reconnect that did not connect is answered with, by the state it was attempted from: what
/// the attempt failed on is kept as it is, so a credential the server lacks stays one.
fn reconnect_refusal(name: &str, before: &meka_mcp::ServerState, error: MekaError) -> MekaError {
    tracing::debug!("failed to reconnect MCP server '{name}': {error}");
    match before {
        meka_mcp::ServerState::Disabled => MekaError::McpServerDisabled {
            name: name.to_string(),
        },
        before => MekaError::McpReconnectFailed {
            name: name.to_string(),
            was: before.label(),
            cause: Box::new(error),
        },
    }
}

/// An account's usage, identity and statistics, as its provider reports them: asked of the
/// account's own provider, never a model, so no profile is needed.
#[derive(Clone)]
pub(crate) struct Accounts {
    providers: Arc<meka_provider::ProviderRegistry>,
    store: meka_store::Store,
}

/// Who an account is, as its provider says, and the state of the credential stored for it.
#[derive(Debug, Clone)]
pub(crate) struct Whoami {
    pub(crate) backend: meka_base::config::Backend,
    /// `None` when the backend reports none, or the provider could not be asked: that is logged,
    /// and the credential's own state is still the answer.
    pub(crate) identity: Option<meka_provider::AccountIdentity>,
    pub(crate) auth: AuthStatus,
}

impl Accounts {
    /// The account's usage, `None` when its backend reports none.
    pub(crate) async fn usage(&self, account: &str) -> Result<Option<meka_provider::AccountUsage>> {
        let (provider, _) = self.providers.resolve_account(account).await?;
        provider.fetch_usage().await
    }

    /// The account's identity and its credential's state, read after the identity call, which may
    /// refresh and rotate the token. An account with no stored credential is
    /// [`MekaError::AccountLoginRequired`].
    pub(crate) async fn identity(&self, account: &str) -> Result<Whoami> {
        let (provider, backend) = self.providers.resolve_account(account).await?;
        let identity = provider.fetch_identity().await;
        let credential = self
            .store
            .token_store()
            .load_account_credential(account)
            .await?
            .ok_or_else(|| MekaError::AccountLoginRequired {
                account: account.to_string(),
            })?;
        // Judged once the credential is known to be there: a logged-out account is told so once,
        // by the refusal that names its remedy.
        let identity = match identity {
            Ok(identity) => identity,
            Err(error) => {
                tracing::warn!("failed to fetch identity: {error}");
                None
            }
        };
        Ok(Whoami {
            backend,
            identity,
            auth: AuthStatus::from_credential(&credential, self.store.clock().now()),
        })
    }

    /// The account's usage statistics, `None` when its backend reports none.
    pub(crate) async fn stats(&self, account: &str) -> Result<Option<meka_provider::UsageStats>> {
        let (provider, _) = self.providers.resolve_account(account).await?;
        provider.fetch_usage_stats().await
    }
}

/// Local (no-network) auth status for a stored credential: is the token valid, and when does it
/// expire. Serialized as the `auth` block of `meka account whoami --format json`.
#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct AuthStatus {
    pub(crate) valid: bool,
    /// Token expiry as RFC 3339, the form every wire carries a time in (`None` for API keys and
    /// for a token with no expiry).
    pub(crate) expires_at: Option<String>,
    /// Seconds until expiry (negative if already expired).
    pub(crate) expires_in_seconds: Option<i64>,
}

impl AuthStatus {
    /// `credential`'s state at `now`.
    pub(crate) fn from_credential(
        credential: &meka_store::AuthCredential,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Self {
        match credential {
            meka_store::AuthCredential::OAuthToken { expires_at, .. } => {
                // `expires_at` is stored as epoch milliseconds.
                let expires_in_seconds = expires_at.map(|millis| millis / 1000 - now.timestamp());
                let expires_at = expires_at
                    .and_then(chrono::DateTime::<chrono::Utc>::from_timestamp_millis)
                    .map(|expiry| expiry.to_rfc3339());
                AuthStatus {
                    valid: expires_in_seconds.is_none_or(|remaining| remaining > 0),
                    expires_at,
                    expires_in_seconds,
                }
            }
            meka_store::AuthCredential::ApiKey(_) => AuthStatus {
                valid: true,
                expires_at: None,
                expires_in_seconds: None,
            },
        }
    }
}

/// Entries the recall keeps.
pub(crate) const RECALL_CAPACITY: usize = 5000;

/// The lines typed on the screen, across every session and run, that Up and Ctrl+R bring back. On
/// a connection of its own and synchronous, since a key press walks them and cannot await.
#[derive(Clone)]
pub(crate) struct Recall {
    store: Arc<std::sync::Mutex<meka_store::recall::RecallStore>>,
}

impl Recall {
    fn open(store: &meka_store::Store) -> Result<Self> {
        let recall = meka_store::recall::RecallStore::open(
            store.database_path(),
            RECALL_CAPACITY,
            store.clock().clone(),
        )?;
        Ok(Self {
            store: Arc::new(std::sync::Mutex::new(recall)),
        })
    }

    /// The recall entries `store` keeps, for a test of what reads them.
    #[cfg(test)]
    pub(crate) fn open_for_test(store: &meka_store::Store) -> Result<Self> {
        Self::open(store)
    }

    /// The newest entry, which a new one is compared against before it is kept.
    pub(crate) fn latest(&self) -> Result<Option<String>> {
        meka_base::sync::lock(&self.store).latest()
    }

    /// Keep `line`, newest, dropping the oldest past [`RECALL_CAPACITY`].
    pub(crate) fn append(&self, line: &str) -> Result<()> {
        meka_base::sync::lock(&self.store).append(line).map(|_| ())
    }

    /// The newest `limit` entries, oldest first as they are shown; `0` for every one.
    pub(crate) fn recent(&self, limit: usize) -> Result<Vec<String>> {
        meka_base::sync::lock(&self.store).recent(limit)
    }

    /// The newest `limit` entries holding `words`, newest first; every entry for no words.
    pub(crate) fn search(&self, words: &str, limit: i64) -> Result<Vec<String>> {
        let filter = meka_store::recall::RecallFilter {
            command_line: (!words.is_empty())
                .then(|| meka_store::recall::CommandLineMatch::Substring(words.to_string())),
            ..meka_store::recall::RecallFilter::default()
        };
        Ok(meka_base::sync::lock(&self.store)
            .search(
                &filter,
                meka_store::recall::RecallOrder::NewestFirst,
                Some(limit),
            )?
            .into_iter()
            .map(|(_, line)| line)
            .collect())
    }

    /// Forget every entry; answers how many there were.
    pub(crate) fn clear(&self) -> Result<usize> {
        meka_base::sync::lock(&self.store).clear_all()
    }
}

#[cfg(test)]
mod tests;
