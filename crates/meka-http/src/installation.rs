//! The installation: `config.toml` as this process serves it, its accounts,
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
use meka_runtime::{
    apply::{AccountToAdd, InstallationEdit},
    installation::{Patch, account, account::OAuthSettings, mcp::ServerSecrets, profile},
    login::{LoginEnd, LoginId, LoginState, LoginSubject},
    view::{AccountView, ProfileDetailView, ProfileView},
};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::{
    errors::{ErrorKind, ProblemDetail},
    info::rfc3339,
    schedules::is_whole_id,
    scope,
    state::ServeState,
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
                LoginEnd::Committed => Ok(Begun::Committed),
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
        LoginEnd::Committed => ProblemDetail::internal_sanitized(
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
/// login in the words of the server that rejected it as `relay` allows, one whose request got no
/// answer as the endpoint's failure, an MCP server's as its login words and logs it, every other as
/// the door's refusal. Worded once a login: [`HttpLogins::failure`] keeps it.
fn failed(relay: bool, subject: &LoginSubject, error: MekaError) -> ProblemDetail {
    match (subject, error) {
        (LoginSubject::Account(_), MekaError::AccountLoginRejected { message, .. }) => {
            refused(rejection_sentence(relay, &message))
        }
        (LoginSubject::Account(_), MekaError::AccountLoginUnanswered { .. }) => login_unanswered(),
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
        Some(LoginState::Ended(LoginEnd::Committed)) => Ok(login_standing(Some(Ok(())))),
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
        Some(LoginState::Ended(LoginEnd::Committed)) => return Ok(()),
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
                    Ok(LoginEnd::Committed) => Ok(()),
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

/// `GET /v1/config`: where the installation is, when `config.toml` was last read whole and
/// written, whether an edit awaits `POST /v1/config/reload`, and what only a restart applies.
#[utoipa::path(
    get,
    path = "/v1/config",
    tag = "installation",
    responses(
        (status = 200, description = "Where the installation is and how this server stands against it", body = ConfigResponse),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["config:r"]))
)]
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

/// `POST /v1/config/reload`: read `config.toml` again and serve what a write over HTTP would
/// have: the accounts and profiles, the MCP servers brought to the file's entries, and the standing
/// instructions. Every other section is read at startup alone, and the answer names those that
/// changed.
#[utoipa::path(
    post,
    path = "/v1/config/reload",
    tag = "installation",
    responses(
        (status = 200, description = "What the reload applied, and what waits for a restart", body = ReloadResponse),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 422, description = "`config.toml` fails to parse, or holds anything startup would refuse; nothing was applied", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["config:w"]))
)]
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

/// `GET /v1/accounts`: every account, with whether a credential is stored under it.
#[utoipa::path(
    get,
    path = "/v1/accounts",
    tag = "installation",
    responses(
        (status = 200, description = "Configured accounts", body = AccountsResponse),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["config:r"]))
)]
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

/// `GET /v1/accounts/{name}`: one account as the server serves it, with whether a credential is
/// stored under it.
#[utoipa::path(
    get,
    path = "/v1/accounts/{name}",
    tag = "installation",
    params(("name" = String, Path, description = "Account name")),
    responses(
        (status = 200, description = "The account", body = AccountView),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 404, description = "No such account", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["config:r"]))
)]
pub(crate) async fn get_account(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::ConfigRead>,
    Path(name): Path<String>,
) -> Result<Json<AccountView>, ProblemDetail> {
    account_view(&state, &name).await.map(Json)
}

/// `POST /v1/accounts`: add an account, with its key when its backend takes one.
///
/// A subscription backend's account is added without a credential and logged in through
/// `POST /v1/accounts/{name}/login`, as `meka account add` would have run the flow, or, on
/// `claude-subscription`, with the long-lived token it presents in place of a login.
#[utoipa::path(
    post,
    path = "/v1/accounts",
    tag = "installation",
    request_body = CreateAccountRequest,
    responses(
        (status = 201, description = "Account added", body = AccountView),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 413, description = "Request body exceeds `[serve] max_body_bytes`", body = ProblemDetail),
        (status = 422, description = "Invalid body: a name in use, an unknown backend, a setting the backend never reads, a key or a token where none is taken, both at once, or no key where one is taken; or `config.toml` holds something startup would refuse, which refuses every write until it is repaired", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["config:w"]))
)]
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
    let credential = body.credential()?;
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

/// `PATCH /v1/accounts/{name}`: rename an account, moving its credential and every profile on it.
///
/// A rename is all an account takes: its other settings are what a login was made against, so
/// another endpoint or backend is another account.
#[utoipa::path(
    patch,
    path = "/v1/accounts/{name}",
    tag = "installation",
    params(("name" = String, Path, description = "Account name")),
    request_body = RenameRequest,
    responses(
        (status = 200, description = "The account under its new name", body = AccountView),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 404, description = "No such account", body = ProblemDetail),
        (status = 409, description = "A session or sub-agent running on this server may run on the account, or another Meka is refreshing its credential, which refreshes under its name", body = ProblemDetail),
        (status = 413, description = "Request body exceeds `[serve] max_body_bytes`", body = ProblemDetail),
        (status = 422, description = "Invalid new name, or one in use; or `config.toml` holds something startup would refuse, which refuses every write until it is repaired", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["config:w"]))
)]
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

/// `DELETE /v1/accounts/{name}`: remove an account and the credential stored under its name,
/// or a credential alone when no account claims it.
#[utoipa::path(
    delete,
    path = "/v1/accounts/{name}",
    tag = "installation",
    params(("name" = String, Path, description = "Account name")),
    responses(
        (status = 204, description = "Account removed"),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 404, description = "No such account, and no credential under the name", body = ProblemDetail),
        (status = 422, description = "A profile names the account; or `config.toml` holds something startup would refuse, which refuses every write until it is repaired", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["config:w"]))
)]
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

/// `POST /v1/accounts/{name}/login`: store a credential for an account, replacing the one it has.
///
/// An API-key backend takes the key in the body, as `meka account login` reads it from stdin, and
/// is answered 200 with the account; a `claude-subscription` account takes a long-lived token
/// the same way. A subscription backend otherwise takes no body: the login runs in the browser,
/// and the answer is 202 with the URL to open and a `login_id` that
/// `POST /v1/accounts/{name}/login/{login_id}` completes with what the browser gave. A
/// `chatgpt-subscription` login also holds the loopback listener the browser is sent back to,
/// when the port is free, so a browser on this machine completes it on its own. Beginning a login
/// on an account that has one pending replaces it.
#[utoipa::path(
    post,
    path = "/v1/accounts/{name}/login",
    tag = "installation",
    params(("name" = String, Path, description = "Account name")),
    request_body = LoginRequest,
    responses(
        (status = 200, description = "Logged in with the key or the token; the account, now authenticated", body = AccountView),
        (status = 202, description = "A browser login begun; open the URL, then complete the login", body = LoginStarted),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 404, description = "No such account", body = ProblemDetail),
        (status = 413, description = "Request body exceeds `[serve] max_body_bytes`", body = ProblemDetail),
        (status = 422, description = "No key for a backend that takes one, a key or a token for a backend that takes none, or both at once; or `config.toml` holds something startup would refuse, which refuses every write until it is repaired", body = ProblemDetail),
        (status = 502, description = "The login produced no authorization URL in time; the reason is in the Meka log", body = ProblemDetail),
        (status = 503, description = "The server is shutting down", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["config:w"]))
)]
pub(crate) async fn login_account(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::ConfigWrite>,
    Path(name): Path<String>,
    raw_body: Bytes,
) -> Result<Response, ProblemDetail> {
    if let Some(credential) = LoginRequest::parse(&raw_body)?.credential()? {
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

/// `GET /v1/accounts/{name}/login/{login_id}`: where a browser login stands.
#[utoipa::path(
    get,
    path = "/v1/accounts/{name}/login/{login_id}",
    operation_id = "login_status",
    tag = "installation",
    params(
        ("name" = String, Path, description = "Account name"),
        ("login_id" = String, Path, description = "The login, as `POST /v1/accounts/{name}/login` named it"),
    ),
    responses(
        (status = 200, description = "Where the login stands", body = LoginStatus),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 404, description = "No such login pending on the account, or one that lapsed", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["config:r"]))
)]
pub(crate) async fn account_login_status(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::ConfigRead>,
    Path((name, login_id)): Path<(String, String)>,
) -> Result<Json<LoginStatus>, ProblemDetail> {
    login_status(&state, &LoginSubject::Account(name), &login_id).map(Json)
}

/// `POST /v1/accounts/{name}/login/{login_id}`: complete a browser login with what the browser
/// gave, storing the credential.
///
/// A login the loopback listener has already completed answers 200 as well; one it has already
/// failed answers 422 with why. A code the authorization server rejects ends the login, since the
/// code is spent; a paste that carries no code leaves it pending for another try.
#[utoipa::path(
    post,
    path = "/v1/accounts/{name}/login/{login_id}",
    operation_id = "complete_login",
    tag = "installation",
    params(
        ("name" = String, Path, description = "Account name"),
        ("login_id" = String, Path, description = "The login, as `POST /v1/accounts/{name}/login` named it"),
    ),
    request_body = CompleteLoginRequest,
    responses(
        (status = 200, description = "Logged in; the account, now authenticated", body = AccountView),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 404, description = "No such login pending on the account, or one that lapsed", body = ProblemDetail),
        (status = 413, description = "Request body exceeds `[serve] max_body_bytes`", body = ProblemDetail),
        (status = 422, description = "No code in what was pasted, another login's state, a login a server rejected (the code's exchange, or on `google-ai-subscription` the token refresh or the read of the account's project after it), or an account with no Cloud Code project; or `config.toml` holds something startup would refuse, which refuses every write until it is repaired", body = ProblemDetail),
        (status = 502, description = "A request of the login got no answer Meka can use, or the login lapsed; the reason is in the Meka log", body = ProblemDetail),
        (status = 503, description = "The server is shutting down", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["config:w"]))
)]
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

/// `GET /v1/profiles`: configured profiles, with their account, backend and model only.
///
/// Under any read scope, with the other discovery endpoints: a client that may run turns may see
/// which profiles it can run them on. No credentials are returned: they live in the database,
/// keyed by account name, and never transit this API.
#[utoipa::path(
    get,
    path = "/v1/profiles",
    tag = "installation",
    responses(
        (status = 200, description = "Configured profiles", body = ProfilesResponse),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(
        ("bearerAuth" = ["sessions:r"]),
        ("bearerAuth" = ["mcp:r"]),
        ("bearerAuth" = ["skills:r"]),
        ("bearerAuth" = ["memory:r"]),
        ("bearerAuth" = ["schedule:r"]),
        ("bearerAuth" = ["config:r"])
    )
)]
pub(crate) async fn profiles(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::AnyRead>,
) -> Json<ProfilesResponse> {
    Json(profiles_response(&state.runtime.installation().profiles()))
}

/// `GET /v1/profiles/{name}`: one profile, with every setting it states.
#[utoipa::path(
    get,
    path = "/v1/profiles/{name}",
    tag = "installation",
    params(("name" = String, Path, description = "Profile name")),
    responses(
        (status = 200, description = "The profile", body = ProfileDetailView),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 404, description = "No such profile", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["config:r"]))
)]
pub(crate) async fn get_profile(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::ConfigRead>,
    Path(name): Path<String>,
) -> Result<Json<ProfileDetailView>, ProblemDetail> {
    profile_detail(&state.runtime.installation().profiles(), &name).map(Json)
}

/// `POST /v1/profiles`: add a profile on a configured account.
#[utoipa::path(
    post,
    path = "/v1/profiles",
    tag = "installation",
    request_body = CreateProfileRequest,
    responses(
        (status = 201, description = "Profile added", body = ProfileDetailView),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 413, description = "Request body exceeds `[serve] max_body_bytes`", body = ProblemDetail),
        (status = 422, description = "Invalid body: a name in use, an account not configured, a setting the backend never sends, a profile that could not run, or `default: true` on a server started with `--profile`; or `config.toml` holds something startup would refuse, which refuses every write until it is repaired", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["config:w"]))
)]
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

/// `PATCH /v1/profiles/{name}`: change a profile's settings, make it the default, or rename it.
#[utoipa::path(
    patch,
    path = "/v1/profiles/{name}",
    tag = "installation",
    params(("name" = String, Path, description = "Profile name")),
    request_body = PatchProfileRequest,
    responses(
        (status = 200, description = "The profile as it now stands", body = ProfileDetailView),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 404, description = "No such profile", body = ProblemDetail),
        (status = 413, description = "Request body exceeds `[serve] max_body_bytes`", body = ProblemDetail),
        (status = 422, description = "Invalid body: a value the key refuses, a setting the backend never sends, a profile that could not run on the result, `default: false`, `default: true` on a server started with `--profile`, a `name` sent beside other changes, or a rename of the profile the server was started with `--profile` naming; or `config.toml` holds something startup would refuse, which refuses every write until it is repaired", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["config:w"]))
)]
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

/// `DELETE /v1/profiles/{name}`: remove a profile. The sessions recorded on it keep the name and
/// refuse to resume until it is configured again or they are moved.
#[utoipa::path(
    delete,
    path = "/v1/profiles/{name}",
    tag = "installation",
    params(("name" = String, Path, description = "Profile name")),
    responses(
        (status = 204, description = "Profile removed"),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 404, description = "No such profile", body = ProblemDetail),
        (status = 422, description = "Another profile names it in `fallbacks`; it is the default while two or more profiles would remain; or the server was started with `--profile` naming it; or `config.toml` holds something startup would refuse, which refuses every write until it is repaired", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["config:w"]))
)]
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

/// `GET /v1/mcp/{name}`: one server's configuration and connection state.
#[utoipa::path(
    get,
    path = "/v1/mcp/{name}",
    tag = "installation",
    params(("name" = String, Path, description = "MCP server name")),
    responses(
        (status = 200, description = "The server as configured, with the kinds of credential stored for it and its connection state", body = McpServerStatus),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 404, description = "No such server", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["config:r"]))
)]
pub(crate) async fn get_mcp_server(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::ConfigRead>,
    Path(name): Path<String>,
) -> Result<Json<McpServerStatus>, ProblemDetail> {
    server_status(&state, &name).await.map(Json)
}

/// `POST /v1/mcp`: add a server to `config.toml` and to the running manager, which connects it
/// in the background.
///
/// The answer's `state` is where the connection stands at once, `pending` for a server about to
/// connect; `GET /v1/mcp` says when it has. No login runs: a server whose endpoint asks for one
/// is logged in through `POST /v1/mcp/{name}/login`.
#[utoipa::path(
    post,
    path = "/v1/mcp",
    tag = "installation",
    request_body = McpServerRequest,
    responses(
        (status = 201, description = "Server added", body = McpServerStatus),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 413, description = "Request body exceeds `[serve] max_body_bytes`", body = ProblemDetail),
        (status = 422, description = "Invalid body: a name in use or reserved, keys that do not fit the transport, or a secret the entry cannot present; or `config.toml` holds something startup would refuse, which refuses every write until it is repaired", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["config:w"]))
)]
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

/// `PATCH /v1/mcp/{name}`: change a server's entry in place. A change to what its connection is
/// made from, or to a credential it stores, restarts it; a change to its tool policy alone applies
/// on the connection it holds; `disabled: true` stops it and `false` starts it.
#[utoipa::path(
    patch,
    path = "/v1/mcp/{name}",
    tag = "installation",
    params(("name" = String, Path, description = "MCP server name")),
    request_body = PatchMcpServerRequest,
    responses(
        (status = 200, description = "The server as it now stands", body = McpServerStatus),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 404, description = "No such server", body = ProblemDetail),
        (status = 413, description = "Request body exceeds `[serve] max_body_bytes`", body = ProblemDetail),
        (status = 422, description = "Invalid body: keys that do not fit the transport, an `auth` block beside a stored bearer, or a secret the entry cannot present; or `config.toml` holds something startup would refuse, which refuses every write until it is repaired", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["config:w"]))
)]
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

/// `DELETE /v1/mcp/{name}`: remove a server from `config.toml` and from the running manager,
/// closing its connection and dropping its tools from every session, and clear the credentials
/// stored under its name, the OAuth grant revoked at the provider once the removal is served,
/// where it can be. A name with credentials and no entry is cleared the same way.
#[utoipa::path(
    delete,
    path = "/v1/mcp/{name}",
    tag = "installation",
    params(("name" = String, Path, description = "MCP server name")),
    responses(
        (status = 204, description = "Server removed"),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 404, description = "No such server, and no credentials under the name", body = ProblemDetail),
        (status = 422, description = "`config.toml` holds something startup would refuse, which refuses every write until it is repaired", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["config:w"]))
)]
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

/// `POST /v1/mcp/{name}/login`: store a credential for a server, or begin its OAuth login in the
/// browser.
///
/// With `auth_token` or `client_secret`, the secret is stored, as `meka mcp login
/// --auth-token-stdin` or `--client-secret-stdin` stores it, and the server is restarted from its
/// entry; the answer is the server as it stands. With neither, the OAuth login `meka mcp
/// login` runs at a terminal begins: the answer is 202 with the URL to open and a `login_id`,
/// the server holds the loopback listener the browser is sent back to, and a browser elsewhere
/// is answered by posting the callback URL to `POST /v1/mcp/{name}/login/{login_id}`. The server
/// is restarted from the entry as the file then states it once the login completes. A
/// `client_credentials` server needs no browser: its login connects with the stored secret and is
/// answered 200 with the server, as a stored secret is.
#[utoipa::path(
    post,
    path = "/v1/mcp/{name}/login",
    tag = "installation",
    params(("name" = String, Path, description = "MCP server name")),
    request_body = McpLoginRequest,
    responses(
        (status = 200, description = "The secret stored, or a login that needed no browser completed: a `client_credentials` server's; the server as it stands", body = McpServerStatus),
        (status = 202, description = "A browser login begun; open the URL, then complete the login", body = LoginStarted),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 404, description = "No such server", body = ProblemDetail),
        (status = 413, description = "Request body exceeds `[serve] max_body_bytes`", body = ProblemDetail),
        (status = 422, description = "A secret the entry cannot present, both secrets at once, or a login the entry cannot run: a stdio server, or one holding a bearer; or `config.toml` holds something startup would refuse, which refuses every write until it is repaired", body = ProblemDetail),
        (status = 502, description = "The login did not begin: the server or its authorization server did not answer; the reason is in the Meka log", body = ProblemDetail),
        (status = 503, description = "The server is shutting down", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["config:w"]))
)]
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

/// `GET /v1/mcp/{name}/login/{login_id}`: where a browser login stands.
#[utoipa::path(
    get,
    path = "/v1/mcp/{name}/login/{login_id}",
    tag = "installation",
    params(
        ("name" = String, Path, description = "MCP server name"),
        ("login_id" = String, Path, description = "The login, as `POST /v1/mcp/{name}/login` named it"),
    ),
    responses(
        (status = 200, description = "Where the login stands", body = LoginStatus),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 404, description = "No such login pending on the server, or one that lapsed", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["config:r"]))
)]
pub(crate) async fn mcp_login_status(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::ConfigRead>,
    Path((name, login_id)): Path<(String, String)>,
) -> Result<Json<LoginStatus>, ProblemDetail> {
    login_status(&state, &LoginSubject::Server(name), &login_id).map(Json)
}

/// `POST /v1/mcp/{name}/login/{login_id}`: complete a browser login with the callback URL the
/// browser was sent to, when it could not reach the listener itself.
///
/// A URL with no code in it is refused and leaves the login pending, as an account's is. The
/// answer waits for the exchange and the commit; the restart connects in the background, so the
/// server it carries is `pending` until it has.
#[utoipa::path(
    post,
    path = "/v1/mcp/{name}/login/{login_id}",
    tag = "installation",
    params(
        ("name" = String, Path, description = "MCP server name"),
        ("login_id" = String, Path, description = "The login, as `POST /v1/mcp/{name}/login` named it"),
    ),
    request_body = CompleteLoginRequest,
    responses(
        (status = 200, description = "Logged in; the server as it now stands", body = McpServerStatus),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 404, description = "No such login pending on the server, or one that lapsed", body = ProblemDetail),
        (status = 413, description = "Request body exceeds `[serve] max_body_bytes`", body = ProblemDetail),
        (status = 422, description = "No code in what was posted, another login's state, or a login that had already ended; or `config.toml` holds something startup would refuse, which refuses every write until it is repaired", body = ProblemDetail),
        (status = 502, description = "The exchange at the authorization server failed; the reason is in the Meka log", body = ProblemDetail),
        (status = 503, description = "The server is shutting down", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["config:w"]))
)]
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

/// `POST /v1/mcp/{name}/logout`: clear every credential stored for a server and restart it
/// without them, the OAuth grant revoked at the provider once that is served, where it can be. A
/// server holding none is left as it is.
#[utoipa::path(
    post,
    path = "/v1/mcp/{name}/logout",
    tag = "installation",
    params(("name" = String, Path, description = "MCP server name")),
    responses(
        (status = 204, description = "Credentials cleared"),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 404, description = "No such server, and no credentials under the name", body = ProblemDetail),
        (status = 422, description = "`config.toml` holds something startup would refuse, which refuses every write until it is repaired", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["config:w"]))
)]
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

/// What a door's error is on the wire, for every door, under `[serve] relay_provider_errors` as
/// `relay` says it: a refusal of what was sent is the 422 every refusal of a body is, worded by
/// [`ProblemDetail::for_error`] with this API's remedy where the shell's sentence names a command;
/// a fault of the file or the store is the sanitized 500 with the text in the log under `context`,
/// where the operator reads it.
pub(crate) fn door_refusal(
    relay: bool,
    context: &str,
    error: meka_base::error::MekaError,
) -> ProblemDetail {
    if error.kind() == ErrorKind::Internal {
        return ProblemDetail::internal_sanitized(context, error);
    }
    ProblemDetail::for_error(&error, relay)
}

/// The 422 for a body the door would not be asked about.
pub(crate) fn refused(sentence: impl Into<String>) -> ProblemDetail {
    ProblemDetail::new(
        ErrorKind::InvalidBody,
        StatusCode::UNPROCESSABLE_ENTITY,
        sentence,
    )
}

/// The 502 for a login the other side did not see through.
fn upstream(sentence: impl Into<String>) -> ProblemDetail {
    ProblemDetail::new(ErrorKind::Provider, StatusCode::BAD_GATEWAY, sentence)
}

/// The 404 for a name no account, profile or server has, in the words every door refuses one
/// with.
pub(crate) fn not_found(
    noun: &str,
    name: &str,
    known: impl IntoIterator<Item = impl AsRef<str>>,
) -> ProblemDetail {
    ProblemDetail::new(
        ErrorKind::NotFound,
        StatusCode::NOT_FOUND,
        meka_base::text::unknown_name(noun, name, known),
    )
}

/// Where the installation is and how what this server serves stands against `config.toml`, as
/// `GET /v1/config` answers.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct ConfigResponse {
    /// `config.toml`'s path; absent when no config directory can be determined.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) config_path: Option<String>,
    /// The data directory, where the store lives; absent when none can be determined.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) data_dir: Option<String>,
    /// When this process last read `config.toml` whole, RFC 3339: its start, the last
    /// `POST /v1/config/reload`, or its own last write, each of which reads the whole file.
    pub(crate) config_loaded_at: String,
    /// When `config.toml` was last written, RFC 3339; absent when there is no file.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) config_modified_at: Option<String>,
    /// Whether `config.toml` has changed since this process last read it whole: an edit made in a
    /// shell, which `POST /v1/config/reload` applies. A write of the server's own reads the file
    /// again, so it leaves this `false`. Compared on the file's modification time, so it holds
    /// where the two instants above, spelled to the second, read equal.
    pub(crate) config_changed: bool,
    /// The sections of `config.toml` that state something else than the file this server
    /// started on and are read at startup alone, so neither a reload nor a write applies them and
    /// only a restart does: `permissions`, `shell`, `[mcp]`'s own keys as `mcp`, and the rest.
    pub(crate) restart_required: Vec<&'static str>,
}

/// What `POST /v1/config/reload` applied.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct ReloadResponse {
    /// RFC 3339, when this read of `config.toml` was made; `GET /v1/config` reports the same
    /// instant from now on.
    pub(crate) config_loaded_at: String,
    /// MCP servers the file names that were not running, started.
    pub(crate) servers_added: Vec<String>,
    /// MCP servers whose connection or credential changed, restarted on the file's entry.
    pub(crate) servers_restarted: Vec<String>,
    /// MCP servers whose tool policy alone changed, given it on the connection they hold.
    pub(crate) servers_reconfigured: Vec<String>,
    /// MCP servers the file no longer names, taken out of the running manager.
    pub(crate) servers_removed: Vec<String>,
    /// Sections of `config.toml` that state something else than the file this server started
    /// on and are read at startup alone, so only a restart applies them; as `GET /v1/config`
    /// reports.
    pub(crate) restart_required: Vec<&'static str>,
}

/// What `GET /v1/accounts` answers.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct AccountsResponse {
    pub(crate) accounts: Vec<AccountView>,
    /// Names a credential is stored under that no account claims, which `DELETE
    /// /v1/accounts/{name}` clears. Absent when there are none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) orphaned_credentials: Vec<String>,
}

/// The body of `POST /v1/accounts`: the `[accounts.<name>]` settings, and the key for a backend
/// that takes one.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateAccountRequest {
    pub(crate) name: String,
    /// The backend, as `[accounts.<name>].backend` names it.
    pub(crate) backend: String,
    /// The API base URL; omitted, the backend's own applies.
    #[serde(
        default,
        deserialize_with = "meka_base::text::deserialize_blank_as_none"
    )]
    pub(crate) base_url: Option<String>,
    /// The OAuth token endpoint, read by the subscription backends alone.
    #[serde(
        default,
        deserialize_with = "meka_base::text::deserialize_blank_as_none"
    )]
    pub(crate) oauth_token_url: Option<String>,
    /// The OAuth client id, read by the subscription backends alone.
    #[serde(
        default,
        deserialize_with = "meka_base::text::deserialize_blank_as_none"
    )]
    pub(crate) client_id: Option<String>,
    /// Whether to send the interleaved-thinking beta, read by `anthropic-messages` alone.
    pub(crate) interleaved_thinking: Option<bool>,
    /// Whether to send `prompt_cache_key`, read by `openai-responses` alone.
    pub(crate) prompt_cache_key: Option<bool>,
    /// Whether a streamed request asks for its usage, read by `openai-chat-completions` alone.
    pub(crate) stream_usage: Option<bool>,
    /// The longest tool name the endpoint takes, in bytes, read by the four API-key backends.
    pub(crate) max_tool_name_bytes: Option<usize>,
    /// The key an API-key backend presents, stored in the database and never in `config.toml`.
    /// Required on such a backend, refused on one that logs in through the browser.
    #[serde(
        default,
        deserialize_with = "meka_base::text::deserialize_blank_as_none"
    )]
    pub(crate) api_key: Option<String>,
    /// The long-lived token a `claude-subscription` account presents in place of a browser
    /// login, stored as the key is. Refused on every other backend.
    #[serde(
        default,
        deserialize_with = "meka_base::text::deserialize_blank_as_none"
    )]
    pub(crate) token: Option<String>,
}

/// The credential a body's `api_key` or `token` brings, none for neither: refused for both at
/// once.
fn given_credential(
    api_key: Option<String>,
    token: Option<String>,
) -> Result<Option<account::GivenCredential>, ProblemDetail> {
    match (api_key, token) {
        (Some(_), Some(_)) => Err(refused(
            "`api_key` and `token` are two credentials; send the one the backend takes",
        )),
        (Some(key), None) => Ok(Some(account::GivenCredential::ApiKey(key))),
        (None, Some(token)) => Ok(Some(account::GivenCredential::Token(token))),
        (None, None) => Ok(None),
    }
}

impl CreateAccountRequest {
    /// The endpoint settings the body states, as the door takes them.
    pub(crate) fn endpoint(&self) -> account::EndpointSettings {
        account::EndpointSettings {
            interleaved_thinking: self.interleaved_thinking,
            prompt_cache_key: self.prompt_cache_key,
            stream_usage: self.stream_usage,
            max_tool_name_bytes: self.max_tool_name_bytes,
        }
    }

    /// The credential the body brings, none for an account to log in through the browser.
    pub(crate) fn credential(&self) -> Result<Option<account::GivenCredential>, ProblemDetail> {
        given_credential(self.api_key.clone(), self.token.clone())
    }
}

/// The body of `PATCH /v1/accounts/{name}`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct RenameRequest {
    /// The name the account moves to.
    pub(crate) name: String,
}

/// The 409 for renaming the account `name` while `sessions` sessions open here may run on it.
pub(crate) fn account_in_use(name: &str, sessions: usize) -> ProblemDetail {
    ProblemDetail::new(
        ErrorKind::AccountInUse,
        StatusCode::CONFLICT,
        format!(
            "{sessions} session(s) open on this server may run on '{name}'; rename it once they \
             have closed"
        ),
    )
}

/// The body of `POST /v1/accounts/{name}/login`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct LoginRequest {
    /// The key an API-key backend presents, replacing the one stored. Absent on a subscription
    /// backend.
    #[serde(
        default,
        deserialize_with = "meka_base::text::deserialize_blank_as_none"
    )]
    pub(crate) api_key: Option<String>,
    /// The long-lived token a `claude-subscription` account presents, replacing the credential
    /// stored. Absent for a login that runs in the browser.
    #[serde(
        default,
        deserialize_with = "meka_base::text::deserialize_blank_as_none"
    )]
    pub(crate) token: Option<String>,
}

impl LoginRequest {
    /// The body as posted: none is a login to begin in the browser.
    pub(crate) fn parse(raw_body: &[u8]) -> Result<Self, ProblemDetail> {
        if raw_body.is_empty() {
            return Ok(Self {
                api_key: None,
                token: None,
            });
        }
        serde_json::from_slice(raw_body)
            .map_err(|error| ProblemDetail::invalid_body("login", error))
    }

    /// The credential to store; none for a login in the browser.
    pub(crate) fn credential(self) -> Result<Option<account::GivenCredential>, ProblemDetail> {
        given_credential(self.api_key, self.token)
    }
}

/// How long a login begun over HTTP may take to produce its URL: an account's is immediate, an
/// MCP server's follows the discovery and the metadata fetch at the server.
const LOGIN_URL_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

/// The person's side of a browser login run over HTTP, an account's or an MCP server's: the URL
/// and what completes the login are kept for the request that began it to answer with, and the
/// pasted line arrives from the request that completes it. The screen and the terminal have
/// their own.
pub(crate) struct HttpLoginPrompt {
    authorization_url: std::sync::Mutex<Option<String>>,
    /// What completes the login, once the flow says: whether it holds a listener, and what a
    /// paste is read as.
    completion: std::sync::Mutex<Option<meka_base::oauth::Completion>>,
    /// Why the last paste was refused, for the request that posted it; taken by that request.
    paste_refusal: std::sync::Mutex<Option<String>>,
    /// Woken on every change above, and when the login ends however it ends.
    changed: tokio::sync::Notify,
    pasted: std::sync::Mutex<Option<String>>,
    paste_ready: tokio::sync::Notify,
    cancel: tokio_util::sync::CancellationToken,
}

impl HttpLoginPrompt {
    /// The person's side of a login that nothing has shown or pasted yet, whose wait for a paste
    /// ends at `cancel`.
    pub(crate) fn new(cancel: tokio_util::sync::CancellationToken) -> Self {
        Self {
            authorization_url: std::sync::Mutex::new(None),
            completion: std::sync::Mutex::new(None),
            paste_refusal: std::sync::Mutex::new(None),
            changed: tokio::sync::Notify::new(),
            pasted: std::sync::Mutex::new(None),
            paste_ready: tokio::sync::Notify::new(),
            cancel,
        }
    }

    /// Wake every request waiting on this login: the ones registered now, and the one that
    /// checked just before registering, which the stored permit reaches.
    fn wake(&self) {
        self.changed.notify_waiters();
        self.changed.notify_one();
    }

    /// Woken on every change of what the flow said, and when the login ends.
    pub(crate) fn changed(&self) -> tokio::sync::futures::Notified<'_> {
        self.changed.notified()
    }

    /// The URL the person opens and what completes the login, once the flow has said both.
    pub(crate) fn address(&self) -> Option<(String, meka_base::oauth::Completion)> {
        let url = meka_base::sync::lock(&self.authorization_url).clone();
        let completion = *meka_base::sync::lock(&self.completion);
        url.zip(completion)
    }

    /// Hand the flow `line` as what was pasted, forgetting a refusal an earlier paste earned.
    pub(crate) fn paste(&self, line: String) {
        meka_base::sync::lock(&self.paste_refusal).take();
        *meka_base::sync::lock(&self.pasted) = Some(line);
        self.paste_ready.notify_one();
    }

    /// Why the flow refused the last paste, once.
    pub(crate) fn take_paste_refusal(&self) -> Option<String> {
        meka_base::sync::lock(&self.paste_refusal).take()
    }
}

#[async_trait::async_trait]
impl meka_base::oauth::LoginPrompt for HttpLoginPrompt {
    fn authorize_at(&self, url: &str) {
        *meka_base::sync::lock(&self.authorization_url) = Some(url.to_string());
        self.wake();
    }

    fn awaiting(&self, completion: meka_base::oauth::Completion) {
        *meka_base::sync::lock(&self.completion) = Some(completion);
        self.wake();
    }

    fn accepts_paste(&self) -> bool {
        true
    }

    async fn read_pasted_line(&self) -> std::result::Result<Option<String>, String> {
        loop {
            if let Some(line) = meka_base::sync::lock(&self.pasted).take() {
                return Ok(Some(line));
            }
            // `notify_one` keeps a permit when nothing waits, so a paste landing between the
            // check above and this wait is not lost.
            tokio::select! {
                () = self.paste_ready.notified() => {}
                () = self.cancel.cancelled() => {
                    return Err("the login was replaced or canceled".to_string());
                }
            }
        }
    }

    fn paste_refused(&self, reason: &str) {
        *meka_base::sync::lock(&self.paste_refusal) = Some(reason.to_string());
        self.wake();
    }
}

/// Where a login stands, from how it ended: `None` while it waits, the problem its completion is
/// answered with when it failed.
pub(crate) fn login_standing(outcome: Option<Result<(), ProblemDetail>>) -> LoginStatus {
    match outcome {
        None => LoginStatus {
            status: "pending",
            error: None,
        },
        Some(Ok(())) => LoginStatus {
            status: "completed",
            error: None,
        },
        Some(Err(problem)) => LoginStatus {
            status: "failed",
            error: Some(problem.detail.unwrap_or(problem.title)),
        },
    }
}

/// The sentence for a login a server rejected in `message`, relayed as `relay` says.
pub(crate) fn rejection_sentence(relay: bool, message: &str) -> String {
    if relay {
        message.to_string()
    } else {
        "the login did not complete; see the server log".to_string()
    }
}

/// Why a login ended that a login begun on its subject since replaced.
pub(crate) const LOGIN_REPLACED: &str = "the login was replaced";

/// Why a login ended whose account or server a write took out of the file.
pub(crate) const LOGIN_SUBJECT_REMOVED: &str = "the login's account or server was removed";

/// Why a login ended as the server began shutting down.
pub(crate) const LOGIN_SHUT_DOWN: &str = "the server is shutting down";

/// What `POST /v1/accounts/{name}/login` answers when the login runs in the browser.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct LoginStarted {
    /// Names the login to `GET` and `POST /v1/accounts/{name}/login/{login_id}`.
    pub(crate) login_id: String,
    /// The URL the person opens.
    pub(crate) authorization_url: String,
    /// What the person brings back and the client posts as `code`: `code`, the one the vendor's
    /// page shows after the login, or `callback_url`, the address the browser was sent to.
    pub(crate) completes_with: &'static str,
    /// Whether the server holds the loopback listener the browser is sent back to, so a browser
    /// on the server's own machine completes the login without the client posting anything.
    pub(crate) listening: bool,
    /// When the login lapses, RFC 3339.
    pub(crate) expires_at: String,
}

impl LoginStarted {
    /// The answer for login `login_id`, opened at `authorization_url` and completed as
    /// `completion` says, lapsing at `expires_at`.
    pub(crate) fn new(
        login_id: String,
        authorization_url: String,
        completion: meka_base::oauth::Completion,
        expires_at: String,
    ) -> Self {
        Self {
            login_id,
            authorization_url,
            completes_with: match completion.paste {
                Some(meka_base::oauth::Paste::AuthorizationCode) => "code",
                _ => "callback_url",
            },
            listening: completion.listener_seconds.is_some(),
            expires_at,
        }
    }
}

/// Where a browser login stands, as `GET /v1/accounts/{name}/login/{login_id}` answers.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct LoginStatus {
    /// `pending`, `completed` or `failed`.
    pub(crate) status: &'static str,
    /// Why a `failed` login failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) error: Option<String>,
}

/// What a login on an account, when `account`, or an MCP server is called in a sentence.
fn login_noun(account: bool) -> &'static str {
    if account { "account" } else { "MCP server" }
}

/// The 404 for `login_id`, which names no login pending on `subject`.
pub(crate) fn no_login_pending(account: bool, subject: &str, login_id: &str) -> ProblemDetail {
    let noun = login_noun(account);
    ProblemDetail::new(
        ErrorKind::NotFound,
        StatusCode::NOT_FOUND,
        format!("no login '{login_id}' is pending for {noun} '{subject}'"),
    )
}

/// The 502 for a login on `subject` that produced no URL within [`LOGIN_URL_WAIT`].
pub(crate) fn no_address_in_time(account: bool, subject: &str) -> ProblemDetail {
    let noun = login_noun(account);
    upstream(format!(
        "the login for {noun} '{subject}' produced no authorization URL within {}s; the reason \
         is in the Meka log",
        LOGIN_URL_WAIT.as_secs()
    ))
}

/// The 502 for a login on `subject` whose lifetime passed while a completion waited on it.
pub(crate) fn not_completed_in_time(account: bool, subject: &str) -> ProblemDetail {
    let noun = login_noun(account);
    upstream(format!(
        "the login for {noun} '{subject}' did not complete in time"
    ))
}

/// The 502 for a login one of whose requests got no answer Meka can use: the code's exchange, or a
/// request the login makes after it.
pub(crate) fn login_unanswered() -> ProblemDetail {
    upstream("a request of the login got no answer Meka can use; the reason is in the Meka log")
}

/// Refused for a blank paste, which the flow would wait past as a terminal does, so it is refused
/// here rather than held until the login lapses.
pub(crate) fn refuse_a_blank_code(pasted: &str) -> Result<(), ProblemDetail> {
    if pasted.trim().is_empty() {
        return Err(refused("code cannot be empty"));
    }
    Ok(())
}

/// The body of `POST /v1/accounts/{name}/login/{login_id}`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CompleteLoginRequest {
    /// What the browser gave: the code the vendor's page shows, as shown, or the callback URL a
    /// `chatgpt-subscription` login sent the browser to.
    pub(crate) code: String,
}

/// What `GET /v1/profiles` answers.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct ProfilesResponse {
    pub(crate) profiles: Vec<ProfileView>,
}

/// What `GET /v1/profiles` answers of `catalog`.
pub(crate) fn profiles_response(catalog: &meka_base::config::ProfileCatalog) -> ProfilesResponse {
    let default_profile = catalog.default_profile.as_deref().ok();
    let profiles = catalog
        .profiles
        .iter()
        .map(|(name, profile)| {
            ProfileView::from_config(
                name,
                profile,
                &catalog.accounts,
                Some(name.as_str()) == default_profile,
            )
        })
        .collect();
    ProfilesResponse { profiles }
}

/// One profile's detail from the catalog, or the 404 for a name it lacks.
pub(crate) fn profile_detail(
    catalog: &meka_base::config::ProfileCatalog,
    name: &str,
) -> Result<ProfileDetailView, ProblemDetail> {
    let Some(profile) = catalog.profiles.get(name) else {
        return Err(not_found("profile", name, catalog.profiles.keys()));
    };
    let is_default = catalog.default_profile.as_deref().ok() == Some(name);
    Ok(ProfileDetailView::from_config(
        name,
        profile,
        &catalog.accounts,
        is_default,
    ))
}

/// The body of `POST /v1/profiles`: `[profiles.<name>]` as it will be written. A setting left
/// out is left out of the profile, so its documented default applies.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateProfileRequest {
    pub(crate) name: String,
    /// The account the profile bills, which must be configured.
    pub(crate) account: String,
    pub(crate) model: String,
    /// The profiles a turn moves to when this one cannot serve it, in order.
    #[serde(default)]
    pub(crate) fallbacks: Vec<String>,
    pub(crate) context_window: Option<u64>,
    pub(crate) max_output_tokens: Option<u64>,
    pub(crate) max_request_bytes: Option<u64>,
    #[serde(
        default,
        deserialize_with = "meka_base::text::deserialize_blank_as_none"
    )]
    pub(crate) effort: Option<String>,
    pub(crate) vision: Option<bool>,
    #[serde(default)]
    #[schema(value_type = Option<String>)]
    pub(crate) deferred_tools: Option<meka_base::config::DeferredTools>,
    #[serde(default)]
    #[schema(value_type = Option<String>)]
    pub(crate) thinking: Option<meka_base::config::ThinkingMode>,
    pub(crate) thinking_budget: Option<u64>,
    pub(crate) cache_control: Option<bool>,
    #[serde(default)]
    #[schema(value_type = Option<String>)]
    pub(crate) thinking_display: Option<meka_base::config::ThinkingDisplay>,
    pub(crate) encrypted_reasoning: Option<bool>,
    pub(crate) reasoning_summary: Option<bool>,
    #[serde(
        default,
        deserialize_with = "meka_base::text::deserialize_blank_as_none"
    )]
    pub(crate) cyber_access_program: Option<String>,
    /// Request fields sent as written, each a top-level field of the request body.
    #[schema(value_type = Option<Object>)]
    pub(crate) parameters: Option<serde_json::Map<String, serde_json::Value>>,
    /// Make the profile the one a session gets when it names none.
    #[serde(default)]
    pub(crate) default: bool,
}

impl CreateProfileRequest {
    /// The settings the body states beside the profile's account and model, as the door takes
    /// them: refused for `parameters` TOML cannot hold.
    pub(crate) fn tuning(&self) -> meka_base::error::Result<profile::ProfileTuning> {
        Ok(profile::ProfileTuning {
            fallbacks: self.fallbacks.clone(),
            context_window: self.context_window,
            max_output_tokens: self.max_output_tokens,
            max_request_bytes: self.max_request_bytes,
            effort: self.effort.clone(),
            vision: self.vision,
            deferred_tools: self.deferred_tools,
            thinking: self.thinking,
            thinking_budget: self.thinking_budget,
            cache_control: self.cache_control,
            thinking_display: self.thinking_display,
            encrypted_reasoning: self.encrypted_reasoning,
            reasoning_summary: self.reasoning_summary,
            cyber_access_program: self.cyber_access_program.clone(),
            parameters: match &self.parameters {
                Some(parameters) => profile::parameters_from_json(parameters)?,
                None => Vec::new(),
            },
        })
    }
}

/// The body of `PATCH /v1/profiles/{name}`: a new `name`, sent on its own; `default: true`; and
/// any of the settings `meka profile set` writes, each left out to keep, `null` to remove, or a
/// value to set.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PatchProfileRequest {
    /// The name the profile moves to, taking every session recorded on it along. Sent on its
    /// own: a rename moves rows in the store, and is not combined with a change to the file. A
    /// blank one is a rename the door refuses, as an account's is, never a rename left out.
    #[serde(default)]
    pub(crate) name: Option<String>,
    /// `true` makes the profile the one a session gets when it names none. `false` is refused:
    /// the default is unset by removing the profile or choosing another.
    #[serde(default)]
    pub(crate) default: Option<bool>,
    #[serde(default)]
    #[schema(value_type = Option<String>)]
    pub(crate) model: Patch<String>,
    #[serde(default)]
    #[schema(value_type = Option<Vec<String>>)]
    pub(crate) fallbacks: Patch<Vec<String>>,
    #[serde(default)]
    #[schema(value_type = Option<u64>)]
    pub(crate) context_window: Patch<u64>,
    #[serde(default)]
    #[schema(value_type = Option<u64>)]
    pub(crate) max_output_tokens: Patch<u64>,
    #[serde(default)]
    #[schema(value_type = Option<u64>)]
    pub(crate) max_request_bytes: Patch<u64>,
    #[serde(default)]
    #[schema(value_type = Option<String>)]
    pub(crate) effort: Patch<String>,
    #[serde(default)]
    #[schema(value_type = Option<bool>)]
    pub(crate) vision: Patch<bool>,
    #[serde(default)]
    #[schema(value_type = Option<String>)]
    pub(crate) deferred_tools: Patch<meka_base::config::DeferredTools>,
    #[serde(default)]
    #[schema(value_type = Option<String>)]
    pub(crate) thinking: Patch<meka_base::config::ThinkingMode>,
    #[serde(default)]
    #[schema(value_type = Option<u64>)]
    pub(crate) thinking_budget: Patch<u64>,
    #[serde(default)]
    #[schema(value_type = Option<bool>)]
    pub(crate) cache_control: Patch<bool>,
    #[serde(default)]
    #[schema(value_type = Option<String>)]
    pub(crate) thinking_display: Patch<meka_base::config::ThinkingDisplay>,
    #[serde(default)]
    #[schema(value_type = Option<bool>)]
    pub(crate) encrypted_reasoning: Patch<bool>,
    #[serde(default)]
    #[schema(value_type = Option<bool>)]
    pub(crate) reasoning_summary: Patch<bool>,
    #[serde(default)]
    #[schema(value_type = Option<String>)]
    pub(crate) cyber_access_program: Patch<String>,
    /// The request fields sent as written, replaced whole; `null` removes them all.
    #[serde(default)]
    #[schema(value_type = Option<Object>)]
    pub(crate) parameters: Patch<serde_json::Map<String, serde_json::Value>>,
}

impl PatchProfileRequest {
    /// The changes the body asks for, as the edit door takes them. The door reads each value and
    /// refuses one no profile may carry, in the words `meka profile set` would; a `parameters`
    /// value TOML cannot hold is refused here, on its way into the file's terms.
    pub(crate) fn into_changes(self) -> meka_base::error::Result<profile::ProfileChanges> {
        let parameters = match &self.parameters {
            Patch::Keep => profile::ParametersChange::Keep,
            Patch::Remove => profile::ParametersChange::Remove,
            Patch::Set(parameters) => {
                profile::ParametersChange::Replace(profile::parameters_from_json(parameters)?)
            }
        };
        Ok(profile::ProfileChanges {
            model: self.model,
            fallbacks: self.fallbacks,
            context_window: self.context_window,
            max_output_tokens: self.max_output_tokens,
            max_request_bytes: self.max_request_bytes,
            effort: self.effort,
            vision: self.vision,
            deferred_tools: self.deferred_tools,
            thinking: self.thinking,
            thinking_budget: self.thinking_budget,
            cache_control: self.cache_control,
            thinking_display: self.thinking_display,
            encrypted_reasoning: self.encrypted_reasoning,
            reasoning_summary: self.reasoning_summary,
            cyber_access_program: self.cyber_access_program,
            parameters,
        })
    }
}

/// The 422 for `default: false` on a profile, which unsets nothing.
pub(crate) fn default_false_refused() -> ProblemDetail {
    refused("`default: false` unsets nothing; remove the profile or make another the default")
}

/// The 422 for a rename sent beside other changes: a rename moves rows in the store, and is not
/// combined with a change to the file.
pub(crate) fn rename_alone_refused() -> ProblemDetail {
    refused(
        "`name` renames the profile and is sent on its own; change its settings in another request",
    )
}

/// The 422 for renaming or removing `name`, the profile `--profile` started this server on.
pub(crate) fn started_profile_kept(name: &str) -> ProblemDetail {
    refused(format!(
        "this server was started with `--profile {name}`, which selects it as the default; \
         restart the server without `--profile` first"
    ))
}

/// The 422 for making a profile the default on a server `--profile` started on `started`.
pub(crate) fn default_under_started_profile(started: &str) -> ProblemDetail {
    refused(format!(
        "this server was started with `--profile {started}`, which selects the default; restart \
         the server without `--profile` first"
    ))
}

/// A configured server's entry and where its connection stands: `GET /v1/mcp/{name}`, and what
/// every write answers with.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct McpServerStatus {
    #[serde(flatten)]
    pub(crate) detail: meka_runtime::view::McpServerDetail,
    /// `pending`, `connected`, `failed` or `disabled`.
    pub(crate) state: String,
    /// Why the last connect failed, on a `failed` server, with URLs redacted as the connector
    /// records them: a client that manages servers without a shell has no log to read it from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) error: Option<String>,
}

impl McpServerStatus {
    /// Server `name`'s `detail` with where its connection stands: `connection`, or disabled for a
    /// name the client has no entry for.
    pub(crate) fn new(
        detail: meka_runtime::view::McpServerDetail,
        name: &str,
        connection: Option<&meka_runtime::doors::ServerState>,
    ) -> Self {
        let error = match connection {
            Some(meka_runtime::doors::ServerState::Failed {
                needs: Some(need), ..
            }) => Some(crate::errors::api_wording(&need.refusal(name))),
            Some(meka_runtime::doors::ServerState::Failed { error, .. }) => Some(error.clone()),
            _ => None,
        };
        let state = match connection {
            Some(state) => state.label(),
            None => meka_runtime::doors::ServerState::Disabled.label(),
        };
        Self {
            detail,
            state: state.to_string(),
            error,
        }
    }
}

/// The body of `POST /v1/mcp`: a `[[mcp.servers]]` entry as `config.toml` holds it, with the
/// secrets the entry presents beside its keys, which go to the store and never to the file.
///
/// Parsed by [`Self::parse`] and described by hand rather than derived: serde does not combine
/// `flatten` with the entry's `deny_unknown_fields`, and the entry has to keep refusing a key it
/// does not model.
#[derive(Debug)]
pub(crate) struct McpServerRequest {
    pub(crate) server: meka_base::config::McpServerConfig,
    /// A bearer sent verbatim on every request, for an http server with no `auth` block.
    pub(crate) auth_token: Option<String>,
    /// The client secret a confidential OAuth client presents, for an `auth` block of type
    /// `oauth` or `client_credentials`.
    pub(crate) client_secret: Option<String>,
}

impl utoipa::PartialSchema for McpServerRequest {
    fn schema() -> utoipa::openapi::RefOr<utoipa::openapi::schema::Schema> {
        use utoipa::openapi::schema::{AllOfBuilder, ObjectBuilder, Type};
        AllOfBuilder::new()
            .item(utoipa::openapi::Ref::from_schema_name("McpServerConfig"))
            .item(
                ObjectBuilder::new()
                    .property(
                        "auth_token",
                        ObjectBuilder::new()
                            .schema_type(Type::String)
                            .description(Some(
                                "A bearer sent verbatim on every request, for an http server \
                                 with no `auth` block",
                            )),
                    )
                    .property(
                        "client_secret",
                        ObjectBuilder::new()
                            .schema_type(Type::String)
                            .description(Some(
                                "The client secret a confidential OAuth client presents, for an \
                                 `auth` block of type `oauth` or `client_credentials`",
                            )),
                    ),
            )
            .into()
    }
}

impl utoipa::ToSchema for McpServerRequest {}

impl McpServerRequest {
    /// The two secrets taken off the object, the rest read as the entry, which refuses a key it
    /// does not model. A blank secret is none.
    pub(crate) fn parse(raw_body: &[u8]) -> serde_json::Result<Self> {
        let mut object: serde_json::Map<String, serde_json::Value> =
            serde_json::from_slice(raw_body)?;
        let mut secret = |key: &str| -> serde_json::Result<Option<String>> {
            match object.remove(key) {
                None | Some(serde_json::Value::Null) => Ok(None),
                Some(value) => {
                    let text: String = serde_json::from_value(value)?;
                    Ok(Some(text).filter(|text| !text.trim().is_empty()))
                }
            }
        };
        let auth_token = secret("auth_token")?;
        let client_secret = secret("client_secret")?;
        let server = serde_json::from_value(serde_json::Value::Object(object))?;
        Ok(Self {
            server,
            auth_token,
            client_secret,
        })
    }
}

/// The body of `PATCH /v1/mcp/{name}`: any of the entry's keys, each left out to keep, `null` to
/// remove, or a value to set, `env`, `headers` and `tool_permissions` merging key by key, and the
/// two secrets, each `null` to clear the kind. A string key reads `""` as `null`. `name` and
/// `transport` are not changed: another transport is another server.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PatchMcpServerRequest {
    #[serde(default)]
    #[schema(value_type = Option<String>)]
    pub(crate) command: Patch<String>,
    #[serde(default)]
    #[schema(value_type = Option<Vec<String>>)]
    pub(crate) args: Patch<Vec<String>>,
    /// Merged into the entry's: a key set to a string is set, one set to `null` removed.
    #[serde(default)]
    #[schema(value_type = Option<std::collections::HashMap<String, Option<String>>>)]
    pub(crate) env: Patch<std::collections::HashMap<String, Option<String>>>,
    #[serde(default)]
    #[schema(value_type = Option<String>)]
    pub(crate) url: Patch<String>,
    /// Merged into the entry's, as `env` is.
    #[serde(default)]
    #[schema(value_type = Option<std::collections::HashMap<String, Option<String>>>)]
    pub(crate) headers: Patch<std::collections::HashMap<String, Option<String>>>,
    #[serde(default)]
    #[schema(value_type = Option<String>)]
    pub(crate) headers_helper: Patch<String>,
    #[serde(default)]
    #[schema(value_type = Option<meka_base::config::McpAuthConfig>)]
    pub(crate) auth: Patch<meka_base::config::McpAuthConfig>,
    #[serde(default)]
    #[schema(value_type = Option<String>)]
    pub(crate) permission: Patch<meka_base::permission::Permission>,
    #[serde(default)]
    #[schema(value_type = Option<Vec<String>>)]
    pub(crate) allowed_tools: Patch<Vec<String>>,
    #[serde(default)]
    #[schema(value_type = Option<Vec<String>>)]
    pub(crate) disabled_tools: Patch<Vec<String>>,
    #[serde(default)]
    #[schema(value_type = Option<Vec<String>>)]
    pub(crate) eager_load_tools: Patch<Vec<String>>,
    #[serde(default)]
    #[schema(value_type = Option<String>)]
    pub(crate) deferral: Patch<meka_base::config::Deferral>,
    /// Merged into the entry's, as `env` is.
    #[serde(default)]
    #[schema(value_type = Option<std::collections::HashMap<String, Option<String>>>)]
    pub(crate) tool_permissions:
        Patch<std::collections::HashMap<String, Option<meka_base::permission::Permission>>>,
    #[serde(default)]
    #[schema(value_type = Option<bool>)]
    pub(crate) trust_read_only_hint: Patch<bool>,
    #[serde(default)]
    #[schema(value_type = Option<bool>)]
    pub(crate) disabled: Patch<bool>,
    #[serde(default)]
    #[schema(value_type = Option<bool>)]
    pub(crate) required: Patch<bool>,
    #[serde(default)]
    #[schema(value_type = Option<String>)]
    pub(crate) auth_token: Patch<String>,
    #[serde(default)]
    #[schema(value_type = Option<String>)]
    pub(crate) client_secret: Patch<String>,
}

impl PatchMcpServerRequest {
    /// The changes the body asks for, as the edit door takes them.
    pub(crate) fn into_changes(self) -> meka_runtime::installation::mcp::ServerChanges {
        meka_runtime::installation::mcp::ServerChanges {
            command: self.command,
            args: self.args,
            env: self.env,
            url: self.url,
            headers: self.headers,
            headers_helper: self.headers_helper,
            auth: self.auth,
            permission: self.permission,
            allowed_tools: self.allowed_tools,
            disabled_tools: self.disabled_tools,
            eager_load_tools: self.eager_load_tools,
            deferral: self.deferral,
            tool_permissions: self.tool_permissions,
            trust_read_only_hint: self.trust_read_only_hint,
            disabled: self.disabled,
            required: self.required,
            auth_token: self.auth_token,
            client_secret: self.client_secret,
        }
    }
}

/// The body of `POST /v1/mcp/{name}/login`: a secret to store, or none to begin the OAuth login
/// in the browser.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct McpLoginRequest {
    /// A bearer sent verbatim on every request, for a server with no `auth` block.
    #[serde(
        default,
        deserialize_with = "meka_base::text::deserialize_blank_as_none"
    )]
    pub(crate) auth_token: Option<String>,
    /// The client secret a confidential OAuth client presents.
    #[serde(
        default,
        deserialize_with = "meka_base::text::deserialize_blank_as_none"
    )]
    pub(crate) client_secret: Option<String>,
}

impl McpLoginRequest {
    /// The body as posted: none is a login to begin in the browser.
    pub(crate) fn parse(raw_body: &[u8]) -> Result<Self, ProblemDetail> {
        if raw_body.is_empty() {
            return Ok(Self {
                auth_token: None,
                client_secret: None,
            });
        }
        serde_json::from_slice(raw_body)
            .map_err(|error| ProblemDetail::invalid_body("MCP login", error))
    }

    /// The secret to store and its kind, none for a login in the browser: refused for both at
    /// once.
    pub(crate) fn secret(
        self,
    ) -> Result<Option<(meka_runtime::installation::mcp::McpCredentialKind, String)>, ProblemDetail>
    {
        match (self.auth_token, self.client_secret) {
            (Some(_), Some(_)) => Err(refused(
                "`auth_token` and `client_secret` are two credentials; store one per request",
            )),
            (Some(token), None) => Ok(Some((
                meka_runtime::installation::mcp::McpCredentialKind::Bearer,
                token,
            ))),
            (None, Some(secret)) => Ok(Some((
                meka_runtime::installation::mcp::McpCredentialKind::ClientSecret,
                secret,
            ))),
            (None, None) => Ok(None),
        }
    }
}

/// What an MCP login's failure is on the wire, under `[serve] relay_provider_errors` as `relay`
/// says it, logged here.
pub(crate) fn mcp_login_failure(
    relay: bool,
    server: &str,
    error: meka_base::error::MekaError,
) -> ProblemDetail {
    tracing::warn!("the login for MCP server '{server}' failed: {error}");
    mcp_login_refusal(relay, error)
}

/// [`mcp_login_failure`] for a failure already logged.
fn mcp_login_refusal(relay: bool, error: meka_base::error::MekaError) -> ProblemDetail {
    match &error {
        meka_base::error::MekaError::McpCredentialInTheWay { .. } => {
            door_refusal(relay, "the MCP login failed", error)
        }
        _ if error.kind() == ErrorKind::InvalidBody => {
            refused(meka_base::text::redact_urls(&error.sentence()))
        }
        meka_base::error::MekaError::McpAuth { message, .. } => upstream(format!(
            "the login did not complete: {}",
            meka_base::text::redact_urls(message)
        )),
        meka_base::error::MekaError::Database(_) | meka_base::error::MekaError::Io(_) => {
            ProblemDetail::internal_sanitized("the MCP login failed", error)
        }
        _ => upstream("the login did not complete; the reason is in the Meka log"),
    }
}

#[cfg(test)]
mod tests;
