//! The installation on the runtime: `config.toml` as this process serves it, its accounts,
//! profiles and MCP servers with the credentials stored for them, and their browser logins. Each
//! edit is one `Runtime::apply`; a login is the runtime's, and the host keeps the person's side of
//! it and which login a request names.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use axum::{
    Json,
    body::Bytes,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use meka_base::error::MekaError;
use uuid::Uuid;

use super::{schedules::is_whole_id, state::ServeState};
use crate::{
    host::http::{
        errors::ProblemDetail,
        handlers::{
            info::rfc3339,
            installation::{
                AccountsResponse, CompleteLoginRequest, ConfigResponse, CreateAccountRequest,
                CreateProfileRequest, HttpLoginPrompt, LOGIN_REPLACED, LOGIN_SHUT_DOWN,
                LOGIN_SUBJECT_REMOVED, LoginRequest, LoginStarted, LoginStatus, McpLoginRequest,
                McpServerRequest, McpServerStatus, PatchMcpServerRequest, PatchProfileRequest,
                ProfilesResponse, ReloadResponse, RenameRequest, account_in_use,
                default_false_refused, default_under_started_profile, door_refusal,
                exchange_unanswered, login_standing, mcp_login_failure, no_address_in_time,
                no_login_pending, not_completed_in_time, not_found, profile_detail,
                profiles_response, refuse_a_blank_code, refused, rejection_sentence,
                rename_alone_refused, started_profile_kept,
            },
        },
        scope,
    },
    installation::{
        account::{self, OAuthSettings},
        mcp::ServerSecrets,
    },
    runtime::{
        apply::{AccountToAdd, InstallationEdit},
        login::{LoginEnd, LoginId, LoginState, LoginSubject},
    },
    view::{AccountView, ProfileDetailView},
};

// The logins.

/// The browser logins begun here, by the id the runtime gave each: what each is for, the person's
/// side of it, which a completion hands its paste to, and how it failed once that was worded. A
/// login reads here until another begins on its subject, as this API has promised, while the
/// runtime's table keeps it until its lifetime passes.
#[derive(Clone, Default)]
pub(crate) struct HttpLogins {
    held: Arc<Mutex<Held>>,
}

#[derive(Default)]
struct Held {
    logins: HashMap<LoginId, HeldLogin>,
    /// How many logins have been held.
    holds: u64,
}

struct HeldLogin {
    subject: LoginSubject,
    prompt: Arc<HttpLoginPrompt>,
    /// How many logins were held before it.
    place: u64,
    /// What its failure is answered with, worded at the first read of it.
    failure: Option<ProblemDetail>,
}

impl HttpLogins {
    /// Where the holds stand, which a login's begin takes before it is asked.
    fn mark(&self) -> u64 {
        meka_base::sync::lock(&self.held).holds
    }

    /// Hold `login`, begun on `subject` with `prompt`, and forget every earlier login on the
    /// subject and every one the runtime no longer `knows`.
    fn hold(
        &self,
        login: LoginId,
        subject: LoginSubject,
        prompt: Arc<HttpLoginPrompt>,
        knows: impl Fn(LoginId) -> bool,
    ) {
        let mut held = meka_base::sync::lock(&self.held);
        held.logins
            .retain(|id, other| other.subject != subject && knows(*id));
        let place = held.holds;
        held.holds += 1;
        held.logins.insert(login, HeldLogin {
            subject,
            prompt,
            place,
            failure: None,
        });
    }

    /// Forget every login on `subject` held before `mark`, for a login begun at `mark` that ended
    /// before it was held: one held since is a later begin's, and stays.
    fn forget(&self, subject: &LoginSubject, mark: u64) {
        meka_base::sync::lock(&self.held)
            .logins
            .retain(|_, other| other.subject != *subject || other.place >= mark);
    }

    /// The login `login_id` names, written whole as it was handed out, and the person's side of
    /// it, if it was begun here on `subject` and is still held.
    fn find(
        &self,
        subject: &LoginSubject,
        login_id: &str,
    ) -> Option<(LoginId, Arc<HttpLoginPrompt>)> {
        if !is_whole_id(login_id) {
            return None;
        }
        let login = LoginId(Uuid::parse_str(login_id).ok()?);
        let held = meka_base::sync::lock(&self.held);
        held.logins
            .get(&login)
            .filter(|held| held.subject == *subject)
            .map(|held| (login, Arc::clone(&held.prompt)))
    }

    /// What `login`'s failure is answered with: worded by `word` at the first read, which logs
    /// what its wording logs, and the same answer at every read after; worded alone for a login
    /// no longer held.
    fn failure(&self, login: LoginId, word: impl FnOnce() -> ProblemDetail) -> ProblemDetail {
        match meka_base::sync::lock(&self.held).logins.get_mut(&login) {
            Some(held) => held.failure.get_or_insert_with(word).clone(),
            None => word(),
        }
    }
}

/// Whether `subject` is an account's, and its name, as this API's sentences take them.
fn named(subject: &LoginSubject) -> (bool, &str) {
    match subject {
        LoginSubject::Account(name) => (true, name),
        LoginSubject::Server(name) => (false, name),
    }
}

/// How a login begun over HTTP stands when its request is answered.
enum Begun {
    /// Waiting for the person: the URL to open and what completes the login.
    Browser(LoginStarted),
    /// Committed already, by a flow that needed no browser: a `client_credentials` server proves
    /// its client with the secret alone.
    Committed,
}

/// Begin a login on `subject`, with an [`HttpLoginPrompt`] as the person's side: answered with the
/// URL and what completes it once both are out, or with how it ended when it ended first.
async fn begin_login(state: &ServeState, subject: LoginSubject) -> Result<Begun, ProblemDetail> {
    let relay = state.config.relay_provider_errors;
    let logins = state.runtime.logins();
    let mark = state.logins.mark();
    // The runtime's end of a login is the one that ends a paste's wait, so this one never fires.
    let prompt = Arc::new(HttpLoginPrompt::new(
        tokio_util::sync::CancellationToken::new(),
    ));
    let login = logins
        .begin(subject.clone(), Arc::clone(&prompt) as _)
        .await
        .map_err(|error| door_refusal(relay, "failed to begin the login", error))?;
    let (account, name) = named(&subject);
    match logins.status(login) {
        Some(LoginState::Waiting { expires_at, .. }) => {
            let (authorization_url, completion) = prompt.address().ok_or_else(|| {
                ProblemDetail::internal_sanitized(
                    "failed to begin the login",
                    "the login waits without its address",
                )
            })?;
            let started = LoginStarted::new(
                login.to_string(),
                authorization_url,
                completion,
                rfc3339(expires_at),
            );
            let noun = if account { "account" } else { "MCP server" };
            tracing::info!("began a browser login for {noun} '{name}' via HTTP");
            state
                .logins
                .hold(login, subject, prompt, |id| logins.status(id).is_some());
            Ok(Begun::Browser(started))
        }
        Some(LoginState::Ended(end)) => {
            state.logins.forget(&subject, mark);
            match end {
                LoginEnd::Committed(_) => Ok(Begun::Committed),
                LoginEnd::NoAddress => Err(no_address_in_time(account, name)),
                LoginEnd::ShutDown => Err(ProblemDetail::for_error(&MekaError::Leaving, relay)),
                end => Err(waited_end(relay, &subject, end)),
            }
        }
        None => Err(ProblemDetail::internal_sanitized(
            "failed to begin the login",
            format!("login {login} is not held as it begins"),
        )),
    }
}

/// What a request waiting on a login is answered with once it has ended `end`; a failure is worded
/// here for a login no longer held, and through [`HttpLogins::failure`] for one held.
fn waited_end(relay: bool, subject: &LoginSubject, end: LoginEnd) -> ProblemDetail {
    let (account, name) = named(subject);
    match end {
        LoginEnd::Committed(_) => ProblemDetail::internal_sanitized(
            "failed to answer a login",
            "a committed login read as a failure",
        ),
        LoginEnd::Failed(error) => failed(relay, subject, error),
        LoginEnd::Lapsed => not_completed_in_time(account, name),
        LoginEnd::NoAddress => no_address_in_time(account, name),
        LoginEnd::Replaced => refused(LOGIN_REPLACED),
        LoginEnd::SubjectRemoved => refused(LOGIN_SUBJECT_REMOVED),
        LoginEnd::ShutDown => refused(LOGIN_SHUT_DOWN),
    }
}

/// What a login on `subject` that failed on `error` is answered with: an account's rejected
/// exchange in the authorization server's words as `relay` allows, one that got no answer as the
/// endpoint's failure, an MCP server's as its login words and logs it, every other as the door's
/// refusal. Worded once a login: [`HttpLogins::failure`] keeps it.
fn failed(relay: bool, subject: &LoginSubject, error: MekaError) -> ProblemDetail {
    match (subject, error) {
        (LoginSubject::Account(_), MekaError::AccountLoginRejected { message, .. }) => {
            refused(rejection_sentence(relay, &message))
        }
        (LoginSubject::Account(_), MekaError::AccountLoginUnanswered { .. }) => {
            exchange_unanswered()
        }
        (LoginSubject::Account(_), error) => {
            door_refusal(relay, "failed to store the account credential", error)
        }
        (LoginSubject::Server(name), error) => mcp_login_failure(relay, name, error),
    }
}

/// Where login `login_id` on `subject` stands. A login ended from outside its own flow (another
/// begun on its subject, its subject removed, its lifetime passed, the shutdown) reads as none.
fn login_status(
    state: &ServeState,
    subject: &LoginSubject,
    login_id: &str,
) -> Result<LoginStatus, ProblemDetail> {
    let (account, name) = named(subject);
    let gone = || no_login_pending(account, name, login_id);
    let (login, _) = state.logins.find(subject, login_id).ok_or_else(gone)?;
    match state.runtime.logins().status(login) {
        Some(LoginState::Waiting { .. }) => Ok(login_standing(None)),
        Some(LoginState::Ended(LoginEnd::Committed(_))) => Ok(login_standing(Some(Ok(())))),
        Some(LoginState::Ended(LoginEnd::Failed(error))) => {
            let relay = state.config.relay_provider_errors;
            let failure = state
                .logins
                .failure(login, || failed(relay, subject, error));
            Ok(login_standing(Some(Err(failure))))
        }
        Some(LoginState::Ended(_)) | None => Err(gone()),
    }
}

/// Complete login `login_id` on `subject` with `code`, what the browser gave: handed to the flow
/// as a paste, and answered as the login ends, or with the flow's refusal of the paste, which
/// leaves the login waiting for another. A login that has committed is completed again, and one
/// that has failed answers why.
async fn complete_login(
    state: &ServeState,
    subject: &LoginSubject,
    login_id: &str,
    code: String,
) -> Result<(), ProblemDetail> {
    let relay = state.config.relay_provider_errors;
    let (account, name) = named(subject);
    let gone = || no_login_pending(account, name, login_id);
    let (login, prompt) = state.logins.find(subject, login_id).ok_or_else(gone)?;
    refuse_a_blank_code(&code)?;
    let logins = state.runtime.logins();
    match logins.status(login) {
        Some(LoginState::Waiting { .. }) => prompt.paste(code),
        Some(LoginState::Ended(LoginEnd::Committed(_))) => return Ok(()),
        Some(LoginState::Ended(LoginEnd::Failed(error))) => {
            return Err(state
                .logins
                .failure(login, || failed(relay, subject, error)));
        }
        Some(LoginState::Ended(_)) | None => return Err(gone()),
    }
    let mut ended = std::pin::pin!(logins.ended(login));
    loop {
        if let Some(reason) = prompt.take_paste_refusal() {
            return Err(refused(reason));
        }
        tokio::select! {
            biased;
            end = &mut ended => {
                return match end {
                    Ok(LoginEnd::Committed(_)) => Ok(()),
                    Ok(LoginEnd::Failed(error)) => Err(state
                        .logins
                        .failure(login, || failed(relay, subject, error))),
                    Ok(end) => Err(waited_end(relay, subject, end)),
                    Err(MekaError::LoginNotFound { .. }) => Err(gone()),
                    Err(error) => Err(door_refusal(relay, "failed to complete the login", error)),
                };
            }
            () = prompt.changed() => {}
        }
    }
}

// The file.

pub(crate) async fn config(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::ConfigRead>,
) -> Json<ConfigResponse> {
    let file = state.runtime.installation().file();
    Json(ConfigResponse {
        config_path: file.path.map(|path| path.display().to_string()),
        data_dir: file.data_directory.map(|path| path.display().to_string()),
        config_loaded_at: rfc3339(file.read_at),
        config_modified_at: file.modified_at.map(rfc3339),
        config_changed: file.changed,
        restart_required: file.restart_required,
    })
}

pub(crate) async fn reload_config(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::ConfigWrite>,
) -> Result<Json<ReloadResponse>, ProblemDetail> {
    let applied = state
        .runtime
        .apply(InstallationEdit::Reload)
        .await
        .map_err(refusal(&state, "failed to reload config.toml"))?;
    let servers = applied.servers;
    tracing::info!(
        "reloaded config.toml via HTTP: {added} MCP server(s) added, {restarted} restarted, \
         {reconfigured} reconfigured, {removed} removed",
        added = servers.added.len(),
        restarted = servers.restarted.len(),
        reconfigured = servers.reconfigured.len(),
        removed = servers.removed.len()
    );
    let read_at = applied
        .read_at
        .unwrap_or_else(|| state.runtime.installation().file().read_at);
    Ok(Json(ReloadResponse {
        config_loaded_at: rfc3339(read_at),
        servers_added: servers.added,
        servers_restarted: servers.restarted,
        servers_reconfigured: servers.reconfigured,
        servers_removed: servers.removed,
        restart_required: applied.restart_required,
    }))
}

/// What a door's error is on the wire, as every route of this API words one: `context` names a
/// fault in the log.
pub(crate) fn refusal(
    state: &ServeState,
    context: &'static str,
) -> impl FnOnce(MekaError) -> ProblemDetail + use<> {
    let relay = state.config.relay_provider_errors;
    move |error| door_refusal(relay, context, error)
}

/// Apply `edit`, its refusal worded as every door's is, `context` the log's for a fault.
async fn apply(
    state: &ServeState,
    edit: InstallationEdit,
    context: &'static str,
) -> Result<(), ProblemDetail> {
    state
        .runtime
        .apply(edit)
        .await
        .map(|_| ())
        .map_err(refusal(state, context))
}

// Accounts.

pub(crate) async fn accounts(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::ConfigRead>,
) -> Result<Json<AccountsResponse>, ProblemDetail> {
    let listed = state
        .runtime
        .installation()
        .accounts()
        .await
        .map_err(|error| ProblemDetail::internal_sanitized("failed to list accounts", error))?;
    Ok(Json(AccountsResponse {
        accounts: listed.accounts,
        orphaned_credentials: listed.orphaned_credentials,
    }))
}

/// Account `name` as served, or the 404 naming the accounts that are.
async fn account_view(state: &ServeState, name: &str) -> Result<AccountView, ProblemDetail> {
    let listed = state
        .runtime
        .installation()
        .accounts()
        .await
        .map_err(|error| ProblemDetail::internal_sanitized("failed to read the account", error))?;
    let known: Vec<String> = listed
        .accounts
        .iter()
        .map(|account| account.name.clone())
        .collect();
    listed
        .accounts
        .into_iter()
        .find(|account| account.name == name)
        .ok_or_else(|| not_found("account", name, known))
}

pub(crate) async fn get_account(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::ConfigRead>,
    Path(name): Path<String>,
) -> Result<Json<AccountView>, ProblemDetail> {
    account_view(&state, &name).await.map(Json)
}

pub(crate) async fn create_account(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::ConfigWrite>,
    raw_body: Bytes,
) -> Result<(StatusCode, Json<AccountView>), ProblemDetail> {
    let body: CreateAccountRequest = serde_json::from_slice(&raw_body)
        .map_err(|error| ProblemDetail::invalid_body("account", error))?;
    let backend =
        account::validate_backend(&body.backend).map_err(|error| refused(error.sentence()))?;
    let name = body.name.clone();
    let credential = body.credential();
    let account = AccountToAdd {
        name: name.clone(),
        backend,
        endpoint: body.endpoint(),
        base_url: body.base_url,
        settings: OAuthSettings {
            oauth_token_url: body.oauth_token_url,
            client_id: body.client_id,
        },
    };
    apply(
        &state,
        InstallationEdit::AddAccount {
            account,
            credential,
        },
        "failed to add the account",
    )
    .await?;
    tracing::info!("added account '{name}' via HTTP");
    Ok((
        StatusCode::CREATED,
        Json(account_view(&state, &name).await?),
    ))
}

pub(crate) async fn rename_account(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::ConfigWrite>,
    Path(name): Path<String>,
    raw_body: Bytes,
) -> Result<Json<AccountView>, ProblemDetail> {
    let body: RenameRequest = serde_json::from_slice(&raw_body)
        .map_err(|error| ProblemDetail::invalid_body("account patch", error))?;
    state
        .runtime
        .apply(InstallationEdit::RenameAccount {
            name: name.clone(),
            to: body.name.clone(),
        })
        .await
        .map_err(|error| match error {
            MekaError::AccountInUse { account, sessions } => account_in_use(&account, sessions),
            error => refusal(&state, "failed to rename the account")(error),
        })?;
    tracing::info!(
        "renamed account '{name}' to '{new}' via HTTP",
        new = body.name
    );
    Ok(Json(account_view(&state, &body.name).await?))
}

pub(crate) async fn delete_account(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::ConfigWrite>,
    Path(name): Path<String>,
) -> Result<StatusCode, ProblemDetail> {
    apply(
        &state,
        InstallationEdit::RemoveAccount { name },
        "failed to remove the account",
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(crate) async fn login_account(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::ConfigWrite>,
    Path(name): Path<String>,
    raw_body: Bytes,
) -> Result<Response, ProblemDetail> {
    if let Some(credential) = LoginRequest::parse(&raw_body)?.credential() {
        apply(
            &state,
            InstallationEdit::StoreAccountCredential {
                name: name.clone(),
                credential,
            },
            "failed to store the account credential",
        )
        .await?;
        tracing::info!("re-authenticated account '{name}' via HTTP");
        return Ok(Json(account_view(&state, &name).await?).into_response());
    }
    match begin_login(&state, LoginSubject::Account(name.clone())).await? {
        Begun::Browser(started) => Ok((StatusCode::ACCEPTED, Json(started)).into_response()),
        Begun::Committed => Ok(Json(account_view(&state, &name).await?).into_response()),
    }
}

pub(crate) async fn account_login_status(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::ConfigRead>,
    Path((name, login_id)): Path<(String, String)>,
) -> Result<Json<LoginStatus>, ProblemDetail> {
    login_status(&state, &LoginSubject::Account(name), &login_id).map(Json)
}

pub(crate) async fn complete_account_login(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::ConfigWrite>,
    Path((name, login_id)): Path<(String, String)>,
    raw_body: Bytes,
) -> Result<Json<AccountView>, ProblemDetail> {
    let body: CompleteLoginRequest = serde_json::from_slice(&raw_body)
        .map_err(|error| ProblemDetail::invalid_body("login completion", error))?;
    complete_login(
        &state,
        &LoginSubject::Account(name.clone()),
        &login_id,
        body.code,
    )
    .await?;
    Ok(Json(account_view(&state, &name).await?))
}

// Profiles.

/// A profile edit's refusal on the wire: the profile the path names, missing, is the 404 every
/// `{name}` route answers; `--profile`'s refusal says what the edit would lose, the profile itself
/// when the edit renames or removes it (`losing`), the default otherwise.
fn profile_refusal(
    state: &ServeState,
    path: Option<&str>,
    losing: bool,
    error: MekaError,
) -> ProblemDetail {
    match error {
        MekaError::ProfileNotConfigured { name, known } if path == Some(name.as_str()) => {
            not_found("profile", &name, known)
        }
        MekaError::ProfileSelectedAtStart { profile } if losing => started_profile_kept(&profile),
        MekaError::ProfileSelectedAtStart { profile } => default_under_started_profile(&profile),
        error => refusal(state, "failed to write the profile")(error),
    }
}

pub(crate) async fn profiles(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::AnyRead>,
) -> Json<ProfilesResponse> {
    Json(profiles_response(&state.runtime.installation().profiles()))
}

pub(crate) async fn get_profile(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::ConfigRead>,
    Path(name): Path<String>,
) -> Result<Json<ProfileDetailView>, ProblemDetail> {
    profile_detail(&state.runtime.installation().profiles(), &name).map(Json)
}

pub(crate) async fn create_profile(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::ConfigWrite>,
    raw_body: Bytes,
) -> Result<(StatusCode, Json<ProfileDetailView>), ProblemDetail> {
    let body: CreateProfileRequest = serde_json::from_slice(&raw_body)
        .map_err(|error| ProblemDetail::invalid_body("profile", error))?;
    let tuning = body
        .tuning()
        .map_err(refusal(&state, "failed to read the parameters"))?;
    let name = body.name;
    let account = body.account;
    state
        .runtime
        .apply(InstallationEdit::AddProfile {
            name: name.clone(),
            account: account.clone(),
            model: body.model,
            tuning,
            default: body.default,
        })
        .await
        .map_err(|error| profile_refusal(&state, None, false, error))?;
    tracing::info!("added profile '{name}' on account '{account}' via HTTP");
    let catalog = state.runtime.installation().profiles();
    Ok((StatusCode::CREATED, Json(profile_detail(&catalog, &name)?)))
}

pub(crate) async fn patch_profile(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::ConfigWrite>,
    Path(name): Path<String>,
    raw_body: Bytes,
) -> Result<Json<ProfileDetailView>, ProblemDetail> {
    let body: PatchProfileRequest = serde_json::from_slice(&raw_body)
        .map_err(|error| ProblemDetail::invalid_body("profile patch", error))?;
    if body.default == Some(false) {
        return Err(default_false_refused());
    }
    let default = body.default == Some(true);
    let to = body.name.clone();
    let changes = body
        .into_changes()
        .map_err(refusal(&state, "failed to read the parameters"))?;
    if to.is_some() && (default || !changes.is_empty()) {
        return Err(rename_alone_refused());
    }
    let keys = changes.keys();
    let edit = match &to {
        Some(to) => InstallationEdit::RenameProfile {
            name: name.clone(),
            to: to.clone(),
        },
        None => InstallationEdit::EditProfile {
            name: name.clone(),
            changes,
            default,
        },
    };
    state
        .runtime
        .apply(edit)
        .await
        .map_err(|error| profile_refusal(&state, Some(&name), to.is_some(), error))?;
    match &to {
        Some(to) => tracing::info!("renamed profile '{name}' to '{to}' via HTTP"),
        None => {
            if default {
                tracing::info!("default profile set to '{name}' via HTTP");
            }
            if !keys.is_empty() {
                tracing::info!(
                    "changed profile '{name}' via HTTP: {keys}",
                    keys = keys.join(", ")
                );
            }
        }
    }
    let catalog = state.runtime.installation().profiles();
    Ok(Json(profile_detail(
        &catalog,
        to.as_deref().unwrap_or(&name),
    )?))
}

pub(crate) async fn delete_profile(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::ConfigWrite>,
    Path(name): Path<String>,
) -> Result<StatusCode, ProblemDetail> {
    state
        .runtime
        .apply(InstallationEdit::RemoveProfile { name: name.clone() })
        .await
        .map_err(|error| profile_refusal(&state, Some(&name), true, error))?;
    Ok(StatusCode::NO_CONTENT)
}

// MCP servers.

/// Server `name`'s entry as the client serves it and where its connection stands.
async fn server_status(state: &ServeState, name: &str) -> Result<McpServerStatus, ProblemDetail> {
    let detail = state
        .runtime
        .installation()
        .mcp_server(name)
        .await
        .map_err(refusal(state, "failed to read the server"))?;
    let connection = state
        .runtime
        .mcp()
        .servers()
        .await
        .into_iter()
        .find(|server| server.name == name)
        .and_then(|server| server.state);
    Ok(McpServerStatus::new(detail, name, connection.as_ref()))
}

pub(crate) async fn get_mcp_server(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::ConfigRead>,
    Path(name): Path<String>,
) -> Result<Json<McpServerStatus>, ProblemDetail> {
    server_status(&state, &name).await.map(Json)
}

pub(crate) async fn create_mcp_server(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::ConfigWrite>,
    raw_body: Bytes,
) -> Result<(StatusCode, Json<McpServerStatus>), ProblemDetail> {
    let body = McpServerRequest::parse(&raw_body)
        .map_err(|error| ProblemDetail::invalid_body("MCP server", error))?;
    let name = body.server.name.clone();
    apply(
        &state,
        InstallationEdit::AddServer {
            server: body.server,
            secrets: ServerSecrets {
                auth_token: body.auth_token,
                client_secret: body.client_secret,
            },
        },
        "failed to add the MCP server",
    )
    .await?;
    tracing::info!("added MCP server '{name}' via HTTP");
    Ok((
        StatusCode::CREATED,
        Json(server_status(&state, &name).await?),
    ))
}

pub(crate) async fn patch_mcp_server(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::ConfigWrite>,
    Path(name): Path<String>,
    raw_body: Bytes,
) -> Result<Json<McpServerStatus>, ProblemDetail> {
    let body: PatchMcpServerRequest = serde_json::from_slice(&raw_body)
        .map_err(|error| ProblemDetail::invalid_body("MCP server patch", error))?;
    apply(
        &state,
        InstallationEdit::EditServer {
            name: name.clone(),
            changes: body.into_changes(),
        },
        "failed to change the MCP server",
    )
    .await?;
    tracing::info!("changed MCP server '{name}' via HTTP");
    Ok(Json(server_status(&state, &name).await?))
}

pub(crate) async fn delete_mcp_server(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::ConfigWrite>,
    Path(name): Path<String>,
) -> Result<StatusCode, ProblemDetail> {
    apply(
        &state,
        InstallationEdit::RemoveServer { name: name.clone() },
        "failed to remove the MCP server",
    )
    .await?;
    tracing::info!("removed MCP server '{name}' via HTTP");
    Ok(StatusCode::NO_CONTENT)
}

pub(crate) async fn login_mcp_server(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::ConfigWrite>,
    Path(name): Path<String>,
    raw_body: Bytes,
) -> Result<Response, ProblemDetail> {
    if let Some((kind, secret)) = McpLoginRequest::parse(&raw_body)?.secret()? {
        apply(
            &state,
            InstallationEdit::StoreServerSecret {
                name: name.clone(),
                kind,
                secret,
            },
            "failed to store the credential",
        )
        .await?;
        tracing::info!("stored a credential for MCP server '{name}' via HTTP");
        return Ok(Json(server_status(&state, &name).await?).into_response());
    }
    match begin_login(&state, LoginSubject::Server(name.clone())).await? {
        Begun::Browser(started) => Ok((StatusCode::ACCEPTED, Json(started)).into_response()),
        Begun::Committed => Ok(Json(server_status(&state, &name).await?).into_response()),
    }
}

pub(crate) async fn mcp_login_status(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::ConfigRead>,
    Path((name, login_id)): Path<(String, String)>,
) -> Result<Json<LoginStatus>, ProblemDetail> {
    login_status(&state, &LoginSubject::Server(name), &login_id).map(Json)
}

pub(crate) async fn complete_mcp_login(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::ConfigWrite>,
    Path((name, login_id)): Path<(String, String)>,
    raw_body: Bytes,
) -> Result<Json<McpServerStatus>, ProblemDetail> {
    let body: CompleteLoginRequest = serde_json::from_slice(&raw_body)
        .map_err(|error| ProblemDetail::invalid_body("login completion", error))?;
    complete_login(
        &state,
        &LoginSubject::Server(name.clone()),
        &login_id,
        body.code,
    )
    .await?;
    tracing::info!("completed the browser login for MCP server '{name}' via HTTP");
    Ok(Json(server_status(&state, &name).await?))
}

pub(crate) async fn logout_mcp_server(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::ConfigWrite>,
    Path(name): Path<String>,
) -> Result<StatusCode, ProblemDetail> {
    apply(
        &state,
        InstallationEdit::LogoutServer { name: name.clone() },
        "failed to clear the credentials",
    )
    .await?;
    tracing::info!("logged out MCP server '{name}' via HTTP");
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests;
