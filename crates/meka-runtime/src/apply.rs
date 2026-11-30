//! The installation's edits through the runtime (`Runtime::apply`): the accounts, profiles and MCP
//! servers of `config.toml` with the credentials stored for them, the standing instructions and
//! the projects.
//!
//! An edit is queued as it is asked and run one at a time in the order asked, each on a task of
//! its own, to its end whoever stops waiting for it. Each runs one door of `installation` through
//! the one sequence that writes and serves the file (`SharedDeps::write_installation`), on the
//! parse that sequence hands over: what the edit names is required there, and what depends on
//! what runs here is asked there, ahead of anything the door writes. A rename written is then told
//! to what holds the old name, served or not: each session resident here takes it on its own task,
//! and nothing here waits for it. Every record it changed, a resident session's by that session and
//! a row no session here holds by the edit, is told once the file is served, and not at all when
//! it is not. After every edit, each session resident here whose profile serves otherwise than its
//! last record said tells its record again, on its own task.

use std::{collections::HashSet, sync::Mutex};

use chrono::{DateTime, Utc};
use meka_base::{
    config::{Backend, ConfigFile, McpServerConfig},
    error::{MekaError, Result},
};
use meka_mcp::auth::Revocation;
use meka_store::{AuthCredential, McpCredentialKind};
use tokio::{sync::mpsc, task::JoinHandle};
use uuid::Uuid;

use super::{
    assembly::{InstructionsFailure, ServedServers},
    handle::{Answer, Pending, Renaming, SessionHandle, answer_later, reply},
    login::LoginCommit,
    process::{Runtime, WeakRuntime, session_row},
    stream::ProcessEvent,
};
use crate::installation::{
    self,
    account::{self, CredentialKind, EndpointSettings, NewAccount, OAuthSettings},
    mcp::{self, ServerChanges, ServerSecrets},
    profile::{self, ProfileChanges, ProfileTuning},
};

// What an edit is.

/// One edit of the installation: each one door of `installation`, with what it is handed.
pub enum InstallationEdit {
    /// Serve the file as it stands.
    Reload,
    AddAccount {
        account: AccountToAdd,
        credential: Option<AuthCredential>,
    },
    RenameAccount {
        name: String,
        to: String,
    },
    RemoveAccount {
        name: String,
    },
    /// Store a key for the account, or the credential a login produced.
    StoreAccountCredential {
        name: String,
        credential: AuthCredential,
    },
    AddProfile {
        name: String,
        account: String,
        model: String,
        tuning: ProfileTuning,
        /// Make it the default profile.
        default: bool,
    },
    EditProfile {
        name: String,
        changes: ProfileChanges,
        /// Make it the default profile.
        default: bool,
    },
    RenameProfile {
        name: String,
        to: String,
    },
    RemoveProfile {
        name: String,
    },
    AddServer {
        server: McpServerConfig,
        secrets: ServerSecrets,
    },
    /// Change a server's entry, its `disabled` and its secrets among it.
    EditServer {
        name: String,
        changes: ServerChanges,
    },
    RemoveServer {
        name: String,
    },
    StoreServerSecret {
        name: String,
        kind: McpCredentialKind,
        secret: String,
    },
    /// Clear the credentials stored for a server, revoking its grant.
    LogoutServer {
        name: String,
    },
    /// Write the standing instructions, or remove them when `content` is blank.
    WriteInstructions {
        content: String,
    },
    AddProject {
        name: String,
    },
    RenameProject {
        name: String,
        to: String,
    },
    RemoveProject {
        name: String,
    },
}

/// An account to add: the `[accounts.<name>]` settings a login is made against.
pub struct AccountToAdd {
    pub name: String,
    pub backend: Backend,
    pub base_url: Option<String>,
    pub settings: OAuthSettings,
    pub endpoint: EndpointSettings,
}

impl AccountToAdd {
    fn as_new(&self) -> NewAccount<'_> {
        NewAccount {
            name: &self.name,
            backend: self.backend,
            base_url: self.base_url.as_deref(),
            settings: &self.settings,
            endpoint: self.endpoint,
        }
    }
}

/// Which edit was applied, by the names it carries and nothing secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Edited {
    Reload,
    AccountAdded {
        name: String,
    },
    AccountRenamed {
        name: String,
        to: String,
    },
    AccountRemoved {
        name: String,
    },
    AccountCredentialStored {
        name: String,
    },
    ProfileAdded {
        name: String,
    },
    ProfileChanged {
        name: String,
    },
    ProfileRenamed {
        name: String,
        to: String,
    },
    ProfileRemoved {
        name: String,
    },
    ServerAdded {
        name: String,
    },
    ServerChanged {
        name: String,
    },
    ServerRemoved {
        name: String,
    },
    ServerSecretStored {
        name: String,
        kind: McpCredentialKind,
    },
    ServerLoggedOut {
        name: String,
    },
    InstructionsWritten,
    ProjectAdded {
        name: String,
    },
    ProjectRenamed {
        name: String,
        to: String,
    },
    ProjectRemoved {
        name: String,
    },
}

impl InstallationEdit {
    fn edited(&self) -> Edited {
        let named = String::clone;
        match self {
            Self::Reload => Edited::Reload,
            Self::AddAccount { account, .. } => Edited::AccountAdded {
                name: account.name.clone(),
            },
            Self::RenameAccount { name, to } => Edited::AccountRenamed {
                name: named(name),
                to: named(to),
            },
            Self::RemoveAccount { name } => Edited::AccountRemoved { name: named(name) },
            Self::StoreAccountCredential { name, .. } => {
                Edited::AccountCredentialStored { name: named(name) }
            }
            Self::AddProfile { name, .. } => Edited::ProfileAdded { name: named(name) },
            Self::EditProfile { name, .. } => Edited::ProfileChanged { name: named(name) },
            Self::RenameProfile { name, to } => Edited::ProfileRenamed {
                name: named(name),
                to: named(to),
            },
            Self::RemoveProfile { name } => Edited::ProfileRemoved { name: named(name) },
            Self::AddServer { server, .. } => Edited::ServerAdded {
                name: server.name.clone(),
            },
            Self::EditServer { name, .. } => Edited::ServerChanged { name: named(name) },
            Self::RemoveServer { name } => Edited::ServerRemoved { name: named(name) },
            Self::StoreServerSecret { name, kind, .. } => Edited::ServerSecretStored {
                name: named(name),
                kind: *kind,
            },
            Self::LogoutServer { name } => Edited::ServerLoggedOut { name: named(name) },
            Self::WriteInstructions { .. } => Edited::InstructionsWritten,
            Self::AddProject { name } => Edited::ProjectAdded { name: named(name) },
            Self::RenameProject { name, to } => Edited::ProjectRenamed {
                name: named(name),
                to: named(to),
            },
            Self::RemoveProject { name } => Edited::ProjectRemoved { name: named(name) },
        }
    }
}

/// An edit of the installation as it was applied to what runs here: what a host answers it with,
/// and nothing a session's own record says. Each session a rename moved is told by its `Session`
/// record once the file is served: one nobody holds here ahead of this, one resident here on its
/// own task, in no order against this. The names alone: nothing secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Applied {
    pub(crate) edit: Edited,
    /// What serving the file brought the MCP client to; nothing for an edit that serves no file.
    pub servers: ServedServers,
    /// When the file served was read; none for an edit that serves no file.
    pub read_at: Option<DateTime<Utc>>,
    /// The sections of the file that state something else than the file the process started on
    /// and are read at startup alone.
    pub restart_required: Vec<&'static str>,
}

// The queue.

/// The edits asked and not started, and the one task that runs them.
#[derive(Default)]
pub(super) struct EditQueue {
    asked: Mutex<Option<mpsc::UnboundedSender<Asked>>>,
    task: Mutex<Option<JoinHandle<()>>>,
    /// Told as a drain begins, for a test that holds an edit until the shutdown waits for it.
    #[cfg(any(test, feature = "testing"))]
    draining: tokio::sync::Notify,
}

/// The queue's task ends with the last runtime, dropped without a shutdown; an edit running holds
/// one, so none is cut.
impl Drop for EditQueue {
    fn drop(&mut self) {
        if let Some(task) = meka_base::sync::lock(&self.task).take() {
            task.abort();
        }
    }
}

struct Asked {
    queued: Queued,
    answer: Answer<Applied>,
}

/// What the queue runs: an edit a host asked, or a login's commit, which only `Logins` makes.
enum Queued {
    Edit(Box<InstallationEdit>),
    Login(LoginCommit),
}

/// What an edit's door did beyond what serving answers, kept as the door returns, ahead of the
/// serving: a clear the door committed is owed its revocation whether or not the file is served
/// after it.
#[derive(Default)]
pub(super) struct Done {
    /// What it owes the server a grant was cleared for.
    revocation: Option<Revocation>,
}

impl From<()> for Done {
    fn from((): ()) -> Self {
        Self::default()
    }
}

impl From<Revocation> for Done {
    fn from(revocation: Revocation) -> Self {
        Self {
            revocation: Some(revocation),
        }
    }
}

impl Runtime {
    /// Apply `edit` to the installation and to what runs here: queued as it is called, behind the
    /// edits asked before it, and run to its end whoever stops waiting for it. Refused as
    /// [`MekaError::Leaving`] once leaving has begun; an edit asked before that and not started
    /// then is answered so, with nothing of it written.
    pub fn apply(&self, edit: InstallationEdit) -> Pending<Applied> {
        self.enqueue(Queued::Edit(Box::new(edit)))
    }

    /// Commit what a login obtained, queued as an edit is.
    pub(super) fn commit_login(&self, commit: LoginCommit) -> Pending<Applied> {
        self.enqueue(Queued::Login(commit))
    }

    fn enqueue(&self, queued: Queued) -> Pending<Applied> {
        let (answer, pending) = answer_later();
        if self.is_leaving() {
            reply(answer, Err(MekaError::Leaving));
            return pending;
        }
        let (_, edits) = self.installation_edits();
        let asked = Asked { queued, answer };
        let refused = match &*meka_base::sync::lock(&edits.asked) {
            Some(queue) => queue.send(asked).err().map(|unsent| unsent.0),
            None => Some(asked),
        };
        if let Some(refused) = refused {
            reply(refused.answer, Err(MekaError::Leaving));
        }
        pending
    }

    /// Start the task that runs the edits, once the process exists to hold it weakly.
    pub(super) fn start_applying(&self) {
        let (queue, asked) = mpsc::unbounded_channel();
        let (_, edits) = self.installation_edits();
        *meka_base::sync::lock(&edits.asked) = Some(queue);
        *meka_base::sync::lock(&edits.task) =
            Some(tokio::spawn(run_edits(self.downgrade(), asked)));
    }

    /// Wait for the edit running, if one is, to end; none starts once leaving has begun, and the
    /// ones that waited are answered [`MekaError::Leaving`]. Not cut short: an edit stopped between
    /// its rows and its file would leave the two apart, and every wait inside one is bounded.
    pub(super) async fn drain_edits(&self) {
        let (_, edits) = self.installation_edits();
        drop(meka_base::sync::lock(&edits.asked).take());
        #[cfg(any(test, feature = "testing"))]
        edits.draining.notify_one();
        let task = meka_base::sync::lock(&edits.task).take();
        if let Some(task) = task
            && let Err(error) = task.await
            && error.is_panic()
        {
            tracing::warn!("the task running the installation's edits panicked: {error}");
        }
    }

    /// Run `queued` to its end, tell every session resident here to refit, then send the
    /// revocation its door owes, whatever the edit answered.
    async fn run_queued(&self, queued: Queued) -> Result<Applied> {
        let mut owed = Done::default();
        let ran = match queued {
            Queued::Edit(edit) => self.run_edit(*edit, &mut owed).await,
            Queued::Login(commit) => self.run_commit(commit, &mut owed).await,
        };
        // Whatever the edit answered: a door that wrote and then failed serves the file all the
        // same, and a serving that fails past the catalog has replaced it.
        for handle in self.residents() {
            handle.refit();
        }
        // Bounded by the revocation's own requests, ten seconds each, which the next edit waits
        // behind: the grant is cleared here already, and the request is the server's to answer.
        // Sent on a failed serving too: nothing undoes the clear, so nothing would send it later.
        if let Some(revocation) = owed.revocation {
            revocation.send().await;
        }
        ran
    }

    /// Run `edit` to its end: its door through the file's one sequence, or the store's call for a
    /// project, and what a rename moved told. What the door owes is left in `owed` as it returns.
    async fn run_edit(&self, edit: InstallationEdit, owed: &mut Done) -> Result<Applied> {
        let edited = edit.edited();
        let store = self.assembly().store.clone();
        let token_store = store.token_store();
        let directories = self.assembly().config.directories.clone();
        let applied = match edit {
            InstallationEdit::Reload => {
                self.through_the_file(edited, owed, async |_| Ok(()))
                    .await?
            }
            InstallationEdit::AddAccount {
                account,
                credential,
            } => {
                self.through_the_file(edited, owed, async |_| {
                    account::add_account(
                        &account.as_new(),
                        credential.as_ref(),
                        &token_store,
                        &directories,
                    )
                    .await
                })
                .await?
            }
            InstallationEdit::RenameAccount { name, to } => {
                self.through_the_file(edited, owed, async |file| {
                    let configured = require_account(file, &name)?;
                    self.refuse_renaming_an_account_in_use(&name, configured)
                        .await?;
                    account::rename_account(&name, &to, &token_store, &directories).await
                })
                .await?
            }
            InstallationEdit::RemoveAccount { name } => {
                self.through_the_file(edited, owed, async |file| {
                    // A credential alone holds the name of an account removed from the file.
                    if !file.accounts.contains_key(&name) {
                        let orphaned =
                            account::orphaned_accounts(&token_store, &file.accounts).await?;
                        if !orphaned.contains(&name) {
                            return Err(unknown_account(file, &name, orphaned));
                        }
                    }
                    account::remove_account(&name, &token_store, &directories).await
                })
                .await?
            }
            InstallationEdit::StoreAccountCredential { name, credential } => {
                self.through_the_file(edited, owed, async |file| {
                    require_account(file, &name)?;
                    account::store_credential(file, &name, &credential, &token_store).await
                })
                .await?
            }
            InstallationEdit::AddProfile {
                name,
                account,
                model,
                tuning,
                default,
            } => {
                self.through_the_file(edited, owed, async |_| {
                    self.refuse_under_the_started_profile(None, default)?;
                    profile::write_profile(&name, &account, &model, &tuning, default, &directories)
                })
                .await?
            }
            InstallationEdit::EditProfile {
                name,
                changes,
                default,
            } => {
                self.through_the_file(edited, owed, async |file| {
                    meka_base::config::require_profile(&name, &file.profiles)?;
                    self.refuse_under_the_started_profile(None, default)?;
                    profile::edit_profile(&name, &changes, default, &directories)
                })
                .await?
            }
            InstallationEdit::RenameProfile { name, to } => {
                let mut moved = Vec::new();
                let mut taking = Vec::new();
                let served = self
                    .through_the_file(edited, owed, async |file| {
                        meka_base::config::require_profile(&name, &file.profiles)?;
                        self.refuse_under_the_started_profile(Some(&name), false)?;
                        moved = profile::rename_profile(&name, &to, &store, &directories).await?;
                        // The sessions here take the rename as it is written, whether or not the
                        // file is then served: the rows and the file hold the new name from here.
                        taking = self.tell_the_residents(Renaming::Profile {
                            from: name.clone(),
                            to: to.clone(),
                        });
                        Ok(())
                    })
                    .await?;
                // Told once the file is served, so a reader that asks for the profile a record
                // names on hearing it finds it; a file written and not served tells nothing.
                self.tell_the_records(&moved, &taking).await;
                served
            }
            InstallationEdit::RemoveProfile { name } => {
                self.through_the_file(edited, owed, async |file| {
                    meka_base::config::require_profile(&name, &file.profiles)?;
                    self.refuse_under_the_started_profile(Some(&name), false)?;
                    profile::remove_profile(&name, &store, &directories).await
                })
                .await?
            }
            InstallationEdit::AddServer { server, secrets } => {
                self.through_the_file(edited, owed, async |_| {
                    mcp::add_server(&server, &secrets, &token_store, &directories).await
                })
                .await?
            }
            InstallationEdit::EditServer { name, changes } => {
                self.through_the_file(edited, owed, async |file| {
                    require_server(file, &name)?;
                    mcp::edit_server(&name, &changes, &token_store, &directories)
                        .await
                        .map(|(_, revocation)| revocation)
                })
                .await?
            }
            InstallationEdit::RemoveServer { name } => {
                self.through_the_file(edited, owed, async |file| {
                    if !token_store.has_mcp_credentials(&name).await? {
                        require_server(file, &name)?;
                    }
                    mcp::remove_server(&name, &token_store, &directories).await
                })
                .await?
            }
            InstallationEdit::StoreServerSecret { name, kind, secret } => {
                self.through_the_file(edited, owed, async |file| {
                    require_server(file, &name)?;
                    mcp::store_server_secret(
                        &file.mcp_servers(),
                        &token_store,
                        &name,
                        kind,
                        &secret,
                    )
                    .await
                })
                .await?
            }
            InstallationEdit::LogoutServer { name } => {
                self.through_the_file(edited, owed, async |file| {
                    if !token_store.has_mcp_credentials(&name).await? {
                        require_server(file, &name)?;
                    }
                    mcp::logout_server(&file.mcp_servers(), &token_store, &name).await
                })
                .await?
            }
            InstallationEdit::WriteInstructions { content } => {
                let config = &self.assembly().config;
                let (installation, _) = self.installation_edits();
                installation
                    .write_instructions(|| {
                        let path = installation::instructions_target(config)
                            .map_err(|reason| MekaError::InstructionsOverridden { reason })?;
                        installation::write_instructions_file(&path, &content).map_err(|error| {
                            MekaError::io(format!(
                                "failed to write the standing instructions: {error}"
                            ))
                        })
                    })
                    .await
                    .map_err(|failure| match failure {
                        InstructionsFailure::Write(error) | InstructionsFailure::Reload(error) => {
                            error
                        }
                    })?;
                without_the_file(edited)
            }
            InstallationEdit::AddProject { name } => {
                store.add_project(&name).await?;
                without_the_file(edited)
            }
            InstallationEdit::RenameProject { name, to } => {
                let renamed = store.rename_project(&name, &to).await?;
                let taking = self.tell_the_residents(Renaming::Project { from: name, to });
                self.tell_the_records(&renamed.sessions, &taking).await;
                without_the_file(edited)
            }
            InstallationEdit::RemoveProject { name } => {
                store.remove_project(&name).await?;
                without_the_file(edited)
            }
        };
        Ok(applied)
    }

    /// Run `door` through the one sequence that writes `config.toml` and serves it, on the parse
    /// it hands over, and answer what was applied. What the door did is left in `owed` as soon as
    /// it returns, ahead of the serving, so a serving that fails after it does not lose it. A
    /// login whose subject the file no longer names ends once the write has returned, however it
    /// returned.
    pub(super) async fn through_the_file<D: Into<Done>>(
        &self,
        edit: Edited,
        owed: &mut Done,
        door: impl AsyncFnOnce(&ConfigFile) -> Result<D>,
    ) -> Result<Applied> {
        let (installation, _) = self.installation_edits();
        let written = installation
            .write_installation(async |file| {
                *owed = door(file).await?.into();
                Ok(())
            })
            .await;
        // After every return, a door's that wrote and then failed included: the check reads the
        // file itself and ends only a login whose subject the file lacks, so after a door that
        // wrote nothing it ends nothing.
        self.end_logins_whose_subject_is_gone();
        let ((), servers) = written.map_err(|failure| self.installation_refusal(failure))?;
        Ok(Applied {
            edit,
            servers,
            read_at: Some(installation.whole_read().at),
            restart_required: installation.sections_awaiting_restart(),
        })
    }

    // What depends on what runs here.

    /// Refuse renaming the account `name`, configured as `configured`, while a session running
    /// here may bill it through a credential it refreshes: the next refresh would write to a
    /// row the rename moved. A session runs on its profile and any profile that one falls back
    /// to. A key is held by its provider whole and refreshes nothing, and an account with no
    /// credential stored has none to refresh.
    async fn refuse_renaming_an_account_in_use(
        &self,
        name: &str,
        configured: &meka_base::config::AccountConfig,
    ) -> Result<()> {
        let refreshes = account::validate_backend(&configured.backend).is_ok_and(|backend| {
            !matches!(account::credential_kind(backend), CredentialKind::ApiKey)
        });
        let store = &self.assembly().store;
        if !refreshes
            || !store
                .token_store()
                .list_credential_accounts()
                .await?
                .iter()
                .any(|account| account == name)
        {
            return Ok(());
        }
        // A resident session's profile is its task's: the one its `Live` shows. A sub-agent at
        // work here is one of them.
        let profiles: Vec<String> = self
            .residents()
            .iter()
            .filter_map(|handle| handle.live().settings.map(|settings| settings.profile))
            .collect();
        let catalog = self.assembly().providers.catalog();
        let sessions = profiles
            .iter()
            .filter(|profile| meka_base::config::chain_may_bill(&catalog, profile, name))
            .count();
        if sessions > 0 {
            return Err(MekaError::AccountInUse {
                account: name.to_string(),
                sessions,
            });
        }
        Ok(())
    }

    /// Refuse what would lose the profile `--profile` selected as the process started, which stays
    /// its default for as long as it runs: renaming or removing it (`losing`), or making another
    /// the default under it (`default`), which would move the file's default and nothing a session
    /// gets.
    fn refuse_under_the_started_profile(&self, losing: Option<&str>, default: bool) -> Result<()> {
        let (installation, _) = self.installation_edits();
        match installation.requested_profile() {
            Some(started) if default || losing == Some(started) => {
                Err(MekaError::ProfileSelectedAtStart {
                    profile: started.to_string(),
                })
            }
            _ => Ok(()),
        }
    }

    // What follows a rename.

    /// Tell every session resident here, a leaving one's included, that the old name of
    /// `renaming` is moved on the rows and in the file: each takes it on its own task, and nothing
    /// waits for it, a sub-agent at work here among them. Answers the sessions told.
    fn tell_the_residents(&self, renaming: Renaming) -> Vec<SessionHandle> {
        let residents = self.residents();
        for handle in &residents {
            handle.renamed(renaming.clone());
        }
        residents
    }

    /// Tell the records a rename changed, once it is served: each of the sessions `taking` tells
    /// its own on its task, and nothing waits for it; each row of `moved` none of them holds is
    /// told by its record here.
    async fn tell_the_records(&self, moved: &[Uuid], taking: &[SessionHandle]) {
        for handle in taking {
            handle.renames_served();
        }
        let taken: HashSet<Uuid> = taking.iter().filter_map(SessionHandle::id).collect();
        let catalog = self.catalog();
        for id in moved.iter().filter(|id| !taken.contains(id)) {
            match session_row(&self.assembly().store, *id).await {
                Ok(row) => self.announce(ProcessEvent::Session(Box::new(catalog.record_of(row)))),
                Err(error) => {
                    tracing::warn!(
                        "failed to read the row of session {id} a rename moved: {error}"
                    );
                }
            }
        }
    }
}

/// The edits' task: each edit in the order asked, run to its end, then the revocation it owes
/// sent, then answered. Ends once the queue is closed and empty.
async fn run_edits(runtime: WeakRuntime, mut asked: mpsc::UnboundedReceiver<Asked>) {
    while let Some(Asked { queued, answer }) = asked.recv().await {
        let Some(runtime) = runtime.upgrade() else {
            reply(answer, Err(MekaError::Leaving));
            continue;
        };
        // As a session's commands queued behind its release are answered: nothing of it written.
        if runtime.is_leaving() {
            reply(answer, Err(MekaError::Leaving));
            continue;
        }
        // On a task of its own, waited for before the next starts: a panic in a door, in serving
        // or in what follows a rename ends that edit, which is answered so, and not the queue.
        let ran = tokio::spawn(async move { runtime.run_queued(queued).await }).await;
        reply(
            answer,
            ran.unwrap_or_else(|ended| {
                tracing::error!("an edit of the installation ended before it did: {ended}");
                Err(MekaError::Internal(
                    "the edit's task ended before the edit did".to_string(),
                ))
            }),
        );
    }
}

/// What an edit that serves no file applied: the edit alone.
fn without_the_file(edit: Edited) -> Applied {
    Applied {
        edit,
        servers: ServedServers::default(),
        read_at: None,
        restart_required: Vec::new(),
    }
}

/// The account `name` as `file` configures it, or the refusal naming the ones it does.
pub(super) fn require_account<'a>(
    file: &'a ConfigFile,
    name: &str,
) -> Result<&'a meka_base::config::AccountConfig> {
    file.accounts
        .get(name)
        .ok_or_else(|| unknown_account(file, name, Vec::new()))
}

/// The refusal of `name`, an account `file` lacks, naming the ones it has and, for a door that
/// takes their names too, the stored credentials no account claims: `orphaned`.
fn unknown_account(file: &ConfigFile, name: &str, orphaned: Vec<String>) -> MekaError {
    MekaError::UnknownAccount {
        name: name.to_string(),
        known: file.accounts.keys().cloned().collect(),
        orphaned,
    }
}

/// Refused unless `file` has an entry for the MCP server `name`.
pub(super) fn require_server(file: &ConfigFile, name: &str) -> Result<()> {
    let servers = file.mcp_servers();
    if servers.iter().any(|server| server.name == name) {
        return Ok(());
    }
    Err(MekaError::UnknownMcpServer {
        name: name.to_string(),
        known: servers.into_iter().map(|server| server.name).collect(),
    })
}

#[cfg(test)]
mod tests;
