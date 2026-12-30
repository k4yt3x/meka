//! The `[[mcp.servers]]` entries and the credentials stored for them: the doors `meka mcp` and
//! `/v1/mcp` write through, and the logins and logouts both run.

use std::sync::Arc;

use meka_base::{
    config::{McpAuthConfig, McpServerConfig, McpTransport},
    error::{MekaError, Result},
    paths::Directories,
};
use meka_mcp::{McpClientContext, McpClientManager};
/// What a secret stored for an MCP server is: a bearer token, a client secret, or the tokens a
/// login acquired, as a request's body or the terminal hands one to a server's doors.
pub use meka_store::McpCredentialKind;
use meka_store::TokenStore;

use super::Patch;
use crate::view::{McpServerDetail, McpServerView};

/// `config.toml` holds something this command cannot work with.
fn config_err(message: impl Into<String>) -> MekaError {
    MekaError::Config(message.into())
}

/// The command was asked for something it cannot do as asked.
pub fn usage_err(message: impl Into<String>) -> MekaError {
    MekaError::Usage(message.into())
}

/// The configured server `name` denotes, or the refusal naming the ones that exist.
pub fn require_server<'a>(
    servers: &'a [McpServerConfig],
    name: &str,
) -> Result<&'a McpServerConfig> {
    servers
        .iter()
        .find(|server| server.name == name)
        .ok_or_else(|| {
            usage_err(meka_base::text::unknown_name(
                "MCP server",
                name,
                servers.iter().map(|server| server.name.as_str()),
            ))
        })
}

/// The endpoint `config`'s credentials are bound to and presented at: its `url` with every
/// `${VAR}` expanded as a connect expands it, in `meka_mcp::auth::canonical_endpoint`'s form;
/// empty for a stdio server, which holds none. Refused when this process's environment
/// leaves a reference in the `url` unresolved: a binding made from the literal would hold the
/// credential for a URL no connect reaches, for good.
pub(crate) fn endpoint_of(config: &McpServerConfig) -> Result<String> {
    meka_mcp::auth::resolved_endpoint(config).map_err(|what| {
        config_err(format!(
            "the `url` of MCP server '{name}' does not resolve here: {what}",
            name = config.name
        ))
    })
}

/// One server's configuration in full, as `meka mcp get` prints it and `GET /v1/mcp/{name}`
/// answers with: the entry, the kinds of credential stored under it, and where the stored grant
/// was minted against.
pub async fn server_detail(
    config: &McpServerConfig,
    overlay: &meka_base::config::McpOverlay,
    token_store: &TokenStore,
) -> Result<McpServerDetail> {
    let name = config.name.as_str();
    // Where this process cannot resolve the `url`, whether a credential is held for it cannot be
    // asked here; each kind held is listed as held, and the connect that can resolve it decides.
    let url = endpoint_of(config).ok();
    let mut credentials = Vec::new();
    let mut credentials_for_another_endpoint = Vec::new();
    for kind in [
        meka_store::McpCredentialKind::Bearer,
        meka_store::McpCredentialKind::ClientSecret,
        meka_store::McpCredentialKind::OAuth,
    ] {
        let Some(stored) = token_store.load_mcp_credentials(name, kind).await? else {
            continue;
        };
        if url
            .as_deref()
            .is_none_or(|url| meka_mcp::auth::presentable(kind, &stored.endpoint, url))
        {
            credentials.push(kind.label());
        } else {
            credentials_for_another_endpoint.push(crate::view::CredentialElsewhereView {
                kind: kind.label(),
                stored_for: meka_mcp::auth::endpoint_origin(&stored.endpoint),
            });
        }
    }
    let sorted_keys = |map: Option<&std::collections::HashMap<String, String>>| -> Vec<String> {
        let mut keys: Vec<String> = map
            .map(|map| map.keys().cloned().collect())
            .unwrap_or_default();
        keys.sort();
        keys
    };
    // What the server runs under, for the listing's fields; the rest is the entry as written.
    let served = overlay.settled(config);
    let inherited = [
        ("required", config.required.is_none()),
        ("deferral", config.deferral.is_none()),
    ]
    .into_iter()
    .filter_map(|(key, unsaid)| unsaid.then_some(key))
    .collect();
    Ok(McpServerDetail {
        server: McpServerView::from(&served),
        deferral: served.deferral.unwrap_or_default().name(),
        inherited,
        env_keys: sorted_keys(config.env.as_ref()),
        header_keys: sorted_keys(config.headers.as_ref()),
        credentials,
        credentials_for_another_endpoint,
        headers_helper: config.headers_helper.clone(),
        auth: config.auth.clone(),
        allowed_tools: config.allowed_tools.clone(),
        disabled_tools: config.disabled_tools.clone(),
        eager_load_tools: config.eager_load_tools.clone(),
        trust_read_only_hint: config.trust_read_only_hint,
        tool_permissions: config
            .tool_permissions
            .as_ref()
            .filter(|permissions| !permissions.is_empty())
            .map(|permissions| {
                permissions
                    .iter()
                    .map(|(tool, level)| (tool.clone(), *level))
                    .collect()
            }),
    })
}

/// The document as it will be written, refused ahead of the write when the edit would leave it
/// unreadable. A file that already fails the typed read is written as edited: these doors reach
/// only the entry they name, which they read as typed, and they are how such a file is repaired,
/// as `account remove` and `profile remove` are, so a key Meka does not know elsewhere in it is
/// not theirs to refuse.
fn reparsed_edit(before: &str, document: &toml_edit::DocumentMut) -> Result<String> {
    let after = document.to_string();
    if toml::from_str::<meka_base::config::ConfigFile>(before).is_err() {
        return Ok(after);
    }
    super::account::reparse_after_edit(before, &after)
        .map_err(|error| MekaError::Config(error.to_string()))?;
    Ok(after)
}

/// How long a probe gives one server to connect: `meka mcp tools` and `meka mcp reconnect`.
pub const PROBE_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Connect `config` on its own, wait for the connector to settle, and say whether it ended
/// connected; the manager comes back for what the caller reads off it. The one probe `mcp tools`,
/// `mcp reconnect` and a login share, so the three cannot count differently; `connect_timeout`
/// bounds the connect, the browser wait of a login included.
pub async fn connect_alone(
    config: &McpServerConfig,
    overlay: &meka_base::config::McpOverlay,
    mcp_default: Option<meka_base::permission::Permission>,
    token_store: &TokenStore,
    context: Arc<McpClientContext>,
    connect_timeout: std::time::Duration,
    directories: &Directories,
) -> Result<(Arc<McpClientManager>, bool)> {
    // None of the three probes calls a tool, so the per-call cap never applies and the default
    // stands in rather than threading a `ResolvedConfig` these commands do not otherwise need;
    // the overlay is threaded, since what a probe lists is what the entry runs under.
    let manager = McpClientManager::prepare_with_overlay(
        std::slice::from_ref(config),
        overlay.clone(),
        mcp_default,
        Some(token_store.clone()),
        context,
        meka_base::config::DEFAULT_MCP_TOOL_TIMEOUT,
        directories,
    )
    .await?;
    manager.start_connector(meka_mcp::McpRuntimeConfig {
        connect_timeout,
        stdio_concurrency: 1,
        http_concurrency: 1,
    });
    manager.await_settled().await;
    let connected = if let Some(entry) = manager.server_entry(&config.name) {
        matches!(
            &*entry.state.read().await,
            meka_mcp::ServerState::Connected { .. }
        )
    } else {
        false
    };
    Ok((manager, connected))
}

/// Why a probe [`connect_alone`] made ended short of `Connected`, for a command to answer with: a
/// server short of a credential it could present is the refusal that names the remedy, and any
/// other failure is in the log the connector wrote.
pub async fn probe_failure(manager: &McpClientManager, name: &str) -> MekaError {
    if let Some(entry) = manager.server_entry(name)
        && let meka_mcp::ServerState::Failed {
            needs: Some(need), ..
        } = entry.state().await
    {
        return need.refusal(name);
    }
    MekaError::McpConnection {
        server_name: name.to_string(),
        message: "failed to connect; see logs above".to_string(),
    }
}

/// Clear every credential stored for a server: `meka mcp logout`, the screen's `/mcp logout` and
/// `POST /v1/mcp/{name}/logout`. A name neither configured nor holding a credential is refused.
/// Answers the revocation of the OAuth grant it cleared, for the caller to send once the clear
/// has committed.
pub async fn logout_server(
    servers: &[McpServerConfig],
    token_store: &TokenStore,
    name: &str,
) -> Result<meka_mcp::auth::Revocation> {
    // A credential no entry claims is this door's to clear too, so the name is unknown only when
    // neither side has it.
    if require_server(servers, name).is_err() && !token_store.has_mcp_credentials(name).await? {
        return Err(usage_err(meka_base::text::unknown_name(
            "MCP server",
            name,
            servers.iter().map(|server| server.name.as_str()),
        )));
    }
    // Read ahead of the clear it outlives: whatever grant is stored under the name, presented
    // to the server or not, is one nothing will use again.
    let revocation = meka_mcp::auth::stored_revocation(token_store, name).await?;

    // Named, because the kinds are not equally replaceable: an OAuth bundle is reobtained by
    // logging in again, while a bearer or a client secret was typed by the user and Meka is now its
    // only holder. `logout` still clears them all, but says which of the user's own secrets went.
    let cleared: Vec<&str> = {
        let mut found = Vec::new();
        for kind in [
            meka_store::McpCredentialKind::Bearer,
            meka_store::McpCredentialKind::ClientSecret,
            meka_store::McpCredentialKind::OAuth,
        ] {
            if token_store
                .load_mcp_credentials(name, kind)
                .await?
                .is_some()
            {
                found.push(kind.label());
            }
        }
        found
    };
    token_store.clear_mcp_credentials(name).await?;
    if cleared.is_empty() {
        tracing::info!("'{name}' had no stored credentials");
    } else {
        tracing::info!(
            "cleared {cleared} for '{name}'",
            cleared = cleared.join(", ")
        );
    }
    Ok(revocation)
}

/// Store a secret the user already holds: `meka mcp login --auth-token-stdin` or
/// `--client-secret-stdin`, and `POST /v1/mcp/{name}/login` with one.
///
/// Separate from [`login_server`] because the two do opposite things: that one goes and obtains a
/// credential, this one is handed one. A confidential OAuth client needs both, in this order:
/// deposit the client secret, then run the flow that presents it.
pub async fn store_server_secret(
    servers: &[McpServerConfig],
    token_store: &TokenStore,
    name: &str,
    kind: meka_store::McpCredentialKind,
    secret: &str,
) -> Result<()> {
    let endpoint = require_secret_endpoint(servers, name, kind)?;
    token_store
        .save_mcp_credentials(name, kind, secret, &endpoint)
        .await?;
    tracing::info!("stored {kind} for '{name}'", kind = kind.label());
    Ok(())
}

/// The endpoint a secret of `kind` for the server `name` is bound to, or the refusal
/// [`store_server_secret`] makes of one: a name no server has, a secret the server's
/// configuration cannot present, a `url` that does not resolve here. A door that reads the
/// secret, from a person or a pipe, asks this ahead of the read.
pub fn require_secret_endpoint(
    servers: &[McpServerConfig],
    name: &str,
    kind: meka_store::McpCredentialKind,
) -> Result<String> {
    let server = require_server(servers, name)?;
    refuse_a_misplaced_secret(server, kind)?;
    endpoint_of(server)
}

/// Refuse a secret of `kind` on a server whose configuration cannot present it: the states
/// `resolve_add_args` refuses at add time, asked again by every other door onto the same state,
/// because a rule enforced at one door of several is not enforced.
fn refuse_a_misplaced_secret(
    server: &McpServerConfig,
    kind: meka_store::McpCredentialKind,
) -> Result<()> {
    use meka_store::McpCredentialKind;

    let name = server.name.as_str();
    // Checked against config rather than accepted for any name, so a typo leaves a stranded
    // credential under a server that will never exist rather than silently doing nothing useful.
    if server.transport != McpTransport::Http {
        return Err(usage_err(format!(
            "server '{name}' is stdio and has no HTTP credential; its secrets go in `env`"
        )));
    }
    match (kind, &server.auth) {
        (McpCredentialKind::Bearer, Some(_)) => Err(usage_err(format!(
            "server '{name}' authenticates through its `[auth]` block, beside which a bearer is \
             never sent; drop the block first"
        ))),
        (McpCredentialKind::ClientSecret, None) => Err(usage_err(format!(
            "server '{name}' has no `[auth]` block to present a client secret; add one with \
             `type = \"oauth\"` or `\"client_credentials\"` first"
        ))),
        (McpCredentialKind::ClientSecret, Some(McpAuthConfig::ClientCredentialsJwt { .. })) => {
            Err(usage_err(format!(
                "server '{name}' authenticates with a signed JWT, not a client secret; the key it \
                 signs with is `signing_key_path`"
            )))
        }
        _ => Ok(()),
    }
}

/// Connect `config` once with a person at hand for the browser step, against `token_store`, and
/// say why its handshake did not land, or `None` for one that did. The reason is the
/// bare cause the connector recorded on the flow's own entry, URLs redacted: the connect's error
/// is answered as a state there, and a login that fails on it would otherwise say only that it did
/// not complete.
async fn login_flow(
    config: &McpServerConfig,
    overlay: &meka_base::config::McpOverlay,
    token_store: &TokenStore,
    prompt: Arc<dyn meka_base::oauth::LoginPrompt>,
    directories: &Directories,
) -> Result<Option<String>> {
    let context = McpClientContext::new();
    // The one place a person is there to finish a browser login, so the one place the client is
    // given a way to ask them.
    context.set_login_prompt(prompt);
    // No `[mcp].default_permission`, for the reason `run_reconnect` gives. The connect holds the
    // browser wait, so its bound is the callback's plus a probe's, or the wait the person is told
    // of would be cut short.
    let (manager, connected) = connect_alone(
        config,
        overlay,
        None,
        token_store,
        context,
        meka_mcp::auth::OAUTH_CALLBACK_TIMEOUT + PROBE_CONNECT_TIMEOUT,
        directories,
    )
    .await?;
    let entry = manager.server_entry(&config.name);
    // A login is the handshake landing with what the flow minted. A tool listing that fails after
    // it leaves the server `Failed`, which is the server's to say at its next connect: failing the
    // login on it would throw away a credential the server has just accepted.
    let landed = connected || entry.as_ref().is_some_and(|entry| entry.has_connected());
    let reason = if landed {
        None
    } else {
        let recorded = match entry {
            Some(entry) => match entry.state().await {
                meka_mcp::ServerState::Failed { error, .. } => Some(error),
                _ => None,
            },
            None => None,
        };
        Some(recorded.unwrap_or_else(|| "the OAuth flow did not complete".to_string()))
    };
    manager.shutdown_arc().await;
    Ok(reason)
}

/// What a server's OAuth login obtained, not yet stored: the entry it ran against, as the
/// servers it was handed stated it, and what the flow minted.
pub(crate) struct McpGrant {
    entry: McpServerConfig,
    /// The bundle the flow minted, bound to the endpoint it was issued for; `None` for a server
    /// that connected without one.
    bundle: Option<meka_store::McpCredential>,
    /// The entry had no `auth` block, so the login assumed `type = "oauth"`, which the commit
    /// records so later runs do not assume.
    assumed_auth: bool,
    /// What the commit does about a bearer stored for the server.
    over_a_bearer: OverABearer,
}

#[cfg(test)]
impl McpGrant {
    /// What a flow run against `entry` would answer, minting `bundle`.
    pub(crate) fn for_test(
        entry: McpServerConfig,
        bundle: Option<meka_store::McpCredential>,
    ) -> Self {
        Self {
            entry,
            bundle,
            assumed_auth: false,
            over_a_bearer: OverABearer::Refuse,
        }
    }
}

/// Run a server's OAuth flow, with `prompt` as the person's side of it, and answer what it minted
/// without storing it: `meka mcp login`, the screen's `/mcp login` and `POST /v1/mcp/{name}/login`
/// with no body, each of which stores it through [`commit_login`].
///
/// An explicit `[auth]` block is honored as written. An HTTP server without one is assumed to take
/// `type = "oauth"`. A stdio server has nothing to log in to, and a disabled one is connected by
/// nothing. The flow runs against a store in memory, holding the server's client secret alone, so
/// a stale bundle cannot be picked up mid-authorization, and what is stored for the server, a
/// bearer the login is to replace included, is never touched under its running connection: a
/// login that does not complete leaves it as it was.
pub(crate) async fn obtain_login(
    servers: &[McpServerConfig],
    overlay: &meka_base::config::McpOverlay,
    token_store: &TokenStore,
    name: &str,
    prompt: Arc<dyn meka_base::oauth::LoginPrompt>,
    directories: &Directories,
    over_a_bearer: OverABearer,
) -> Result<McpGrant> {
    let entry = require_server(servers, name)?.clone();
    refuse_a_login_over_a_bearer(token_store, name, over_a_bearer).await?;
    refuse_a_disabled_server(&entry)?;
    let (config, assumed_auth) = if entry.auth.is_some() {
        (entry.clone(), false)
    } else {
        match entry.transport {
            McpTransport::Http => {
                let mut assumed = entry.clone();
                assumed.auth = Some(McpAuthConfig::OAuth {
                    client_id: None,
                    scopes: None,
                    redirect_port: None,
                });
                tracing::info!("no [auth] block for '{name}'; assuming OAuth authorization_code");
                (assumed, true)
            }
            McpTransport::Stdio => {
                return Err(usage_err(format!(
                    "server '{name}' is stdio; there is nothing to log in to"
                )));
            }
        }
    };

    // A confidential client's stored `client_secret` is an *input* to the flow, so it is the one
    // credential the staging store is given.
    let staging = meka_store::Store::in_memory(meka_base::clock::Clock::system())
        .await?
        .token_store();
    if let Some(secret) = token_store
        .load_mcp_credentials(name, meka_store::McpCredentialKind::ClientSecret)
        .await?
    {
        // Bound as it is stored, so the flow presents it where the connect would and nowhere else.
        staging
            .save_mcp_credentials(
                name,
                meka_store::McpCredentialKind::ClientSecret,
                &secret.secret,
                &secret.endpoint,
            )
            .await?;
    }
    if let Some(reason) = login_flow(&config, overlay, &staging, prompt, directories).await? {
        // The flow's own word on why the login did not complete.
        return Err(MekaError::McpAuth {
            server_name: name.to_string(),
            message: reason,
        });
    }
    let bundle = staging
        .load_mcp_credentials(name, meka_store::McpCredentialKind::OAuth)
        .await?;
    Ok(McpGrant {
        entry,
        bundle,
        assumed_auth,
        over_a_bearer,
    })
}

/// Refuse a login to a disabled server, which nothing connects.
fn refuse_a_disabled_server(server: &McpServerConfig) -> Result<()> {
    if server.disabled.unwrap_or(false) {
        return Err(usage_err(format!(
            "server '{name}' is disabled; enable it first",
            name = server.name
        )));
    }
    Ok(())
}

/// The logins open to a server at a door with a person, by its entry and what the store holds.
#[derive(Debug, PartialEq, Eq)]
pub enum OpenLogins {
    /// The flow its entry states and no other: an `[auth]` block that proves a client, with
    /// nobody to ask, a stdio server, whose login that flow's door refuses, and an `oauth` entry
    /// of a shape no door writes, which a bearer token could not edit.
    Flow,
    /// A bearer token and no other: a disabled server with no `[auth]` block, which no flow
    /// connects and a bearer is stored for all the same.
    Bearer,
    /// OAuth or a bearer token, the person's to choose, each replacing what the server has of
    /// the other: a bearer token through [`replace_login_with_bearer`], an OAuth login as
    /// `over_a_bearer` says. That is to replace the bearer where one is stored when the question
    /// is asked, and to be refused over one stored since where none is.
    Either { over_a_bearer: OverABearer },
}

/// The logins open to the server `name`, for a door that asks a person which. The question is
/// put only where either answer can be given, so what either would refuse is refused here,
/// ahead of it: a `url` no credential can be bound to, and a disabled server with an `[auth]`
/// block, whose flow nothing connects.
pub async fn open_logins(
    servers: &[McpServerConfig],
    token_store: &TokenStore,
    name: &str,
) -> Result<OpenLogins> {
    let server = require_server(servers, name)?;
    if server.transport != McpTransport::Http {
        return Ok(OpenLogins::Flow);
    }
    match &server.auth {
        Some(
            McpAuthConfig::ClientCredentials { .. } | McpAuthConfig::ClientCredentialsJwt { .. },
        ) => return Ok(OpenLogins::Flow),
        // A refusal read as an answer: the edit a bearer token makes of the entry refuses it.
        Some(McpAuthConfig::OAuth { .. }) if validate_server_shape(server).is_err() => {
            return Ok(OpenLogins::Flow);
        }
        Some(McpAuthConfig::OAuth { .. }) | None => {}
    }
    endpoint_of(server)?;
    if server.auth.is_none() && server.disabled.unwrap_or(false) {
        return Ok(OpenLogins::Bearer);
    }
    refuse_a_disabled_server(server)?;
    let bearer_stored = token_store
        .load_mcp_credentials(name, McpCredentialKind::Bearer)
        .await?
        .is_some();
    let over_a_bearer = if bearer_stored {
        OverABearer::Replace
    } else {
        OverABearer::Refuse
    };
    Ok(OpenLogins::Either { over_a_bearer })
}

/// Log a server in with a bearer token a person gave at a door that asks for one: `meka mcp
/// login` at a terminal, where they chose it or it was all that was open. The token is what the
/// server logs in with from here, in place of whatever it had. Over an `oauth` block that is one
/// edit, which drops the block, stores the bearer and clears the tokens the flow obtained with its
/// client secret, and which a failure leaves undone. With no block, the token takes the place of a
/// bearer already stored, and OAuth tokens a login left without its block are cleared. Answers the
/// revocation of the tokens it cleared, for the caller to send.
pub async fn replace_login_with_bearer(
    servers: &[McpServerConfig],
    token_store: &TokenStore,
    name: &str,
    token: &str,
    directories: &Directories,
) -> Result<meka_mcp::auth::Revocation> {
    let server = require_server(servers, name)?;
    if matches!(server.auth, Some(McpAuthConfig::OAuth { .. })) {
        let changes = ServerChanges {
            auth: Patch::Remove,
            auth_token: Patch::Set(token.to_string()),
            client_secret: Patch::Remove,
            ..ServerChanges::default()
        };
        let (_, revocation) = edit_server(name, &changes, token_store, directories).await?;
        return Ok(revocation);
    }
    store_server_secret(servers, token_store, name, McpCredentialKind::Bearer, token).await?;
    // The login stands from here: nothing presents tokens that have no block, so failing to
    // clear them fails nothing.
    let cleared: Result<meka_mcp::auth::Revocation> = async {
        let revocation = meka_mcp::auth::stored_revocation(token_store, name).await?;
        token_store
            .clear_mcp_credentials_of_kind(name, McpCredentialKind::OAuth)
            .await?;
        Ok(revocation)
    }
    .await;
    Ok(cleared.unwrap_or_else(|error| {
        tracing::warn!(
            "failed to clear the OAuth tokens left stored for '{name}': {error}; its bearer \
             stands, and `meka mcp login {name}` at a terminal clears them"
        );
        meka_mcp::auth::Revocation::none()
    }))
}

/// What a login does about a bearer stored for the server, which cannot stand beside the block
/// a login leaves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverABearer {
    /// Refuse the login: nobody at this door chose the flow over the bearer.
    Refuse,
    /// Replace the bearer with what the flow mints, once it has: a person chose the flow.
    Replace,
}

/// Refuse a login nobody chose over the bearer stored for the server. Asked ahead of the flow and
/// again at the commit, because a stored bearer makes *any* such login incoherent, not only the
/// one that would invent an `[auth]` block: a connect presents one or the other, and beside a
/// block it is the bearer the person stored that is never sent again.
async fn refuse_a_login_over_a_bearer(
    token_store: &TokenStore,
    name: &str,
    over_a_bearer: OverABearer,
) -> Result<()> {
    if over_a_bearer == OverABearer::Replace {
        return Ok(());
    }
    if token_store
        .load_mcp_credentials(name, meka_store::McpCredentialKind::Bearer)
        .await?
        .is_some()
    {
        return Err(MekaError::McpCredentialInTheWay {
            server_name: name.to_string(),
            obstacle: meka_base::error::McpCredentialObstacle::StoredBearer,
        });
    }
    Ok(())
}

/// Store what a login minted in place of the bundle stored for the server, and record the `auth`
/// block it assumed. Refused when `config_file` no longer states the entry the login ran
/// against, removed or changed while the person was in the browser, since the bundle is for an
/// endpoint or an `auth` the entry no longer states, and when a bearer has been stored for the
/// server meanwhile, unless the login is to replace one, which is then cleared.
pub(crate) async fn commit_login(
    config_file: &meka_base::config::ConfigFile,
    grant: McpGrant,
    token_store: &TokenStore,
    directories: &Directories,
) -> Result<()> {
    let current = config_file
        .mcp_servers()
        .into_iter()
        .find(|server| server.name == grant.entry.name);
    commit_login_against(current.as_ref(), grant, token_store, directories).await
}

/// [`commit_login`] against `current`, the entry as the file now states it, `None` when it states
/// none.
async fn commit_login_against(
    current: Option<&McpServerConfig>,
    grant: McpGrant,
    token_store: &TokenStore,
    directories: &Directories,
) -> Result<()> {
    let name = grant.entry.name.as_str();
    if !current.is_some_and(|current| same_connection(current, &grant.entry)) {
        return Err(usage_err(format!(
            "server '{name}' changed while its login ran; log in again"
        )));
    }
    refuse_a_login_over_a_bearer(token_store, name, grant.over_a_bearer).await?;
    let tokens_before = token_store
        .load_mcp_credentials(name, meka_store::McpCredentialKind::OAuth)
        .await?;
    match &grant.bundle {
        Some(bundle) => {
            token_store
                .save_mcp_credentials(
                    name,
                    meka_store::McpCredentialKind::OAuth,
                    &bundle.secret,
                    &bundle.endpoint,
                )
                .await?;
        }
        None => {
            token_store
                .clear_mcp_credentials_of_kind(name, meka_store::McpCredentialKind::OAuth)
                .await?;
        }
    }
    let block_written = if grant.assumed_auth {
        persist_auth_block_for(name, directories)
    } else {
        Ok(())
    };
    match grant.over_a_bearer {
        OverABearer::Refuse => {
            if let Err(error) = block_written {
                // The login itself succeeded, so the write-back is a warning rather than a
                // failure.
                tracing::warn!(
                    "failed to write `[auth] type = \"oauth\"` for '{name}' to config.toml: \
                     {error}; the login itself succeeded"
                );
            }
        }
        OverABearer::Replace => {
            // The bearer goes last, once the tokens are stored and the entry states the block
            // that presents them: until both hold, it is what the server logs in with. A commit
            // that cannot write the block leaves it, and takes back the tokens nothing presents.
            if let Err(error) = block_written {
                take_back_tokens(token_store, name, tokens_before).await;
                return Err(error);
            }
            // The login stands from here: a connect presents the block's tokens whether or not
            // the bearer's row is gone.
            if let Err(error) = token_store
                .clear_mcp_credentials_of_kind(name, meka_store::McpCredentialKind::Bearer)
                .await
            {
                tracing::warn!(
                    "failed to clear the bearer stored for '{name}': {error}; its login stands, \
                     and `meka mcp login {name}` at a terminal clears it"
                );
            }
        }
    }
    tracing::info!("authorized '{name}'");
    Ok(())
}

/// Put back what the store held of a server's OAuth tokens before a commit that failed past
/// storing its own, and revoke those: the login the server had stands, and a grant nothing
/// presents is not left live.
async fn take_back_tokens(
    token_store: &TokenStore,
    name: &str,
    before: Option<meka_store::McpCredential>,
) {
    let taken_back: Result<meka_mcp::auth::Revocation> = async {
        let revocation = meka_mcp::auth::stored_revocation(token_store, name).await?;
        put_back_secret(token_store, name, McpCredentialKind::OAuth, before.as_ref()).await?;
        Ok(revocation)
    }
    .await;
    match taken_back {
        Ok(revocation) => revocation.send().await,
        Err(undo) => tracing::warn!(
            "failed to take the OAuth tokens for '{name}' back out after a failed login: {undo}; \
             they stand as the login stored them"
        ),
    }
}

/// Log a server in at a terminal: [`obtain_login`], then [`commit_login`] against the entry as
/// the file states it once the person is done. The entry alone is read, off the raw document, as
/// `meka mcp add` wrote it: a key Meka does not know elsewhere in the file is not this door's
/// business, as it is not the add's.
pub async fn login_server(
    servers: &[McpServerConfig],
    overlay: &meka_base::config::McpOverlay,
    token_store: &TokenStore,
    name: &str,
    prompt: Arc<dyn meka_base::oauth::LoginPrompt>,
    directories: &Directories,
    over_a_bearer: OverABearer,
) -> Result<()> {
    let grant = obtain_login(
        servers,
        overlay,
        token_store,
        name,
        prompt,
        directories,
        over_a_bearer,
    )
    .await?;
    commit_login_against(
        entry_as_written(name, directories)?.as_ref(),
        grant,
        token_store,
        directories,
    )
    .await
}

/// Write `[mcp.servers.auth] type = "oauth"` for a named server that has no `auth` key, so the
/// assumption [`login_server`] made is recorded rather than reapplied on every later run.
fn persist_auth_block_for(name: &str, directories: &Directories) -> Result<()> {
    // Held to the end of the function, so this read and the write below cannot interleave with
    // another editor's, `device_id::persist` on an ordinary launch included.
    let (_config_lock, path, mut document) = super::account::open_document(directories)?;
    let before = document.to_string();

    let mutated = {
        let servers = document
            .get_mut("mcp")
            .and_then(|m| m.as_table_mut())
            .and_then(|t| t.get_mut("servers"))
            .and_then(|s| s.as_array_of_tables_mut())
            .ok_or_else(|| config_err("config has no [[mcp.servers]] entries".to_string()))?;

        let mut target = None;
        for entry in servers.iter_mut() {
            if entry.get("name").and_then(|v| v.as_str()) == Some(name) {
                target = Some(entry);
                break;
            }
        }
        let entry = target.ok_or_else(|| {
            config_err(format!(
                "server '{name}' not found in [[mcp.servers]] after login"
            ))
        })?;
        if entry.contains_key("auth") {
            false
        } else {
            let mut auth_table = toml_edit::Table::new();
            auth_table.insert("type", toml_edit::value("oauth"));
            entry.insert("auth", toml_edit::Item::Table(auth_table));
            true
        }
    };

    if mutated {
        meka_base::fs::write_file_atomic(&path, &reparsed_edit(&before, &document)?)
            .map_err(|error| MekaError::io(format!("failed to write config: {error}")))?;
    }
    Ok(())
}

/// The secrets an entry is added or edited with, which go to the store and never to the table.
#[derive(Default)]
pub struct ServerSecrets {
    pub auth_token: Option<String>,
    pub client_secret: Option<String>,
}

impl ServerSecrets {
    /// The kinds of secret given.
    fn kinds(&self) -> Vec<McpCredentialKind> {
        let mut kinds = Vec::new();
        if self.auth_token.is_some() {
            kinds.push(McpCredentialKind::Bearer);
        }
        if self.client_secret.is_some() {
            kinds.push(McpCredentialKind::ClientSecret);
        }
        kinds
    }
}

/// Refuse a name no tool prefix can carry, one Meka reserves, or none: the rule the running
/// manager holds an entry to, asked ahead of the write so the file never holds an entry the next
/// start refuses.
fn validate_server_name(name: &str) -> Result<()> {
    meka_mcp::sanitize::validate_server_name(name).map_err(usage_err)
}

/// Refuse an entry whose keys do not fit its transport: the rule `resolve_add_args` applies to
/// the flags, asked of the entry itself by every door that writes one, so a stdio server never
/// carries a URL and an HTTP one never a command.
pub(crate) fn validate_server_shape(config: &McpServerConfig) -> Result<()> {
    let name = config.name.as_str();
    match config.transport {
        McpTransport::Stdio => {
            if config.command.as_deref().is_none_or(str::is_empty) {
                return Err(usage_err(format!(
                    "server '{name}' is stdio and needs `command`"
                )));
            }
            if config.url.is_some()
                || config.headers.is_some()
                || config.headers_helper.is_some()
                || config.auth.is_some()
            {
                return Err(usage_err(format!(
                    "server '{name}' is stdio; `url`, `headers`, `headers_helper` and `auth` are \
                     for an http server"
                )));
            }
        }
        McpTransport::Http => {
            if config.url.as_deref().is_none_or(str::is_empty) {
                return Err(usage_err(format!(
                    "server '{name}' is http and needs `url`"
                )));
            }
            if config.command.is_some() || config.args.is_some() || config.env.is_some() {
                return Err(usage_err(format!(
                    "server '{name}' is http; `command`, `args` and `env` are for a stdio server"
                )));
            }
        }
    }
    Ok(())
}

/// Refuse a `client_credentials` entry left with no client secret to present: the flow has
/// nothing else to prove which client it is, so the server could never connect. Asked of an add,
/// and of an edit that sets the block or clears the secret; an edit touching neither leaves the
/// entry in whatever state it was already in.
fn refuse_client_credentials_without_a_secret(
    config: &McpServerConfig,
    secret_after: bool,
) -> Result<()> {
    if matches!(config.auth, Some(McpAuthConfig::ClientCredentials { .. })) && !secret_after {
        return Err(usage_err(format!(
            "server '{name}' authenticates with `client_credentials` and has no client secret to \
             present; store one with it",
            name = config.name
        )));
    }
    Ok(())
}

/// Refuse an entry no add writes, by what it states and the `kinds` of secret it comes with: a
/// name no tool prefix carries, keys that do not fit its transport, and a secret it cannot present
/// or bind to its endpoint.
fn refuse_an_unusable_entry(config: &McpServerConfig, kinds: &[McpCredentialKind]) -> Result<()> {
    validate_server_name(&config.name)?;
    validate_server_shape(config)?;
    refuse_client_credentials_without_a_secret(
        config,
        kinds.contains(&McpCredentialKind::ClientSecret),
    )?;
    for kind in [McpCredentialKind::Bearer, McpCredentialKind::ClientSecret] {
        if kinds.contains(&kind) {
            refuse_a_misplaced_secret(config, kind)?;
        }
    }
    // The endpoint the secrets are bound to, asked ahead of the write so a `url` this process
    // cannot resolve is refused with nothing to roll back.
    if !kinds.is_empty() {
        endpoint_of(config)?;
    }
    Ok(())
}

/// The file as an add of `config` writes it, under the lock it was read under, which the write
/// is made under too. Refused where `mcp` or `mcp.servers` is not what an entry goes into, the
/// name is in use, or the edit would leave the file unreadable. `leftover_credential` is read by
/// the caller, ahead of the lock: the lock is never held across an await, since its depth is a
/// thread-local and a task resuming on another worker would leave it wrong (see
/// `ConfigFileLock`).
fn file_with_entry(
    config: &McpServerConfig,
    leftover_credential: bool,
    directories: &Directories,
) -> Result<(
    meka_base::config::ConfigFileLock,
    std::path::PathBuf,
    String,
)> {
    let (config_lock, path, mut document) = super::account::open_document(directories)?;
    let before = document.to_string();

    let servers_array = document
        .entry("mcp")
        .or_insert(toml_edit::Item::Table(toml_edit::Table::new()))
        .as_table_mut()
        .ok_or_else(|| config_err("`mcp` in config.toml is not a table"))?
        .entry("servers")
        .or_insert(toml_edit::Item::ArrayOfTables(
            toml_edit::ArrayOfTables::new(),
        ))
        .as_array_of_tables_mut()
        .ok_or_else(|| config_err("`mcp.servers` in config.toml is not an array of tables"))?;

    let name = config.name.as_str();
    for existing_entry in servers_array.iter() {
        if existing_entry
            .get("name")
            .and_then(|v| v.as_str())
            .is_some_and(|n| n == name)
        {
            return Err(usage_err(format!(
                "server '{name}' already exists in config.toml"
            )));
        }
    }

    // A secret already filed under this name belongs to a server the loop above has just shown is
    // not in config: a hand-deleted `[[mcp.servers]]` entry leaves its credentials behind. Adding
    // the name again would attach the old bearer to whatever URL the new entry names, and clearing
    // it would destroy a credential without being asked, so neither: name what is in the way and
    // let `mcp remove` clear it properly, revoking at the provider on the way out.
    //
    // After the duplicate check so the message can say the entry is gone, and before the write so
    // the refusal needs no rollback.
    if leftover_credential {
        return Err(MekaError::McpCredentialInTheWay {
            server_name: name.to_string(),
            obstacle: meka_base::error::McpCredentialObstacle::LeftFromRemovedServer,
        });
    }

    servers_array.push(server_config_to_table(config));
    let edited = reparsed_edit(&before, &document)?;
    Ok((config_lock, path, edited))
}

/// What [`add_server`] refuses of `config` ahead of writing it, with `kinds` the secrets it will
/// come with: asked by a door ahead of reading those secrets, so a person is not asked for one
/// the add then refuses. It is the add up to its write, and writes nothing.
pub async fn refuse_an_entry_no_add_takes(
    config: &McpServerConfig,
    kinds: &[McpCredentialKind],
    token_store: &TokenStore,
    directories: &Directories,
) -> Result<()> {
    refuse_an_unusable_entry(config, kinds)?;
    let leftover_credential = token_store.has_mcp_credentials(&config.name).await?;
    file_with_entry(config, leftover_credential, directories).map(drop)
}

/// Write `config` as a new `[[mcp.servers]]` entry and store its secrets: `meka mcp add` once
/// its flags are resolved, and `POST /v1/mcp`.
///
/// The entry is refused when the name is in use or a credential is stored under it, and written
/// before the secrets so a failed credential write can roll it back; a failure anywhere leaves
/// the file as it was.
pub async fn add_server(
    config: &McpServerConfig,
    secrets: &ServerSecrets,
    token_store: &TokenStore,
    directories: &Directories,
) -> Result<()> {
    refuse_an_unusable_entry(config, &secrets.kinds())?;
    let name = config.name.as_str();
    let leftover_credential = token_store.has_mcp_credentials(name).await?;
    // Held across the read and the write below, so the two cannot interleave with another
    // editor's (`device_id::persist` on an ordinary launch included), and released the moment the
    // write lands; see the `drop` below.
    let (config_lock, path, edited) = file_with_entry(config, leftover_credential, directories)?;

    meka_base::fs::write_file_atomic(&path, &edited)
        .map_err(|error| MekaError::io(format!("failed to write config: {error}")))?;
    tracing::info!("added '{name}' to {path}", path = path.display());

    // Released before anything that talks to a network or waits on a human: `lock_config_file`
    // blocks with no timeout, so holding it across the OAuth flow would hang every other Meka
    // launch that touches `config.toml` (`device_id::persist` does, on an ordinary start) for as
    // long as the browser login takes. `purge_server` takes the lock again for the rollback below.
    drop(config_lock);

    // Secrets are not config, so they land here rather than in the table just written. Straight
    // after that write, because a server whose entry exists without the credential it needs would
    // make unauthenticated requests and be told it is unauthorized, which says nothing about the
    // real cause. A failure rolls the entry back like every other post-persist failure.
    if let Err(error) = store_secrets(config, secrets, token_store).await {
        tracing::warn!(
            "failed to store credentials for '{name}': {error}; rolling back the config entry"
        );
        return Err(roll_back(name, token_store, error, directories).await);
    }
    Ok(())
}

/// What `PATCH /v1/mcp/{name}` and `meka mcp enable|disable` change on an entry: each key kept,
/// removed or set, a string key reading a blank as a removal. `env`, `headers` and
/// `tool_permissions` merge into what the entry holds, an entry of `None` removing that one key,
/// since a listing shows the keys of the first two and never their values. The secrets go to the
/// store: a removal clears the kind.
#[derive(Default)]
pub struct ServerChanges {
    pub command: Patch<String>,
    pub args: Patch<Vec<String>>,
    pub env: Patch<std::collections::HashMap<String, Option<String>>>,
    pub url: Patch<String>,
    pub headers: Patch<std::collections::HashMap<String, Option<String>>>,
    pub headers_helper: Patch<String>,
    pub auth: Patch<McpAuthConfig>,
    pub permission: Patch<meka_base::permission::Permission>,
    pub allowed_tools: Patch<Vec<String>>,
    pub disabled_tools: Patch<Vec<String>>,
    pub eager_load_tools: Patch<Vec<String>>,
    pub deferral: Patch<meka_base::config::Deferral>,
    pub tool_permissions:
        Patch<std::collections::HashMap<String, Option<meka_base::permission::Permission>>>,
    pub trust_read_only_hint: Patch<bool>,
    pub disabled: Patch<bool>,
    pub required: Patch<bool>,
    pub auth_token: Patch<String>,
    pub client_secret: Patch<String>,
}

/// Apply `changes` to the `[[mcp.servers]]` entry named `name`, in place, and give back the entry
/// as the file now states it. One critical section: the entry is read, changed, validated whole
/// through [`validate_server_shape`] and written once under the config file lock, so two edits
/// cannot combine into an entry either would refuse. Every untouched key keeps its place and its
/// comment; a changed key keeps the comment beside it. The secrets land in the store after the
/// write, each refused on a shape that cannot present it.
pub async fn edit_server(
    name: &str,
    changes: &ServerChanges,
    token_store: &TokenStore,
    directories: &Directories,
) -> Result<(McpServerConfig, meka_mcp::auth::Revocation)> {
    // Read ahead of the lock, which is never held across an await (see `ConfigFileLock`); the
    // rule it feeds is asked under the lock, of the entry as it stands then.
    let bearer_stored = token_store
        .load_mcp_credentials(name, meka_store::McpCredentialKind::Bearer)
        .await?
        .is_some();
    let client_secret_stored = token_store
        .load_mcp_credentials(name, meka_store::McpCredentialKind::ClientSecret)
        .await?
        .is_some();
    let auth_token = changes.auth_token.clone().blank_removes();
    let client_secret = changes.client_secret.clone().blank_removes();
    let (config, original, original_table, path, touched, endpoint) = {
        let (_config_lock, path, mut document) = super::account::open_document(directories)?;
        let before = document.to_string();
        // The entry alone is read as typed, off the raw document: this door is one a shell
        // repairs a file with, so a key Meka does not know elsewhere in it is not its business.
        let known = server_names(&document);
        let unknown = || {
            usage_err(meka_base::text::unknown_name(
                "MCP server",
                name,
                known.iter(),
            ))
        };
        let entry_table = document
            .get("mcp")
            .and_then(|mcp| mcp.get("servers"))
            .and_then(|servers| servers.as_array_of_tables())
            .and_then(|servers| {
                servers
                    .iter()
                    .find(|entry| entry.get("name").and_then(|v| v.as_str()) == Some(name))
            })
            .ok_or_else(unknown)?;
        let mut config: McpServerConfig =
            toml::from_str(&render_entry(entry_table)).map_err(|error| {
                config_err(format!(
                    "server '{name}' in config.toml does not parse: {error}"
                ))
            })?;
        let original = config.clone();
        let original_table = entry_table.clone();
        let mut touched: Vec<&'static str> = Vec::new();
        macro_rules! apply {
            ($field:ident, $key:literal, $patch:expr) => {
                match $patch {
                    Patch::Keep => {}
                    Patch::Remove => {
                        config.$field = None;
                        touched.push($key);
                    }
                    Patch::Set(value) => {
                        config.$field = Some(value);
                        touched.push($key);
                    }
                }
            };
        }
        macro_rules! merge {
            ($field:ident, $key:literal, $patch:expr) => {
                match $patch {
                    Patch::Keep => {}
                    Patch::Remove => {
                        config.$field = None;
                        touched.push($key);
                    }
                    Patch::Set(entries) => {
                        let mut merged = config.$field.take().unwrap_or_default();
                        for (entry, value) in entries {
                            match value {
                                Some(value) => {
                                    merged.insert(entry, value);
                                }
                                None => {
                                    merged.remove(&entry);
                                }
                            }
                        }
                        config.$field = (!merged.is_empty()).then_some(merged);
                        touched.push($key);
                    }
                }
            };
        }
        apply!(command, "command", changes.command.clone().blank_removes());
        apply!(args, "args", changes.args.clone());
        merge!(env, "env", changes.env.clone());
        apply!(url, "url", changes.url.clone().blank_removes());
        merge!(headers, "headers", changes.headers.clone());
        apply!(
            headers_helper,
            "headers_helper",
            changes.headers_helper.clone().blank_removes()
        );
        apply!(auth, "auth", changes.auth.clone());
        apply!(permission, "permission", changes.permission.clone());
        apply!(
            allowed_tools,
            "allowed_tools",
            changes.allowed_tools.clone()
        );
        apply!(
            disabled_tools,
            "disabled_tools",
            changes.disabled_tools.clone()
        );
        apply!(
            eager_load_tools,
            "eager_load_tools",
            changes.eager_load_tools.clone()
        );
        apply!(deferral, "deferral", changes.deferral.clone());
        merge!(
            tool_permissions,
            "tool_permissions",
            changes.tool_permissions.clone()
        );
        apply!(
            trust_read_only_hint,
            "trust_read_only_hint",
            changes.trust_read_only_hint.clone()
        );
        apply!(required, "required", changes.required.clone());
        match changes.disabled {
            Patch::Keep => {}
            // `false` is the key's absence: a server not disabled carries no key, which keeps
            // the diff minimal for one that never was.
            Patch::Remove | Patch::Set(false) => {
                config.disabled = None;
                touched.push("disabled");
            }
            Patch::Set(true) => {
                config.disabled = Some(true);
                touched.push("disabled");
            }
        }
        validate_server_shape(&config)?;
        // A bearer in the store is never sent beside an `auth` block, so neither may be set
        // while the other stands; asked of the shape about to be written and the store as it was
        // read.
        let bearer_after = match &auth_token {
            Patch::Set(_) => true,
            Patch::Remove => false,
            Patch::Keep => bearer_stored,
        };
        if bearer_after && config.auth.is_some() {
            return Err(usage_err(format!(
                "server '{name}' would hold both an `auth` block and a stored bearer, which is \
                 never sent beside it; set one or the other"
            )));
        }
        if touched.contains(&"auth") || matches!(client_secret, Patch::Remove) {
            let secret_after = match &client_secret {
                Patch::Set(_) => true,
                Patch::Remove => false,
                Patch::Keep => client_secret_stored,
            };
            refuse_client_credentials_without_a_secret(&config, secret_after)?;
        }
        if matches!(auth_token, Patch::Set(_)) {
            refuse_a_misplaced_secret(&config, meka_store::McpCredentialKind::Bearer)?;
        }
        if matches!(client_secret, Patch::Set(_)) {
            refuse_a_misplaced_secret(&config, meka_store::McpCredentialKind::ClientSecret)?;
        }
        // The endpoint a secret set here is bound to and the stored grant is held to, asked ahead
        // of the write. A `url` this process cannot resolve is refused where either needs it: a
        // secret set, or the `url` itself changed. Untouched, it names the endpoint it named
        // before, and only whether the grant was already bound elsewhere goes unasked.
        let endpoint = match endpoint_of(&config) {
            Ok(endpoint) => Some(endpoint),
            Err(error)
                if touched.contains(&"url")
                    || matches!(auth_token, Patch::Set(_))
                    || matches!(client_secret, Patch::Set(_)) =>
            {
                return Err(error);
            }
            Err(_) => None,
        };
        let fresh = server_config_to_table(&config);
        {
            let servers = document
                .get_mut("mcp")
                .and_then(|m| m.as_table_mut())
                .and_then(|t| t.get_mut("servers"))
                .and_then(|s| s.as_array_of_tables_mut())
                .ok_or_else(unknown)?;
            let entry = servers
                .iter_mut()
                .find(|entry| entry.get("name").and_then(|v| v.as_str()) == Some(name))
                .ok_or_else(unknown)?;
            for key in &touched {
                match fresh.get(key) {
                    Some(item) => {
                        // The value's decor holds what follows it on the line, so a `# note`
                        // beside the old value stays beside the new one.
                        let mut item = item.clone();
                        if let (Some(existing), Some(value)) = (
                            entry.get(key).and_then(|item| item.as_value()),
                            item.as_value_mut(),
                        ) {
                            *value.decor_mut() = existing.decor().clone();
                        }
                        entry.insert(key, item);
                    }
                    None => {
                        entry.remove(key);
                    }
                }
            }
        }
        meka_base::fs::write_file_atomic(&path, &reparsed_edit(&before, &document)?)
            .map_err(|error| MekaError::io(format!("failed to write config: {error}")))?;
        (config, original, original_table, path, touched, endpoint)
    };

    match store_changed_secrets(
        name,
        &config,
        &original,
        &SecretChanges {
            auth_token: &auth_token,
            client_secret: &client_secret,
            endpoint: endpoint.as_deref(),
        },
        token_store,
    )
    .await
    {
        Ok(revocation) => {
            tracing::info!(
                "changed '{name}' in {path}: {keys}",
                path = path.display(),
                keys = touched.join(", ")
            );
            Ok((config, revocation))
        }
        Err(error) => {
            // The entry goes back to what it was, so a failed edit changes nothing in the file.
            if let Err(undo) = restore_entry(name, original_table, directories) {
                tracing::warn!(
                    "failed to put '{name}' back as it was after a failed edit: {undo}; it stands \
                     as edited without the credential change"
                );
            }
            Err(error)
        }
    }
}

/// What an edit does to the store: each secret set, cleared or kept, and the endpoint the entry
/// now names, `None` where this process cannot resolve its `url`.
struct SecretChanges<'a> {
    auth_token: &'a Patch<String>,
    client_secret: &'a Patch<String>,
    endpoint: Option<&'a str>,
}

/// The store's half of an edit, after the entry is written: each secret set or cleared, bound to
/// the endpoint the entry now states, and the OAuth bundle cleared when the edit changed the
/// `auth` block it was minted under or left it bound to an endpoint the entry no longer names,
/// since nothing will present it again. Answers the revocation of that bundle, for the caller to
/// send once the edit commits, read before any secret is written: it presents the client secret
/// the grant was minted with, never one the edit stores for the new endpoint. A write that fails
/// puts back each secret written before it, as the entry is put back: a secret left stored beside
/// the entry as it was can be a pair the edit refuses, a bearer beside an `auth` block. The bundle
/// is cleared last, so nothing is written after it.
async fn store_changed_secrets(
    name: &str,
    config: &McpServerConfig,
    original: &McpServerConfig,
    changes: &SecretChanges<'_>,
    token_store: &TokenStore,
) -> Result<meka_mcp::auth::Revocation> {
    let bundle = token_store
        .load_mcp_credentials(name, meka_store::McpCredentialKind::OAuth)
        .await?;
    let clears_the_bundle = bundle.is_some_and(|bundle| {
        config.auth != original.auth
            || changes.endpoint.is_some_and(|endpoint| {
                !meka_mcp::auth::presentable(
                    meka_store::McpCredentialKind::OAuth,
                    &bundle.endpoint,
                    endpoint,
                )
            })
    });
    let revocation = if clears_the_bundle {
        meka_mcp::auth::stored_revocation(token_store, name).await?
    } else {
        meka_mcp::auth::Revocation::none()
    };
    // Each kind written, with what it held before the write.
    let mut written: Vec<(McpCredentialKind, Option<meka_store::McpCredential>)> = Vec::new();
    let stored: Result<()> = async {
        for (change, kind) in [
            (changes.auth_token, McpCredentialKind::Bearer),
            (changes.client_secret, McpCredentialKind::ClientSecret),
        ] {
            if matches!(change, Patch::Keep) {
                continue;
            }
            let before = token_store.load_mcp_credentials(name, kind).await?;
            match change {
                Patch::Set(secret) => {
                    let endpoint = changes.endpoint.ok_or_else(|| {
                        MekaError::Internal(format!(
                            "a secret for '{name}' reached the store with no endpoint to bind it \
                             to"
                        ))
                    })?;
                    token_store
                        .save_mcp_credentials(name, kind, secret, endpoint)
                        .await?;
                    tracing::info!("stored {kind} for '{name}'", kind = kind.label());
                }
                Patch::Remove => {
                    token_store
                        .clear_mcp_credentials_of_kind(name, kind)
                        .await?;
                    if before.is_some() {
                        tracing::info!("cleared {kind} for '{name}'", kind = kind.label());
                    }
                }
                Patch::Keep => {}
            }
            written.push((kind, before));
        }
        if clears_the_bundle {
            token_store
                .clear_mcp_credentials_of_kind(name, McpCredentialKind::OAuth)
                .await?;
            tracing::info!(
                "cleared the OAuth tokens for '{name}', which its new entry does not present"
            );
        }
        Ok(())
    }
    .await;
    if let Err(error) = stored {
        for (kind, before) in written.into_iter().rev() {
            let undone = put_back_secret(token_store, name, kind, before.as_ref()).await;
            if let Err(undo) = undone {
                tracing::warn!(
                    "failed to put the {kind} for '{name}' back after a failed edit: {undo}; it \
                     stands as the edit stored it",
                    kind = kind.label()
                );
            }
        }
        return Err(error);
    }
    Ok(revocation)
}

/// Put a server's secret of `kind` back as it was: stored again as `before` holds it, or cleared
/// where there was none.
async fn put_back_secret(
    token_store: &TokenStore,
    name: &str,
    kind: McpCredentialKind,
    before: Option<&meka_store::McpCredential>,
) -> Result<()> {
    match before {
        Some(before) => {
            token_store
                .save_mcp_credentials(name, kind, &before.secret, &before.endpoint)
                .await
        }
        None => token_store.clear_mcp_credentials_of_kind(name, kind).await,
    }
}

/// Put the `[[mcp.servers]]` entry named `name` back as `table`, where it stands in the file.
fn restore_entry(name: &str, table: toml_edit::Table, directories: &Directories) -> Result<()> {
    let (_config_lock, path, mut document) = super::account::open_document(directories)?;
    let entry = document
        .get_mut("mcp")
        .and_then(|mcp| mcp.as_table_mut())
        .and_then(|mcp| mcp.get_mut("servers"))
        .and_then(|servers| servers.as_array_of_tables_mut())
        .and_then(|servers| {
            servers
                .iter_mut()
                .find(|entry| entry.get("name").and_then(|v| v.as_str()) == Some(name))
        })
        .ok_or_else(|| config_err(format!("server '{name}' is no longer in config.toml")))?;
    *entry = table;
    meka_base::fs::write_file_atomic(&path, &document.to_string())
        .map_err(|error| MekaError::io(format!("failed to write config: {error}")))
}

/// Write the secrets `add` was given to the store, under the kind each one is, bound to
/// `config`'s endpoint.
///
/// Two separate rows rather than one, because `--auth-token-stdin` and `--client-secret-stdin` are
/// mutually exclusive only by the flag rules above; the schema does not depend on that and neither
/// does this.
async fn store_secrets(
    config: &McpServerConfig,
    secrets: &ServerSecrets,
    token_store: &TokenStore,
) -> Result<()> {
    use meka_store::McpCredentialKind;

    if secrets.auth_token.is_none() && secrets.client_secret.is_none() {
        return Ok(());
    }
    let endpoint = endpoint_of(config)?;
    if let Some(token) = &secrets.auth_token {
        token_store
            .save_mcp_credentials(&config.name, McpCredentialKind::Bearer, token, &endpoint)
            .await?;
    }
    if let Some(secret) = &secrets.client_secret {
        token_store
            .save_mcp_credentials(
                &config.name,
                McpCredentialKind::ClientSecret,
                secret,
                &endpoint,
            )
            .await?;
    }
    Ok(())
}

/// Undo everything `add` wrote, so a failure anywhere after the config write leaves the user where
/// a clean `mcp remove` would. Returns `error` unchanged, for `return Err(roll_back(…).await)`.
///
/// The reason is logged by the caller, which is the only place that knows it; a rollback that
/// itself fails is reported here, because at that point the user has to finish it by hand.
pub async fn roll_back(
    name: &str,
    token_store: &TokenStore,
    error: MekaError,
    directories: &Directories,
) -> MekaError {
    match purge_server(name, token_store, directories).await {
        Ok((_, revocation)) => revocation.send().await,
        Err(purge_error) => tracing::warn!(
            "failed to roll back '{name}': {purge_error}; remove its entry from config.toml by hand"
        ),
    }
    error
}

/// Serialize an entry into the TOML table `[[mcp.servers]]` carries, in the order the reference
/// documents the keys. Only the keys the entry states are emitted so hand-edited config files stay
/// readable.
///
/// No secret is here to write: a bearer and a client secret go to the store, and this function is
/// handed no way to write one.
pub fn server_config_to_table(config: &McpServerConfig) -> toml_edit::Table {
    let mut table = toml_edit::Table::new();
    table.insert("name", toml_edit::value(config.name.clone()));
    table.insert("transport", toml_edit::value(config.transport.name()));

    if let Some(command) = &config.command {
        table.insert("command", toml_edit::value(command.clone()));
    }
    insert_string_array(&mut table, "args", config.args.as_deref());
    if let Some(env) = config.env.as_ref().filter(|env| !env.is_empty()) {
        table.insert(
            "env",
            toml_edit::Item::Value(toml_edit::Value::InlineTable(inline_table(env))),
        );
    }
    if let Some(url) = &config.url {
        table.insert("url", toml_edit::value(url.clone()));
    }
    if let Some(headers) = config
        .headers
        .as_ref()
        .filter(|headers| !headers.is_empty())
    {
        table.insert(
            "headers",
            toml_edit::Item::Value(toml_edit::Value::InlineTable(inline_table(headers))),
        );
    }
    if let Some(helper) = &config.headers_helper {
        table.insert("headers_helper", toml_edit::value(helper.clone()));
    }
    if let Some(permission) = &config.permission {
        table.insert("permission", toml_edit::value(permission.name()));
    }
    if let Some(trust) = config.trust_read_only_hint {
        table.insert("trust_read_only_hint", toml_edit::value(trust));
    }
    if config.disabled.unwrap_or(false) {
        table.insert("disabled", toml_edit::value(true));
    }
    if let Some(required) = config.required {
        table.insert("required", toml_edit::value(required));
    }
    if let Some(auth) = &config.auth {
        table.insert("auth", toml_edit::Item::Table(auth_to_toml(auth)));
    }
    insert_string_array(&mut table, "allowed_tools", config.allowed_tools.as_deref());
    insert_string_array(
        &mut table,
        "disabled_tools",
        config.disabled_tools.as_deref(),
    );
    insert_string_array(
        &mut table,
        "eager_load_tools",
        config.eager_load_tools.as_deref(),
    );
    if let Some(deferral) = config.deferral {
        table.insert("deferral", toml_edit::value(deferral.name()));
    }
    if let Some(permissions) = config.tool_permissions.as_ref()
        && !permissions.is_empty()
    {
        let mut tpt = toml_edit::Table::new();
        // Stable key order so the TOML diff is review-friendly.
        let mut keys: Vec<&String> = permissions.keys().collect();
        keys.sort();
        for key in keys {
            tpt.insert(key, toml_edit::value(permissions[key].name()));
        }
        table.insert("tool_permissions", toml_edit::Item::Table(tpt));
    }
    table
}

/// The names a credential is stored under that no entry in `servers` claims: a hand-deleted
/// `[[mcp.servers]]` entry leaves its credentials behind, and nothing else names them. Asked only
/// of a list read from a file that parsed: an empty list from one that did not would report every
/// credential as left over.
pub async fn orphaned_credentials(
    servers: &[McpServerConfig],
    token_store: &TokenStore,
) -> Result<Vec<String>> {
    Ok(token_store
        .list_mcp_credential_servers()
        .await?
        .into_iter()
        .filter(|name| !servers.iter().any(|config| &config.name == name))
        .collect())
}

/// An entry's table rendered as the root of a document of its own: a table on its own prints its
/// keys and not the sub-tables under it, which an `auth` block is.
pub(crate) fn render_entry(table: &toml_edit::Table) -> String {
    let mut standalone = toml_edit::DocumentMut::new();
    *standalone.as_table_mut() = table.clone();
    standalone.to_string()
}

/// Whether two entries are one entry as `config.toml` states it: equal as the file would be
/// written from each, since a door may hand the manager a copy that says what the writer leaves
/// unsaid, a `false` or an empty list, and the file reads that back as unsaid.
pub(crate) fn same_entry(a: &McpServerConfig, b: &McpServerConfig) -> bool {
    render_entry(&server_config_to_table(a)) == render_entry(&server_config_to_table(b))
}

/// Whether two entries make the same connection: one entry, by [`same_entry`], once the keys the
/// connection is not made from are set aside. Those are the server's tool policy, which a running
/// server takes in place ([`meka_mcp::McpClientManager::reconfigure_server`]), so a permission
/// or a tool list changed over HTTP does not restart a process holding state.
pub(crate) fn same_connection(a: &McpServerConfig, b: &McpServerConfig) -> bool {
    same_entry(&connection_of(a), &connection_of(b))
}

/// The entry with its tool policy left unsaid. Spelled out field by field, so a key added to the
/// entry is placed on one side or the other before it builds.
fn connection_of(config: &McpServerConfig) -> McpServerConfig {
    let McpServerConfig {
        name,
        transport,
        command,
        args,
        env,
        url,
        headers,
        headers_helper,
        auth,
        disabled,
        permission: _,
        allowed_tools: _,
        disabled_tools: _,
        eager_load_tools: _,
        deferral: _,
        tool_permissions: _,
        trust_read_only_hint: _,
        required: _,
    } = config.clone();
    McpServerConfig {
        name,
        transport,
        command,
        args,
        env,
        url,
        headers,
        headers_helper,
        auth,
        disabled,
        permission: None,
        allowed_tools: None,
        disabled_tools: None,
        eager_load_tools: None,
        deferral: None,
        tool_permissions: None,
        trust_read_only_hint: None,
        required: None,
    }
}

/// `map` as an inline table, keys in order so the TOML diff is review-friendly.
fn inline_table(map: &std::collections::HashMap<String, String>) -> toml_edit::InlineTable {
    let mut table = toml_edit::InlineTable::new();
    let mut keys: Vec<&String> = map.keys().collect();
    keys.sort();
    for key in keys {
        table.insert(key, toml_edit::Value::from(map[key].as_str()));
    }
    table
}

fn auth_to_toml(auth: &McpAuthConfig) -> toml_edit::Table {
    let mut t = toml_edit::Table::new();
    match auth {
        McpAuthConfig::OAuth {
            client_id,
            scopes,
            redirect_port,
        } => {
            t.insert("type", toml_edit::value("oauth"));
            if let Some(id) = client_id {
                t.insert("client_id", toml_edit::value(id.clone()));
            }
            insert_string_array(&mut t, "scopes", scopes.as_deref());
            if let Some(port) = redirect_port {
                t.insert("redirect_port", toml_edit::value(*port as i64));
            }
        }
        McpAuthConfig::ClientCredentials { client_id, scopes } => {
            t.insert("type", toml_edit::value("client_credentials"));
            t.insert("client_id", toml_edit::value(client_id.clone()));
            insert_string_array(&mut t, "scopes", scopes.as_deref());
        }
        McpAuthConfig::ClientCredentialsJwt {
            client_id,
            signing_key_path,
            signing_algorithm,
            scopes,
        } => {
            t.insert("type", toml_edit::value("client_credentials_jwt"));
            t.insert("client_id", toml_edit::value(client_id.clone()));
            t.insert(
                "signing_key_path",
                toml_edit::value(signing_key_path.clone()),
            );
            if let Some(alg) = signing_algorithm {
                t.insert("signing_algorithm", toml_edit::value(alg.clone()));
            }
            insert_string_array(&mut t, "scopes", scopes.as_deref());
        }
    }
    t
}

fn insert_string_array(table: &mut toml_edit::Table, key: &str, values: Option<&[String]>) {
    let Some(values) = values else {
        return;
    };
    if values.is_empty() {
        return;
    }
    let mut arr = toml_edit::Array::new();
    for v in values {
        arr.push(v.as_str());
    }
    table.insert(key, toml_edit::Item::Value(toml_edit::Value::Array(arr)));
}

/// What [`purge_server`] found to remove.
enum Purged {
    /// The `[[mcp.servers]]` entry was removed, along with any local state.
    Server(std::path::PathBuf),
    /// There was no config entry, but stored credentials were cleared: the leftover of a server
    /// deleted from `config.toml` by hand.
    CredentialsOnly,
}

/// Wipe every trace of `name`: any stored credentials and the `[[mcp.servers]]` entry in
/// `config.toml`. Silent: callers print their own user-facing line. Used by both `remove_server`
/// (user-invoked) and `add`'s rollback path. Answers the revocation of the OAuth grant it cleared,
/// read before the clear, for the caller to send once the removal commits; a config write that
/// fails after the clear sends it here, since the error it answers carries nothing to send.
///
/// The credentials go first: removing an entry is refused for nothing once the name is known, so
/// a removal that gets this far always logs the server out, and a config write failing after
/// leaves an entry with nothing to present, which a second removal finishes.
///
/// A missing config entry is only an error when there is nothing else to remove either. This is the
/// one command that deletes an MCP credential as part of deleting a server, so refusing on a name
/// that is absent from `config.toml` would strand the OAuth bundle of a server whose entry was
/// deleted by hand: `mcp list` reports it, and nothing else would clear it.
async fn purge_server(
    name: &str,
    token_store: &TokenStore,
    directories: &Directories,
) -> Result<(Purged, meka_mcp::auth::Revocation)> {
    // Probed under a short guard, dropped before the awaits below, for the reason `ConfigFileLock`
    // gives; the removal asks again under its own.
    let known = {
        let (_config_lock, _path, document) = super::account::open_document(directories)?;
        server_names(&document)
    };
    let configured = known.iter().any(|server| server == name);
    if !configured && !token_store.has_mcp_credentials(name).await? {
        return Err(usage_err(meka_base::text::unknown_name(
            "MCP server",
            name,
            known,
        )));
    }

    let revocation = meka_mcp::auth::stored_revocation(token_store, name).await?;
    token_store.clear_mcp_credentials(name).await?;
    if !configured {
        return Ok((Purged::CredentialsOnly, revocation));
    }

    match remove_entry(name, directories) {
        Ok(path) => Ok((Purged::Server(path), revocation)),
        Err(error) => {
            // The clear has committed and nothing presents the grant again, nor is it stored for a
            // second removal to find: owed now, whatever the file does.
            revocation.send().await;
            Err(error)
        }
    }
}

/// Take the `[[mcp.servers]]` entry named `name` out of `config.toml`, answering the file's path;
/// nothing written when the file states none. Under the config lock, dropped before it answers.
fn remove_entry(name: &str, directories: &Directories) -> Result<std::path::PathBuf> {
    let (_config_lock, path, mut document) = super::account::open_document(directories)?;
    let before = document.to_string();
    let removed = document
        .get_mut("mcp")
        .and_then(|m| m.as_table_mut())
        .and_then(|t| t.get_mut("servers"))
        .and_then(|s| s.as_array_of_tables_mut())
        .is_some_and(|servers| {
            let original_len = servers.len();
            servers.retain(|entry| entry.get("name").and_then(|v| v.as_str()) != Some(name));
            servers.len() != original_len
        });
    if removed {
        meka_base::fs::write_file_atomic(&path, &reparsed_edit(&before, &document)?)
            .map_err(|error| MekaError::io(format!("failed to write config: {error}")))?;
    }
    Ok(path)
}

/// The `[[mcp.servers]]` entry named `name` as the file states it, read alone off the raw document
/// and parsed as typed; `None` when the file states none.
fn entry_as_written(name: &str, directories: &Directories) -> Result<Option<McpServerConfig>> {
    let (_config_lock, _path, document) = super::account::open_document(directories)?;
    let Some(table) = document
        .get("mcp")
        .and_then(|mcp| mcp.get("servers"))
        .and_then(|servers| servers.as_array_of_tables())
        .and_then(|servers| {
            servers
                .iter()
                .find(|entry| entry.get("name").and_then(|v| v.as_str()) == Some(name))
        })
    else {
        return Ok(None);
    };
    toml::from_str(&render_entry(table))
        .map(Some)
        .map_err(|error| {
            config_err(format!(
                "server '{name}' in config.toml does not parse: {error}"
            ))
        })
}

/// The server names `config.toml` carries, off the raw document, for a refusal on a file the typed
/// config may not parse.
fn server_names(document: &toml_edit::DocumentMut) -> Vec<String> {
    document
        .get("mcp")
        .and_then(|mcp| mcp.get("servers"))
        .and_then(|servers| servers.as_array_of_tables())
        .map(|servers| {
            servers
                .iter()
                .filter_map(|entry| entry.get("name").and_then(|name| name.as_str()))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// Remove a server: clear every credential stored under the name and delete the entry from
/// config.toml: `meka mcp remove` and `DELETE /v1/mcp/{name}`. Answers the revocation of the
/// OAuth grant it cleared, for the caller to send once the removal commits.
pub async fn remove_server(
    name: &str,
    token_store: &TokenStore,
    directories: &Directories,
) -> Result<meka_mcp::auth::Revocation> {
    let (purged, revocation) = purge_server(name, token_store, directories).await?;
    match purged {
        Purged::Server(path) => {
            tracing::info!("removed '{name}' from {path}", path = path.display())
        }
        Purged::CredentialsOnly => {
            tracing::info!("cleared stored credentials for '{name}'; no server was configured")
        }
    }
    Ok(revocation)
}

#[cfg(test)]
mod tests;
