use meka_runtime::installation::mcp::server_config_to_table;

use super::*;

async fn memory_token_store() -> TokenStore {
    meka_store::Store::for_test().await.token_store()
}

fn bare_add(name: &str, location: Option<&str>) -> AddArgs {
    AddArgs {
        name: name.to_string(),
        location: location.map(str::to_string),
        args: Vec::new(),
        transport: None,
        env: Vec::new(),
        header: Vec::new(),
        auth: None,
        on_stdin: None,
        client_id: None,
        signing_key: None,
        signing_algorithm: None,
        scope: Vec::new(),
        redirect_port: None,
        permission: None,
        no_login: false,
        allow_tool: Vec::new(),
        disable_tool: Vec::new(),
        eager_load_tool: Vec::new(),
        deferral: None,
        tool_permission: Vec::new(),
        disabled: false,
        required: false,
    }
}

#[test]
fn resolve_autodetects_http_from_url() {
    let resolved = resolve_add_args(bare_add("notion", Some("https://mcp.notion.com/mcp")))
        .expect("should resolve");
    assert_eq!(resolved.transport, McpTransport::Http);
    assert_eq!(resolved.url.as_deref(), Some("https://mcp.notion.com/mcp"));
    assert!(resolved.command.is_none());
    assert!(resolved.auth.is_none());
}

#[test]
fn resolve_autodetects_stdio_from_command() {
    let mut args = bare_add("pg", Some("npx"));
    args.args = vec![
        "-y".to_string(),
        "@modelcontextprotocol/server-postgres".to_string(),
    ];
    let resolved = resolve_add_args(args).expect("should resolve");
    assert_eq!(resolved.transport, McpTransport::Stdio);
    assert_eq!(resolved.command.as_deref(), Some("npx"));
    assert_eq!(resolved.stdio_args.len(), 2);
    assert!(resolved.url.is_none());
}

#[test]
fn resolve_http_requires_location() {
    let err = resolve_add_args({
        let mut args = bare_add("srv", None);
        args.transport = Some(McpTransport::Http);
        args
    })
    .expect_err("http with no URL should error");
    assert!(format!("{err}").contains("http transport needs a URL"));
}

#[test]
fn resolve_stdio_requires_command() {
    let err = resolve_add_args({
        let mut args = bare_add("srv", None);
        args.transport = Some(McpTransport::Stdio);
        args
    })
    .expect_err("stdio with no command should error");
    assert!(format!("{err}").contains("stdio transport needs an executable"));
}

#[test]
fn resolve_http_rejects_trailing_args() {
    let mut args = bare_add("srv", Some("https://example.com"));
    args.args = vec!["extra".to_string()];
    let err = resolve_add_args(args).expect_err("should reject trailing args on http");
    assert!(format!("{err}").contains("trailing arguments"));
}

#[test]
fn resolve_rejects_env_on_http() {
    let mut args = bare_add("srv", Some("https://example.com"));
    args.env = vec!["K=V".to_string()];
    let err = resolve_add_args(args).expect_err("env on http should error");
    assert!(format!("{err}").contains("`--env` is stdio-only"));
}

#[test]
fn resolve_rejects_header_on_stdio() {
    let mut args = bare_add("srv", Some("/usr/bin/mcp"));
    args.header = vec!["X-Custom=1".to_string()];
    let err = resolve_add_args(args).expect_err("header on stdio should error");
    assert!(format!("{err}").contains("`--header` is HTTP-only"));
}

#[test]
fn resolve_rejects_auth_token_with_auth_flag() {
    let mut args = bare_add("srv", Some("https://example.com"));
    args.on_stdin = Some(McpSecretKind::Bearer);
    args.auth = Some(crate::cli::McpAuthKind::OAuth);
    let err = resolve_add_args(args).expect_err("mutually exclusive flags");
    assert!(format!("{err}").contains("cannot be combined"));
}

#[test]
fn resolve_client_credentials_requires_id_and_secret() {
    let mut args = bare_add("srv", Some("https://example.com"));
    args.auth = Some(crate::cli::McpAuthKind::ClientCredentials);
    let err = resolve_add_args(args).expect_err("missing client-id");
    assert!(format!("{err}").contains("--client-id"));
}

#[test]
fn resolve_oauth_builds_empty_config_when_no_flags() {
    let mut args = bare_add("notion", Some("https://mcp.notion.com/mcp"));
    args.auth = Some(crate::cli::McpAuthKind::OAuth);
    let resolved = resolve_add_args(args).expect("should resolve");
    match resolved.auth {
        Some(McpAuthConfig::OAuth {
            client_id,
            scopes,
            redirect_port,
        }) => {
            assert!(client_id.is_none());
            assert!(scopes.is_none());
            assert!(redirect_port.is_none());
        }
        other => panic!("expected OAuth auth, got {:?}", other.is_some()),
    }
}

/// A flag of the OAuth family configures an `[auth]` block, so one given with no `--auth` is
/// refused, beside a bearer token too: accepted there, it would be dropped without a word.
#[test]
fn resolve_rejects_oauth_flags_without_auth() {
    for on_stdin in [None, Some(McpSecretKind::Bearer)] {
        let mut args = bare_add("srv", Some("https://example.com"));
        args.client_id = Some("id".to_string());
        args.on_stdin = on_stdin;
        let err = resolve_add_args(args).expect_err("orphan oauth flag");
        assert!(format!("{err}").contains("OAuth-family flags"), "{err}");
    }
}

#[test]
fn resolve_auth_token_works_alone() {
    let mut args = bare_add("srv", Some("https://example.com"));
    args.on_stdin = Some(McpSecretKind::Bearer);
    let resolved = resolve_add_args(args).expect("should resolve");
    assert_eq!(resolved.on_stdin, Some(McpSecretKind::Bearer));
    assert!(resolved.auth.is_none());
}

/// `--auth client_credentials` cannot authenticate without one, so `add` says so at add time
/// rather than letting the first connect fail.
#[test]
fn client_credentials_without_a_secret_is_refused() {
    let mut args = bare_add("srv", Some("https://example.com"));
    args.auth = Some(crate::cli::McpAuthKind::ClientCredentials);
    args.client_id = Some("id".to_string());
    let error = resolve_add_args(args).expect_err("no secret should be refused");
    assert!(
        format!("{error}").contains("--client-secret-stdin"),
        "the error should name the flag that supplies it, got: {error}"
    );
}

#[test]
fn parse_kv_pairs_rejects_missing_separator() {
    let err = parse_kv_pairs("--env", &["bad".to_string()]).expect_err("no = should error");
    assert!(format!("{err}").contains("--env"));
    assert!(format!("{err}").contains("KEY=VALUE"));
}

#[test]
fn parse_kv_pairs_rejects_empty_key() {
    let err =
        parse_kv_pairs("--header", &["=value".to_string()]).expect_err("empty key should error");
    assert!(format!("{err}").contains("empty key"));
}

#[test]
fn build_server_table_emits_oauth_block() {
    let mut args = bare_add("notion", Some("https://mcp.notion.com/mcp"));
    args.auth = Some(crate::cli::McpAuthKind::OAuth);
    args.scope = vec!["read".to_string(), "write".to_string()];
    args.redirect_port = Some(8400);
    let resolved = resolve_add_args(args).expect("resolve");
    // Parse it back through toml to confirm the schema matches what ResolvedConfig expects.
    // Checking the textual rendering is fragile because toml_edit decides when to emit a
    // standalone `[mcp.servers.auth]` header.
    let mut doc = toml_edit::DocumentMut::new();
    let mut servers = toml_edit::ArrayOfTables::new();
    servers.push(server_config_to_table(&resolved_to_server_config(
        &resolved,
    )));
    doc.insert(
        "mcp",
        toml_edit::Item::Table({
            let mut t = toml_edit::Table::new();
            t.insert("servers", toml_edit::Item::ArrayOfTables(servers));
            t
        }),
    );
    let parsed: meka_base::config::ConfigFile =
        toml::from_str(&doc.to_string()).expect("valid config");
    let servers = parsed.mcp.expect("mcp").servers.expect("servers");
    assert_eq!(servers.len(), 1);
    let server = &servers[0];
    assert_eq!(server.name, "notion");
    assert!(matches!(
        &server.auth,
        Some(meka_base::config::McpAuthConfig::OAuth { redirect_port: Some(8400), scopes: Some(s), .. })
        if s == &vec!["read".to_string(), "write".to_string()]
    ));
}

/// `--required` is written by exactly one `if` in `build_server_table`, and nothing else
/// asserts it. Without this, dropping that branch leaves `meka mcp add --required` silently
/// producing an optional server with the whole suite still green.
#[test]
fn build_server_table_persists_required_only_when_set() {
    let round_trip = |required: bool| {
        let mut args = bare_add("bridge", Some("http://127.0.0.1:9100/mcp"));
        args.required = required;
        let resolved = resolve_add_args(args).expect("resolve");
        let mut doc = toml_edit::DocumentMut::new();
        let mut servers = toml_edit::ArrayOfTables::new();
        servers.push(server_config_to_table(&resolved_to_server_config(
            &resolved,
        )));
        doc.insert(
            "mcp",
            toml_edit::Item::Table({
                let mut table = toml_edit::Table::new();
                table.insert("servers", toml_edit::Item::ArrayOfTables(servers));
                table
            }),
        );
        let parsed: meka_base::config::ConfigFile =
            toml::from_str(&doc.to_string()).expect("valid config");
        parsed.mcp.expect("mcp").servers.expect("servers")[0].required
    };
    assert_eq!(round_trip(true), Some(true));
    // Left out entirely when false, so the server keeps inheriting `[mcp].default_required`.
    assert_eq!(round_trip(false), None);
}

/// `--deferral` is written as the key, and left out when the flag was not given, so the server
/// keeps inheriting `[mcp].deferral`; a spelling outside the three is refused at the flag.
#[test]
fn build_server_table_persists_deferral_only_when_set() {
    let round_trip = |deferral: Option<meka_base::config::Deferral>| {
        let mut args = bare_add("bridge", Some("http://127.0.0.1:9100/mcp"));
        args.deferral = deferral;
        let resolved = resolve_add_args(args)?;
        let mut doc = toml_edit::DocumentMut::new();
        let mut servers = toml_edit::ArrayOfTables::new();
        servers.push(server_config_to_table(&resolved_to_server_config(
            &resolved,
        )));
        doc.insert(
            "mcp",
            toml_edit::Item::Table({
                let mut table = toml_edit::Table::new();
                table.insert("servers", toml_edit::Item::ArrayOfTables(servers));
                table
            }),
        );
        let parsed: meka_base::config::ConfigFile =
            toml::from_str(&doc.to_string()).expect("valid config");
        Ok::<_, anyhow::Error>(parsed.mcp.expect("mcp").servers.expect("servers")[0].deferral)
    };
    assert_eq!(
        round_trip(Some(meka_base::config::Deferral::Eager)).expect("resolve"),
        Some(meka_base::config::Deferral::Eager)
    );
    assert_eq!(round_trip(None).expect("resolve"), None);
    use clap::Parser as _;
    let refused = crate::cli::Cli::try_parse_from([
        "meka",
        "mcp",
        "add",
        "--deferral",
        "lazy",
        "bridge",
        "http://127.0.0.1:9100/mcp",
    ])
    .expect_err("refused at the flag");
    assert!(
        refused.to_string().contains("deferred, eager, hidden"),
        "{refused}"
    );
}

fn server_named(name: &str) -> McpServerConfig {
    let resolved = resolve_add_args(bare_add(name, Some("https://example.test/mcp")))
        .expect("resolve add args");
    resolved_to_server_config(&resolved)
}

/// What `meka mcp add` does about a login is decided by its flags and the probe together: a
/// server that wants authorization is logged in to by the flow a flag or its challenge names,
/// and only where neither names one is it left for a person to say. `--no-login` sets a login
/// aside, and so does `--disabled`, since no login connects a disabled server.
#[test]
fn an_add_leaves_the_login_to_a_person_only_where_no_flag_or_challenge_names_one() {
    use crate::cli::McpAuthKind;

    #[derive(Clone, Copy, Debug, Default)]
    struct Flags {
        auth: Option<McpAuthKind>,
        no_login: bool,
        disabled: bool,
    }
    let resolved = |flags: Flags| {
        let mut args = bare_add("srv", Some("https://example.com"));
        args.auth = flags.auth;
        args.no_login = flags.no_login;
        args.disabled = flags.disabled;
        if flags.auth == Some(McpAuthKind::ClientCredentials) {
            args.client_id = Some("id".to_string());
            args.on_stdin = Some(McpSecretKind::ClientSecret);
        }
        resolve_add_args(args).expect("resolve")
    };
    let unadvertised = ProbeOutcome::AuthRequired {
        advertises_oauth: false,
    };
    let advertised = ProbeOutcome::AuthRequired {
        advertises_oauth: true,
    };
    let bare = Flags::default();
    let oauth = Flags {
        auth: Some(McpAuthKind::OAuth),
        ..bare
    };
    let client_credentials = Flags {
        auth: Some(McpAuthKind::ClientCredentials),
        ..bare
    };
    let no_login = |flags: Flags| Flags {
        no_login: true,
        ..flags
    };
    let disabled = |flags: Flags| Flags {
        disabled: true,
        ..flags
    };
    for (flags, probe, expected) in [
        (bare, &unadvertised, AddLogin::Unstated),
        (bare, &advertised, AddLogin::Flow),
        (oauth, &unadvertised, AddLogin::Flow),
        (client_credentials, &unadvertised, AddLogin::Flow),
        (no_login(bare), &unadvertised, AddLogin::Skipped),
        (disabled(bare), &unadvertised, AddLogin::Skipped),
        (disabled(bare), &advertised, AddLogin::Skipped),
        (bare, &ProbeOutcome::Open, AddLogin::None),
        (bare, &ProbeOutcome::Inconclusive, AddLogin::None),
        (disabled(bare), &ProbeOutcome::Open, AddLogin::None),
        (oauth, &ProbeOutcome::Open, AddLogin::Flow),
        (
            no_login(oauth),
            &ProbeOutcome::Inconclusive,
            AddLogin::Skipped,
        ),
        (disabled(oauth), &ProbeOutcome::Open, AddLogin::Skipped),
        (client_credentials, &ProbeOutcome::Open, AddLogin::None),
    ] {
        assert_eq!(
            login_after_add(&resolved(flags), probe),
            expected,
            "{flags:?}, {probe:?}"
        );
    }
}

/// A login nobody chose over the bearer is refused for a server with a stored bearer **whichever
/// branch it would take**.
///
/// Both are covered because they fail differently. With no `[auth]` block, login invents one
/// and persists `type = "oauth"` to config.toml, making the broken pairing permanent. With one
/// hand-added to config, nothing is invented but the flow still runs and deposits a bundle
/// beside a bearer no connect presents again. A guard sited inside the first branch leaves the
/// second wide open.
#[tokio::test]
async fn login_is_refused_for_a_server_that_has_a_stored_bearer() {
    for auth in [
        None,
        Some(McpAuthConfig::OAuth {
            client_id: None,
            scopes: None,
            redirect_port: None,
        }),
    ] {
        let store = memory_token_store().await;
        store
            .save_mcp_credentials(
                "api",
                meka_store::McpCredentialKind::Bearer,
                "bearer-not-a-real-token",
                "https://example.test/mcp",
            )
            .await
            .expect("save");

        let mut server = server_named("api");
        let had_auth = auth.is_some();
        server.auth = auth;

        let error = login_server(
            std::slice::from_ref(&server),
            &meka_base::config::McpOverlay::default(),
            &store,
            "api",
            Arc::new(TerminalLogin),
            &meka_base::paths::Directories::new(None, None),
            OverABearer::Refuse,
        )
        .await
        .expect_err("a stored bearer must stop the login");
        assert!(
            format!("{error}").contains("meka mcp logout api"),
            "the error should name the command that drops it (auth block: {had_auth}), got: {error}"
        );
        assert_eq!(
            store
                .load_mcp_credentials("api", meka_store::McpCredentialKind::Bearer)
                .await
                .expect("load")
                .map(|stored| stored.secret)
                .as_deref(),
            Some("bearer-not-a-real-token"),
            "and it must not have cleared the bearer it refused over (auth block: {had_auth})"
        );
    }
}

/// OAuth bundles are keyed by server name and nothing prunes them, so a hand-deleted
/// `[[mcp.servers]]` entry leaves a live refresh token behind. This diff is the only thing that
/// can name one.
#[tokio::test]
async fn orphaned_credentials_names_bundles_no_server_claims() {
    let store = memory_token_store().await;
    for name in ["linear", "retired"] {
        store
            .save_mcp_credentials(
                name,
                meka_store::McpCredentialKind::OAuth,
                r#"{"client_id":"c","token_response":{"access_token":"at","token_type":"bearer"}}"#,
                "",
            )
            .await
            .expect("save");
    }

    // `notion` is configured but never logged in to, which is not an orphan: the diff runs in
    // one direction only.
    let servers = vec![server_named("linear"), server_named("notion")];
    let orphans = meka_runtime::installation::mcp::orphaned_credentials(&servers, &store)
        .await
        .expect("diff credentials against servers");
    assert_eq!(orphans, vec!["retired".to_string()]);
}

/// A name whose config entry was deleted by hand keeps its credentials, so the name is free
/// while the secret is not. Re-adding it must not attach that secret to the new server.
///
/// The leak this stops: `add api https://first…  --auth-token-stdin`, hand-delete the entry,
/// then `add api https://second…` with no secret at all. The bearer issued for the first host
/// would be loaded by server name and sent to the second on the first connect, with `mcp get`
/// reporting a credential the user never gave this server.
#[tokio::test]
async fn add_refuses_a_name_whose_credential_outlived_its_config_entry() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("config.toml"), "[mcp]\n").expect("write config");
    let store = memory_token_store().await;
    store
        .save_mcp_credentials(
            "api",
            meka_store::McpCredentialKind::Bearer,
            "bearer-not-a-real-token",
            "",
        )
        .await
        .expect("save the credential the deleted server left behind");

    let directories = meka_base::paths::Directories::new(Some(dir.path().to_path_buf()), None);
    // Loopback discard port: `run_add` must refuse before it can probe, so nothing dials out.
    let result = run_add(
        bare_add("api", Some("http://127.0.0.1:9/mcp")),
        &meka_base::config::McpOverlay::default(),
        &store,
        &directories,
    )
    .await;

    let error = result.expect_err("a name with a stored credential must be refused");
    let message = format!("{error}");
    assert!(
        message.contains("meka mcp remove api"),
        "the error should name the command that clears it, got: {message}"
    );

    let written = std::fs::read_to_string(dir.path().join("config.toml")).expect("read config");
    assert!(
        !written.contains("127.0.0.1"),
        "the refusal must come before the config write, got:\n{written}"
    );
    assert_eq!(
        store
            .load_mcp_credentials("api", meka_store::McpCredentialKind::Bearer)
            .await
            .expect("load")
            .map(|stored| stored.secret)
            .as_deref(),
        Some("bearer-not-a-real-token"),
        "and it must not have destroyed the credential it refused over"
    );
}
