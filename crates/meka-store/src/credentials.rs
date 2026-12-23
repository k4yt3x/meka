//! Account and MCP credentials: the `account_credentials` and `mcp_credentials` tables, behind
//! [`TokenStore`], and the wait for another process's refresh of one ([`await_credential_lock`]).

use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::*;

/// An account's credential as the row holds it, with the version the row was at.
///
/// The version is the row's `updated_at`, the same value
/// [`TokenStore::account_credential_version`] answers, and it is what a refresh presents to
/// [`TokenStore::replace_account_credential`] as "the row I read". It stands in for the
/// credential's bytes so the swap does not depend on how `serde` happens to spell a value this
/// build reads back out.
#[derive(Debug, Clone)]
pub struct StoredCredential {
    pub credential: AuthCredential,
    pub version: String,
}

/// What became of a compare-and-swap on an account's stored credential.
///
/// No equality derive: comparing credentials is not something callers should be doing, and
/// [`AuthCredential`]'s own `Debug` redacts, so this stays printable without leaking a token.
#[derive(Debug, Clone)]
pub enum CredentialWrite {
    /// The row was still at the version this write was derived from, and now holds the new value.
    Stored,
    /// Something else wrote first. This is what the row holds now.
    ///
    /// Newer in *write order*, which is the only thing this type knows and less than it sounds: it
    /// is neither necessarily unexpired nor necessarily the same kind of credential. Whether it is
    /// worth switching to is the caller's question (see
    /// `meka_provider::credential::is_worth_adopting`), and retrying is never the answer, because
    /// the value this write was derived from is gone.
    Superseded(Box<StoredCredential>),
    /// The account has no stored credential at all: removed while this write was in flight.
    /// Re-creating it would resurrect an account the user just disconnected.
    Gone,
}
/// Which kind of secret a `mcp_credentials` row holds, and therefore how its `secret` column is to
/// be read.
///
/// Stored rather than inferred from the value's shape. Sniffing would make every reader depend on
/// what rmcp's serialization happens to look like this week, which is a fact about someone else's
/// system and would go stale with nothing to notice.
///
/// Three variants rather than "secret or not", because a server can hold two at once and they are
/// not interchangeable: a confidential `auth = "oauth"` client keeps its long-lived
/// [`Self::ClientSecret`] *and* the [`Self::OAuth`] bundle obtained with it, and a token refresh
/// must rewrite only the second. That is what `(server_name, kind)` keys the table on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpCredentialKind {
    /// A static token sent verbatim as `Authorization: Bearer <token>`. It *is* the credential:
    /// nothing is exchanged for it and Meka never rewrites it.
    Bearer,
    /// The client half of an OAuth client's identity, presented to an authorization server to
    /// obtain an access token. Long-lived, and Meka never rewrites it either.
    ClientSecret,
    /// An rmcp OAuth bundle, obtained by the authorization-code flow and refreshed in place by the
    /// adapter. The only kind Meka itself rewrites.
    OAuth,
}
impl McpCredentialKind {
    /// Every kind, in the order the names sort.
    pub(crate) const ALL: [Self; 3] = [Self::Bearer, Self::ClientSecret, Self::OAuth];

    /// The stored discriminator. Values are part of the schema, so they are written out here rather
    /// than derived from the variant names, which are free to be renamed.
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Bearer => "bearer",
            Self::ClientSecret => "client_secret",
            Self::OAuth => "oauth",
        }
    }

    /// What to call this kind when telling the user about it. Deliberately not [`Self::name`]:
    /// that one is a schema value and must not drift to suit a sentence.
    pub fn label(self) -> &'static str {
        match self {
            Self::Bearer => "bearer token",
            Self::ClientSecret => "client secret",
            Self::OAuth => "OAuth tokens",
        }
    }
}
impl std::fmt::Display for McpCredentialKind {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.name())
    }
}
impl From<meka_base::error::McpSecretKind> for McpCredentialKind {
    fn from(secret: meka_base::error::McpSecretKind) -> Self {
        match secret {
            meka_base::error::McpSecretKind::Bearer => Self::Bearer,
            meka_base::error::McpSecretKind::ClientSecret => Self::ClientSecret,
        }
    }
}
impl std::str::FromStr for McpCredentialKind {
    type Err = String;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        Self::ALL
            .iter()
            .copied()
            .find(|kind| kind.name() == value)
            .ok_or_else(|| {
                format!(
                    "'{value}' is not a credential kind. Supported: {}",
                    Self::ALL
                        .iter()
                        .map(|kind| kind.name())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            })
    }
}
/// The credential tables of the store, handed out by [`Store::token_store`].
#[derive(Clone)]
pub struct TokenStore {
    pub(super) connection: Arc<Connection>,
    /// What a credential's `updated_at` reads.
    pub(super) clock: meka_base::clock::Clock,
    /// Where the per-account credential locks live, shared with the session locks because they are
    /// the same kind of thing: a claim one process makes on a name, released by the OS when it
    /// exits. See [`TokenStore::try_lock_account_credential`].
    pub(super) lock_dir: PathBuf,
    /// Keeps an in-memory store's lock directory alive for as long as any handle on that store is,
    /// exactly as [`Store`] does. Without it a `TokenStore` outliving its store would
    /// be locking files under a directory that had already been removed.
    pub(super) _ephemeral_lock_dir: Option<Arc<EphemeralLockDir>>,
}
impl TokenStore {
    /// How many times each MCP server's credentials have changed, by any process's write, a token
    /// refresh aside: what a running manager entry records when it is built, so a host serving
    /// the installation can tell a server whose credential changed under it from one running the
    /// credential it was built with. A server never written is absent, which reads as zero.
    pub async fn mcp_credential_generations(
        &self,
    ) -> Result<std::collections::HashMap<String, u64>> {
        self.connection
            .call(|connection| -> rusqlite::Result<_> {
                let mut statement = connection
                    .prepare("SELECT server, generation FROM mcp_credential_generations")?;
                let generations = statement
                    .query_map([], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
                    })?
                    .map(|row| {
                        row.map(|(server, generation)| {
                            (server, u64::try_from(generation).unwrap_or(0))
                        })
                    })
                    .collect::<rusqlite::Result<std::collections::HashMap<String, u64>>>()?;
                Ok(generations)
            })
            .await
            .map_err(|error| {
                MekaError::Database(format!(
                    "failed to read MCP credential generations: {error}"
                ))
            })
    }

    /// Try to take the lock that serializes one account's credential rotation across processes.
    /// `None` means another Meka is already refreshing that account.
    ///
    /// Separate from the session locks beside it because the thing being protected is different: a
    /// session lock says who owns a conversation, this says who is allowed to spend a refresh
    /// token. Two processes refreshing the same account both present the token the other is about
    /// to invalidate, and against an issuer with a reuse window both succeed, leaving the
    /// database holding the *older* of the two, superseded, with the next launch getting
    /// `invalid_grant` and nothing naming why.
    ///
    /// The account name is hashed rather than used directly: it is a TOML table key with no charset
    /// rule behind it, so `[accounts."a/b"]` would otherwise name a path. A readable prefix is
    /// kept so an operator listing the directory can see what these files are.
    pub fn try_lock_account_credential(&self, account: &str) -> Result<Option<FileLock>> {
        try_lock_file(&self.credential_lock_path(ACCOUNT_LOCK_PREFIX, account))
    }

    /// [`Self::try_lock_account_credential`] for an MCP server's OAuth bundle, which a refresh
    /// rotates the same way: two processes on one server would each spend the refresh token the
    /// other is about to.
    pub fn try_lock_mcp_credential(&self, server: &str) -> Result<Option<FileLock>> {
        try_lock_file(&self.credential_lock_path(MCP_LOCK_PREFIX, server))
    }

    /// The lock file for one credential, under `prefix`: the name hashed, since neither an account
    /// nor a server name has a charset rule that keeps it a file name, with a readable part kept so
    /// an operator listing the directory can see what the file is.
    fn credential_lock_path(&self, prefix: &str, name: &str) -> std::path::PathBuf {
        use sha2::{Digest, Sha256};
        let digest = Sha256::digest(name.as_bytes());
        let readable: String = name
            .chars()
            .filter(|character| character.is_ascii_alphanumeric() || *character == '-')
            .take(24)
            .collect();
        self.lock_dir.join(format!(
            "{prefix}{readable}-{:x}.lock",
            // The digest's leading four bytes, short enough that the name stays readable; the
            // readable part beside it keeps a collision to names that also agree on it. Rendered
            // by `{:x}`, which drops leading zeros, so this is up to eight hex digits.
            digest
                .iter()
                .take(4)
                .fold(0u32, |word, &byte| (word << 8) | u32::from(byte))
        ))
    }

    /// Load the stored credential (API key or OAuth bundle) for an account, keyed by the
    /// user-chosen account name. The credential is stored as a serialized [`AuthCredential`].
    pub async fn load_account_credential(&self, account: &str) -> Result<Option<AuthCredential>> {
        Ok(self
            .load_account_credential_versioned(account)
            .await?
            .map(|stored| stored.credential))
    }

    /// [`Self::load_account_credential`] with the row's version, for a reader that will later
    /// offer a replacement derived from what it read.
    pub async fn load_account_credential_versioned(
        &self,
        account: &str,
    ) -> Result<Option<StoredCredential>> {
        let account = account.to_string();
        let row: Option<(String, String)> = self
            .connection
            .call(move |connection| -> rusqlite::Result<_> {
                let result = connection.query_row(
                    "SELECT credentials_json, updated_at FROM account_credentials WHERE account = ?1",
                    rusqlite::params![account],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                );
                match result {
                    Ok(row) => Ok(Some(row)),
                    Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
                    Err(error) => Err(error),
                }
            })
            .await
            .map_err(|error| {
                MekaError::Database(format!("failed to load account credential: {error}"))
            })?;

        match row {
            Some((json, version)) => {
                let credential = serde_json::from_str(&json).map_err(|error| {
                    MekaError::Database(format!(
                        "failed to parse stored account credential: {error}"
                    ))
                })?;
                Ok(Some(StoredCredential {
                    credential,
                    version,
                }))
            }
            None => Ok(None),
        }
    }

    /// Leave the account's row in place holding a credential no reader can parse, as a damaged
    /// store does.
    #[cfg(any(test, feature = "testing"))]
    pub async fn damage_account_credential_for_test(&self, account: &str) -> Result<()> {
        let account = account.to_string();
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                connection.execute(
                    "UPDATE account_credentials SET credentials_json = '{' WHERE account = ?1",
                    rusqlite::params![account],
                )
            })
            .await
            .map(|_| ())
            .map_err(|error| {
                MekaError::Database(format!("failed to damage account credential: {error}"))
            })
    }

    /// A value that changes whenever an account's stored credential does, without reading the
    /// credential.
    ///
    /// For a holder that built something *from* a credential and needs to know whether the thing it
    /// built is still the right one. `meka_provider::ProviderRegistry` is the caller: it keeps
    /// a built provider for reuse, and the writer that supersedes the credential is usually
    /// another process (`meka account login` while `meka serve` runs), so a push cannot reach
    /// it. Comparing this against the value the provider was built from is the whole check.
    ///
    /// `None` for an account with no stored credential, which is a distinct answer from any
    /// version: a memo built while one existed must not survive `meka account remove`.
    ///
    /// The row's `updated_at` rather than a digest of the credential, because the point is to avoid
    /// pulling a secret into memory for a comparison. Every writer here stamps it
    /// ([`Self::save_account_credential`], [`Self::replace_account_credential`]), so a write the
    /// value of which happens to be unchanged still moves it, and the cost is a rebuild rather than
    /// a wrong answer.
    pub async fn account_credential_version(&self, account: &str) -> Result<Option<String>> {
        let account = account.to_string();
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                let result = connection.query_row(
                    "SELECT updated_at FROM account_credentials WHERE account = ?1",
                    rusqlite::params![account],
                    |row| row.get::<_, String>(0),
                );
                match result {
                    Ok(version) => Ok(Some(version)),
                    Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
                    Err(error) => Err(error),
                }
            })
            .await
            .map_err(|error| {
                MekaError::Database(format!(
                    "failed to read account credential version: {error}"
                ))
            })
    }

    /// Replace an account's credential only if the stored one is still what the caller derived its
    /// new value from.
    ///
    /// This is the door a *refresh* goes through, and the reason it is a compare-and-swap is that a
    /// refresh is not an assignment: it is a value computed from the old one, over a network round
    /// trip long enough for something else to have written. Two of those somethings are real. Two
    /// Meka processes refreshing at once both present the same refresh token, and against an issuer
    /// with a reuse window *both* succeed, so a blind upsert leaves the database holding whichever
    /// finished last, which is the token the issuer has already superseded, and the next launch
    /// gets `invalid_grant` with nothing naming why. And a `meka account login` completing during
    /// a slow refresh is simply overwritten, silently, by a credential minted before it.
    ///
    /// Returns [`CredentialWrite::Superseded`] with what the row holds now, so the caller can
    /// decide whether to switch to it. Newer in write order is not the same as usable; see
    /// `meka_provider::credential::is_worth_adopting`.
    ///
    /// Keyed on the row's version, its `updated_at`, which every writer here stamps, rather than
    /// on the stored JSON. Comparing the bytes would re-serialize the value this build read back
    /// out, so the first field added to [`AuthCredential`] would make every row written before it
    /// unswappable: `serde` fills the new field on the way in and writes it on the way out, and no
    /// refresh would land again until the user signed in afresh.
    pub async fn replace_account_credential(
        &self,
        account: &str,
        expected_version: &str,
        credential: &AuthCredential,
    ) -> Result<CredentialWrite> {
        let json = serde_json::to_string(credential).map_err(|error| {
            MekaError::Database(format!("failed to serialize account credential: {error}"))
        })?;
        let now = self.clock.now().to_rfc3339();
        let account_for_db = account.to_string();
        let expected_version = expected_version.to_string();
        let changed = self
            .connection
            .call(move |connection| -> rusqlite::Result<_> {
                connection.execute(
                    "UPDATE account_credentials SET credentials_json = ?3, updated_at = ?4 \
                     WHERE account = ?1 AND updated_at = ?2",
                    rusqlite::params![account_for_db, expected_version, json, now],
                )
            })
            .await
            .map_err(|error| {
                MekaError::Database(format!("failed to save account credential: {error}"))
            })?;
        if changed == 1 {
            return Ok(CredentialWrite::Stored);
        }
        // Zero rows means the row moved, or that there is no row at all: an account whose
        // credential was deleted mid-refresh. Both are "somebody else decided what this account
        // holds", and in neither case may a token minted from a superseded one be written back.
        match self.load_account_credential_versioned(account).await? {
            Some(current) => Ok(CredentialWrite::Superseded(Box::new(current))),
            None => Ok(CredentialWrite::Gone),
        }
    }

    /// Persist (or replace) the credential for an account, keyed by account name.
    ///
    /// The unconditional door, for a caller whose credential is not derived from a stored one: a
    /// fresh `meka account login` or `account add`, where overwriting whatever is there is the
    /// point. A refresh wants [`Self::replace_account_credential`].
    pub async fn save_account_credential(
        &self,
        account: &str,
        credential: &AuthCredential,
    ) -> Result<()> {
        let account = account.to_string();
        let json = serde_json::to_string(credential).map_err(|error| {
            MekaError::Database(format!("failed to serialize account credential: {error}"))
        })?;
        let now = self.clock.now().to_rfc3339();
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                connection.execute(
                    "INSERT INTO account_credentials (account, credentials_json, updated_at) \
                     VALUES (?1, ?2, ?3) \
                     ON CONFLICT(account) DO UPDATE SET \
                         credentials_json = excluded.credentials_json, \
                         updated_at = excluded.updated_at",
                    rusqlite::params![account, json, now],
                )?;
                Ok(())
            })
            .await
            .map_err(|error| {
                MekaError::Database(format!("failed to save account credential: {error}"))
            })
    }

    /// Remove the stored credential for an account (used by `account remove`).
    pub async fn delete_account_credential(&self, account: &str) -> Result<()> {
        let account = account.to_string();
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                connection.execute(
                    "DELETE FROM account_credentials WHERE account = ?1",
                    rusqlite::params![account],
                )?;
                Ok(())
            })
            .await
            .map_err(|error| {
                MekaError::Database(format!("failed to delete account credential: {error}"))
            })
    }

    /// Move an account's stored credential to a new name, for `account rename`. An account with
    /// no credential moves nothing, which is not an error: the rename is of the account.
    pub async fn rename_account_credential(&self, account: &str, new_account: &str) -> Result<()> {
        let account = account.to_string();
        let new_account = new_account.to_string();
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                connection.execute(
                    "UPDATE account_credentials SET account = ?2 WHERE account = ?1",
                    rusqlite::params![account, new_account],
                )?;
                Ok(())
            })
            .await
            .map_err(|error| {
                MekaError::Database(format!("failed to rename account credential: {error}"))
            })
    }

    /// Every account name that has a stored credential, sorted.
    ///
    /// Credentials are keyed by account name and nothing enforces that the name still exists in
    /// `config.toml`: deleting an `[accounts.<name>]` block by hand leaves its API key or OAuth
    /// refresh token here indefinitely. Without this query the leftover cannot be named, so it
    /// cannot be reported or removed; `meka account list` diffs the result against the configured
    /// accounts.
    pub async fn list_credential_accounts(&self) -> Result<Vec<String>> {
        self.connection
            .call(|connection| -> rusqlite::Result<_> {
                let mut statement = connection
                    .prepare("SELECT account FROM account_credentials ORDER BY account")?;
                let accounts = statement
                    .query_map([], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<String>>>()?;
                Ok(accounts)
            })
            .await
            .map_err(|error| {
                MekaError::Database(format!("failed to list account credentials: {error}"))
            })
    }

    /// One server's stored secret of `kind`, with the endpoint it was stored for, or `None`.
    ///
    /// Matching on `kind` as well as the name is what makes "this server has no bearer" and "this
    /// server has an OAuth bundle" different answers, rather than handing an OAuth blob to a caller
    /// that would read it as a token.
    pub async fn load_mcp_credentials(
        &self,
        server_name: &str,
        kind: McpCredentialKind,
    ) -> Result<Option<McpCredential>> {
        let server_name = server_name.to_string();
        let kind = kind.name();
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                let result = connection.query_row(
                    "SELECT secret, endpoint FROM mcp_credentials WHERE server = ?1 AND kind = ?2",
                    rusqlite::params![server_name, kind],
                    |row| {
                        Ok(McpCredential {
                            secret: row.get(0)?,
                            endpoint: row.get(1)?,
                        })
                    },
                );

                match result {
                    Ok(credential) => Ok(Some(credential)),
                    Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
                    Err(error) => Err(error),
                }
            })
            .await
            .map_err(|error| {
                MekaError::Database(format!("failed to load MCP credentials: {error}"))
            })
    }

    /// Replace an MCP server's credentials only if the stored ones are still the ones the caller
    /// last read. Returns whether the write landed.
    ///
    /// The same compare-and-swap as [`Self::replace_account_credential`], for the same reason: two
    /// Meka processes refreshing one server's OAuth token both write, and a blind upsert leaves the
    /// database holding whichever finished last rather than the one the issuer considers current.
    /// It arbitrates less here because rmcp owns the refresh and hands this adapter only a
    /// `load`/`save` pair, so the losing process keeps using its own token for the rest of its run.
    /// What it does guarantee is that the *stored* credential is never moved backwards, which is
    /// what the next process to start will load.
    ///
    /// Scoped to the `oauth` row because that is the only kind anything refreshes. A bearer and a
    /// client secret are written once by the user and read thereafter, so a compare-and-swap over
    /// them would arbitrate a race that cannot happen.
    pub async fn replace_mcp_credentials(
        &self,
        server_name: &str,
        expected_json: &str,
        json: &str,
    ) -> Result<bool> {
        let server_name = server_name.to_string();
        let expected_json = expected_json.to_string();
        let json = json.to_string();
        let now = self.clock.now().to_rfc3339();
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                connection.execute(
                    "UPDATE mcp_credentials SET secret = ?3, updated_at = ?4 \
                     WHERE server = ?1 AND secret = ?2 AND kind = 'oauth'",
                    rusqlite::params![server_name, expected_json, json, now],
                )
            })
            .await
            .map(|changed| changed == 1)
            .map_err(|error| {
                MekaError::Database(format!("failed to save MCP credentials: {error}"))
            })
    }

    /// Persist (or replace) one of an MCP server's secrets unconditionally, bound to `endpoint`,
    /// the one a connect presents it to, for a caller whose value is not derived from a stored
    /// one: `meka mcp add` / `login` reading from stdin, and the interactive authorization flow
    /// depositing its first bundle.
    ///
    /// The conflict target is the whole key, so writing one kind leaves the server's other kinds
    /// untouched. That is what lets a confidential client hold its client secret while its OAuth
    /// bundle is replaced.
    pub async fn save_mcp_credentials(
        &self,
        server_name: &str,
        kind: McpCredentialKind,
        secret: &str,
        endpoint: &str,
    ) -> Result<()> {
        let server_name = server_name.to_string();
        let kind = kind.name();
        let secret = secret.to_string();
        let endpoint = endpoint.to_string();
        let now = self.clock.now().to_rfc3339();

        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                let transaction = connection.transaction()?;
                // The same secret for the same endpoint again is no write: the row, its time and
                // the count stay.
                let changed = transaction.execute(
                    "INSERT INTO mcp_credentials (server, kind, secret, updated_at, endpoint)
                     VALUES (?1, ?2, ?3, ?4, ?5)
                     ON CONFLICT(server, kind) DO UPDATE SET
                         secret = excluded.secret,
                         updated_at = excluded.updated_at,
                         endpoint = excluded.endpoint
                     WHERE mcp_credentials.secret != excluded.secret
                        OR mcp_credentials.endpoint != excluded.endpoint",
                    rusqlite::params![server_name, kind, secret, now, endpoint],
                )?;
                count_a_write(&transaction, &server_name, changed)?;
                transaction.commit()
            })
            .await
            .map_err(|error| {
                MekaError::Database(format!("failed to save MCP credentials: {error}"))
            })
    }

    /// Drop just one of a server's secrets.
    ///
    /// `meka mcp login` clears the OAuth row before running the flow, so a stale bundle cannot be
    /// picked up mid-authorization. It must leave the other kinds alone: a confidential client's
    /// `client_secret` is an *input* to the flow it is about to run, and clearing everything would
    /// delete the credential the login needs to succeed.
    pub async fn clear_mcp_credentials_of_kind(
        &self,
        server_name: &str,
        kind: McpCredentialKind,
    ) -> Result<()> {
        let server_name = server_name.to_string();
        let kind = kind.name();
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                let transaction = connection.transaction()?;
                let changed = transaction.execute(
                    "DELETE FROM mcp_credentials WHERE server = ?1 AND kind = ?2",
                    rusqlite::params![server_name, kind],
                )?;
                count_a_write(&transaction, &server_name, changed)?;
                transaction.commit()
            })
            .await
            .map_err(|error| {
                MekaError::Database(format!("failed to clear MCP credentials: {error}"))
            })
    }

    /// Drop every secret this server has, whatever kind. `meka mcp logout` and `remove`.
    pub async fn clear_mcp_credentials(&self, server_name: &str) -> Result<()> {
        let server_name = server_name.to_string();
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                let transaction = connection.transaction()?;
                let changed = transaction.execute(
                    "DELETE FROM mcp_credentials WHERE server = ?1",
                    rusqlite::params![server_name],
                )?;
                count_a_write(&transaction, &server_name, changed)?;
                transaction.commit()
            })
            .await
            .map_err(|error| {
                MekaError::Database(format!("failed to clear MCP credentials: {error}"))
            })
    }

    /// Whether this server has a stored credential at all, whatever kind.
    ///
    /// `meka mcp remove` asks this rather than loading, because it is about to delete every kind
    /// and only needs to know there is something to delete. Loading with a guessed kind would make
    /// a server that authenticates the other way look like a name that does not exist.
    pub async fn has_mcp_credentials(&self, server_name: &str) -> Result<bool> {
        let server_name = server_name.to_string();
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                let count: i64 = connection.query_row(
                    "SELECT COUNT(*) FROM mcp_credentials WHERE server = ?1",
                    rusqlite::params![server_name],
                    |row| row.get(0),
                )?;
                Ok(count > 0)
            })
            .await
            .map_err(|error| {
                MekaError::Database(format!("failed to look up MCP credentials: {error}"))
            })
    }

    /// Every MCP server name that has a stored credential of any kind, sorted.
    ///
    /// The counterpart to [`Self::list_credential_accounts`], and stale for the same reason:
    /// deleting an `[[mcp.servers]]` entry by hand strands its secret here. `meka mcp list` diffs
    /// the result against the configured servers.
    ///
    /// Kind-agnostic on purpose: an orphaned bearer is exactly as much of a leak as an orphaned
    /// OAuth bundle, and the report exists to name what is still lying around.
    pub async fn list_mcp_credential_servers(&self) -> Result<Vec<String>> {
        self.connection
            .call(|connection| -> rusqlite::Result<_> {
                // DISTINCT because the table is keyed by `(server_name, kind)`: a confidential
                // OAuth client holds two rows and a bearer beside them would make three, and this
                // answers "which servers have a secret", not "how many secrets are there".
                let mut statement = connection
                    .prepare("SELECT DISTINCT server FROM mcp_credentials ORDER BY server")?;
                let servers = statement
                    .query_map([], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<String>>>()?;
                Ok(servers)
            })
            .await
            .map_err(|error| {
                MekaError::Database(format!("failed to list MCP credentials: {error}"))
            })
    }
}
/// How long to wait for another process's refresh of the same credential: past the refresh's own
/// timeout and its write, so a slow holder is waited out rather than raced. Racing it posts the
/// refresh token the holder is spending, which an issuer rejects as reused, and the rejection reads
/// as a dead login while the holder has just stored a live one.
pub(crate) const CREDENTIAL_LOCK_WAIT: Duration =
    Duration::from_secs(meka_base::oauth::REFRESH_TIMEOUT.as_secs() + 5);
/// Wait, briefly, for exclusive use of an account's credential across processes.
///
/// `None` means the wait ran out or the lock could not be asked for at all. The caller proceeds
/// either way: this reduces contention, it does not establish correctness.
pub async fn await_credential_lock(
    store: &TokenStore,
    account: &str,
) -> Option<meka_base::fs::FileLock> {
    await_lock(account, || store.try_lock_account_credential(account)).await
}

/// [`await_credential_lock`] for an MCP server's OAuth bundle.
pub async fn await_mcp_credential_lock(
    store: &TokenStore,
    server: &str,
) -> Option<meka_base::fs::FileLock> {
    await_lock(server, || store.try_lock_mcp_credential(server)).await
}

/// The wait under both: `try_lock` until it hands a lock over or [`CREDENTIAL_LOCK_WAIT`] passes.
async fn await_lock(
    name: &str,
    try_lock: impl Fn() -> Result<Option<meka_base::fs::FileLock>>,
) -> Option<meka_base::fs::FileLock> {
    let deadline = tokio::time::Instant::now() + CREDENTIAL_LOCK_WAIT;
    loop {
        match try_lock() {
            Ok(Some(lock)) => return Some(lock),
            Ok(None) => {}
            // Not "someone has it" but "we could not ask": an unwritable lock directory, or
            // descriptors exhausted. Retrying would not help and refusing to refresh would be
            // worse than refreshing unserialized, so stop waiting and let the swap arbitrate.
            Err(error) => {
                tracing::debug!("failed to take the credential lock for '{name}': {error}");
                return None;
            }
        }
        if tokio::time::Instant::now() >= deadline {
            tracing::debug!(
                "another process has been refreshing '{name}' for {CREDENTIAL_LOCK_WAIT:?}; going ahead"
            );
            return None;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}
/// Count a write of `server`'s credentials in the transaction that makes it, so the count and the
/// write land together: [`TokenStore::mcp_credential_generations`]. A statement that changed no
/// row, a clear of nothing or the same secret again, is not counted, or the server it names would
/// be restarted for a change that is not one.
fn count_a_write(
    transaction: &rusqlite::Transaction<'_>,
    server: &str,
    changed_rows: usize,
) -> rusqlite::Result<()> {
    if changed_rows == 0 {
        return Ok(());
    }
    transaction.execute(
        "INSERT INTO mcp_credential_generations (server, generation) VALUES (?1, 1)
         ON CONFLICT(server) DO UPDATE SET generation = generation + 1",
        rusqlite::params![server],
    )?;
    Ok(())
}
/// One stored MCP secret and the endpoint it was stored for: the server's URL in the canonical
/// form a connect compares, empty for one no server claims.
#[derive(Clone)]
pub struct McpCredential {
    pub secret: String,
    pub endpoint: String,
}

impl std::fmt::Debug for McpCredential {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("McpCredential")
            .field("secret", &"<redacted>")
            .field("endpoint", &self.endpoint)
            .finish()
    }
}

/// What an account authenticates with, as the `account_credentials` row serializes it. Each of a
/// token's optional fields is left out of the row when it has nothing, so a row without one is a
/// shape this build writes.
#[derive(Clone, Serialize, Deserialize)]
pub enum AuthCredential {
    ApiKey(String),
    OAuthToken {
        access_token: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        refresh_token: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expires_at: Option<i64>,
        /// The account the bearer token belongs to, as each subscription names it:
        /// `chatgpt-subscription` reads `chatgpt_account_id` out of the id_token JWT and sends it
        /// as `ChatGPT-Account-ID`; `claude-subscription` takes the token response's account UUID
        /// and sends it in `metadata.user_id`; `google-ai-subscription` sends none and keeps none.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account_id: Option<String>,
        /// The scopes the issuer last said the token carries, in its order, and `None` when it
        /// named none. `claude-subscription` records them, since its refresh names the scopes it
        /// asks for; `chatgpt-subscription`, whose refresh names none, records none;
        /// `google-ai-subscription` records them and reads none back, since its refresh names the
        /// client's own six whatever the token carries.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scopes: Option<Vec<String>>,
    },
}
/// Hand-written so a credential cannot reach a log through a `{:?}` on any struct that holds one.
///
/// The derived impl prints the bearer token verbatim, and a provider struct is exactly the kind of
/// thing that ends up inside a `tracing::debug!` or an error's `{:?}`. Lengths are kept because
/// they are what a "wrong key pasted" diagnosis needs.
impl std::fmt::Debug for AuthCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ApiKey(key) => f
                .debug_tuple("ApiKey")
                .field(&format_args!("[REDACTED len={}]", key.len()))
                .finish(),
            Self::OAuthToken {
                access_token,
                refresh_token,
                expires_at,
                account_id,
                scopes,
            } => f
                .debug_struct("OAuthToken")
                .field(
                    "access_token",
                    &format_args!("[REDACTED len={}]", access_token.len()),
                )
                .field(
                    "refresh_token",
                    &refresh_token
                        .as_ref()
                        .map(|token| format_args!("[REDACTED len={}]", token.len()).to_string()),
                )
                .field("expires_at", expires_at)
                .field("account_id", account_id)
                .field("scopes", scopes)
                .finish(),
        }
    }
}

#[cfg(test)]
mod tests;
