//! The accounts in `[accounts.<name>]`, the credential each holds in the database, and the
//! browser login that acquires one: the doors `meka account` and `/v1/accounts` write through,
//! and the shared editor of `config.toml` every door in this module tree uses.
//!
//! An account is where a request goes and who Meka is when it arrives: a backend, an endpoint, and
//! the OAuth settings a login needs. What is asked of it is a profile's business, in `profile.rs`.

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use meka_base::{
    config,
    error::AccountSecretKind,
    oauth::{Completion, LoginPrompt, Paste, generate_pkce_pair, generate_state},
    paths::Directories,
};
use meka_provider::{
    DEFAULT_CHATGPT_SUBSCRIPTION_CLIENT_ID, DEFAULT_CLAUDE_SUBSCRIPTION_CLIENT_ID,
    DEFAULT_CLAUDE_SUBSCRIPTION_TOKEN_URL, DEFAULT_GOOGLE_AI_SUBSCRIPTION_CLIENT_ID,
    DEFAULT_GOOGLE_AI_SUBSCRIPTION_TOKEN_URL, GOOGLE_AI_SUBSCRIPTION_CLIENT_SECRET,
};
use meka_store::{AuthCredential, TokenStore};

/// Claude Code 2.1.357's `MANUAL_REDIRECT_URL`: the hosted page that shows the code the user
/// pastes back.
const REDIRECT_URI: &str = "https://platform.claude.com/oauth/code/callback";
/// Claude Code 2.1.357's `CLAUDE_AI_AUTHORIZE_URL`: the consumer login for a claude.ai account, as
/// opposed to its console login at `platform.claude.com/oauth/authorize`.
const AUTHORIZE_URL: &str = "https://claude.com/cai/oauth/authorize";
/// The scope set Claude Code 2.1.357 requests for a claude.ai login, in the order its long
/// sign-in link lists it. The last, `org:desktop_config`, is what lets an organization answer
/// with a grant of its settings alone, `user:profile` and that scope and no inference.
const SCOPES: &str = "org:create_api_key user:profile user:inference user:sessions:claude_code \
                      user:mcp_servers user:file_upload user:plugins user:privacy_consents:write \
                      org:desktop_config";
/// Claude Code 2.1.357's `CLAUDE_AI_ORIGIN`, which answers its short sign-in link.
const SHORT_LINK_ORIGIN: &str = "https://claude.ai";
/// The scopes a short sign-in link names by a bit each, in the order of their bits. Read from
/// Claude Code 2.1.337, the last release whose bundle is readable; the link 2.1.357 prints for
/// [`SCOPES`] is the one this table gives.
const SHORT_LINK_SCOPES: [&str; 11] = [
    "org:create_api_key",
    "user:profile",
    "user:inference",
    "user:sessions:claude_code",
    "user:mcp_servers",
    "user:file_upload",
    "user:plugins",
    "user:projects:read",
    "user:projects:write",
    "user:privacy_consents:write",
    "org:desktop_config",
];

/// `chatgpt-subscription` OAuth flow constants. Mirror Codex's first-party CLI: the authorization
/// server lives at `auth.openai.com`, and the redirect names the listener on `127.0.0.1:1455` by
/// its address, as Codex 0.167 does.
const CODEX_AUTHORIZE_URL: &str = "https://auth.openai.com/oauth/authorize";
const CODEX_TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
const CODEX_REDIRECT_PORT: u16 = 1455;
const CODEX_SCOPES: &str =
    "openid profile email offline_access api.connectors.read api.connectors.invoke";

/// `google-ai-subscription` OAuth flow constants, as the Antigravity CLI 1.6.1 signs in: Google's
/// authorization server, and the hosted page that shows the code the person pastes back.
const GOOGLE_AI_SUBSCRIPTION_AUTHORIZE_URL: &str = "https://accounts.google.com/o/oauth2/auth";
const GOOGLE_AI_SUBSCRIPTION_REDIRECT_URI: &str = "https://antigravity.google/oauth-callback";
/// The one scope the client's sign-in link asks for.
const GOOGLE_AI_SUBSCRIPTION_LOGIN_SCOPE: &str = "https://www.googleapis.com/auth/flexible-api";
/// The scope the client's code exchange names, which is not the link's.
const GOOGLE_AI_SUBSCRIPTION_EXCHANGE_SCOPE: &str =
    "openid https://www.googleapis.com/auth/userinfo.email";
/// The two OAuth overrides an account may state. Both are flag-only: they replace values Meka has
/// to hardcode but does not own, and almost nobody states them.
#[derive(Default)]
pub struct OAuthSettings {
    pub oauth_token_url: Option<String>,
    pub client_id: Option<String>,
}

/// Remove `[accounts.<name>]` and the credential stored under the name, either of which may be
/// all there is: `meka account remove` and `DELETE /v1/accounts/{name}`.
pub async fn remove_account(
    name: &str,
    token_store: &TokenStore,
    directories: &Directories,
) -> meka_base::error::Result<()> {
    // No configured account required: this is the only path that deletes a credential, so it has
    // to work on one whose `[accounts.<name>]` block was deleted by hand. Both sides are read
    // before either is touched, so a typo fails instead of reporting a removal that removed
    // nothing. `open_document` rather than the parsed config, because `remove` is one of the
    // ways a config.toml Meka cannot deserialize gets repaired.
    //
    // Whether the row is *there*, not whether it parses: `load_account_credential` fails on a row
    // it cannot deserialize, and the one surface that removes a corrupt row must not refuse it for
    // being corrupt.
    let has_credential = token_store
        .list_credential_accounts()
        .await?
        .iter()
        .any(|account| account == name);

    // Under its own short-lived guard, dropped before the `await` below. `ConfigFileLock` tracks
    // reentrancy in a thread-local depth counter, so a guard held across an await on a
    // multi-threaded runtime can resume on a worker where the depth reads zero, and a nested
    // acquisition then self-deadlocks on the file lock this process already holds.
    let configured = {
        let (_lock, _path, document) = open_document(directories)?;
        // Ahead of every write. A profile that names this account cannot run without it, and
        // every session on that profile would refuse to resume; refusing here names what to move
        // first rather than cascading a deletion the user did not ask for.
        refuse_a_referenced_account(&document, name)?;
        table_names(&document, "accounts")
    };
    let has_account = configured.iter().any(|account| account == name);
    if !has_account && !has_credential {
        let orphaned: Vec<String> = token_store
            .list_credential_accounts()
            .await?
            .into_iter()
            .filter(|account| !configured.contains(account))
            .collect();
        return Err(super::refusal(meka_base::text::unknown_account(
            name,
            &configured,
            &orphaned,
        )));
    }

    // The file first, refused under its lock while a profile names the account, and the
    // credential after: a refusal then leaves both as they were, and a credential that fails to
    // delete after the write is one no account names, which the listing shows and another
    // removal clears.
    let removed_account = remove_account_under_lock(name, directories)?;
    if let Err(error) = token_store.delete_account_credential(name).await {
        tracing::warn!(
            "removed '{name}' from config.toml, but failed to delete its stored credential: \
             {error}; remove it again to clear the credential"
        );
        return Err(error);
    }

    // What the write actually did, not what a probe predicted.
    if removed_account {
        tracing::info!("removed account '{name}'");
    } else {
        tracing::info!("cleared the stored credential for '{name}'; no account was configured");
    }
    Ok(())
}

/// Refuse to remove an account while a profile names it.
///
/// Asked twice by `remove_account`, of the file as it stands each time: ahead of the name check,
/// so a refusal names the profiles in the way rather than calling the name unknown, and again
/// under the lock the config write takes, because a `profile add` naming this account can land
/// between the two and the first answer is stale by then.
fn refuse_a_referenced_account(
    document: &toml_edit::DocumentMut,
    name: &str,
) -> meka_base::error::Result<()> {
    let referenced_by = profiles_on_account(document, name);
    if referenced_by.is_empty() {
        return Ok(());
    }
    Err(super::refusal(format!(
        "account '{}' is named by profile(s) {}; remove them first",
        name,
        referenced_by.join(", ")
    )))
}

/// Remove `[accounts.<name>]` from the file, answering whether there was one to remove.
///
/// The check and the write are one critical section: `_lock` is held to the end, and the document
/// is read under it rather than carried over from `remove_account`'s probe, so the edit applies
/// to the current file. No `await` inside, for the reason `remove_account` gives about
/// `ConfigFileLock`.
fn remove_account_under_lock(
    name: &str,
    directories: &Directories,
) -> meka_base::error::Result<bool> {
    let (_lock, path, mut document) = open_document(directories)?;
    refuse_a_referenced_account(&document, name)?;
    let removed = remove_account_document(&mut document, name);
    meka_base::fs::write_file_atomic(&path, &document.to_string())?;
    Ok(removed)
}

/// The profiles naming `account`, read off the raw document so `remove` can refuse on a config
/// Meka cannot otherwise parse.
fn profiles_on_account(document: &toml_edit::DocumentMut, account: &str) -> Vec<String> {
    document
        .get("profiles")
        .and_then(|item| item.as_table_like())
        .map(|profiles| {
            profiles
                .iter()
                .filter(|(_, profile)| {
                    profile
                        .as_table_like()
                        .and_then(|profile| profile.get("account"))
                        .and_then(|item| item.as_str())
                        == Some(account)
                })
                .map(|(name, _)| name.to_string())
                .collect()
        })
        .unwrap_or_default()
}

/// Rename `[accounts.<name>]`, moving the credential and every profile on it: `meka account
/// rename` and `PATCH /v1/accounts/{name}`.
pub async fn rename_account(
    name: &str,
    new_name: &str,
    token_store: &TokenStore,
    directories: &Directories,
) -> meka_base::error::Result<()> {
    super::refuse_an_unusable_name("account", new_name)?;
    // Probed under a short guard, dropped before the `await` below, for the reason
    // `remove_account` gives about `ConfigFileLock`; the write asks again under its own.
    {
        let (_lock, _path, document) = open_document(directories)?;
        refuse_an_unrenameable_account(&document, name, new_name)?;
    }
    // A leftover credential under the new name would collide with the moved one, and it is a
    // secret nobody configured: refused by name rather than overwritten.
    refuse_a_leftover_credential(token_store, new_name).await?;

    // Held until the row and the file both carry the new name. A refresh in flight in another Meka
    // stores its result against the row it read, and with that row moved it finds nothing to
    // update and drops the rotated token, leaving the moved row holding a refresh token the issuer
    // has already spent.
    let Some(_refresh_guard) = token_store.try_lock_account_credential(name)? else {
        return Err(meka_base::error::MekaError::AccountRefreshing {
            account: name.to_string(),
        });
    };

    // The credential moves first, and moves back if the config write then fails, so the two never
    // disagree for longer than this function runs. The other order has no undo: a config already
    // renamed makes the second half unrepeatable.
    token_store
        .rename_account_credential(name, new_name)
        .await?;
    if let Err(error) = rename_account_under_lock(name, new_name, directories) {
        if let Err(undo) = token_store.rename_account_credential(new_name, name).await {
            tracing::warn!(
                "failed to move the credential back to '{name}': {undo}; log in again with `meka \
                 account login {name}`"
            );
        }
        return Err(error);
    }
    tracing::info!("renamed account '{name}' to '{new_name}'");
    Ok(())
}

/// Refuse a rename that names no account or takes a name in use.
///
/// Asked twice by `rename_account`, of the file as it stands each time, because an `account add`
/// taking the new name can land between the probe and the write.
fn refuse_an_unrenameable_account(
    document: &toml_edit::DocumentMut,
    name: &str,
    new_name: &str,
) -> meka_base::error::Result<()> {
    let accounts = table_names(document, "accounts");
    if !accounts.iter().any(|account| account == name) {
        return Err(super::refusal(meka_base::text::unknown_name(
            "account", name, &accounts,
        )));
    }
    if accounts.iter().any(|account| account == new_name) {
        return Err(super::refusal(format!(
            "an account named '{new_name}' already exists"
        )));
    }
    Ok(())
}

/// Rename `[accounts.<name>]` and repoint every profile on it, as one critical section: `_lock` is
/// held to the end, and the document is read under it rather than carried over from
/// `rename_account`'s probe. No `await` inside, for the reason `remove_account` gives about
/// `ConfigFileLock`.
fn rename_account_under_lock(
    name: &str,
    new_name: &str,
    directories: &Directories,
) -> meka_base::error::Result<()> {
    let (_lock, path, mut document) = open_document(directories)?;
    refuse_an_unrenameable_account(&document, name, new_name)?;
    rename_table_entry(&mut document, "accounts", name, new_name)?;
    for profile in profiles_on_account(&document, name) {
        if let Some(item) = document
            .get_mut("profiles")
            .and_then(|item| item.as_table_like_mut())
            .and_then(|profiles| profiles.get_mut(&profile))
            .and_then(|item| item.as_table_like_mut())
            .and_then(|profile| profile.get_mut("account"))
        {
            repoint_name(item, new_name);
        }
    }
    meka_base::fs::write_file_atomic(&path, &document.to_string())?;
    Ok(())
}

/// Rename `[<section>.<name>]` to `[<section>.<new_name>]` where it stands. A header table's place
/// in the file and the comments above it travel with the table itself, not with the key, so taking
/// the entry out and putting it back under the new key moves nothing else; an inline spelling has
/// no position to keep, and its entry lands at the end.
///
/// Shared with `profile.rs`, which renames under `[profiles]` the same way.
pub(super) fn rename_table_entry(
    document: &mut toml_edit::DocumentMut,
    section: &str,
    name: &str,
    new_name: &str,
) -> meka_base::error::Result<()> {
    let table = document
        .get_mut(section)
        .and_then(|item| item.as_table_like_mut())
        .ok_or_else(|| super::refusal(format!("no `[{section}]` table in config.toml")))?;
    let item = table
        .remove(name)
        .ok_or_else(|| super::refusal(format!("no `[{section}.{name}]` table in config.toml")))?;
    table.insert(new_name, item);
    Ok(())
}

/// Point a name-valued key at `name`, keeping whatever comment sat beside the old value.
pub(super) fn repoint_name(item: &mut toml_edit::Item, name: &str) {
    let decor = item.as_value().map(|value| value.decor().clone());
    let mut value = toml_edit::Value::from(name);
    if let Some(decor) = decor {
        *value.decor_mut() = decor;
    }
    *item = toml_edit::Item::Value(value);
}

/// Every account as either listing shows it, with whether a credential is stored under its name.
pub(crate) async fn account_views(
    token_store: &TokenStore,
    accounts: &std::collections::BTreeMap<String, config::AccountConfig>,
) -> meka_base::error::Result<Vec<crate::view::AccountView>> {
    let mut views: Vec<crate::view::AccountView> = Vec::with_capacity(accounts.len());
    for (name, account) in accounts {
        // The error arm is its own answer, not a "no". `load_account_credential` fails on a row it
        // cannot deserialize, and reporting that as "never logged in" sends the user to `meka
        // account login`, which writes a new credential over a row they were never told was
        // corrupt.
        let authenticated = match token_store.load_account_credential(name).await {
            Ok(Some(_)) => "yes",
            Ok(None) => "no",
            Err(error) => {
                tracing::warn!("failed to read the stored credential for '{name}': {error}");
                "unreadable"
            }
        };
        views.push(crate::view::AccountView::new(name, account, authenticated));
    }
    Ok(views)
}

/// Account names holding a stored credential that no configured account claims.
///
/// A credential is keyed by account name and nothing deletes it when the `[accounts.<name>]` block
/// goes away by hand, so an API key or OAuth refresh token can outlive its account indefinitely.
/// This diff is the only thing that can name one, and `account list` is where a name is worth
/// something: `meka account remove <name>` then clears it.
///
/// Safe to compute here only because the caller already failed on an unreadable config. An empty
/// account map that came from a config Meka could not parse would report every credential in the
/// database as an orphan.
pub(crate) async fn orphaned_accounts(
    token_store: &TokenStore,
    accounts: &std::collections::BTreeMap<String, config::AccountConfig>,
) -> meka_base::error::Result<Vec<String>> {
    Ok(token_store
        .list_credential_accounts()
        .await?
        .into_iter()
        .filter(|account| !accounts.contains_key(account))
        .collect())
}

/// The backend `value` names, or the refusal naming the ones Meka has.
pub fn validate_backend(value: &str) -> meka_base::error::Result<config::Backend> {
    value.parse::<config::Backend>().map_err(super::refusal)
}

/// How a backend proves who it is: an interactive OAuth flow, or a key the user pastes.
///
/// Named apart from the CLI's `acquire_credential` so the flow can be asked about without running
/// a login. An exhaustive match over [`config::Backend`], so a backend added there and forgotten
/// here fails to build rather than panicking at the credential step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialKind {
    /// A Claude subscription login, against Anthropic's authorization server.
    ClaudeLogin,
    /// A ChatGPT subscription login, against OpenAI's.
    ChatGptLogin,
    /// A Google AI subscription login, against Google's.
    GoogleAiLogin,
    /// A key the user supplies, for any endpoint the backend's protocol reaches.
    ApiKey,
}

/// Which flow acquires this backend's credential, naming the *specific* login rather than "OAuth".
///
/// The distinction is load-bearing: the subscription flows use different client ids, scopes and
/// callback handling, and they are not interchangeable. The variant carries the vendor so the match
/// decides it: one `OAuth` variant with the vendor picked by a string test inside the dispatch arm
/// would let another OAuth backend silently receive OpenAI's login while still satisfying a test
/// that only asserted *some* kind existed.
pub fn credential_kind(backend: config::Backend) -> CredentialKind {
    match backend {
        config::Backend::ClaudeSubscription => CredentialKind::ClaudeLogin,
        config::Backend::ChatGptSubscription => CredentialKind::ChatGptLogin,
        config::Backend::GoogleAiSubscription => CredentialKind::GoogleAiLogin,
        config::Backend::AnthropicMessages
        | config::Backend::GeminiInteractions
        | config::Backend::OpenAiChatCompletions
        | config::Backend::OpenAiResponses => CredentialKind::ApiKey,
    }
}

/// Returns the lock alongside the document so a caller cannot read, mutate and write without
/// holding it: the whole point is that the read and the write are one critical section, and a
/// separate `lock_config_file()` call would be a step someone eventually forgets.
///
/// Shared with `profile.rs`, which edits the same file under the same lock.
pub(super) fn open_document(
    directories: &Directories,
) -> meka_base::error::Result<(
    config::ConfigFileLock,
    std::path::PathBuf,
    toml_edit::DocumentMut,
)> {
    let lock = config::lock_config_file(directories).map_err(|error| {
        meka_base::error::MekaError::io(format!("failed to lock config: {error}"))
    })?;
    let path = directories.config_file().ok_or_else(|| {
        meka_base::error::MekaError::io("failed to determine the config directory")
    })?;
    // Only a genuinely absent file starts from empty. Treating *any* read failure as "" turns
    // "I couldn't read your config" into "your config is blank", and the caller writes that blank
    // document straight back over the real file: one non-UTF-8 byte or a mode-000 file, and
    // `account remove` truncates config.toml to nothing, accounts and MCP servers included. The
    // one opener for every editor of the raw document, `meka mcp`'s included.
    let contents = match std::fs::read_to_string(&path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => {
            return Err(meka_base::error::MekaError::io(format!(
                "failed to read config at {}: {}",
                path.display(),
                error
            )));
        }
    };
    let document = contents
        .parse::<toml_edit::DocumentMut>()
        .map_err(|error| {
            meka_base::error::MekaError::Config(format!("failed to parse config: {error}"))
        })?;
    Ok((lock, path, document))
}

/// Borrow `[<section>]` as a real (header) table, creating it implicit if absent. Without this,
/// auto-vivifying `document[section][name]` produces an *inline* table, which renders the whole
/// block on one line.
///
/// A section that is present but written some other way is refused, not replaced. Both spellings
/// deserialize, so a listing and the duplicate guard see the same entries either way; treating "not
/// a header table" as "absent" would overwrite the lot. `profiles = { work = … }` plus one `meka
/// profile add home` would leave a file naming only `home`, silently and with exit 0.
pub(super) fn ensure_section_table<'a>(
    document: &'a mut toml_edit::DocumentMut,
    section: &str,
) -> meka_base::error::Result<&'a mut toml_edit::Table> {
    if document.get(section).is_none() {
        let mut table = toml_edit::Table::new();
        // Implicit so the parent emits `[<section>.<name>]` headers rather than a bare
        // `[<section>]`.
        table.set_implicit(true);
        document[section] = toml_edit::Item::Table(table);
    }
    document
        .get_mut(section)
        .and_then(|item| item.as_table_mut())
        .ok_or_else(|| {
            super::refusal(format!(
                "`{section}` in config.toml is not a section; spell each entry as its own \
                 `[{section}.<name>]` section"
            ))
        })
}

/// The names under `[<section>]`, whichever way the section is spelled.
///
/// `as_table_like` rather than `as_table` because an inline `accounts = { … }` deserializes and so
/// is a config Meka runs on; a probe that could not see it would report entries as absent while
/// they are in the file.
pub(super) fn table_names(document: &toml_edit::DocumentMut, section: &str) -> Vec<String> {
    document
        .get(section)
        .and_then(|item| item.as_table_like())
        .map(|table| table.iter().map(|(name, _)| name.to_string()).collect())
        .unwrap_or_default()
}

/// Refuse a write that leaves `config.toml` unreadable, before the file is touched, and hand back
/// the parsed result for the caller's own checks.
///
/// `before` is what the file said when the lock was taken. The reparse covers the whole document,
/// so an unrelated defect anywhere in it would otherwise be reported as something this command
/// did; asking whether it already failed is the difference between naming the line the user must
/// fix and blaming an edit that had nothing to do with it. It stays a refusal either way, because
/// writing on top of a file Meka cannot read would strand the rest of its contents.
pub(super) fn reparse_after_edit(
    before: &str,
    after: &str,
) -> meka_base::error::Result<config::ConfigFile> {
    toml::from_str(after).map_err(|error| {
        if toml::from_str::<config::ConfigFile>(before).is_err() {
            super::refusal(format!(
                "config.toml already fails to parse, so this is not what broke it: {error}"
            ))
        } else {
            super::refusal(format!("that change makes config.toml unreadable: {error}"))
        }
    })
}

/// Insert `[accounts.<name>]` into `document`. Pure mutation so it can be unit-tested without
/// touching the filesystem.
fn upsert_account_document(
    document: &mut toml_edit::DocumentMut,
    account: &NewAccount<'_>,
) -> meka_base::error::Result<()> {
    let mut table = toml_edit::Table::new();
    // Written in [`config::AccountConfig`]'s canonical order. An unset setting is left out rather
    // than written at its default, so the account records only what the user actually chose and a
    // later change to a default reaches existing accounts.
    table.insert("backend", toml_edit::value(account.backend.name()));
    if let Some(url) = account.base_url {
        table.insert("base_url", toml_edit::value(url));
    }
    if let Some(url) = account.settings.oauth_token_url.as_deref() {
        table.insert("oauth_token_url", toml_edit::value(url));
    }
    if let Some(client_id) = account.settings.client_id.as_deref() {
        table.insert("client_id", toml_edit::value(client_id));
    }
    for (key, value) in account.endpoint.stated() {
        table.insert(key, toml_edit::Item::Value(value));
    }
    // The one line that makes "every writer leaves the canonical order" true of this writer
    // whatever order the inserts above run in.
    let mut table = toml_edit::Item::Table(table);
    config::sort_account_keys(&mut table);
    ensure_section_table(document, "accounts")?.insert(account.name, table);
    Ok(())
}

/// Remove `[accounts.<name>]` from `document`, answering whether there was one to remove.
fn remove_account_document(document: &mut toml_edit::DocumentMut, name: &str) -> bool {
    document
        .get_mut("accounts")
        .and_then(|item| item.as_table_like_mut())
        .and_then(|accounts| accounts.remove(name))
        .is_some()
}

/// An account as a door adds it: the `[accounts.<name>]` settings a login is made against.
pub struct NewAccount<'a> {
    pub name: &'a str,
    pub backend: config::Backend,
    pub base_url: Option<&'a str>,
    pub settings: &'a OAuthSettings,
    pub endpoint: EndpointSettings,
}

/// What an account states its endpoint takes, beside the settings a login is made against: each
/// field the endpoint takes or refuses, and the longest tool name it takes, unset for the
/// backend's default.
#[derive(Clone, Copy, Debug, Default)]
pub struct EndpointSettings {
    pub interleaved_thinking: Option<bool>,
    pub prompt_cache_key: Option<bool>,
    pub stream_usage: Option<bool>,
    pub max_tool_name_bytes: Option<usize>,
}

impl EndpointSettings {
    /// Each setting stated, with its key and its value as `config.toml` takes it, in the order the
    /// file carries them.
    fn stated(&self) -> Vec<(&'static str, toml_edit::Value)> {
        let switches = [
            ("interleaved_thinking", self.interleaved_thinking),
            ("prompt_cache_key", self.prompt_cache_key),
            ("stream_usage", self.stream_usage),
        ]
        .into_iter()
        .filter_map(|(key, value)| value.map(|value| (key, toml_edit::Value::from(value))));
        let cap = self
            .max_tool_name_bytes
            .and_then(|bytes| i64::try_from(bytes).ok())
            .map(|bytes| ("max_tool_name_bytes", toml_edit::Value::from(bytes)));
        switches.chain(cap).collect()
    }
}

/// Refuse a setting `backend` never reads: a body or a command states exactly what it means to
/// write, and a setting written and never read reads as configured while doing nothing.
pub fn refuse_inert_account_keys(account: &NewAccount<'_>) -> meka_base::error::Result<()> {
    // First, so a value the file cannot hold is refused rather than left out of what is stated.
    if let Some(bytes) = account.endpoint.max_tool_name_bytes {
        config::check_tool_name_bytes(bytes).map_err(super::refusal)?;
    }
    for (key, given) in [
        (
            "oauth_token_url",
            account.settings.oauth_token_url.is_some(),
        ),
        ("client_id", account.settings.client_id.is_some()),
    ]
    .into_iter()
    .chain(
        account
            .endpoint
            .stated()
            .into_iter()
            .map(|(key, _)| (key, true)),
    ) {
        if given && !account.backend.reads_account_key(key) {
            return Err(super::refusal(format!(
                "an account on '{backend}' never reads `{key}`; drop it",
                backend = account.backend
            )));
        }
    }
    Ok(())
}

/// What a door is handed for an account to authenticate with, by how it was come by: the one
/// thing beside the account's backend that says whether it is the backend's to take.
pub enum GivenCredential {
    /// A key the person supplies.
    ApiKey(String),
    /// A long-lived token the backend's issuer minted for the person to carry.
    Token(String),
    /// What a browser login minted.
    Login(AuthCredential),
}

impl GivenCredential {
    /// The credential as the account's row holds it. A long-lived token is an access token and
    /// nothing else: its issuer states no expiry to whoever is handed one, and nothing refreshes
    /// it.
    fn to_stored(&self) -> AuthCredential {
        match self {
            Self::ApiKey(key) => AuthCredential::ApiKey(key.clone()),
            Self::Token(token) => AuthCredential::OAuthToken {
                access_token: token.clone(),
                refresh_token: None,
                expires_at: None,
                account_id: None,
                scopes: None,
            },
            Self::Login(credential) => credential.clone(),
        }
    }
}

/// Refuse a secret of `kind` for an account on `backend`: a key where it logs in through the
/// browser, a long-lived token where its issuer mints none. Asked by a door ahead of reading the
/// secret, and by [`refuse_a_credential_of_the_wrong_kind`] of what it is handed.
pub fn refuse_a_secret_of_the_wrong_kind(
    account: &str,
    backend: config::Backend,
    kind: AccountSecretKind,
) -> meka_base::error::Result<()> {
    let taken = match kind {
        AccountSecretKind::ApiKey => !backend.is_subscription(),
        AccountSecretKind::Token => backend.takes_token(),
    };
    if taken {
        return Ok(());
    }
    Err(meka_base::error::MekaError::AccountCredentialKind {
        account: account.to_string(),
        backend: backend.name().to_string(),
        given: Some(kind),
    })
}

/// Refuse what a door was handed where `backend` does not take it: a secret of the wrong kind,
/// or a login's tokens, or nothing, for one that takes a key. `None` is allowed for a browser
/// backend, whose account may be added ahead of its login. A key is a key whichever variant
/// holds it.
fn refuse_a_credential_of_the_wrong_kind(
    account: &str,
    backend: config::Backend,
    given: Option<&GivenCredential>,
) -> meka_base::error::Result<()> {
    match given {
        Some(GivenCredential::ApiKey(_) | GivenCredential::Login(AuthCredential::ApiKey(_))) => {
            refuse_a_secret_of_the_wrong_kind(account, backend, AccountSecretKind::ApiKey)
        }
        Some(GivenCredential::Token(_)) => {
            refuse_a_secret_of_the_wrong_kind(account, backend, AccountSecretKind::Token)
        }
        Some(GivenCredential::Login(AuthCredential::OAuthToken { .. })) | None => {
            if backend.is_subscription() {
                return Ok(());
            }
            Err(meka_base::error::MekaError::AccountCredentialKind {
                account: account.to_string(),
                backend: backend.name().to_string(),
                given: None,
            })
        }
    }
}

/// Refuse a name a credential is stored under: on an add or a rename, the door has already found
/// no account of that name, so the credential is one a removed account left behind. Adopted, it
/// would be presented by an account whose backend or endpoint it was never minted for;
/// overwritten, a secret would be destroyed unasked. `meka account remove` and `DELETE
/// /v1/accounts/{name}` clear it.
pub async fn refuse_a_leftover_credential(
    token_store: &TokenStore,
    name: &str,
) -> meka_base::error::Result<()> {
    if token_store
        .list_credential_accounts()
        .await?
        .iter()
        .any(|account| account == name)
    {
        return Err(meka_base::error::MekaError::AccountCredentialLeftOver {
            account: name.to_string(),
        });
    }
    Ok(())
}

/// Refuse a `base_url` the backend cannot build its requests on, which is the provider's to say
/// ([`meka_provider::check_base_url`]). Asked where an account is added, which a
/// `POST /v1/accounts` with no credential reaches through no login, and where a login begins
/// ([`BrowserLogin::begin`]), which an account edited by hand reaches through no add: a
/// `google-ai-subscription` login would otherwise find out on the request it ends with, its code
/// spent.
fn refuse_an_unusable_base_url(
    backend: config::Backend,
    base_url: Option<&str>,
) -> meka_base::error::Result<()> {
    let Some(url) = base_url else {
        return Ok(());
    };
    meka_provider::check_base_url(backend, url).map_err(|error| super::refusal(error.to_string()))
}

/// Add `[accounts.<name>]` and store its credential: `meka account add` once it holds one, and
/// `POST /v1/accounts`, which may add a browser backend's account ahead of its login. Refused for
/// an unusable name or one in use, a credential a removed account left under the name, a setting
/// the backend never reads, a `base_url` the backend's paths cannot be appended to
/// ([`refuse_an_unusable_base_url`]), and a credential of the wrong kind. The
/// account lands before the secret, so a credential no account names is never left, and is taken
/// back out when the secret fails to store, so a failed add leaves the file as it was.
pub async fn add_account(
    account: &NewAccount<'_>,
    credential: Option<&GivenCredential>,
    token_store: &TokenStore,
    directories: &Directories,
) -> meka_base::error::Result<()> {
    let name = account.name;
    super::refuse_an_unusable_name("account", name)?;
    refuse_inert_account_keys(account)?;
    refuse_an_unusable_base_url(account.backend, account.base_url)?;
    refuse_a_credential_of_the_wrong_kind(name, account.backend, credential)?;
    // Read ahead of the lock, which is never held across an await; acted on after the duplicate
    // check below, so the refusal names what is in the way.
    let leftover = refuse_a_leftover_credential(token_store, name).await;
    {
        // `_lock` is held to the end of this block, so the read and the write are one critical
        // section, and released before the credential write awaits.
        let (_lock, path, mut document) = open_document(directories)?;
        // Asked again now that the lock is held: the prompts and the browser login a terminal
        // runs ahead of this can take minutes, and an account written in that window by another
        // `account add` or by hand would be replaced wholesale.
        if document
            .get("accounts")
            .and_then(|accounts| accounts.get(name))
            .is_some()
        {
            return Err(super::refusal(format!(
                "an account named '{name}' already exists"
            )));
        }
        leftover?;
        let before = document.to_string();
        upsert_account_document(&mut document, account)?;
        let after = document.to_string();
        reparse_after_edit(&before, &after)?;
        meka_base::fs::write_file_atomic(&path, &after)?;
    }
    if let Some(credential) = credential
        && let Err(error) = token_store
            .save_account_credential(name, &credential.to_stored())
            .await
    {
        if let Err(undo) = take_back_account(name, directories) {
            tracing::warn!(
                "failed to take '{name}' back out of config.toml after its credential failed to \
                 store: {undo}"
            );
        }
        return Err(error);
    }
    Ok(())
}

/// Take back out the account an add wrote, after its credential failed to store; left in place
/// once a profile names it, since that profile runs on it.
fn take_back_account(name: &str, directories: &Directories) -> meka_base::error::Result<()> {
    let (_lock, path, mut document) = open_document(directories)?;
    refuse_a_referenced_account(&document, name)?;
    if remove_account_document(&mut document, name) {
        meka_base::fs::write_file_atomic(&path, &document.to_string())?;
    }
    Ok(())
}

/// The account `name` in the parsed file, or the refusal naming the configured ones.
pub fn require_account<'a>(
    config_file: &'a config::ConfigFile,
    name: &str,
) -> meka_base::error::Result<&'a config::AccountConfig> {
    config_file.accounts.get(name).ok_or_else(|| {
        super::refusal(meka_base::text::unknown_name(
            "account",
            name,
            config_file.accounts.keys(),
        ))
    })
}

/// Store `credential` for the account `name`, replacing the one it has: `POST
/// /v1/accounts/{name}/login` with a key or a long-lived token, and through [`commit_login`]
/// every login. Refused for a name no account has and for a credential of the wrong kind for its
/// backend.
pub(crate) async fn store_credential(
    config_file: &config::ConfigFile,
    name: &str,
    credential: &GivenCredential,
    token_store: &TokenStore,
) -> meka_base::error::Result<()> {
    let account = require_account(config_file, name)?;
    let backend = validate_backend(&account.backend)?;
    refuse_a_credential_of_the_wrong_kind(name, backend, Some(credential))?;
    token_store
        .save_account_credential(name, &credential.to_stored())
        .await
}

/// What a login is begun against, each as the account states it or `None` for the backend's own:
/// the backend, the client and token endpoint a grant is minted under, which every later refresh
/// presents and posts to, and the endpoint a login that ends on a request to the account's own
/// sends it to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginTerms {
    backend: config::Backend,
    client_id: Option<String>,
    oauth_token_url: Option<String>,
    base_url: Option<String>,
}

impl LoginTerms {
    /// The terms `account` states now, refused for a `backend` that names none.
    pub fn of(account: &config::AccountConfig) -> meka_base::error::Result<Self> {
        Ok(Self {
            backend: validate_backend(&account.backend)?,
            client_id: account.client_id.clone(),
            oauth_token_url: account.oauth_token_url.clone(),
            base_url: account.base_url.clone(),
        })
    }

    /// The terms `account` will state once it is added: `meka account add` logs in ahead of the
    /// write, against what it is about to record.
    pub fn of_new(account: &NewAccount<'_>) -> Self {
        Self {
            backend: account.backend,
            client_id: account.settings.client_id.clone(),
            oauth_token_url: account.settings.oauth_token_url.clone(),
            base_url: account.base_url.map(str::to_string),
        }
    }

    /// The backend the login is for.
    pub const fn backend(&self) -> config::Backend {
        self.backend
    }
}

/// Store the credential a login obtained for `name`, refused when the account no longer states
/// the terms the login was begun under: renamed or removed while the person was in the browser,
/// or moved to another backend, client or token endpoint, under which the grant would die at its
/// first refresh, or to another `base_url`, which is not the endpoint the login asked.
/// `meka account login` and both of `POST /v1/accounts/{name}/login`'s.
pub async fn commit_login(
    config_file: &config::ConfigFile,
    name: &str,
    began: &LoginTerms,
    credential: &GivenCredential,
    token_store: &TokenStore,
) -> meka_base::error::Result<()> {
    if config_file
        .accounts
        .get(name)
        .is_none_or(|account| LoginTerms::of(account).ok().as_ref() != Some(began))
    {
        return Err(super::refusal(format!(
            "account '{name}' changed while its login ran; log in again"
        )));
    }
    store_credential(config_file, name, credential, token_store).await
}

/// Claude Code's long sign-in link, which names everything the login asks for and carries its
/// state: what an account with a `client_id` of its own is given, since the short link can name
/// Claude Code's client alone.
fn build_authorize_url(
    client_id: &str,
    code_challenge: &str,
    state: &str,
) -> anyhow::Result<String> {
    let mut url = reqwest::Url::parse(AUTHORIZE_URL)?;
    url.query_pairs_mut()
        .append_pair("code", "true")
        .append_pair("client_id", client_id)
        .append_pair("response_type", "code")
        .append_pair("redirect_uri", REDIRECT_URI)
        .append_pair("scope", SCOPES)
        .append_pair("code_challenge", code_challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("state", state);
    Ok(url.to_string())
}

/// Claude Code's short sign-in link for its own client, the one it prints: the origin's
/// `/oauth/authorize?`, then one number and the PKCE challenge with nothing between them. The
/// number is written in base 64 with the URL-safe alphabet, most significant digit first and no
/// leading zero; its lowest bit says which client asks, clear for Claude Code's, and bit
/// `index + 1` is set for each of [`SCOPES`] at `index` of [`SHORT_LINK_SCOPES`], which names
/// them all.
///
/// The link names no redirect and no state: the server takes the client's own redirect, and the
/// state its page shows beside the code is one it made.
fn build_short_authorize_url(code_challenge: &str) -> String {
    let number = SCOPES
        .split(' ')
        .filter_map(|scope| SHORT_LINK_SCOPES.iter().position(|named| *named == scope))
        .fold(0_u32, |number, index| number | 2 << index);
    // Twelve bits at most: the low three bytes make four digits, whose leading zeros go unwritten.
    let [_, high, middle, low] = number.to_be_bytes();
    let digits = URL_SAFE_NO_PAD.encode([high, middle, low]);
    let number = digits.trim_start_matches('A');
    format!("{SHORT_LINK_ORIGIN}/oauth/authorize?{number}{code_challenge}")
}

/// A login the person finishes in a browser, begun: the URL they open, and what completes it
/// once they have.
///
/// One flow for every subscription backend, which `meka account add`, `meka account login` and
/// `POST /v1/accounts/{name}/login` run alike and differ in only one thing, how the person's answer
/// reaches them: a line at the terminal, or a request. The PKCE verifier and the state are held
/// here from the URL to the exchange, so a request completing a login can only complete the one
/// that minted its URL.
struct BrowserLogin {
    kind: CredentialKind,
    /// The URL the person opens.
    authorization_url: String,
    code_verifier: String,
    /// What the exchange names as this login's, and what the browser brings back where the URL
    /// carried it.
    state: String,
    /// Whether the URL carries [`Self::state`]. Claude Code's short sign-in link carries none, so
    /// the state Anthropic's page shows beside the code is the server's own and says nothing of
    /// which login the code is for; the exchange's PKCE verifier still does.
    url_carries_state: bool,
    client_id: String,
    token_url: String,
    /// Where the browser is sent back to: the loopback listener for `chatgpt-subscription`, the
    /// vendor's hosted page for the other two.
    redirect_uri: String,
    /// The account's `base_url` where it states one: where a `google-ai-subscription` login asks
    /// for the account's project.
    base_url: Option<String>,
}

impl BrowserLogin {
    /// Begin a login on `terms`: minted under the account's `client_id` and against its
    /// `oauth_token_url` where it states them, for the reason `run_add` gives: a grant issued to
    /// the default client and then claimed by a custom one dies at its first refresh. Refused,
    /// ahead of the URL the person would open, for a `base_url` the backend cannot build its
    /// requests on: every login begins here, whichever door wrote the account.
    fn begin(terms: &LoginTerms) -> anyhow::Result<Self> {
        let LoginTerms {
            backend,
            client_id,
            oauth_token_url,
            base_url,
        } = terms;
        let backend = *backend;
        refuse_an_unusable_base_url(backend, base_url.as_deref())?;
        let (client_id, oauth_token_url) = (client_id.as_deref(), oauth_token_url.as_deref());
        let kind = credential_kind(backend);
        let (code_verifier, code_challenge) = generate_pkce_pair()?;
        let state = generate_state()?;
        let (client_id, token_url, redirect_uri, authorization_url, url_carries_state) = match kind
        {
            CredentialKind::ClaudeLogin => {
                let client_id = client_id.unwrap_or(DEFAULT_CLAUDE_SUBSCRIPTION_CLIENT_ID);
                let token_url = oauth_token_url.unwrap_or(DEFAULT_CLAUDE_SUBSCRIPTION_TOKEN_URL);
                // As Claude Code does: the short link for its own client, the only one that link
                // can name, and the long one for any other.
                let short = client_id == DEFAULT_CLAUDE_SUBSCRIPTION_CLIENT_ID;
                let url = if short {
                    build_short_authorize_url(&code_challenge)
                } else {
                    build_authorize_url(client_id, &code_challenge, &state)?
                };
                (client_id, token_url, REDIRECT_URI.to_string(), url, !short)
            }
            CredentialKind::ChatGptLogin => {
                let client_id = client_id.unwrap_or(DEFAULT_CHATGPT_SUBSCRIPTION_CLIENT_ID);
                let token_url = oauth_token_url.unwrap_or(CODEX_TOKEN_URL);
                let redirect_uri = format!("http://127.0.0.1:{CODEX_REDIRECT_PORT}/auth/callback");
                let url =
                    build_codex_authorize_url(client_id, &code_challenge, &state, &redirect_uri)?;
                (client_id, token_url, redirect_uri, url, true)
            }
            CredentialKind::GoogleAiLogin => {
                let client_id = client_id.unwrap_or(DEFAULT_GOOGLE_AI_SUBSCRIPTION_CLIENT_ID);
                let token_url = oauth_token_url.unwrap_or(DEFAULT_GOOGLE_AI_SUBSCRIPTION_TOKEN_URL);
                let url =
                    build_google_ai_subscription_authorize_url(client_id, &code_challenge, &state)?;
                (
                    client_id,
                    token_url,
                    GOOGLE_AI_SUBSCRIPTION_REDIRECT_URI.to_string(),
                    url,
                    true,
                )
            }
            CredentialKind::ApiKey => {
                anyhow::bail!("'{backend}' takes an API key and has no browser login")
            }
        };
        Ok(Self {
            kind,
            authorization_url,
            code_verifier,
            state,
            url_carries_state,
            client_id: client_id.to_string(),
            token_url: token_url.to_string(),
            redirect_uri,
            base_url: base_url.clone(),
        })
    }

    /// Whether the browser is sent back to a loopback listener this process can hold, so the
    /// login completes on its own when the browser runs on this machine.
    fn listens_on_loopback(&self) -> bool {
        matches!(self.kind, CredentialKind::ChatGptLogin)
    }

    /// What a pasted line is read as: the code the vendor's page shows, or the URL the browser was
    /// sent to.
    const fn paste(&self) -> Paste {
        match self.kind {
            CredentialKind::ClaudeLogin | CredentialKind::GoogleAiLogin => Paste::AuthorizationCode,
            CredentialKind::ChatGptLogin | CredentialKind::ApiKey => Paste::CallbackUrl,
        }
    }

    /// The code, and the state where the paste carries one, out of what the person pasted:
    /// Anthropic's page hands back `code#state`; Google's hands back the code, and the URL the
    /// browser was sent to carries it too; a Codex login gets the callback URL the browser was sent
    /// to, or its bare query.
    fn parse_pasted(&self, input: &str) -> anyhow::Result<(String, Option<String>)> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            anyhow::bail!("authorization code cannot be empty");
        }
        match self.kind {
            CredentialKind::ClaudeLogin => {
                let (code, state) = parse_claude_paste(trimmed)?;
                Ok((code, Some(state)))
            }
            CredentialKind::GoogleAiLogin => parse_google_ai_subscription_paste(trimmed),
            CredentialKind::ChatGptLogin | CredentialKind::ApiKey => {
                match extract_codex_paste(trimmed) {
                    CodexCallback::Match { code, state } => Ok((code, Some(state))),
                    CodexCallback::AuthError(message) => {
                        anyhow::bail!("the authorization server rejected the login: {message}")
                    }
                    CodexCallback::NotCallback | CodexCallback::Malformed(_) => anyhow::bail!(
                        "no 'code' and 'state' in that input; paste the full callback URL the \
                         browser was sent to"
                    ),
                }
            }
        }
    }

    /// Whether `state`, as the browser brought it back, is this login's: a code presented under
    /// another login's state is a code this login did not ask for. A URL that carried no state
    /// leaves none to hold the answer to.
    fn state_matches(&self, state: &str) -> bool {
        !self.url_carries_state || state == self.state
    }

    /// Exchange the code the browser brought back for the credential, refusing a state that is
    /// not this login's.
    async fn complete(&self, code: &str, state: Option<&str>) -> anyhow::Result<AuthCredential> {
        if state.is_some_and(|state| !self.state_matches(state)) {
            anyhow::bail!("OAuth state mismatch; refusing the callback");
        }
        match self.kind {
            CredentialKind::ClaudeLogin => {
                exchange_claude_code(
                    code,
                    &self.code_verifier,
                    &self.client_id,
                    &self.state,
                    &self.token_url,
                )
                .await
            }
            CredentialKind::GoogleAiLogin => {
                exchange_google_ai_subscription_code(
                    code,
                    &self.code_verifier,
                    &self.client_id,
                    &self.token_url,
                    self.base_url.as_deref(),
                )
                .await
            }
            CredentialKind::ChatGptLogin | CredentialKind::ApiKey => {
                exchange_codex_code(
                    code,
                    &self.code_verifier,
                    &self.client_id,
                    &self.redirect_uri,
                    &self.token_url,
                )
                .await
            }
        }
    }
}

/// The code and the state out of the `code#state` Anthropic's page shows, read as Claude Code
/// 2.1.337 reads a paste. What a person pastes by mistake is refused ahead of the exchange, where
/// a wrong code ends the login: a web address, the short code a browser asks for while signing
/// in, and a paste missing either half. The short sign-in link leaves this the only thing between
/// a wrong paste and the exchange, since the state it would bring back is not the login's to
/// compare.
fn parse_claude_paste(pasted: &str) -> anyhow::Result<(String, String)> {
    let lower = pasted.to_ascii_lowercase();
    if lower.contains("http://") || lower.contains("https://") || lower.contains("/magic-link#") {
        anyhow::bail!("that is a web address, not the code; paste the code the sign-in page shows");
    }
    let unseparated: String = pasted
        .chars()
        .filter(|character| !character.is_whitespace() && *character != '-')
        .collect();
    if (4..=10).contains(&unseparated.len())
        && unseparated.bytes().all(|byte| byte.is_ascii_digit())
    {
        anyhow::bail!(
            "that looks like a verification code; enter it in the browser, then paste the code \
             its last page shows"
        );
    }
    let mut halves = pasted.split('#');
    match (halves.next(), halves.next()) {
        (Some(code), Some(state)) if !code.is_empty() && !state.is_empty() => {
            Ok((code.to_string(), state.to_string()))
        }
        _ => anyhow::bail!(
            "that is not the whole code; copy all of it, the '#' in the middle included"
        ),
    }
}

/// Bind the loopback listener a `chatgpt-subscription` login is sent back to. Fails when another
/// process, or another login, holds the port.
async fn bind_codex_listener() -> std::io::Result<tokio::net::TcpListener> {
    tokio::net::TcpListener::bind(format!("127.0.0.1:{CODEX_REDIRECT_PORT}")).await
}

/// How long a login's requests have to be answered, together, once its code is in hand: the
/// exchange, and the requests a login makes after it. Bounded here because their client bounds its
/// connect alone, and a login left on a silent endpoint would outlive the lifetime that ends it.
const LOGIN_REQUESTS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// A request of a login that the server it went to rejected: the code's exchange or the refresh
/// after it at the authorization server, or the read a login ends on at the account's endpoint.
/// Told apart from every other way a login fails: what it says is the server's, which a surface
/// decides whether to relay, where a timeout or a listener's failure is Meka's own sentence.
#[derive(Debug)]
pub(crate) struct LoginRejected(anyhow::Error);

impl std::fmt::Display for LoginRejected {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(formatter)
    }
}

impl std::error::Error for LoginRejected {}

/// A request of a login that got no answer Meka can use, the exchange or one that follows it: the
/// endpoint unreachable, silent past its bound, or replying with something that is not what the
/// request asks for. Its sentence names the request wherever one request is known to be it. Told
/// apart from [`LoginRejected`] because the remedy is the endpoint's, not the person's.
#[derive(Debug)]
pub(crate) struct LoginUnanswered(anyhow::Error);

impl std::fmt::Display for LoginUnanswered {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(formatter)
    }
}

impl std::error::Error for LoginUnanswered {}

/// How a token call that was answered with something other than a token is said to have failed.
const NO_TOKEN: &str = "answered with no token Meka can read";

/// `what`, a request of a login, kept from an answer Meka can use by `error`, in a sentence that
/// names it and says `how` it failed. `error` is the cause as its source says it: a transport's
/// through [`meka_base::error::format_reqwest_error`], whose outer sentence names no cause.
fn unanswered(what: &str, how: &str, error: impl std::fmt::Display) -> LoginUnanswered {
    LoginUnanswered(anyhow::anyhow!("{what} {how}: {error}"))
}

/// Log an account in through the browser, with `prompt` as the person's side of it: `meka account
/// add` and `meka account login` at a terminal, and `POST /v1/accounts/{name}/login` on the API.
///
/// The URL is minted on `terms`, under the account's `client_id` and against its
/// `oauth_token_url` where it states them, for the reason [`BrowserLogin::begin`] gives. A
/// `chatgpt-subscription` login holds the loopback listener the browser is sent back to for
/// `callback_timeout`, raced against a pasted callback URL where the prompt reads one; when the
/// port is taken, the paste is all there is. A `claude-subscription` login takes the code
/// Anthropic's page shows, pasted, and a `google-ai-subscription` login the code Google's page
/// shows, then refreshes the token and asks the account's `base_url`, or the backend's own, for the
/// account's project. A paste that carries no code, or another login's state where this login's
/// URL carried one, is refused to the prompt and waited past.
pub async fn browser_login(
    terms: &LoginTerms,
    callback_timeout: std::time::Duration,
    prompt: &dyn LoginPrompt,
) -> anyhow::Result<AuthCredential> {
    let login = BrowserLogin::begin(terms)?;
    let listener = if login.listens_on_loopback() {
        match bind_codex_listener().await {
            Ok(listener) => Some(listener),
            // The loopback callback only works when the browser runs on this machine. On a
            // remote or headless box the redirect lands on the user's laptop instead, so a
            // prompt that reads a paste can still finish; a bind failure there degrades to
            // paste-only rather than aborting.
            Err(error) if prompt.accepts_paste() => {
                tracing::warn!(
                    "failed to bind the callback listener on 127.0.0.1:{CODEX_REDIRECT_PORT}: \
                     {error}; falling back to pasting the callback URL"
                );
                None
            }
            Err(error) => anyhow::bail!(
                "failed to bind the callback listener on 127.0.0.1:{CODEX_REDIRECT_PORT}: {error}"
            ),
        }
    } else {
        None
    };
    // A login with no listener is completed by a paste alone, read whatever the input is: the
    // one line a script pipes in is still the code.
    let pastes = listener.is_none() || prompt.accepts_paste();
    prompt.authorize_at(&login.authorization_url);
    prompt.awaiting(Completion {
        listener_seconds: listener.as_ref().map(|_| callback_timeout.as_secs()),
        paste: pastes.then(|| login.paste()),
    });
    let (code, state) = match listener {
        // The accept carries the timeout that bounds the whole wait; the paste reader parks on a
        // closed input so a non-interactive stdin can never win the race against a real callback.
        Some(listener) if pastes => tokio::select! {
            result = accept_codex_callback(listener, &login.state, callback_timeout) => {
                let (code, state) = result?;
                (code, Some(state))
            }
            result = read_paste(&login, prompt, true) => result?,
        },
        Some(listener) => {
            let (code, state) =
                accept_codex_callback(listener, &login.state, callback_timeout).await?;
            (code, Some(state))
        }
        // Bounded like the listener's wait: a login nobody completes ends, rather than holding
        // the prompt for the life of the process.
        None => {
            match tokio::time::timeout(callback_timeout, read_paste(&login, prompt, false)).await {
                Ok(result) => result?,
                Err(_elapsed) => anyhow::bail!(
                    "authorization timed out after {}s",
                    callback_timeout.as_secs()
                ),
            }
        }
    };
    match tokio::time::timeout(
        LOGIN_REQUESTS_TIMEOUT,
        login.complete(&code, state.as_deref()),
    )
    .await
    {
        Ok(exchanged) => exchanged,
        Err(_elapsed) => Err(LoginUnanswered(anyhow::anyhow!(
            "the login's requests were not answered within {}s",
            LOGIN_REQUESTS_TIMEOUT.as_secs()
        ))
        .into()),
    }
}

/// A pasted line that carries the code, read until one does: a blank line is waited past, one
/// with no code, or with another login's state where this login's URL carried one, is refused to
/// the prompt and waited past, and a closed input parks the wait while a listener may still
/// answer, else ends it.
async fn read_paste(
    login: &BrowserLogin,
    prompt: &dyn LoginPrompt,
    listening: bool,
) -> anyhow::Result<(String, Option<String>)> {
    loop {
        let line = match prompt.read_pasted_line().await {
            Err(error) => anyhow::bail!(error),
            Ok(None) if listening => std::future::pending().await,
            Ok(None) => anyhow::bail!("nothing was pasted"),
            Ok(Some(line)) => line,
        };
        if line.trim().is_empty() {
            continue;
        }
        match login.parse_pasted(&line) {
            // Refused ahead of the exchange and waited past: the code was never this login's to
            // spend, so the person can paste the right one.
            Ok((_, Some(state))) if !login.state_matches(&state) => {
                prompt.paste_refused("OAuth state mismatch; refusing the callback");
            }
            Ok(pair) => return Ok(pair),
            Err(error) => prompt.paste_refused(&error.to_string()),
        }
    }
}

#[derive(serde::Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: Option<i64>,
    /// Anthropic's OAuth token response carries the subscriber's account here; its `uuid` is what
    /// Claude Code sends as `metadata.user_id.account_uuid` on every request.
    account: Option<OAuthAccount>,
    /// The scopes granted, which a refresh of the token builds its own `scope` from.
    #[serde(
        default,
        deserialize_with = "meka_base::oauth::deserialize_stated_scope"
    )]
    scope: Option<String>,
}

#[derive(serde::Deserialize)]
struct OAuthAccount {
    uuid: String,
}

async fn exchange_claude_code(
    code: &str,
    code_verifier: &str,
    client_id: &str,
    state: &str,
    token_url: &str,
) -> anyhow::Result<AuthCredential> {
    // The provider client, so the grant goes to `token_url` and nowhere a redirect points, and
    // the reply is read under the same bound as every other.
    let client = meka_provider::build_http_client("claude-subscription", |builder| builder)?;
    /// The exchange's body, in Claude Code 2.1.357's key order.
    #[derive(serde::Serialize)]
    struct CodeExchange<'a> {
        grant_type: &'static str,
        code: &'a str,
        redirect_uri: &'static str,
        client_id: &'a str,
        code_verifier: &'a str,
        state: &'a str,
    }
    let token: TokenResponse = token_call(
        meka_provider::claude_token_headers(client.post(token_url)).json(&CodeExchange {
            grant_type: "authorization_code",
            code,
            redirect_uri: REDIRECT_URI,
            client_id,
            code_verifier,
            state,
        }),
        "token exchange",
    )
    .await?;
    let expires_at = token.expires_in.map(|seconds| {
        let now_millis = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_millis() as i64)
            .unwrap_or(0);
        // Saturating: a nonsense `expires_in` should read as "far future" and let the 401 correct
        // it, not overflow to a past instant and refresh on every request.
        seconds
            .checked_mul(1000)
            .map_or(i64::MAX, |millis| now_millis.saturating_add(millis))
    });

    Ok(AuthCredential::OAuthToken {
        access_token: token.access_token,
        refresh_token: token.refresh_token,
        expires_at,
        account_id: token.account.map(|account| account.uuid),
        scopes: meka_base::oauth::stated_scopes(token.scope.as_deref()),
    })
}

/// One of a login's token calls, sent and read as the answer `T`. An answer that is not one is the
/// endpoint's failure.
async fn token_call<T: serde::de::DeserializeOwned>(
    request: reqwest::RequestBuilder,
    what: &str,
) -> anyhow::Result<T> {
    let body = login_call(request, what).await?;
    Ok(serde_json::from_str(&body).map_err(|error| unanswered(what, NO_TOKEN, error))?)
}

/// One request of a login, sent, and its reply's body. A status that rejects it is the server's
/// rejection in its own words, whole, `what` naming the call: a suspended account's names the
/// reason and where to appeal. A redirect is one that names where it pointed: the client follows
/// none, and the location is the fact that corrects the account's URL. A call that got no answer
/// Meka can read is the endpoint's failure.
async fn login_call(request: reqwest::RequestBuilder, what: &str) -> anyhow::Result<String> {
    let never = tokio_util::sync::CancellationToken::new();
    let response = request.send().await.map_err(|error| {
        unanswered(
            what,
            "was not answered",
            meka_base::error::format_reqwest_error(&error),
        )
    })?;

    if response.status().is_redirection() {
        let status = response.status();
        let location = meka_base::error::redirect_location(response.headers());
        return Err(LoginRejected(anyhow::anyhow!(
            "{what} failed ({status}): the endpoint redirected to '{location}'"
        ))
        .into());
    }
    if !response.status().is_success() {
        let status = response.status();
        let body = meka_base::error::read_whole_reply(response, None, &never)
            .await
            .unwrap_or_default();
        return Err(LoginRejected(anyhow::anyhow!(
            "{what} failed ({status}): {}",
            meka_base::error::render_error_body(&body)
        ))
        .into());
    }

    Ok(meka_base::error::read_whole_reply(response, None, &never)
        .await
        .map_err(|error| unanswered(what, "was not answered whole", error))?)
}

fn build_google_ai_subscription_authorize_url(
    client_id: &str,
    code_challenge: &str,
    state: &str,
) -> anyhow::Result<String> {
    let mut url = reqwest::Url::parse(GOOGLE_AI_SUBSCRIPTION_AUTHORIZE_URL)?;
    // The Antigravity CLI 1.6.1's parameters, in the order its own sign-in link lists them.
    url.query_pairs_mut()
        .append_pair("access_type", "offline")
        .append_pair("client_id", client_id)
        .append_pair("code_challenge", code_challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("prompt", "consent")
        .append_pair("redirect_uri", GOOGLE_AI_SUBSCRIPTION_REDIRECT_URI)
        .append_pair("response_type", "code")
        .append_pair("scope", GOOGLE_AI_SUBSCRIPTION_LOGIN_SCOPE)
        .append_pair("state", state);
    Ok(url.to_string())
}

/// The code out of what the person pasted into a `google-ai-subscription` login: the code Google's
/// page shows, alone, or the URL the browser was sent to, whose query carries the code beside the
/// login's state.
fn parse_google_ai_subscription_paste(input: &str) -> anyhow::Result<(String, Option<String>)> {
    let Some((_, query)) = input.split_once('?') else {
        return Ok((input.to_string(), None));
    };
    let RedirectQuery { code, state, error } =
        read_redirect_query(query.split('#').next().unwrap_or(query));
    if let Some(error) = error {
        anyhow::bail!("the authorization server rejected the login: {error}");
    }
    let Some(code) = code else {
        anyhow::bail!(
            "no 'code' in that URL; paste the code the page shows, or the full URL the browser \
             was sent to"
        )
    };
    Ok((code, state))
}

/// Exchange a `google-ai-subscription` login's code for the credential, as the Antigravity CLI
/// 1.6.1 signs in: the exchange, at once a refresh naming the six scopes its requests are made
/// under, and then Cloud Code at `base_url`, or the backend's own, asked for the account's project,
/// which every request names. The credential is the refreshed access token beside the exchange's
/// refresh token. An account with no project is one the Antigravity CLI never set up, and Meka does
/// not onboard one.
async fn exchange_google_ai_subscription_code(
    code: &str,
    code_verifier: &str,
    client_id: &str,
    token_url: &str,
    base_url: Option<&str>,
) -> anyhow::Result<AuthCredential> {
    // The backend's own client and token calls, so the login reaches Google shaped as the backend's
    // requests are, and for the reason `exchange_claude_code` gives.
    let client = meka_provider::google_ai_subscription_http_client()?;
    /// The exchange's answer as far as a login reads it: the grant every refresh spends.
    #[derive(serde::Deserialize)]
    struct Exchanged {
        refresh_token: Option<String>,
    }
    // The form the Antigravity CLI 1.6.1 posts.
    let exchanged: Exchanged = token_call(
        meka_provider::google_ai_subscription_token_request(&client, token_url, &[
            ("client_id", client_id),
            ("client_secret", GOOGLE_AI_SUBSCRIPTION_CLIENT_SECRET),
            ("code", code),
            ("code_verifier", code_verifier),
            ("grant_type", "authorization_code"),
            ("redirect_uri", GOOGLE_AI_SUBSCRIPTION_REDIRECT_URI),
            ("scope", GOOGLE_AI_SUBSCRIPTION_EXCHANGE_SCOPE),
        ]),
        "Google AI subscription token exchange",
    )
    .await?;
    let Some(refresh_token) = exchanged.refresh_token else {
        return Err(LoginUnanswered(anyhow::anyhow!(
            "the token exchange answered with no refresh token"
        ))
        .into());
    };
    // The client refreshes at once and makes every later call with what that returns. The login
    // does the same, so the project is read with the token a request will carry, and the credential
    // is the one the backend's own refresh would have made of the answer.
    let refreshed: meka_provider::GoogleAiSubscriptionRefreshResponse = token_call(
        meka_provider::google_ai_subscription_refresh_request(
            &client,
            token_url,
            client_id,
            &refresh_token,
        ),
        "Google AI subscription token refresh",
    )
    .await?;

    let project = login_call(
        meka_provider::google_ai_subscription_project_request(
            &client,
            base_url,
            &refreshed.access_token,
        )
        .map_err(|error| LoginUnanswered(error.into()))?,
        "Google AI subscription project read",
    )
    .await?;
    let project = meka_provider::google_ai_subscription_project_in(&project)
        .map_err(|error| LoginUnanswered(error.into()))?;
    if project.is_none() {
        anyhow::bail!(
            "the account has no Cloud Code project; sign in with the Antigravity CLI once to set \
             it up, then log in again"
        );
    }

    Ok(refreshed.into_credential(refresh_token))
}

fn build_codex_authorize_url(
    client_id: &str,
    code_challenge: &str,
    state: &str,
    redirect_uri: &str,
) -> anyhow::Result<String> {
    let mut url = reqwest::Url::parse(CODEX_AUTHORIZE_URL)?;
    // Codex 0.180.0's parameters, in the order its own sign-in link lists them.
    url.query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", client_id)
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("code_challenge", code_challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("state", state)
        .append_pair("scope", CODEX_SCOPES)
        .append_pair("id_token_add_organizations", "true")
        .append_pair("codex_cli_simplified_flow", "true")
        .append_pair(
            "originator",
            meka_provider::openai::subscription::ORIGINATOR,
        );
    Ok(url.to_string())
}

/// Wait on the loopback listener for the browser to be sent back under this login's
/// `expected_state`, answering it a page, and give the code and state it carried; refuses after
/// `timeout`, and on an authorization the server rejected. A callback under another state, a stale
/// tab or another login's browser, is answered a refusal and the wait goes on, ahead of the
/// exchange, so the code this login asked for is still waited on. The page claims no success: the
/// exchange comes after, and may still fail.
async fn accept_codex_callback(
    listener: tokio::net::TcpListener,
    expected_state: &str,
    timeout: std::time::Duration,
) -> anyhow::Result<(String, String)> {
    use tokio::io::AsyncWriteExt;

    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            anyhow::bail!("authorization timed out after {}s", timeout.as_secs());
        }
        let (mut stream, _) = match tokio::time::timeout(remaining, listener.accept()).await {
            Ok(Ok(pair)) => pair,
            Ok(Err(error)) => {
                anyhow::bail!("failed to accept the OAuth callback connection: {error}")
            }
            Err(_) => anyhow::bail!("authorization timed out after {}s", timeout.as_secs()),
        };

        let buffer = match meka_base::oauth::read_callback_request(&mut stream, deadline).await {
            None => anyhow::bail!("authorization timed out after {}s", timeout.as_secs()),
            Some(meka_base::oauth::CallbackRequest::Abandoned) => continue,
            Some(meka_base::oauth::CallbackRequest::Oversized) => {
                if let Err(error) = stream
                    .write_all(b"HTTP/1.1 431 Request Header Fields Too Large\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await {
                    tracing::debug!("failed to answer the callback client: {error}");
                }
                continue;
            }
            Some(meka_base::oauth::CallbackRequest::Head(buffer)) => buffer,
        };

        let request = String::from_utf8_lossy(&buffer);
        match parse_codex_callback_query(&request) {
            CodexCallback::Match { state, .. } if state != expected_state => {
                tracing::warn!("OAuth state mismatch; refusing the callback");
                let body = b"<!DOCTYPE html><html><body>\
                    <h1>Authorization refused</h1>\
                    <p>This callback is not the login Meka is waiting for.</p>\
                    </body></html>";
                let response = format!(
                    "HTTP/1.1 400 Bad Request\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                if let Err(error) = stream.write_all(response.as_bytes()).await {
                    tracing::debug!("failed to answer the callback client: {error}");
                }
                if let Err(error) = stream.write_all(body).await {
                    tracing::debug!("failed to answer the callback client: {error}");
                }
                continue;
            }
            CodexCallback::Match { code, state } => {
                let body = b"<!DOCTYPE html><html><body>\
                    <h1>Return to Meka</h1>\
                    <p>The authorization was received; Meka is completing the login. \
                    You can close this tab.</p>\
                    </body></html>";
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                if let Err(error) = stream.write_all(response.as_bytes()).await {
                    tracing::debug!("failed to answer the callback client: {error}");
                }
                if let Err(error) = stream.write_all(body).await {
                    tracing::debug!("failed to answer the callback client: {error}");
                }
                return Ok((code, state));
            }
            CodexCallback::NotCallback => {
                if let Err(error) = stream
                    .write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await
                {
                    tracing::debug!("failed to answer the callback client: {error}");
                }
                continue;
            }
            // An error or a missing code ends the login only when it is this login's answer: under
            // another state, or none, it is anyone's to send.
            CodexCallback::Malformed(_) | CodexCallback::AuthError(_)
                if meka_base::oauth::callback_state(&request).as_deref()
                    != Some(expected_state) =>
            {
                tracing::warn!("OAuth callback without this login's state; still waiting");
                if let Err(error) = stream
                    .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await {
                    tracing::debug!("failed to answer the callback client: {error}");
                }
                continue;
            }
            CodexCallback::Malformed(message) => {
                if let Err(error) = stream
                    .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await {
                    tracing::debug!("failed to answer the callback client: {error}");
                }
                anyhow::bail!(message);
            }
            CodexCallback::AuthError(message) => {
                if let Err(error) = stream
                    .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await {
                    tracing::debug!("failed to answer the callback client: {error}");
                }
                anyhow::bail!("the authorization server rejected the login: {message}");
            }
        }
    }
}

enum CodexCallback {
    Match { code: String, state: String },
    NotCallback,
    Malformed(String),
    AuthError(String),
}

fn parse_codex_callback_query(request: &str) -> CodexCallback {
    let Some(first_line) = request.lines().next() else {
        return CodexCallback::Malformed("empty HTTP request".to_string());
    };
    let Some(path) = first_line.split_whitespace().nth(1) else {
        return CodexCallback::Malformed("malformed HTTP request line".to_string());
    };
    let (path_component, query_string) = path.split_once('?').unwrap_or((path, ""));
    if !path_component.eq_ignore_ascii_case("/auth/callback") {
        return CodexCallback::NotCallback;
    }
    if query_string.is_empty() {
        return CodexCallback::Malformed("no query parameters in callback URL".to_string());
    }
    code_state_from_query(query_string)
}

/// What the query of a redirect back from an authorization server carries, percent-decoded.
struct RedirectQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

/// The `code`, `state` and `error` of a redirect's `query`: one reader for every login that takes
/// the URL the browser was sent to.
fn read_redirect_query(query: &str) -> RedirectQuery {
    let mut read = RedirectQuery {
        code: None,
        state: None,
        error: None,
    };
    // `form_urlencoded` rather than a hand-rolled split, for the reason given at the matching site
    // in `mcp::auth`: a redirect query is form-encoded, so `+` is a space and decoding it as a
    // literal `+` corrupts any value that contains one.
    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        let decoded = value.into_owned();
        match key.as_ref() {
            "code" => read.code = Some(decoded),
            "state" => read.state = Some(decoded),
            "error" => read.error = Some(decoded),
            _ => {}
        }
    }
    read
}

/// Extract `(code, state)` from a URL query string (percent-decoded). Shared by the loopback
/// callback and the pasted-URL fallback so both validate identically. An `error` param wins over
/// `code`/`state`, so an explicit authorization denial surfaces as [`CodexCallback::AuthError`].
fn code_state_from_query(query: &str) -> CodexCallback {
    let RedirectQuery { code, state, error } = read_redirect_query(query);
    if let Some(message) = error {
        return CodexCallback::AuthError(message);
    }
    match (code, state) {
        (Some(code), Some(state)) => CodexCallback::Match { code, state },
        _ => CodexCallback::Malformed("callback missing 'code' or 'state' parameter".to_string()),
    }
}

/// Parse a manually pasted callback URL, or a bare `code=...&state=...` query. Accepts the full URL
/// the browser tried to load: strips any `#fragment` and takes the substring after the first `?`.
fn extract_codex_paste(input: &str) -> CodexCallback {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return CodexCallback::Malformed("no callback URL pasted".to_string());
    }
    let before_hash = trimmed.split('#').next().unwrap_or(trimmed);
    let query = match before_hash.split_once('?') {
        Some((_, query)) => query,
        None => before_hash,
    };
    code_state_from_query(query)
}

async fn exchange_codex_code(
    code: &str,
    code_verifier: &str,
    client_id: &str,
    redirect_uri: &str,
    token_url: &str,
) -> anyhow::Result<AuthCredential> {
    // The form Codex 0.180.0 posts: its members in its order, encoded as a form encodes them.
    let body = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("grant_type", "authorization_code")
        .append_pair("client_id", client_id)
        .append_pair("code", code)
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("code_verifier", code_verifier)
        .finish();

    // The provider client, for the reason `exchange_claude_code` gives.
    let client = meka_provider::build_http_client("chatgpt-subscription", |builder| builder)?;
    #[derive(serde::Deserialize)]
    struct CodexTokenResponse {
        id_token: Option<String>,
        access_token: String,
        refresh_token: Option<String>,
    }
    let token: CodexTokenResponse = token_call(
        client
            .post(token_url)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(body),
        "Codex token exchange",
    )
    .await?;
    let account_id = token.id_token.as_deref().and_then(extract_codex_account_id);
    let expires_at = extract_jwt_expiration_millis(&token.access_token);

    Ok(AuthCredential::OAuthToken {
        access_token: token.access_token,
        refresh_token: token.refresh_token,
        expires_at,
        account_id,
        scopes: None,
    })
}

/// Decode an OpenAI id_token JWT and extract `chatgpt_account_id` from the nested
/// `https://api.openai.com/auth` claim. Returns `None` on any failure.
fn extract_codex_account_id(jwt: &str) -> Option<String> {
    let payload = jwt.split('.').nth(1)?;
    let bytes = URL_SAFE_NO_PAD.decode(payload).ok()?;
    let value: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    value
        .get("https://api.openai.com/auth")
        .and_then(|auth| auth.get("chatgpt_account_id"))
        .and_then(|id| id.as_str())
        .map(|id| id.to_string())
}

/// Decode the `exp` claim of a JWT (seconds) and return millis, or `None` if missing/malformed.
fn extract_jwt_expiration_millis(jwt: &str) -> Option<i64> {
    let payload = jwt.split('.').nth(1)?;
    let bytes = URL_SAFE_NO_PAD.decode(payload).ok()?;
    let value: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    // Saturating, as the Claude exchange's `expires_in` is: a nonsense `exp` from the token
    // endpoint reads as far future and lets the 401 correct it, rather than wrapping to a past
    // instant that expires the credential at once.
    Some(value.get("exp")?.as_i64()?.saturating_mul(1000))
}

#[cfg(test)]
mod tests;
