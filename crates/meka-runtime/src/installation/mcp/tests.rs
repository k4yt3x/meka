use super::*;

async fn memory_token_store() -> TokenStore {
    meka_store::Store::for_test().await.token_store()
}

/// A running server takes a change to its tool policy on the connection it holds; any key the
/// connection is made from is another connection.
#[test]
fn the_same_connection_sets_the_tool_policy_aside_and_nothing_else() {
    let entry = McpServerConfig::for_test("x");
    let mut policy = entry.clone();
    policy.permission = Some(meka_base::permission::Permission::Read);
    policy.disabled_tools = Some(vec!["t".to_string()]);
    policy.required = Some(true);
    policy.deferral = Some(meka_base::config::Deferral::Eager);
    assert!(!same_entry(&entry, &policy));
    assert!(same_connection(&entry, &policy));
    for change in [
        |config: &mut McpServerConfig| config.url = Some("https://other.test/mcp".to_string()),
        |config: &mut McpServerConfig| config.disabled = Some(true),
        |config: &mut McpServerConfig| {
            config.headers = Some([("A".to_string(), "b".to_string())].into());
        },
    ] {
        let mut moved = policy.clone();
        change(&mut moved);
        assert!(!same_connection(&entry, &moved), "{moved:?}");
    }
}

/// An edit that moves a server's `url` off the resource its OAuth tokens were issued for
/// clears them, answering their revocation for after the commit, since nothing will present
/// them again; a bearer stays stored, bound to the origin it was given for, and a path moved
/// on that origin leaves both where they are.
#[tokio::test]
async fn an_edit_that_moves_the_endpoint_clears_the_tokens_issued_for_the_old_one() {
    use meka_store::McpCredentialKind;
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        dir.path().join("config.toml"),
        "[[mcp.servers]]\nname = \"x\"\ntransport = \"http\"\nurl = \"https://a.test/mcp\"\n",
    )
    .expect("write config");
    let store = memory_token_store().await;
    store
        .save_mcp_credentials(
            "x",
            McpCredentialKind::OAuth,
            r#"{"client_id":"c","token_response":{"access_token":"at","token_type":"bearer"}}"#,
            "https://a.test/mcp",
        )
        .await
        .expect("seed");
    store
        .save_mcp_credentials("x", McpCredentialKind::Bearer, "b", "https://a.test/mcp")
        .await
        .expect("seed");
    let moved_to = |url: &str| ServerChanges {
        url: Patch::Set(url.to_string()),
        ..ServerChanges::default()
    };

    let directories = meka_base::paths::Directories::new(Some(dir.path().to_path_buf()), None);
    let same_resource =
        edit_server("x", &moved_to("https://A.test/mcp/"), &store, &directories).await;
    let moved = edit_server("x", &moved_to("https://b.test/mcp"), &store, &directories).await;

    let (_, revocation) = same_resource.expect("edit");
    assert!(
        !revocation.is_owed(),
        "the same resource, spelled otherwise"
    );
    let (_, revocation) = moved.expect("edit");
    assert!(
        revocation.is_owed(),
        "the tokens it cleared are revoked after"
    );
    assert!(
        store
            .load_mcp_credentials("x", McpCredentialKind::OAuth)
            .await
            .expect("load")
            .is_none(),
        "the tokens issued for the old resource are cleared"
    );
    let bearer = store
        .load_mcp_credentials("x", McpCredentialKind::Bearer)
        .await
        .expect("load")
        .expect("the bearer stays");
    assert_eq!(bearer.endpoint, "https://a.test/mcp");
}

/// An edit that moves the endpoint and stores a client secret for the new one revokes the old
/// grant with the secret it was minted with, read before the new one is written, so a secret
/// meant for the new provider never reaches the old one.
#[tokio::test]
async fn an_edit_revokes_the_old_grant_with_the_old_client_s_secret() {
    use meka_store::McpCredentialKind;
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        dir.path().join("config.toml"),
        "[[mcp.servers]]\nname = \"x\"\ntransport = \"http\"\nurl = \"https://a.test/mcp\"\n\n\
             [mcp.servers.auth]\ntype = \"oauth\"\n",
    )
    .expect("write config");
    let store = memory_token_store().await;
    store
        .save_mcp_credentials(
            "x",
            McpCredentialKind::OAuth,
            r#"{"client_id":"c","token_response":{"access_token":"at","token_type":"bearer"}}"#,
            "https://a.test/mcp",
        )
        .await
        .expect("seed");
    store
        .save_mcp_credentials(
            "x",
            McpCredentialKind::ClientSecret,
            "old",
            "https://a.test/mcp",
        )
        .await
        .expect("seed");

    let directories = meka_base::paths::Directories::new(Some(dir.path().to_path_buf()), None);
    let edited = edit_server(
        "x",
        &ServerChanges {
            url: Patch::Set("https://b.test/mcp".to_string()),
            client_secret: Patch::Set("new".to_string()),
            ..ServerChanges::default()
        },
        &store,
        &directories,
    )
    .await;

    let (_, revocation) = edited.expect("edit");
    assert_eq!(revocation.client_secret_for_test(), Some("old"));
    let stored = store
        .load_mcp_credentials("x", McpCredentialKind::ClientSecret)
        .await
        .expect("load")
        .expect("the new secret");
    assert_eq!(
        (stored.secret.as_str(), stored.endpoint.as_str()),
        ("new", "https://b.test/mcp")
    );
}

/// A secret is never bound to a `url` this process cannot resolve: storing one, or moving the
/// `url` to one, is refused ahead of any write, rather than binding the credential to the
/// literal reference for good.
#[tokio::test]
async fn a_secret_is_never_bound_to_a_url_the_environment_leaves_unresolved() {
    let unresolved = "https://${MEKA_TEST_HOST_NO_ENVIRONMENT_SETS}/mcp";
    let dir = tempfile::tempdir().expect("tempdir");
    let config =
        format!("[[mcp.servers]]\nname = \"x\"\ntransport = \"http\"\nurl = \"{unresolved}\"\n");
    std::fs::write(dir.path().join("config.toml"), &config).expect("write config");
    let store = memory_token_store().await;
    let mut server = server_named("x");
    server.url = Some(unresolved.to_string());

    let refused = endpoint_of(&server).expect_err("an unresolved url binds nothing");
    assert!(
        refused
            .to_string()
            .contains("MEKA_TEST_HOST_NO_ENVIRONMENT_SETS"),
        "{refused}"
    );
    store_server_secret(
        std::slice::from_ref(&server),
        &store,
        "x",
        meka_store::McpCredentialKind::Bearer,
        "b",
    )
    .await
    .expect_err("a bearer for an unresolved url is refused");
    assert!(!store.has_mcp_credentials("x").await.expect("probe"));

    let directories = meka_base::paths::Directories::new(Some(dir.path().to_path_buf()), None);
    let edited = edit_server(
        "x",
        &ServerChanges {
            auth_token: Patch::Set("b".to_string()),
            ..ServerChanges::default()
        },
        &store,
        &directories,
    )
    .await;
    let disabled = edit_server(
        "x",
        &ServerChanges {
            disabled: Patch::Set(true),
            ..ServerChanges::default()
        },
        &store,
        &directories,
    )
    .await;

    edited.expect_err("an edit storing a secret for an unresolved url is refused");
    assert!(!store.has_mcp_credentials("x").await.expect("probe"));
    let (_, revocation) = disabled.expect("an edit that binds nothing goes ahead");
    assert!(!revocation.is_owed(), "no grant was stored to clear");
}

/// The entry a terminal login commits against is read alone, as `meka mcp add` wrote it: a key
/// Meka does not know elsewhere in the file does not throw away a login the person finished.
#[tokio::test]
async fn the_entry_a_login_commits_against_is_read_alone() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        dir.path().join("config.toml"),
        "not_a_key = true\n\n[[mcp.servers]]\nname = \"x\"\ntransport = \"http\"\nurl = \
             \"https://a.test/mcp\"\n",
    )
    .expect("write config");

    let directories = meka_base::paths::Directories::new(Some(dir.path().to_path_buf()), None);
    let entry = entry_as_written("x", &directories);
    let absent = entry_as_written("y", &directories);

    let entry = entry.expect("read").expect("the entry");
    assert_eq!(entry.url.as_deref(), Some("https://a.test/mcp"));
    assert!(absent.expect("read").is_none());
}

/// The edit door reaches only the entry it changes: a key Meka does not know elsewhere in the
/// file, which a shell is repairing, does not stop `meka mcp enable|disable` from touching the
/// server, as the reference promises of every editor; the entry's own sub-tables are read.
#[tokio::test]
async fn an_edit_tolerates_an_unknown_key_elsewhere_in_the_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        dir.path().join("config.toml"),
        "[display]\nbogus_key = 1\n\n[[mcp.servers]]\nname = \"x\"\ntransport = \"http\"\n\
             url = \"https://example.test/mcp\"\n\n[mcp.servers.auth]\ntype = \"oauth\"\n",
    )
    .expect("write config");
    let store = memory_token_store().await;

    let directories = meka_base::paths::Directories::new(Some(dir.path().to_path_buf()), None);
    let result = edit_server(
        "x",
        &ServerChanges {
            disabled: Patch::Set(true),
            ..ServerChanges::default()
        },
        &store,
        &directories,
    )
    .await;
    let (config, _) = result.expect("the entry is edited whatever the rest of the file holds");
    assert_eq!(config.disabled, Some(true));
    assert!(
        matches!(config.auth, Some(McpAuthConfig::OAuth { .. })),
        "the entry's own sub-table is read"
    );
    let written = std::fs::read_to_string(dir.path().join("config.toml")).expect("read");
    assert!(
        written.contains("disabled = true") && written.contains("bogus_key = 1"),
        "{written}"
    );

    let removed = remove_server("x", &store, &directories).await;
    let revocation = removed.expect("the entry is removed whatever the rest of the file holds");
    assert!(!revocation.is_owed(), "no grant was stored to clear");
    let written = std::fs::read_to_string(dir.path().join("config.toml")).expect("read");
    assert!(
        !written.contains("[[mcp.servers]]") && written.contains("bogus_key = 1"),
        "{written}"
    );
}

/// An edit whose store half fails partway puts back the secrets it had stored with the entry, so
/// a failed edit leaves neither the file nor the store changed: a bearer stored for an edit that
/// drops the `auth` block never stays beside the block put back.
#[tokio::test]
async fn an_edit_that_fails_in_the_store_puts_back_the_secrets_it_stored() {
    use meka_store::McpCredentialKind;
    let dir = tempfile::tempdir().expect("tempdir");
    let file = dir.path().join("config.toml");
    let before = "[[mcp.servers]]\nname = \"x\"\ntransport = \"http\"\nurl = \
                  \"https://a.test/mcp\"\n\n[mcp.servers.auth]\ntype = \"oauth\"\n";
    std::fs::write(&file, before).expect("write config");
    let store = meka_store::Store::for_test().await;
    let tokens = store.token_store();
    tokens
        .save_mcp_credentials(
            "x",
            McpCredentialKind::OAuth,
            r#"{"client_id":"c","token_response":{"access_token":"at","token_type":"bearer"}}"#,
            "https://a.test/mcp",
        )
        .await
        .expect("seed");
    // The bundle's clear, the store's last write, fails.
    store
        .run_sql_for_test(
            "CREATE TRIGGER keep_the_bundle BEFORE DELETE ON mcp_credentials \
             WHEN OLD.kind = 'oauth' BEGIN SELECT RAISE(ABORT, 'the store refuses'); END",
        )
        .await;

    let directories = meka_base::paths::Directories::new(Some(dir.path().to_path_buf()), None);
    let edited = edit_server(
        "x",
        &ServerChanges {
            auth: Patch::Remove,
            auth_token: Patch::Set("t".to_string()),
            ..ServerChanges::default()
        },
        &tokens,
        &directories,
    )
    .await;

    assert!(edited.is_err(), "the bundle's clear fails");
    assert_eq!(
        std::fs::read_to_string(&file).expect("read"),
        before,
        "the entry is put back"
    );
    assert!(
        tokens
            .load_mcp_credentials("x", McpCredentialKind::Bearer)
            .await
            .expect("load")
            .is_none(),
        "the bearer the edit stored is taken back out"
    );
}

/// An http server with nothing but a URL, as `meka mcp add <name> --url` writes one.
fn server_named(name: &str) -> McpServerConfig {
    let mut config = McpServerConfig::for_test(name);
    config.url = Some("https://example.test/mcp".to_string());
    config
}

/// What an add refuses of an entry can be asked without adding it, by the kinds of the secrets
/// it will come with: a name in use, a credential a removed server left under the name, a secret
/// the entry cannot present or lacks, and a file whose `mcp` is not what an entry goes into.
#[tokio::test]
async fn what_an_add_refuses_can_be_asked_without_adding() {
    use meka_store::McpCredentialKind::{Bearer, ClientSecret};

    let dir = tempfile::tempdir().expect("tempdir");
    let config =
        "[[mcp.servers]]\nname = \"taken\"\ntransport = \"http\"\nurl = \"https://a.test/mcp\"\n";
    std::fs::write(dir.path().join("config.toml"), config).expect("write config");
    let directories = meka_base::paths::Directories::new(Some(dir.path().to_path_buf()), None);
    let broken = tempfile::tempdir().expect("tempdir");
    std::fs::write(broken.path().join("config.toml"), "mcp = 1\n").expect("write config");
    let broken = meka_base::paths::Directories::new(Some(broken.path().to_path_buf()), None);
    let store = memory_token_store().await;
    store
        .save_mcp_credentials("stale", Bearer, "b", "https://a.test/mcp")
        .await
        .expect("seed");
    let mut flow = server_named("new");
    flow.auth = Some(McpAuthConfig::OAuth {
        client_id: None,
        scopes: None,
        redirect_port: None,
    });
    let mut client = server_named("new");
    client.auth = Some(McpAuthConfig::ClientCredentials {
        client_id: "id".to_string(),
        scopes: None,
    });
    let asked = async |config: &McpServerConfig, kinds: &[McpCredentialKind]| {
        refuse_an_entry_no_add_takes(config, kinds, &store, &directories)
            .await
            .map_err(|error| error.to_string())
    };

    let refused = asked(&server_named("taken"), &[Bearer])
        .await
        .expect_err("in use");
    assert!(refused.contains("already exists"), "{refused}");
    let refused = asked(&server_named("stale"), &[]).await.expect_err("left");
    assert!(refused.contains("meka mcp remove stale"), "{refused}");
    let refused = asked(&flow, &[Bearer]).await.expect_err("misplaced");
    assert!(refused.contains("[auth]"), "{refused}");
    let refused = asked(&client, &[]).await.expect_err("no secret");
    assert!(refused.contains("no client secret"), "{refused}");
    let refused = refuse_an_entry_no_add_takes(&server_named("new"), &[], &store, &broken)
        .await
        .expect_err("not a table");
    assert!(refused.to_string().contains("not a table"), "{refused}");

    assert_eq!(asked(&client, &[ClientSecret]).await, Ok(()));
    assert_eq!(asked(&flow, &[ClientSecret]).await, Ok(()));
    assert_eq!(asked(&server_named("new"), &[Bearer]).await, Ok(()));
    assert_eq!(asked(&server_named("new"), &[]).await, Ok(()));
    assert_eq!(
        std::fs::read_to_string(dir.path().join("config.toml")).expect("read config"),
        config
    );
    assert!(!store.has_mcp_credentials("new").await.expect("probe"));
}

/// The logins open to a server at a door with a person. A stdio server and a block that proves
/// a client have the flow their entry states and no other. Every other server has either way,
/// whatever it holds of each, and an OAuth login chosen there replaces a bearer only where one
/// is stored when the question is asked. An `oauth` entry of a shape no door writes, which a
/// bearer token chosen over it could not edit, has its flow and no other, and a disabled server
/// with no block, which no flow connects, a bearer token and no other, stored or not. What
/// either answer would refuse comes in place of the question: a `url` no credential can be
/// bound to, and a disabled server with a block.
#[tokio::test]
async fn a_server_says_which_logins_are_open_to_it() {
    use meka_store::McpCredentialKind::Bearer;

    let unresolved = "https://${MEKA_TEST_HOST_NO_ENVIRONMENT_SETS}/mcp";
    let with_flow = |name: &str| {
        let mut server = server_named(name);
        server.auth = Some(McpAuthConfig::OAuth {
            client_id: None,
            scopes: None,
            redirect_port: None,
        });
        server
    };
    let mut client = server_named("client");
    client.auth = Some(McpAuthConfig::ClientCredentials {
        client_id: "id".to_string(),
        scopes: None,
    });
    let stdio: McpServerConfig =
        toml::from_str("name = \"pg\"\ntransport = \"stdio\"\ncommand = \"pg-mcp\"\n")
            .expect("the fixture parses");
    let mut off = server_named("off");
    off.disabled = Some(true);
    let mut off_held = server_named("off_held");
    off_held.disabled = Some(true);
    let mut off_flow = with_flow("off_flow");
    off_flow.disabled = Some(true);
    let mut lost = server_named("lost");
    lost.url = Some(unresolved.to_string());
    let mut lost_flow = with_flow("lost_flow");
    lost_flow.url = Some(unresolved.to_string());
    let mut misshapen = with_flow("misshapen");
    misshapen.args = Some(vec!["--stray".to_string()]);
    let servers = [
        server_named("bare"),
        server_named("held"),
        with_flow("flow"),
        with_flow("flow_held"),
        client,
        stdio,
        off,
        off_held,
        off_flow,
        lost,
        lost_flow,
        misshapen,
    ];
    let store = memory_token_store().await;
    for name in ["held", "flow_held", "client", "off_held"] {
        store
            .save_mcp_credentials(name, Bearer, "b", "https://example.test/mcp")
            .await
            .expect("seed");
    }
    let open = async |name: &str| {
        open_logins(&servers, &store, name)
            .await
            .map_err(|error| error.to_string())
    };
    let either = |over_a_bearer| Ok(OpenLogins::Either { over_a_bearer });

    assert_eq!(open("bare").await, either(OverABearer::Refuse));
    assert_eq!(open("held").await, either(OverABearer::Replace));
    assert_eq!(open("flow").await, either(OverABearer::Refuse));
    assert_eq!(open("flow_held").await, either(OverABearer::Replace));
    assert_eq!(open("client").await, Ok(OpenLogins::Flow));
    assert_eq!(open("pg").await, Ok(OpenLogins::Flow));
    assert_eq!(open("off").await, Ok(OpenLogins::Bearer));
    assert_eq!(open("off_held").await, Ok(OpenLogins::Bearer));
    let refused = open("off_flow").await.expect_err("disabled");
    assert!(refused.contains("is disabled"), "{refused}");
    for name in ["lost", "lost_flow"] {
        let refused = open(name).await.expect_err("unresolved");
        assert!(
            refused.contains("MEKA_TEST_HOST_NO_ENVIRONMENT_SETS"),
            "{name}: {refused}"
        );
    }
    assert_eq!(open("misshapen").await, Ok(OpenLogins::Flow));
    let refused = open("absent").await.expect_err("unknown");
    assert!(refused.contains("absent"), "{refused}");
}

/// A bearer token a person chose is what the server logs in with from there, in place of
/// whatever it had. Over an `oauth` block the block leaves the entry and the tokens and client
/// secret the flow was logged in with leave the store. With no block the token takes the place
/// of the bearer stored, and tokens a login left without its block go as well. Either way the
/// tokens cleared are answered for revocation.
#[tokio::test]
async fn a_bearer_token_a_person_chose_replaces_whatever_login_the_server_had() {
    use meka_store::McpCredentialKind::{Bearer, ClientSecret, OAuth};
    let dir = tempfile::tempdir().expect("tempdir");
    let file = dir.path().join("config.toml");
    let plain = "[[mcp.servers]]\nname = \"plain\"\ntransport = \"http\"\nurl = \
                 \"https://example.test/mcp\"\n";
    std::fs::write(
        &file,
        format!(
            "{plain}\n[[mcp.servers]]\nname = \"flow\"\ntransport = \"http\"\nurl = \
             \"https://example.test/mcp\"\n\n[mcp.servers.auth]\ntype = \"oauth\"\nclient_id = \
             \"c\"\n"
        ),
    )
    .expect("write config");
    let directories = meka_base::paths::Directories::new(Some(dir.path().to_path_buf()), None);
    let servers: Vec<McpServerConfig> = ["plain", "flow"]
        .into_iter()
        .map(|name| {
            entry_as_written(name, &directories)
                .expect("read")
                .expect("the entry")
        })
        .collect();
    let store = memory_token_store().await;
    let tokens =
        r#"{"client_id":"c","token_response":{"access_token":"at","token_type":"bearer"}}"#;
    for (name, kind, secret) in [
        ("plain", Bearer, "the-bearer-before"),
        ("plain", OAuth, tokens),
        ("flow", OAuth, tokens),
        ("flow", ClientSecret, "the-client-secret"),
    ] {
        store
            .save_mcp_credentials(name, kind, secret, "https://example.test/mcp")
            .await
            .expect("seed");
    }

    let mut replaced = Vec::new();
    for name in ["plain", "flow"] {
        replaced.push(
            replace_login_with_bearer(&servers, &store, name, "the-bearer", &directories).await,
        );
    }

    for (name, replaced) in ["plain", "flow"].into_iter().zip(replaced) {
        let revocation = replaced.expect("the bearer replaces the login");
        assert!(
            revocation.is_owed(),
            "{name}: the tokens it cleared are revoked after"
        );
        let mut held = Vec::new();
        for kind in [Bearer, OAuth, ClientSecret] {
            let stored = store.load_mcp_credentials(name, kind).await.expect("load");
            held.push(stored.map(|stored| stored.secret));
        }
        assert_eq!(held, [Some("the-bearer".to_string()), None, None], "{name}");
    }
    let written = std::fs::read_to_string(&file).expect("read");
    assert!(
        written.starts_with(plain) && written.contains("\"flow\"") && !written.contains("auth"),
        "{written}"
    );
}

/// A bearer token stored for a server with no block has logged it in, whatever becomes of the
/// tokens a login left there: nothing presents them, so a clear that fails does not fail the
/// login.
#[tokio::test]
async fn a_bearer_login_that_cannot_clear_leftover_tokens_still_stands() {
    use meka_store::McpCredentialKind::{Bearer, OAuth};
    let server = server_named("x");
    let dir = tempfile::tempdir().expect("tempdir");
    let directories = meka_base::paths::Directories::new(Some(dir.path().to_path_buf()), None);
    let store = meka_store::Store::for_test().await;
    let tokens = store.token_store();
    tokens
        .save_mcp_credentials(
            "x",
            OAuth,
            r#"{"client_id":"c","token_response":{"access_token":"at","token_type":"bearer"}}"#,
            "https://example.test/mcp",
        )
        .await
        .expect("seed");
    store
        .run_sql_for_test(
            "CREATE TRIGGER keep_the_tokens BEFORE DELETE ON mcp_credentials \
             WHEN OLD.kind = 'oauth' BEGIN SELECT RAISE(ABORT, 'the store refuses'); END",
        )
        .await;

    let replaced = replace_login_with_bearer(
        std::slice::from_ref(&server),
        &tokens,
        "x",
        "the-bearer",
        &directories,
    )
    .await;

    let revocation = replaced.expect("the login stands");
    assert!(!revocation.is_owed(), "tokens left stored are not revoked");
    let bearer = tokens
        .load_mcp_credentials("x", Bearer)
        .await
        .expect("load");
    assert_eq!(
        bearer.map(|bearer| bearer.secret).as_deref(),
        Some("the-bearer")
    );
}

/// A login that went through, for the server `x` as `directories` states it, to commit over the
/// bearer stored for it. What it minted holds no token, so a commit that takes it back out owes
/// the authorization server no request.
fn grant_over_a_bearer(
    directories: &meka_base::paths::Directories,
    over_a_bearer: OverABearer,
) -> (McpServerConfig, McpGrant) {
    let entry = entry_as_written("x", directories)
        .expect("read")
        .expect("the entry");
    let grant = McpGrant {
        entry: entry.clone(),
        bundle: Some(meka_store::McpCredential {
            secret: r#"{"client_id":"minted","token_response":null}"#.to_string(),
            endpoint: "https://a.test/mcp".to_string(),
        }),
        assumed_auth: true,
        over_a_bearer,
    };
    (entry, grant)
}

/// A login a person chose over the bearer stored for a server replaces it at the commit: the
/// tokens are stored, the bearer cleared and the block the login assumed written. A login nobody
/// chose over the bearer is refused there, and changes nothing.
#[tokio::test]
async fn a_login_chosen_over_a_stored_bearer_replaces_it_at_the_commit() {
    use meka_store::McpCredentialKind::{Bearer, OAuth};
    let dir = tempfile::tempdir().expect("tempdir");
    let file = dir.path().join("config.toml");
    let before =
        "[[mcp.servers]]\nname = \"x\"\ntransport = \"http\"\nurl = \"https://a.test/mcp\"\n";
    std::fs::write(&file, before).expect("write config");
    let directories = meka_base::paths::Directories::new(Some(dir.path().to_path_buf()), None);
    let store = memory_token_store().await;
    store
        .save_mcp_credentials("x", Bearer, "b", "https://a.test/mcp")
        .await
        .expect("seed");
    let stored = async |kind| {
        store
            .load_mcp_credentials("x", kind)
            .await
            .expect("load")
            .is_some()
    };

    let (entry, grant) = grant_over_a_bearer(&directories, OverABearer::Refuse);
    let refused = commit_login_against(Some(&entry), grant, &store, &directories).await;
    let left = (stored(Bearer).await, stored(OAuth).await);
    let written = std::fs::read_to_string(&file).expect("read");
    let (entry, grant) = grant_over_a_bearer(&directories, OverABearer::Replace);
    let replaced = commit_login_against(Some(&entry), grant, &store, &directories).await;

    let refused = refused.expect_err("nobody chose the login over the bearer");
    assert!(
        refused.to_string().contains("meka mcp logout x"),
        "{refused}"
    );
    assert_eq!(left, (true, false), "the refusal stores and clears nothing");
    assert_eq!(written, before);
    replaced.expect("the login the person chose commits");
    assert_eq!((stored(Bearer).await, stored(OAuth).await), (false, true));
    let written = std::fs::read_to_string(&file).expect("read");
    assert!(
        written.contains("[mcp.servers.auth]\ntype = \"oauth\""),
        "{written}"
    );
}

/// A commit that cannot write the block its login assumed. With no bearer to replace, the login
/// stands: its tokens are stored, and the next login assumes the block again. Over a bearer the
/// commit fails and leaves the store as it found it: until the entry states the block nothing
/// presents the tokens, so the bearer stays what the server logs in with, and the tokens the
/// commit stored make way for what was there before them.
#[tokio::test]
async fn a_commit_that_cannot_write_the_block_leaves_the_bearer_it_would_replace() {
    use meka_store::McpCredentialKind::{Bearer, OAuth};
    const BEFORE: &str = r#"{"client_id":"before","token_response":null}"#;
    let dir = tempfile::tempdir().expect("tempdir");
    let file = dir.path().join("config.toml");
    let entry =
        "[[mcp.servers]]\nname = \"x\"\ntransport = \"http\"\nurl = \"https://a.test/mcp\"\n";
    std::fs::write(&file, entry).expect("write config");
    let directories = meka_base::paths::Directories::new(Some(dir.path().to_path_buf()), None);
    let store = memory_token_store().await;
    let stored = async |kind| {
        let stored = store.load_mcp_credentials("x", kind).await.expect("load");
        stored.map(|stored| stored.secret)
    };
    // The file loses the entry past the commit's own look at it, so only the block's write
    // fails.
    let commit_with_no_entry_to_write = async |over_a_bearer| {
        std::fs::write(&file, entry).expect("write config");
        let (entry, grant) = grant_over_a_bearer(&directories, over_a_bearer);
        std::fs::write(&file, "").expect("empty the config");
        commit_login_against(Some(&entry), grant, &store, &directories).await
    };

    let alone = commit_with_no_entry_to_write(OverABearer::Refuse).await;
    let tokens_alone = stored(OAuth).await;
    for (kind, secret) in [(OAuth, BEFORE), (Bearer, "b")] {
        store
            .save_mcp_credentials("x", kind, secret, "https://a.test/mcp")
            .await
            .expect("seed");
    }
    let over_a_bearer = commit_with_no_entry_to_write(OverABearer::Replace).await;

    alone.expect("the login stands without its block");
    assert!(
        tokens_alone.is_some_and(|tokens| tokens.contains("minted")),
        "its tokens are stored"
    );
    assert!(over_a_bearer.is_err(), "the block's write fails");
    assert_eq!(
        stored(Bearer).await.as_deref(),
        Some("b"),
        "the bearer stays"
    );
    assert_eq!(
        stored(OAuth).await.as_deref(),
        Some(BEFORE),
        "the tokens the commit stored are taken back out"
    );
}

/// A commit that stores its tokens and writes its block has logged the server in, whatever
/// becomes of the bearer it was to clear: a connect presents the block's tokens beside a bearer
/// left stored, so a clear that fails does not fail the login.
#[tokio::test]
async fn a_commit_that_cannot_clear_the_bearer_still_stands() {
    use meka_store::McpCredentialKind::{Bearer, OAuth};
    let dir = tempfile::tempdir().expect("tempdir");
    let file = dir.path().join("config.toml");
    std::fs::write(
        &file,
        "[[mcp.servers]]\nname = \"x\"\ntransport = \"http\"\nurl = \"https://a.test/mcp\"\n",
    )
    .expect("write config");
    let directories = meka_base::paths::Directories::new(Some(dir.path().to_path_buf()), None);
    let store = meka_store::Store::for_test().await;
    let tokens = store.token_store();
    tokens
        .save_mcp_credentials("x", Bearer, "b", "https://a.test/mcp")
        .await
        .expect("seed");
    store
        .run_sql_for_test(
            "CREATE TRIGGER keep_the_bearer BEFORE DELETE ON mcp_credentials \
             WHEN OLD.kind = 'bearer' BEGIN SELECT RAISE(ABORT, 'the store refuses'); END",
        )
        .await;

    let (entry, grant) = grant_over_a_bearer(&directories, OverABearer::Replace);
    let committed = commit_login_against(Some(&entry), grant, &tokens, &directories).await;

    committed.expect("the login stands");
    assert!(
        tokens
            .load_mcp_credentials("x", OAuth)
            .await
            .expect("load")
            .is_some(),
        "its tokens are stored"
    );
    let written = std::fs::read_to_string(&file).expect("read");
    assert!(written.contains("type = \"oauth\""), "{written}");
}

/// The bearer a login replaces is cleared only once the tokens taking its place are stored: a
/// commit that cannot store them leaves the server the bearer it presents.
#[tokio::test]
async fn a_commit_that_cannot_store_the_tokens_leaves_the_bearer() {
    use meka_store::McpCredentialKind::Bearer;
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        dir.path().join("config.toml"),
        "[[mcp.servers]]\nname = \"x\"\ntransport = \"http\"\nurl = \"https://a.test/mcp\"\n",
    )
    .expect("write config");
    let directories = meka_base::paths::Directories::new(Some(dir.path().to_path_buf()), None);
    let store = meka_store::Store::for_test().await;
    let tokens = store.token_store();
    tokens
        .save_mcp_credentials("x", Bearer, "b", "https://a.test/mcp")
        .await
        .expect("seed");
    store
        .run_sql_for_test(
            "CREATE TRIGGER refuse_the_tokens BEFORE INSERT ON mcp_credentials \
             WHEN NEW.kind = 'oauth' BEGIN SELECT RAISE(ABORT, 'the store refuses'); END",
        )
        .await;

    let (entry, grant) = grant_over_a_bearer(&directories, OverABearer::Replace);
    let committed = commit_login_against(Some(&entry), grant, &tokens, &directories).await;

    assert!(committed.is_err(), "the tokens' write fails");
    assert!(
        tokens
            .load_mcp_credentials("x", Bearer)
            .await
            .expect("load")
            .is_some(),
        "the bearer stays"
    );
}

/// The step between an add deciding what the secrets are and the store holding them. If it
/// writes nothing, `mcp add --auth-token-stdin` reports success and the server is
/// unauthenticated, with the secret gone from stdin and from anywhere else.
#[tokio::test]
async fn an_add_carries_each_secret_to_the_store_under_its_own_kind() {
    use meka_store::McpCredentialKind;

    let store = memory_token_store().await;
    store_secrets(
        &server_named("api"),
        &ServerSecrets {
            auth_token: None,
            client_secret: Some("cs-not-a-real-secret".to_string()),
        },
        &store,
    )
    .await
    .expect("store");
    store_secrets(
        &server_named("bear"),
        &ServerSecrets {
            auth_token: Some("bearer-not-a-real-token".to_string()),
            client_secret: None,
        },
        &store,
    )
    .await
    .expect("store");

    let stored = async |name: &str, kind| {
        store
            .load_mcp_credentials(name, kind)
            .await
            .expect("load")
            .map(|stored| stored.secret)
    };
    assert_eq!(
        stored("api", McpCredentialKind::ClientSecret)
            .await
            .as_deref(),
        Some("cs-not-a-real-secret")
    );
    assert_eq!(
        stored("bear", McpCredentialKind::Bearer).await.as_deref(),
        Some("bearer-not-a-real-token")
    );
    assert_eq!(
        stored("bear", McpCredentialKind::ClientSecret).await,
        None,
        "a bearer must not be filed as a client secret"
    );
}

/// `meka mcp login --auth-token-stdin` is the second door onto the state `mcp add` refuses, so
/// it applies the same rules. A bearer stored on a server with an `[auth]` block would never be
/// sent: the flow's own `Authorization` header wins, and the user would be left with a secret
/// in the store and a server that still says it is unauthorized.
#[tokio::test]
async fn a_bearer_is_refused_for_a_server_that_authenticates_by_flow() {
    use meka_store::McpCredentialKind;

    let store = memory_token_store().await;
    let mut server = server_named("api");
    server.auth = Some(McpAuthConfig::OAuth {
        client_id: None,
        scopes: None,
        redirect_port: None,
    });

    let error = store_server_secret(
        std::slice::from_ref(&server),
        &store,
        "api",
        McpCredentialKind::Bearer,
        "bearer-not-a-real-token",
    )
    .await
    .expect_err("a bearer beside an [auth] block should be refused");
    assert!(
        format!("{error}").contains("[auth]"),
        "the error should say what is in the way, got: {error}"
    );
    assert!(
        !store
            .has_mcp_credentials("api")
            .await
            .expect("has credentials"),
        "a refused store must write nothing"
    );
}

/// The mirror: nothing presents a client secret when there is no flow to present it.
#[tokio::test]
async fn a_client_secret_is_refused_without_an_auth_block() {
    let store = memory_token_store().await;
    let error = store_server_secret(
        std::slice::from_ref(&server_named("api")),
        &store,
        "api",
        meka_store::McpCredentialKind::ClientSecret,
        "cs-not-a-real-secret",
    )
    .await
    .expect_err("a client secret with no [auth] block should be refused");
    assert!(
        format!("{error}").contains("client_credentials"),
        "the error should name what to add, got: {error}"
    );
}

/// A JWT client signs an assertion; it has no client secret, and `mcp add` says so too.
#[tokio::test]
async fn a_client_secret_is_refused_for_a_jwt_client() {
    let store = memory_token_store().await;
    let mut server = server_named("api");
    server.auth = Some(McpAuthConfig::ClientCredentialsJwt {
        client_id: "id".to_string(),
        signing_key_path: "/key.pem".to_string(),
        signing_algorithm: None,
        scopes: None,
    });

    let error = store_server_secret(
        std::slice::from_ref(&server),
        &store,
        "api",
        meka_store::McpCredentialKind::ClientSecret,
        "cs-not-a-real-secret",
    )
    .await
    .expect_err("a JWT client has no client secret");
    assert!(
        format!("{error}").contains("signing_key_path"),
        "the error should name what it signs with instead, got: {error}"
    );
}

/// A stdio server has no HTTP request to attach a bearer to. Its secrets are `env`, which is
/// config, and the error says so rather than storing something nothing will ever read.
#[tokio::test]
async fn a_secret_is_refused_for_a_stdio_server() {
    let store = memory_token_store().await;
    let stdio: McpServerConfig =
        toml::from_str("name = \"pg\"\ntransport = \"stdio\"\ncommand = \"pg-mcp\"\n")
            .expect("the fixture parses");

    let error = store_server_secret(
        std::slice::from_ref(&stdio),
        &store,
        "pg",
        meka_store::McpCredentialKind::Bearer,
        "bearer-not-a-real-token",
    )
    .await
    .expect_err("a stdio server has no HTTP credential");
    assert!(
        format!("{error}").contains("env"),
        "the error should point at where a stdio secret goes, got: {error}"
    );
    assert!(
        !store.has_mcp_credentials("pg").await.expect("has"),
        "a refused store must write nothing"
    );
}

/// A typo must not strand a secret under a name no server has.
#[tokio::test]
async fn a_secret_is_refused_for_a_server_that_is_not_configured() {
    let store = memory_token_store().await;
    let error = store_server_secret(
        std::slice::from_ref(&server_named("api")),
        &store,
        "apo",
        meka_store::McpCredentialKind::Bearer,
        "bearer-not-a-real-token",
    )
    .await
    .expect_err("an unknown server should be refused");
    assert!(format!("{error}").contains("apo"), "got: {error}");
    assert!(
        store
            .list_mcp_credential_servers()
            .await
            .expect("list")
            .is_empty(),
        "nothing should have been written under the typo"
    );
}

/// `logout` clears every kind, and says which ones it cleared.
///
/// The naming matters because the kinds are not equally replaceable: an OAuth bundle is
/// reobtained by logging in again, while a bearer or a client secret was typed by the user and
/// Meka is now its only holder. A logout that took those away in silence would send them back
/// to the provider with nothing on screen to explain why.
#[tokio::test]
async fn logout_clears_every_kind_and_names_them() {
    use meka_store::McpCredentialKind;

    let store = memory_token_store().await;
    for (kind, secret) in [
        (McpCredentialKind::Bearer, "bearer-not-a-real-token"),
        (McpCredentialKind::ClientSecret, "cs-not-a-real-secret"),
        (McpCredentialKind::OAuth, r#"{"access_token":"at"}"#),
    ] {
        store
            .save_mcp_credentials("api", kind, secret, "https://example.test/mcp")
            .await
            .expect("seed");
    }

    let revocation = logout_server(std::slice::from_ref(&server_named("api")), &store, "api")
        .await
        .expect("logout succeeds");
    assert!(
        !revocation.is_owed(),
        "a bundle not in rmcp's shape names no token to revoke"
    );

    for kind in [
        McpCredentialKind::Bearer,
        McpCredentialKind::ClientSecret,
        McpCredentialKind::OAuth,
    ] {
        assert!(
            store
                .load_mcp_credentials("api", kind)
                .await
                .expect("load")
                .is_none(),
            "{} should have been cleared",
            kind.label()
        );
    }
    assert!(
        !store.has_mcp_credentials("api").await.expect("has"),
        "and the server should hold nothing at all"
    );
}

/// `remove` is the only command that clears an MCP credential, so requiring a config entry
/// would leave a hand-deleted server's OAuth bundle unreachable from every surface Meka has.
#[tokio::test]
async fn remove_clears_credentials_for_a_server_no_longer_in_config() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("config.toml"), "[mcp]\nstrict = true\n").expect("write config");
    let store = memory_token_store().await;
    store
        .save_mcp_credentials(
            "retired",
            meka_store::McpCredentialKind::OAuth,
            r#"{"client_id":"c","token_response":{"access_token":"at","token_type":"bearer"}}"#,
            "",
        )
        .await
        .expect("save");

    let directories = meka_base::paths::Directories::new(Some(dir.path().to_path_buf()), None);
    let result = remove_server("retired", &store, &directories).await;
    let revocation = result.expect("removing an orphaned credential succeeds");
    assert!(!revocation.is_owed(), "no grant was stored to clear");

    assert!(
        store
            .load_mcp_credentials("retired", meka_store::McpCredentialKind::OAuth)
            .await
            .expect("load")
            .is_none(),
        "the stored OAuth bundle must be gone"
    );
}

/// The relaxation above must not turn every typo into a silent success: with no config entry
/// *and* no stored credential there is genuinely nothing to remove.
#[tokio::test]
async fn remove_still_refuses_a_name_that_exists_nowhere() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("config.toml"), "[mcp]\nstrict = true\n").expect("write config");
    let store = memory_token_store().await;

    let directories = meka_base::paths::Directories::new(Some(dir.path().to_path_buf()), None);
    let result = remove_server("typo", &store, &directories).await;

    let error = match result {
        Ok(_) => panic!("removing a name that exists nowhere must fail"),
        Err(error) => error.to_string(),
    };
    assert!(error.contains("no MCP server named 'typo'"), "{error}");
}

fn http(name: &str) -> McpServerConfig {
    let mut config = McpServerConfig::for_test(name);
    config.transport = McpTransport::Http;
    config.url = Some(format!("http://{name}.example/mcp"));
    config.command = None;
    config.args = None;
    config.env = None;
    config
}

fn stdio(name: &str) -> McpServerConfig {
    let mut config = McpServerConfig::for_test(name);
    config.transport = McpTransport::Stdio;
    config.url = None;
    config.headers = None;
    config.command = Some("cmd".to_string());
    config
}

/// An http entry carries none of a stdio server's keys and a stdio entry none of an http
/// server's, each refused on its own.
#[test]
fn a_stray_key_is_refused_on_its_own_for_either_transport() {
    let pair = |key: &str, value: &str| {
        std::collections::HashMap::from([(key.to_string(), value.to_string())])
    };
    let mut with_command = http("x");
    with_command.command = Some("cmd".to_string());
    let mut with_args = http("x");
    with_args.args = Some(vec!["a".to_string()]);
    let mut with_env = http("x");
    with_env.env = Some(pair("K", "v"));
    let mut with_url = stdio("x");
    with_url.url = Some("http://x.example".to_string());
    let mut with_headers = stdio("x");
    with_headers.headers = Some(pair("H", "v"));
    for (key, config) in [
        ("command", with_command),
        ("args", with_args),
        ("env", with_env),
        ("url", with_url),
        ("headers", with_headers),
    ] {
        let error = validate_server_shape(&config).expect_err(key);
        assert!(error.to_string().contains(key), "{key}: {error}");
    }
}

/// The entry written carries its `env` and `headers` as inline tables, keys in order, and
/// leaves an empty map out.
#[test]
fn the_written_entry_carries_its_env_and_headers() {
    let mut config = http("x");
    config.headers = Some(std::collections::HashMap::from([
        ("B".to_string(), "2".to_string()),
        ("A".to_string(), "1".to_string()),
    ]));
    let rendered = server_config_to_table(&config).to_string().replace(' ', "");
    assert!(rendered.contains("headers={A=\"1\",B=\"2\"}"), "{rendered}");
    let mut config = stdio("y");
    config.env = Some(std::collections::HashMap::from([(
        "K".to_string(),
        "v".to_string(),
    )]));
    let rendered = server_config_to_table(&config).to_string().replace(' ', "");
    assert!(rendered.contains("env={K=\"v\"}"), "{rendered}");
    let mut config = http("z");
    config.headers = Some(std::collections::HashMap::new());
    let rendered = server_config_to_table(&config).to_string();
    assert!(!rendered.contains("headers"), "{rendered}");
}
