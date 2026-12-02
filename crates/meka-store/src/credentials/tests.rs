use super::*;

/// Each write of a server's credentials counts, in the database, so a host can tell an entry
/// built before one whichever process made it; a token refresh does not count, or every
/// refresh would restart the server it refreshed.
#[tokio::test]
async fn credential_writes_are_counted_per_server_and_a_refresh_is_not() {
    let directory = tempfile::tempdir().expect("a directory for the store");
    let path = directory.path().join("meka.db");
    let store = Store::open(
        &path,
        &Default::default(),
        meka_base::clock::Clock::system(),
    )
    .await
    .expect("open");
    let tokens = store.token_store();
    let generation = |generations: std::collections::HashMap<String, u64>, server: &str| {
        generations.get(server).copied().unwrap_or(0)
    };
    assert_eq!(
        generation(
            tokens.mcp_credential_generations().await.expect("read"),
            "exa"
        ),
        0
    );
    tokens
        .save_mcp_credentials(
            "exa",
            McpCredentialKind::OAuth,
            r#"{"access_token":"a"}"#,
            "https://srv.example/mcp",
        )
        .await
        .expect("save");
    assert!(
        tokens
            .replace_mcp_credentials("exa", r#"{"access_token":"a"}"#, r#"{"access_token":"b"}"#)
            .await
            .expect("refresh"),
        "the refresh matched"
    );
    tokens
        .clear_mcp_credentials_of_kind("exa", McpCredentialKind::OAuth)
        .await
        .expect("clear");
    tokens
        .clear_mcp_credentials("exa")
        .await
        .expect("clear all");
    // None of these changes a row: nothing is left to clear, and the bearer is stored once.
    tokens
        .clear_mcp_credentials("exa")
        .await
        .expect("clear nothing");
    for _ in 0..2 {
        tokens
            .save_mcp_credentials(
                "other",
                McpCredentialKind::Bearer,
                "same",
                "https://srv.example/mcp",
            )
            .await
            .expect("save the same bearer");
    }
    let another = Store::open(
        &path,
        &Default::default(),
        meka_base::clock::Clock::system(),
    )
    .await
    .expect("a second handle, as another process holds");
    let generations = another
        .token_store()
        .mcp_credential_generations()
        .await
        .expect("read");
    assert_eq!(
        generation(generations.clone(), "exa"),
        2,
        "the save and the clear count, the refresh and the clears of nothing do not, and \
             another handle reads it"
    );
    assert_eq!(
        generation(generations, "other"),
        1,
        "the same secret stored again is one write"
    );
}

#[tokio::test]
async fn mcp_credentials_round_trip() {
    let store = Store::for_test().await;
    let token_store = store.token_store();

    assert!(
        token_store
            .load_mcp_credentials("srv", crate::McpCredentialKind::OAuth)
            .await
            .expect("load absent")
            .is_none(),
        "no credentials should exist yet"
    );

    token_store
        .save_mcp_credentials(
            "srv",
            crate::McpCredentialKind::OAuth,
            r#"{"tokens":{"access_token":"at1"}}"#,
            "https://srv.example/mcp",
        )
        .await
        .expect("save");
    assert_eq!(
        token_store
            .load_mcp_credentials("srv", crate::McpCredentialKind::OAuth)
            .await
            .expect("load")
            .map(|stored| stored.secret)
            .as_deref(),
        Some(r#"{"tokens":{"access_token":"at1"}}"#)
    );

    // Upsert: second save replaces the first.
    token_store
        .save_mcp_credentials(
            "srv",
            crate::McpCredentialKind::OAuth,
            r#"{"tokens":{"access_token":"at2"}}"#,
            "https://srv.example/mcp",
        )
        .await
        .expect("save again");
    assert_eq!(
        token_store
            .load_mcp_credentials("srv", crate::McpCredentialKind::OAuth)
            .await
            .expect("load")
            .map(|stored| stored.secret)
            .as_deref(),
        Some(r#"{"tokens":{"access_token":"at2"}}"#)
    );

    token_store
        .clear_mcp_credentials("srv")
        .await
        .expect("clear");
    assert!(
        token_store
            .load_mcp_credentials("srv", crate::McpCredentialKind::OAuth)
            .await
            .expect("load after clear")
            .is_none()
    );
}

#[tokio::test]
async fn mcp_credentials_are_scoped_per_server() {
    let store = Store::for_test().await;
    let token_store = store.token_store();
    token_store
        .save_mcp_credentials(
            "a",
            crate::McpCredentialKind::OAuth,
            "alpha",
            "https://srv.example/mcp",
        )
        .await
        .expect("save a");
    token_store
        .save_mcp_credentials(
            "b",
            crate::McpCredentialKind::OAuth,
            "beta",
            "https://srv.example/mcp",
        )
        .await
        .expect("save b");
    token_store
        .clear_mcp_credentials("a")
        .await
        .expect("clear a");
    assert!(
        token_store
            .load_mcp_credentials("a", crate::McpCredentialKind::OAuth)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        token_store
            .load_mcp_credentials("b", crate::McpCredentialKind::OAuth)
            .await
            .unwrap()
            .map(|stored| stored.secret)
            .as_deref(),
        Some("beta")
    );
}

/// One server is one name in the listing, however many secrets it holds.
///
/// The listing is a set of server names, and the composite key makes it tempting to forget
/// that: a confidential OAuth client has two rows, and `meka mcp list` would name it twice in
/// the orphaned-credential report, which reads as two different strandings to clean up.
#[tokio::test]
async fn a_server_with_several_kinds_is_listed_once() {
    use crate::McpCredentialKind;

    let store = Store::for_test().await;
    let token_store = store.token_store();
    for kind in [
        McpCredentialKind::Bearer,
        McpCredentialKind::ClientSecret,
        McpCredentialKind::OAuth,
    ] {
        token_store
            .save_mcp_credentials("api", kind, "not-a-real-secret", "https://srv.example/mcp")
            .await
            .expect("save");
    }
    token_store
        .save_mcp_credentials(
            "docs",
            McpCredentialKind::OAuth,
            "not-a-real-secret",
            "https://srv.example/mcp",
        )
        .await
        .expect("save");

    assert_eq!(
        token_store
            .list_mcp_credential_servers()
            .await
            .expect("list"),
        vec!["api".to_string(), "docs".to_string()],
        "three kinds on one server is still one name"
    );
}

/// The case `PRIMARY KEY (server_name, kind)` exists for.
///
/// A confidential `auth = "oauth"` client holds two secrets at once: the long-lived client
/// secret it authenticates *with*, and the bundle it obtained. Refreshing the bundle must not
/// touch the secret. Under a `server_name`-only key these collide, and the server would work
/// until its first token refresh and fail from then on.
#[tokio::test]
async fn one_server_holds_a_client_secret_and_an_oauth_bundle_at_once() {
    use crate::McpCredentialKind;

    let store = Store::for_test().await;
    let token_store = store.token_store();

    token_store
        .save_mcp_credentials(
            "api",
            McpCredentialKind::ClientSecret,
            "cs-not-a-real-secret",
            "https://srv.example/mcp",
        )
        .await
        .expect("save client secret");
    token_store
        .save_mcp_credentials(
            "api",
            McpCredentialKind::OAuth,
            r#"{"access_token":"at1"}"#,
            "https://srv.example/mcp",
        )
        .await
        .expect("save bundle");

    // A refresh: rmcp's adapter compare-and-swaps the bundle it last read.
    assert!(
        token_store
            .replace_mcp_credentials(
                "api",
                r#"{"access_token":"at1"}"#,
                r#"{"access_token":"at2"}"#,
            )
            .await
            .expect("refresh"),
        "the refresh should have matched the stored bundle"
    );

    assert_eq!(
        token_store
            .load_mcp_credentials("api", McpCredentialKind::OAuth)
            .await
            .expect("load bundle")
            .map(|stored| stored.secret)
            .as_deref(),
        Some(r#"{"access_token":"at2"}"#),
        "the refresh should have moved the bundle"
    );
    assert_eq!(
        token_store
            .load_mcp_credentials("api", McpCredentialKind::ClientSecret)
            .await
            .expect("load client secret")
            .map(|stored| stored.secret)
            .as_deref(),
        Some("cs-not-a-real-secret"),
        "the refresh must not have touched the client secret"
    );
}

/// The two strings a kind carries answer to different masters: `name` is schema and must
/// never move, `label` is prose and is free to. Printing the schema token where the prose
/// belongs is the drift worth pinning, since it reads as almost right.
#[test]
fn a_kind_says_one_thing_to_the_schema_and_another_to_the_user() {
    use crate::McpCredentialKind;

    for (kind, stored, shown) in [
        (McpCredentialKind::Bearer, "bearer", "bearer token"),
        (
            McpCredentialKind::ClientSecret,
            "client_secret",
            "client secret",
        ),
        (McpCredentialKind::OAuth, "oauth", "OAuth tokens"),
    ] {
        assert_eq!(kind.name(), stored, "the stored discriminator moved");
        assert_eq!(kind.label(), shown, "the label the user reads moved");
        assert_ne!(
            kind.label(),
            kind.name(),
            "a label that is the schema value is a schema token leaking into the UI"
        );
    }
}

/// `mcp login` clears before authorizing, and must clear only what it is about to replace.
#[tokio::test]
async fn clearing_one_kind_leaves_the_others() {
    use crate::McpCredentialKind;

    let store = Store::for_test().await;
    let token_store = store.token_store();
    for (kind, secret) in [
        (McpCredentialKind::Bearer, "bearer-not-a-real-token"),
        (McpCredentialKind::ClientSecret, "cs-not-a-real-secret"),
        (McpCredentialKind::OAuth, r#"{"access_token":"at1"}"#),
    ] {
        token_store
            .save_mcp_credentials("api", kind, secret, "https://srv.example/mcp")
            .await
            .expect("save");
    }

    token_store
        .clear_mcp_credentials_of_kind("api", McpCredentialKind::OAuth)
        .await
        .expect("clear oauth");

    assert!(
        token_store
            .load_mcp_credentials("api", McpCredentialKind::OAuth)
            .await
            .expect("load oauth")
            .is_none()
    );
    assert!(
        token_store
            .load_mcp_credentials("api", McpCredentialKind::Bearer)
            .await
            .expect("load bearer")
            .is_some(),
        "clearing the OAuth bundle must leave the bearer"
    );
    assert!(
        token_store
            .load_mcp_credentials("api", McpCredentialKind::ClientSecret)
            .await
            .expect("load client secret")
            .is_some(),
        "clearing the OAuth bundle must leave the client secret, which the login needs"
    );
    assert!(
        token_store
            .has_mcp_credentials("api")
            .await
            .expect("has any after clearing one kind"),
        "two kinds remain, so the server still has credentials"
    );
}

#[tokio::test]
async fn oauth_token_round_trip_preserves_all_fields() {
    let store = Store::for_test().await;
    let token_store = store.token_store();

    let credential = AuthCredential::OAuthToken {
        access_token: "access-1".to_string(),
        refresh_token: Some("refresh-1".to_string()),
        expires_at: Some(1_700_000_000_000),
        account_id: Some("account-abc".to_string()),
        scopes: Some(vec![
            "user:profile".to_string(),
            "user:inference".to_string(),
        ]),
    };

    token_store
        .save_account_credential("chatgpt-subscription", &credential)
        .await
        .expect("save");

    let loaded = token_store
        .load_account_credential("chatgpt-subscription")
        .await
        .expect("load")
        .expect("present");

    match loaded {
        AuthCredential::OAuthToken {
            access_token,
            refresh_token,
            expires_at,
            account_id,
            scopes,
        } => {
            assert_eq!(access_token, "access-1");
            assert_eq!(refresh_token.as_deref(), Some("refresh-1"));
            assert_eq!(expires_at, Some(1_700_000_000_000));
            assert_eq!(account_id.as_deref(), Some("account-abc"));
            assert_eq!(
                scopes,
                Some(vec![
                    "user:profile".to_string(),
                    "user:inference".to_string()
                ])
            );
        }
        _ => panic!("expected OAuthToken"),
    }
}

#[tokio::test]
async fn oauth_token_round_trip_account_id_optional() {
    // Claude OAuth doesn't populate `account_id`; make sure round-tripping a `None` value
    // works without losing other fields.
    let store = Store::for_test().await;
    let token_store = store.token_store();

    let credential = AuthCredential::OAuthToken {
        access_token: "claude-token".to_string(),
        refresh_token: None,
        expires_at: None,
        account_id: None,
        scopes: None,
    };

    token_store
        .save_account_credential("claude", &credential)
        .await
        .expect("save");

    let loaded = token_store
        .load_account_credential("claude")
        .await
        .expect("load");

    match loaded {
        Some(AuthCredential::OAuthToken {
            access_token,
            account_id,
            ..
        }) => {
            assert_eq!(access_token, "claude-token");
            assert!(account_id.is_none());
        }
        _ => panic!("expected OAuthToken with account_id=None"),
    }
}

/// Two providers can persist independently with different `account_id` values. This test
/// verifies the provider PK keeps chatgpt-subscription and a hypothetical future OAuth provider
/// isolated.
#[tokio::test]
async fn oauth_token_two_providers_independent() {
    let store = Store::for_test().await;
    let token_store = store.token_store();

    let codex_credential = AuthCredential::OAuthToken {
        access_token: "codex-access".to_string(),
        refresh_token: Some("codex-refresh".to_string()),
        expires_at: Some(2_000_000_000_000),
        account_id: Some("workspace-1".to_string()),
        scopes: None,
    };
    let claude_credential = AuthCredential::OAuthToken {
        access_token: "claude-access".to_string(),
        refresh_token: Some("claude-refresh".to_string()),
        expires_at: Some(3_000_000_000_000),
        account_id: None,
        scopes: None,
    };

    token_store
        .save_account_credential("chatgpt-subscription", &codex_credential)
        .await
        .expect("save codex");
    token_store
        .save_account_credential("claude", &claude_credential)
        .await
        .expect("save claude");

    let codex_loaded = token_store
        .load_account_credential("chatgpt-subscription")
        .await
        .expect("load codex")
        .expect("present");
    let claude_loaded = token_store
        .load_account_credential("claude")
        .await
        .expect("load claude")
        .expect("present");

    if let AuthCredential::OAuthToken { account_id, .. } = codex_loaded {
        assert_eq!(account_id.as_deref(), Some("workspace-1"));
    } else {
        panic!("expected OAuthToken");
    }
    if let AuthCredential::OAuthToken { account_id, .. } = claude_loaded {
        assert!(account_id.is_none());
    } else {
        panic!("expected OAuthToken");
    }
}

#[tokio::test]
async fn api_key_credential_round_trip() {
    let store = Store::for_test().await;
    let token_store = store.token_store();

    let credential = AuthCredential::ApiKey("sk-secret-123".to_string());
    token_store
        .save_account_credential("personal", &credential)
        .await
        .expect("save");

    let loaded = token_store
        .load_account_credential("personal")
        .await
        .expect("load")
        .expect("present");

    match loaded {
        AuthCredential::ApiKey(key) => assert_eq!(key, "sk-secret-123"),
        _ => panic!("expected ApiKey"),
    }
}

#[tokio::test]
async fn delete_account_credential_removes_entry() {
    let store = Store::for_test().await;
    let token_store = store.token_store();

    token_store
        .save_account_credential("work", &AuthCredential::ApiKey("key".to_string()))
        .await
        .expect("save");
    token_store
        .delete_account_credential("work")
        .await
        .expect("delete");

    assert!(
        token_store
            .load_account_credential("work")
            .await
            .expect("load")
            .is_none(),
        "credential must be gone after delete"
    );
    // Deleting a missing profile is a no-op, not an error.
    token_store
        .delete_account_credential("work")
        .await
        .expect("delete missing is a no-op");
}

/// A refresh may only replace the credential it was derived from.
///
/// Two Meka processes refreshing at once both present the same refresh token, and against an
/// issuer with a reuse window both succeed. A blind upsert leaves the database holding
/// whichever refresh finished last, which is the token the issuer has already superseded, and
/// the symptom arrives at the *next* launch as `invalid_grant` with nothing naming the cause.
/// The loser adopts the winner's credential instead, so the store and the issuer agree.
#[tokio::test]
async fn a_refresh_cannot_overwrite_a_credential_it_did_not_read() {
    let store = Store::for_test().await;
    let token_store = store.token_store();
    let original = AuthCredential::ApiKey("original".to_string());
    token_store
        .save_account_credential("work", &original)
        .await
        .expect("save");

    let original_version = token_store
        .load_account_credential_versioned("work")
        .await
        .expect("load")
        .expect("stored")
        .version;

    // The winner: the row is still at the version it read, so its write lands.
    let winner = AuthCredential::ApiKey("winner".to_string());
    match token_store
        .replace_account_credential("work", &original_version, &winner)
        .await
        .expect("swap")
    {
        CredentialWrite::Stored => {}
        other => panic!("expected the first write to land, got {other:?}"),
    }

    // The loser: derived from the same version, which the row has moved past.
    let loser = AuthCredential::ApiKey("loser".to_string());
    match token_store
        .replace_account_credential("work", &original_version, &loser)
        .await
        .expect("swap")
    {
        CredentialWrite::Superseded(current) => match current.credential {
            AuthCredential::ApiKey(key) => assert_eq!(
                key, "winner",
                "the loser must be handed what the row holds, to adopt rather than retry"
            ),
            other => panic!("expected an ApiKey, got {other:?}"),
        },
        other => panic!("expected the second write to be refused, got {other:?}"),
    }

    match token_store
        .load_account_credential("work")
        .await
        .expect("load")
        .expect("still stored")
    {
        AuthCredential::ApiKey(key) => assert_eq!(key, "winner"),
        other => panic!("expected an ApiKey, got {other:?}"),
    }
}

/// A profile disconnected mid-refresh must stay disconnected. Re-creating the row would put
/// back an account the user had just removed, and it would come back working.
#[tokio::test]
async fn a_refresh_does_not_resurrect_a_removed_profile() {
    let store = Store::for_test().await;
    let token_store = store.token_store();
    let original = AuthCredential::ApiKey("original".to_string());
    token_store
        .save_account_credential("work", &original)
        .await
        .expect("save");
    token_store
        .delete_account_credential("work")
        .await
        .expect("remove");

    match token_store
        .replace_account_credential(
            "work",
            "2026-01-01T00:00:00+00:00",
            &AuthCredential::ApiKey("new".into()),
        )
        .await
        .expect("swap")
    {
        CredentialWrite::Gone => {}
        other => panic!("expected the write to find nothing to replace, got {other:?}"),
    }
    assert!(
        token_store
            .load_account_credential("work")
            .await
            .expect("load")
            .is_none(),
        "the profile must stay removed"
    );
}

/// The swap is keyed on the row's version, not on how the credential happens to be spelled.
/// Compared as bytes, a row spelled another way -- one lacking a field this build fills in and
/// writes back out -- would be unswappable, and every refresh would be refused until the user
/// signed in again.
#[tokio::test]
async fn a_row_spelled_differently_is_still_swappable_at_its_version() {
    let store = Store::for_test().await;
    let token_store = store.token_store();
    token_store
        .save_account_credential("work", &AuthCredential::ApiKey("original".to_string()))
        .await
        .expect("save");
    let version = token_store
        .load_account_credential_versioned("work")
        .await
        .expect("load")
        .expect("stored")
        .version;
    // The same value in another spelling, at the same version.
    store
        .connection
        .call(|connection| {
            connection.execute(
                "UPDATE account_credentials SET credentials_json = ?1 WHERE account = 'work'",
                ["{ \"ApiKey\" : \"original\" }"],
            )
        })
        .await
        .expect("respell the row");

    match token_store
        .replace_account_credential(
            "work",
            &version,
            &AuthCredential::ApiKey("refreshed".to_string()),
        )
        .await
        .expect("swap")
    {
        CredentialWrite::Stored => {}
        other => {
            panic!("the row is at the version that was read, so the swap lands: {other:?}")
        }
    }
}

/// The write-ahead log inherits the database's owner-only mode. SQLite derives the `-wal` and
/// `-shm` modes from the main file, and this is the boundary that keeps a credential the store
/// holds from another account on the machine; pinned so a change to how the store is opened
/// cannot widen it unnoticed.
#[cfg(unix)]
#[tokio::test]
async fn the_write_ahead_log_is_owner_only() {
    use std::os::unix::fs::PermissionsExt;

    let temp_dir = tempfile::tempdir().expect("tempdir");
    let db_path = temp_dir.path().join("data").join("meka.db");
    let store = Store::open(
        &db_path,
        &Default::default(),
        meka_base::clock::Clock::system(),
    )
    .await
    .expect("open");
    // A write, so the WAL exists.
    store
        .token_store()
        .save_account_credential("work", &AuthCredential::ApiKey("secret".to_string()))
        .await
        .expect("save");
    let wal = temp_dir.path().join("data").join("meka.db-wal");
    let mode = std::fs::metadata(&wal)
        .expect("the WAL exists after a write")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(
        mode, 0o600,
        "the WAL carries credentials too (got {mode:o})"
    );
}

/// The MCP half of the same rule. rmcp hands the adapter a bare `save`, so what it compares
/// against is the credentials it last *read* -- and a write derived from something the row no
/// longer holds would move the stored credential backwards onto a token another process has
/// already replaced.
#[tokio::test]
async fn an_mcp_refresh_cannot_overwrite_credentials_it_did_not_read() {
    let store = Store::for_test().await;
    let token_store = store.token_store();
    token_store
        .save_mcp_credentials(
            "docs",
            crate::McpCredentialKind::OAuth,
            "{\"token\":\"original\"}",
            "https://srv.example/mcp",
        )
        .await
        .expect("save");

    assert!(
        token_store
            .replace_mcp_credentials("docs", "{\"token\":\"original\"}", "{\"token\":\"first\"}")
            .await
            .expect("swap"),
        "the writer that still holds what it read wins"
    );
    assert!(
        !token_store
            .replace_mcp_credentials("docs", "{\"token\":\"original\"}", "{\"token\":\"second\"}")
            .await
            .expect("swap"),
        "and the writer holding a superseded copy is refused"
    );
    assert_eq!(
        token_store
            .load_mcp_credentials("docs", crate::McpCredentialKind::OAuth)
            .await
            .expect("load")
            .map(|stored| stored.secret)
            .as_deref(),
        Some("{\"token\":\"first\"}"),
        "the stored credential must never move backwards"
    );
}

/// The lock that keeps two processes from spending the same refresh token at once.
///
/// Per profile, not per store: one profile refreshing must not stall an unrelated one, which is
/// the whole reason the file is named after the profile rather than the database.
#[tokio::test]
async fn the_credential_lock_is_per_profile() {
    let store = Store::for_test().await;
    let token_store = store.token_store();

    let held = token_store
        .try_lock_account_credential("work")
        .expect("ask")
        .expect("nobody holds it");
    assert!(
        token_store
            .try_lock_account_credential("work")
            .expect("ask")
            .is_none(),
        "a second holder of the same profile must be refused"
    );
    assert!(
        token_store
            .try_lock_account_credential("personal")
            .expect("ask")
            .is_some(),
        "a different profile is a different lock"
    );

    drop(held);
    assert!(
        token_store
            .try_lock_account_credential("work")
            .expect("ask")
            .is_some(),
        "and it is released when the holder goes"
    );
}

/// A profile name is a TOML table key with no charset rule behind it, so it cannot be a file
/// name directly: `[accounts."../../etc/passwd"]` would otherwise name a path. Stripping is
/// what keeps the file inside the lock directory, and the hash is what keeps two names that
/// strip alike from sharing a lock -- one profile's refresh blocking an unrelated one's, for as
/// long as it takes.
#[tokio::test]
async fn the_credential_lock_handles_a_profile_name_that_is_not_a_file_name() {
    let store = Store::for_test().await;
    let token_store = store.token_store();

    let _escaping = token_store
        .try_lock_account_credential("../../etc/passwd")
        .expect("ask")
        .expect("nobody holds it");
    let inside: Vec<_> = std::fs::read_dir(&store.lock_dir)
        .expect("read the lock dir")
        .filter_map(|entry| entry.ok())
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with(ACCOUNT_LOCK_PREFIX)
        })
        .collect();
    assert_eq!(
        inside.len(),
        1,
        "a path-shaped profile name must still land inside the lock directory"
    );

    // `a/b` and `a.b` both strip to `ab`, so without the hash they would be one lock.
    let _first = token_store
        .try_lock_account_credential("a/b")
        .expect("ask")
        .expect("nobody holds it");
    assert!(
        token_store
            .try_lock_account_credential("a.b")
            .expect("ask")
            .is_some(),
        "two profiles that strip to the same readable name must not share a lock"
    );
}

/// The listing queries exist so a credential whose config entry was deleted by hand can still
/// be named. Nothing else in the codebase enumerates either table, so an unlisted row is an
/// invisible one: a live API key or OAuth refresh token no surface can report or remove.
#[tokio::test]
async fn credential_listings_name_every_stored_row() {
    let store = Store::for_test().await;
    let token_store = store.token_store();

    assert!(
        token_store
            .list_credential_accounts()
            .await
            .expect("list empty")
            .is_empty()
    );
    assert!(
        token_store
            .list_mcp_credential_servers()
            .await
            .expect("list empty")
            .is_empty()
    );

    token_store
        .save_account_credential("work", &AuthCredential::ApiKey("key".to_string()))
        .await
        .expect("save work");
    token_store
        .save_account_credential("archive", &AuthCredential::ApiKey("key".to_string()))
        .await
        .expect("save archive");
    token_store
        .save_mcp_credentials(
            "linear",
            crate::McpCredentialKind::OAuth,
            r#"{"tokens":{"access_token":"at"}}"#,
            "https://srv.example/mcp",
        )
        .await
        .expect("save linear");

    // Sorted, so the reported order doesn't depend on insertion order.
    assert_eq!(
        token_store.list_credential_accounts().await.expect("list"),
        vec!["archive".to_string(), "work".to_string()]
    );
    assert_eq!(
        token_store
            .list_mcp_credential_servers()
            .await
            .expect("list"),
        vec!["linear".to_string()]
    );

    // The two tables are independent: clearing one must not hide rows in the other.
    token_store
        .delete_account_credential("work")
        .await
        .expect("delete");
    assert_eq!(
        token_store.list_credential_accounts().await.expect("list"),
        vec!["archive".to_string()]
    );
    assert_eq!(
        token_store
            .list_mcp_credential_servers()
            .await
            .expect("list"),
        vec!["linear".to_string()]
    );
}

/// An account's credential is read only in the shape this build writes it: a token's optional
/// field is left out when it has nothing, and every key it writes is required.
#[test]
fn every_key_a_credential_writes_is_required() {
    for credential in [
        AuthCredential::ApiKey("key".to_string()),
        AuthCredential::OAuthToken {
            access_token: "a".to_string(),
            refresh_token: Some("r".to_string()),
            expires_at: Some(1),
            account_id: Some("acct".to_string()),
            scopes: Some(vec!["user:inference".to_string()]),
        },
        AuthCredential::OAuthToken {
            access_token: "a".to_string(),
            refresh_token: None,
            expires_at: None,
            account_id: None,
            scopes: None,
        },
    ] {
        assert_eq!(
            meka_base::conversation::testing::keys_a_decode_fills_in(&credential),
            Vec::<String>::new()
        );
    }
}
