use super::{
    testing::{disabled_level_sentence, fixture_server},
    *,
};
use crate::{instructions::resolve as resolve_instructions, sandbox::resolve_sandbox_backend};

/// A sub-agent's grants have one spelling each, the one a stored spec holds, and an
/// `agent_spawn` grant reads them in any case, refusing `write` with its reason and a word
/// that is none of them naming the ones it takes.
#[test]
fn a_sub_agent_s_grants_have_their_one_spelling() {
    crate::text::assert_one_spelling(
        &MemoryAccess::ALL,
        &["none", "read", "write"],
        "full",
        "none, read, write",
    );
    crate::text::assert_one_spelling(
        &InstructionAccess::ALL,
        &["none", "inherit"],
        "copy",
        "none, inherit",
    );
    assert_eq!(MemoryAccess::parse_grant(" Read "), Ok(MemoryAccess::Read));
    assert_eq!(
        InstructionAccess::parse_grant("INHERIT"),
        Ok(InstructionAccess::Inherit)
    );
    let write = MemoryAccess::parse_grant("write").expect_err("never granted");
    assert!(write.contains("not available to sub-agents"), "{write}");
    let unknown = MemoryAccess::parse_grant("full").expect_err("not a level");
    assert!(unknown.contains(r#"use "none" or "read""#), "{unknown}");
    let unknown = InstructionAccess::parse_grant("copy").expect_err("not a grant");
    assert!(unknown.contains(r#"use "none" or "inherit""#), "{unknown}");
}

/// A tilde is expanded whichever separator follows it.
///
/// `~\projects` is what a Windows user types, because it is what PowerShell's own expansion
/// produces. Matching a literal `"~/"` left it alone, so `/cd` reported the tilde back as a
/// missing directory and `[skills] additional_directories` resolved to a root that never
/// existed. `[web].ca_cert_file` is a path setting like the others, so `~` reaches the home
/// directory instead of the web client failing on a file literally named `~/...`.
#[test]
fn the_ca_cert_path_goes_through_tilde_expansion() {
    let home = crate::paths::expand_user_path("~").expect("a home directory");
    let file = WebConfig {
        ca_cert_file: Some("~/certs/corp.pem".to_string()),
        ..WebConfig::default()
    };
    assert_eq!(
        WebClientConfig::from_file(&file).ca_cert_file,
        Some(home.join("certs").join("corp.pem"))
    );
}

#[test]
fn expand_user_path_accepts_either_separator_after_the_tilde() {
    let home = dirs::home_dir().expect("a home directory");

    assert_eq!(expand_user_path("~"), Some(home.clone()));
    assert_eq!(expand_user_path(""), Some(home.clone()));
    assert_eq!(expand_user_path("~/projects"), Some(home.join("projects")));
    #[cfg(windows)]
    assert_eq!(expand_user_path(r"~\projects"), Some(home.join("projects")));

    // Not a tilde-prefixed path: `~foo` is a user reference Meka deliberately does not expand,
    // and it must stay a literal rather than silently becoming `$HOME/foo`.
    assert_eq!(
        expand_user_path("~user/projects"),
        Some(PathBuf::from("~user/projects"))
    );
}

/// `additional_directories` resolution drops what discovery cannot use, and says so each time.
///
/// A repeat, or Meka's own root listed again, makes discovery walk the directory twice and then
/// report every skill in it as shadowed *by itself*, a warning naming one path twice, which
/// an operator can neither act on nor dismiss. The empty entry is the dangerous one: it would
/// expand to `$HOME` and make the whole home directory a skills root.
#[test]
fn additional_directories_drops_repeats_the_native_root_and_empty_entries() {
    let native = PathBuf::from("/config/skills");
    let resolved = resolve_skills_additional_directories(
        &[
            "/a/skills".to_string(),
            "/a/skills".to_string(),
            "/config/skills".to_string(),
            "  ".to_string(),
            "/b/skills".to_string(),
        ],
        Some(native.as_path()),
    );
    assert_eq!(
        resolved,
        vec![PathBuf::from("/a/skills"), PathBuf::from("/b/skills")],
        "order is precedence, so it has to be preserved"
    );

    // With no native root there is nothing to compare against, and the rest still applies.
    assert_eq!(
        resolve_skills_additional_directories(&["/a".to_string(), "/a".to_string()], None),
        vec![PathBuf::from("/a")]
    );
}

/// The empty entry would expand to `$HOME` and, being a directory, be read whole into the
/// prompt; a repeat would put one file's text in twice.
#[test]
fn instruction_files_drop_repeats_and_empty_entries() {
    let resolved = resolve_instruction_files(&[
        "AGENTS.md".to_string(),
        "/srv/notes/site.md".to_string(),
        "AGENTS.md".to_string(),
        " ".to_string(),
    ]);
    assert_eq!(
        resolved,
        vec![
            PathBuf::from("AGENTS.md"),
            PathBuf::from("/srv/notes/site.md")
        ],
        "order is the order in the prompt, so it has to be preserved"
    );
}

/// The overlay a run resolves from `--eager-load-tool` adds each named tool to its server's
/// list once, beside what the file states, and never reaches another server.
#[test]
fn eager_load_overrides_settle_onto_the_named_server_once() {
    let mut servers = vec![fixture_server("notion"), fixture_server("github")];
    servers[0].eager_load_tools = Some(vec!["search".to_string()]);
    let raw = vec![
        "notion:search".to_string(),
        "notion:fetch".to_string(),
        "github:create_issue".to_string(),
    ];
    let overlay = McpOverlay {
        eager_load_tools: eager_load_overrides(&raw, &servers),
        ..Default::default()
    };
    let settled: Vec<McpServerConfig> = servers
        .iter()
        .map(|server| overlay.settled(server))
        .collect();
    assert_eq!(
        settled[0].eager_load_tools.as_deref(),
        Some(&["search".to_string(), "fetch".to_string()][..]),
        "appended once each to the file's list"
    );
    assert_eq!(
        settled[1].eager_load_tools.as_deref(),
        Some(&["create_issue".to_string()][..])
    );
    assert_eq!(
        servers[0].eager_load_tools.as_deref(),
        Some(&["search".to_string()][..]),
        "the entry as the file states it is untouched"
    );
}

/// What a restart alone applies: a section read at startup whose content moved, `[mcp]` for
/// its own keys and never for `[[mcp.servers]]`, which serving the file applies, and nothing
/// for a section written out empty where it was absent.
#[test]
fn the_sections_awaiting_a_restart_are_those_read_at_startup_alone() {
    let table = |text: &str| text.parse::<toml::Table>().expect("toml");
    let started = table(
        "default_profile = \"a\"\n[mcp]\ngrace = \"5s\"\n[[mcp.servers]]\nname = \"x\"\n\
             transport = \"stdio\"\ncommand = \"c\"\n",
    );
    let served_only = table(
        "default_profile = \"b\"\n[profiles.p]\naccount = \"a\"\nmodel = \"m\"\n[mcp]\n\
             grace = \"5s\"\n[[mcp.servers]]\nname = \"y\"\ntransport = \"stdio\"\ncommand = \
             \"c\"\n[display]\n",
    );
    assert_eq!(
        sections_awaiting_restart(&started, &served_only),
        Vec::<&str>::new(),
        "the served sections, and an empty table, are no restart"
    );
    let startup_only = table(
        "default_profile = \"a\"\n[mcp]\ngrace = \"9s\"\n[[mcp.servers]]\nname = \"x\"\n\
             transport = \"stdio\"\ncommand = \"c\"\n[permissions]\ndefault = \"read\"\n",
    );
    assert_eq!(sections_awaiting_restart(&started, &startup_only), [
        "mcp",
        "permissions"
    ]);
}

/// A value missing either side of the colon is dropped; one naming a server the file does
/// not hold yet is kept, for the entry a later add may make; both sides are trimmed.
#[test]
fn eager_load_overrides_keep_every_well_formed_value() {
    let servers = vec![fixture_server("notion")];
    let raw = vec![
        "later:search".to_string(),
        "no-colon".to_string(),
        ":missing-server".to_string(),
        "missing-tool:".to_string(),
        String::new(),
        "  notion : search  ".to_string(),
    ];
    let eager = |server: &str| EagerLoadOverride {
        server: server.to_string(),
        tool: "search".to_string(),
    };
    assert_eq!(eager_load_overrides(&raw, &servers), vec![
        eager("later"),
        eager("notion")
    ]);
}

#[test]
fn web_config_all_fields_parse() {
    let toml_str = r#"
[web]
request_timeout = "60s"
connect_timeout = "5s"
read_timeout = "10s"
max_redirects = 3
proxy = "socks5h://127.0.0.1:1080"
ca_cert_file = "/etc/ssl/corp.pem"
https_only = true
min_tls_version = "1.3"
danger_accept_invalid_certs = true
danger_accept_invalid_hostnames = true
"#;
    let config: ConfigFile = toml::from_str(toml_str).expect("parse toml");
    let web = config.web.expect("web present");
    assert_eq!(
        web.request_timeout,
        Some(std::time::Duration::from_secs(60))
    );
    assert_eq!(web.connect_timeout, Some(std::time::Duration::from_secs(5)));
    assert_eq!(web.read_timeout, Some(std::time::Duration::from_secs(10)));
    assert_eq!(web.max_redirects, Some(3));
    assert_eq!(web.proxy.as_deref(), Some("socks5h://127.0.0.1:1080"));
    assert_eq!(web.ca_cert_file.as_deref(), Some("/etc/ssl/corp.pem"));
    assert_eq!(web.https_only, Some(true));
    assert_eq!(web.min_tls_version.as_deref(), Some("1.3"));
    assert_eq!(web.danger_accept_invalid_certs, Some(true));
    assert_eq!(web.danger_accept_invalid_hostnames, Some(true));
}

#[test]
fn web_client_config_defaults_from_empty_file() {
    // Empty [web] → sensible defaults; no user-surprising failures.
    let file = WebConfig::default();
    let config = WebClientConfig::from_file(&file);
    assert_eq!(
        config.headers.get("user-agent"),
        default_web_headers().get("user-agent")
    );
    assert_eq!(config.request_timeout, std::time::Duration::from_secs(30));
    assert!(config.connect_timeout.is_none());
    assert!(config.read_timeout.is_none());
    assert_eq!(config.max_redirects, 10);
    assert!(config.proxy.is_none());
    assert!(config.ca_cert_file.is_none());
    assert!(!config.https_only);
    assert!(config.min_tls_version.is_none());
    assert!(!config.danger_accept_invalid_certs);
    assert!(!config.danger_accept_invalid_hostnames);
}

#[test]
fn web_client_config_resolves_full_file() {
    let file = WebConfig {
        headers: Some(WebHeaders(
            [(
                reqwest::header::USER_AGENT,
                reqwest::header::HeaderValue::from_static("ua"),
            )]
            .into_iter()
            .collect(),
        )),
        request_timeout: Some(std::time::Duration::from_secs(60)),
        connect_timeout: Some(std::time::Duration::from_secs(5)),
        read_timeout: Some(std::time::Duration::from_secs(10)),
        max_redirects: Some(0),
        proxy: Some("http://proxy.local:8080".to_string()),
        ca_cert_file: Some("/tmp/ca.pem".to_string()),
        https_only: Some(true),
        min_tls_version: Some("1.3".to_string()),
        danger_accept_invalid_certs: Some(true),
        danger_accept_invalid_hostnames: Some(true),
        refuse_private_destinations: None,
    };
    let config = WebClientConfig::from_file(&file);
    assert_eq!(
        config
            .headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_bytes()))
            .collect::<Vec<_>>(),
        [("user-agent", b"ua".as_slice())],
        "a stated set replaces Meka's whole"
    );
    assert_eq!(config.request_timeout, std::time::Duration::from_secs(60));
    assert_eq!(
        config.connect_timeout,
        Some(std::time::Duration::from_secs(5))
    );
    assert_eq!(
        config.read_timeout,
        Some(std::time::Duration::from_secs(10))
    );
    assert_eq!(config.max_redirects, 0);
    assert_eq!(config.proxy.as_deref(), Some("http://proxy.local:8080"));
    assert_eq!(
        config.ca_cert_file.as_deref(),
        Some(std::path::Path::new("/tmp/ca.pem"))
    );
    assert!(config.https_only);
    assert_eq!(config.min_tls_version, Some(MinTlsVersion::V1_3));
    assert!(config.danger_accept_invalid_certs);
    assert!(config.danger_accept_invalid_hostnames);
}

/// `[web].headers` keeps the order the file writes; an empty table is a set of none, and unset
/// is Chrome's. A name given twice in any case, a name or a value a header cannot carry, a
/// value that is not a string and a header Meka sets itself are refused naming the key.
#[test]
fn web_headers_keep_their_order_and_refuse_what_a_request_cannot_carry() {
    let headers = |text: &str| -> Option<reqwest::header::HeaderMap> {
        let config: ConfigFile = toml::from_str(text).expect("parse");
        config
            .web
            .and_then(|web| web.headers)
            .map(|headers| headers.0)
    };
    let names = |map: reqwest::header::HeaderMap| -> Vec<String> {
        map.keys().map(ToString::to_string).collect()
    };
    assert_eq!(
        headers("[web.headers]\nZ-Last = \"1\"\nA-First = \"2\"\nM-Middle = \"3\"\n").map(names),
        Some(vec![
            "z-last".to_string(),
            "a-first".to_string(),
            "m-middle".to_string()
        ])
    );
    assert_eq!(
        headers("[web]\nheaders = {}\n").map(|map| map.len()),
        Some(0)
    );
    assert!(
        default_web_headers()
            .keys()
            .all(|name| !is_reserved_web_header(name)),
        "Meka's own set leaves the reserved headers to the client"
    );
    // A server that picks an image's format from `Accept` picks one Meka reads; an APNG is
    // no format a server converts to, only one it serves as it is.
    let accept = default_web_headers()
        .get(reqwest::header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
        .expect("an Accept");
    for media_type in accept
        .split(',')
        .filter_map(|item| item.split(';').next())
        .filter(|media_type| media_type.starts_with("image/") && *media_type != "image/apng")
    {
        assert!(
            crate::image::is_raster_media_type(media_type),
            "{media_type} is advertised but cannot be read"
        );
    }
    for (text, key) in [
        ("[web.headers]\nHost = \"example.org\"\n", "Host"),
        (
            "[web.headers]\naccept-encoding = \"zstd\"\n",
            "accept-encoding",
        ),
        ("[web.headers]\nX-A = \"1\"\nx-a = \"2\"\n", "x-a"),
        ("[web.headers]\n\"Bad Name\" = \"1\"\n", "Bad Name"),
        ("[web.headers]\nX-Bad = \"line\\nbreak\"\n", "X-Bad"),
        ("[web.headers]\nX-Number = 1\n", "integer"),
    ] {
        let error = toml::from_str::<ConfigFile>(text).expect_err("refused");
        assert!(error.to_string().contains(key), "{text}: {error}");
    }
}

#[test]
fn min_tls_version_parse_accepts_all_valid() {
    assert_eq!(MinTlsVersion::parse("1.0"), Some(MinTlsVersion::V1_0));
    assert_eq!(MinTlsVersion::parse("1.1"), Some(MinTlsVersion::V1_1));
    assert_eq!(MinTlsVersion::parse("1.2"), Some(MinTlsVersion::V1_2));
    assert_eq!(MinTlsVersion::parse("1.3"), Some(MinTlsVersion::V1_3));
    // Whitespace trimming.
    assert_eq!(MinTlsVersion::parse("  1.2  "), Some(MinTlsVersion::V1_2));
}

#[test]
fn min_tls_version_parse_rejects_invalid() {
    assert!(MinTlsVersion::parse("1.5").is_none());
    assert!(MinTlsVersion::parse("tls1.3").is_none());
    assert!(MinTlsVersion::parse("").is_none());
}

#[test]
fn web_client_config_rejects_bad_min_tls_falls_back() {
    // Invalid min_tls_version string logs a warn but doesn't abort; we fall through to
    // reqwest's default rather than failing startup on a typo.
    let file = WebConfig {
        min_tls_version: Some("1.5".to_string()),
        ..WebConfig::default()
    };
    let config = WebClientConfig::from_file(&file);
    assert!(config.min_tls_version.is_none());
}

#[test]
fn mcp_runtime_fields_parse() {
    let toml_str = r#"
[mcp]
default_permission = "read"
default_required = false
grace = "5s"
connect_timeout = "1m"
stdio_concurrency = 2
http_concurrency = 40
"#;
    let config: ConfigFile = toml::from_str(toml_str).expect("parse toml");
    let mcp = config.mcp.expect("mcp present");
    assert_eq!(mcp.default_permission, Some(Permission::Read));
    assert_eq!(mcp.default_required, Some(false));
    assert_eq!(mcp.grace, Some(std::time::Duration::from_secs(5)));
    assert_eq!(
        mcp.connect_timeout,
        Some(std::time::Duration::from_secs(60))
    );
    assert_eq!(mcp.stdio_concurrency, Some(2));
    assert_eq!(mcp.http_concurrency, Some(40));
}

/// `[mcp].default_permission`, a server's `permission` and its `tool_permissions` are refused
/// where the file is parsed, with the line, the way `[permissions]` is. Dropping a level Meka
/// does not have with a warning, or failing the one server's connection later, tells the user
/// nothing about where to look.
#[test]
fn an_mcp_permission_level_meka_does_not_have_is_refused_at_parse() {
    for body in [
        "[mcp]\ndefault_permission = \"write\"\n",
        "[[mcp.servers]]\nname = \"s\"\ntransport = \"http\"\nurl = \"http://x\"\npermission = \"write\"\n",
        "[[mcp.servers]]\nname = \"s\"\ntransport = \"http\"\nurl = \"http://x\"\n[mcp.servers.tool_permissions]\nsearch = \"write\"\n",
    ] {
        let error = toml::from_str::<ConfigFile>(body)
            .expect_err("write is not a level")
            .to_string();
        assert!(
            error.contains("write") && error.contains("unrestricted"),
            "names the value and the levels Meka has: {error}"
        );
    }
}

/// Every key `migrate-0.45-to-0.46.py` renames is refused by its old name, so a file the script
/// did not see fails at the line rather than being read with the setting silently dropped.
#[test]
fn a_renamed_config_key_is_refused_by_its_old_name() {
    for (old_key, body) in [
        (
            "request_timeout_seconds",
            "[web]\nrequest_timeout_seconds = 30\n",
        ),
        (
            "connect_timeout_seconds",
            "[web]\nconnect_timeout_seconds = 5\n",
        ),
        ("read_timeout_seconds", "[web]\nread_timeout_seconds = 5\n"),
        ("grace_seconds", "[mcp]\ngrace_seconds = 3\n"),
        (
            "connect_timeout_seconds",
            "[mcp]\nconnect_timeout_seconds = 30\n",
        ),
        ("strict", "[mcp]\nstrict = true\n"),
        ("retention_days", "[session]\nretention_days = 30\n"),
        ("budget_tokens", "[thinking]\nbudget_tokens = 1000\n"),
    ] {
        let error = toml::from_str::<ConfigFile>(body)
            .expect_err("the old key must not parse")
            .to_string();
        assert!(error.contains(old_key), "{old_key}: {error}");
    }
}

#[test]
fn mcp_server_disabled_parses() {
    let toml_str = r#"
[[mcp.servers]]
name = "flaky"
transport = "stdio"
command = "npx"
disabled = true
"#;
    let config: ConfigFile = toml::from_str(toml_str).expect("parse toml");
    let servers = config.mcp.unwrap().servers.unwrap();
    assert_eq!(servers.len(), 1);
    assert_eq!(servers[0].disabled, Some(true));
}

#[test]
fn mcp_server_disabled_defaults_false() {
    let toml_str = r#"
[[mcp.servers]]
name = "normal"
transport = "stdio"
command = "npx"
"#;
    let config: ConfigFile = toml::from_str(toml_str).expect("parse toml");
    let servers = config.mcp.unwrap().servers.unwrap();
    assert_eq!(servers[0].disabled, None);
}

#[test]
fn config_file_deserialization() {
    let toml_str = r#"
default_profile = "work"

[accounts.work]
backend = "openai-chat-completions"
base_url = "https://api.openai.com/v1"

[profiles.work]
account = "work"
model = "gpt-4o"
"#;
    let config: ConfigFile = toml::from_str(toml_str).expect("failed to parse toml");
    assert_eq!(config.default_profile.as_deref(), Some("work"));
    let account = config
        .accounts
        .get("work")
        .expect("account should be present");
    assert_eq!(account.backend, "openai-chat-completions");
    assert_eq!(
        account.base_url.as_deref(),
        Some("https://api.openai.com/v1")
    );
    let profile = config
        .profiles
        .get("work")
        .expect("profile should be present");
    assert_eq!(profile.account, "work");
    assert_eq!(profile.model.as_deref(), Some("gpt-4o"));
}

#[test]
fn empty_config_file() {
    let config: ConfigFile = toml::from_str("").expect("failed to parse empty toml");
    assert!(config.accounts.is_empty());
    assert!(config.profiles.is_empty());
    assert!(config.default_profile.is_none());
}

#[test]
fn partial_config_file() {
    let toml_str = r#"
[accounts.main]
backend = "claude-subscription"

[profiles.main]
account = "main"
"#;
    let config: ConfigFile = toml::from_str(toml_str).expect("failed to parse toml");
    let account = config
        .accounts
        .get("main")
        .expect("account should be present");
    assert_eq!(account.backend, "claude-subscription");
    assert!(account.base_url.is_none());
    let profile = config
        .profiles
        .get("main")
        .expect("profile should be present");
    assert!(profile.model.is_none());
}

#[test]
fn a_profile_deserializes_effort_and_thinking_display() {
    let toml_str = r#"
[accounts.work]
backend = "claude-subscription"

[profiles.work]
account = "work"
model = "claude-opus-4-6-20250514"
effort = "medium"
thinking = "budgeted"
thinking_display = "redacted"
"#;
    let config: ConfigFile = toml::from_str(toml_str).expect("failed to parse toml");
    let profile = config
        .profiles
        .get("work")
        .expect("profile should be present");
    assert_eq!(profile.effort.as_deref(), Some("medium"));
    assert_eq!(
        profile.thinking,
        Some(crate::config::ThinkingMode::Budgeted)
    );
    assert_eq!(
        profile.thinking_display,
        Some(crate::config::ThinkingDisplay::Redacted)
    );
}

#[test]
fn the_thinking_block_parses_its_keys() {
    let config: ConfigFile = toml::from_str("[thinking]\nbudget = 10000\n").expect("parse");
    let thinking = config.thinking.expect("[thinking] present");
    assert_eq!(thinking.budget, Some(10_000));
}

#[test]
fn unknown_config_keys_are_rejected() {
    // `deny_unknown_fields`: an unrecognized key errors at load instead of silently doing
    // nothing. An unknown key inside a provider profile (here `reasoning_effort`, which Meka
    // does not accept because the provider owns that default).
    let stale_profile = r#"
[accounts.work]
backend = "chatgpt-subscription"

[profiles.work]
account = "work"
model = "gpt-6-astra"
reasoning_effort = "high"
"#;
    let error = toml::from_str::<ConfigFile>(stale_profile)
        .expect_err("unknown profile key must be rejected")
        .to_string();
    assert!(
        error.contains("reasoning_effort") || error.contains("unknown field"),
        "{error}"
    );
    // A typo'd key inside `[session]`.
    assert!(toml::from_str::<ConfigFile>("[session]\ncontex_window = 1000").is_err());
    // A typo'd top-level section.
    assert!(toml::from_str::<ConfigFile>("[sesion]\nfoo = 1").is_err());
    // The corrected config still parses.
    assert!(toml::from_str::<ConfigFile>("[session]\ncontext_window = 1000000").is_ok());
}

#[test]
fn provider_profile_deserializes_capability_knobs() {
    let toml_str = r#"
[accounts.work]
backend = "openai-chat-completions"

[profiles.work]
account = "work"
model = "gpt-5.5"
context_window = 1000000
vision = false
max_output_tokens = 64000
"#;
    let config: ConfigFile = toml::from_str(toml_str).expect("failed to parse toml");
    let profile = config
        .profiles
        .get("work")
        .expect("profile should be present");
    assert_eq!(profile.context_window, Some(1_000_000));
    assert_eq!(profile.vision, Some(false));
    assert_eq!(profile.max_output_tokens, Some(64_000));
}

#[test]
fn provider_profile_capability_knobs_default_to_none() {
    let toml_str = r#"
[accounts.work]
backend = "openai-chat-completions"

[profiles.work]
account = "work"
model = "gpt-5.5"
"#;
    let config: ConfigFile = toml::from_str(toml_str).expect("failed to parse toml");
    let profile = config.profiles.get("work").expect("profile present");
    assert_eq!(profile.context_window, None);
    assert_eq!(profile.vision, None);
    assert_eq!(profile.max_output_tokens, None);
}

/// Deserialization only: `required` reaches the per-server config, and an omitted one stays
/// `None` so resolution can seed it from `default_required`. What that resolution then
/// produces is covered by `default_required_seeds_required_and_per_server_wins`.
#[test]
fn mcp_required_deserialization() {
    let config: ConfigFile = toml::from_str(
        r#"
[mcp]
default_required = true

[[mcp.servers]]
name = "ida"
transport = "stdio"
command = "ida-mcp"
required = false

[[mcp.servers]]
name = "bridge"
transport = "http"
url = "http://127.0.0.1:9100/mcp"
"#,
    )
    .expect("parse");
    let mcp = config.mcp.expect("mcp table");
    assert_eq!(mcp.default_required, Some(true));
    let servers = mcp.servers.expect("servers");
    assert_eq!(servers[0].required, Some(false), "explicit opt-out");
    assert_eq!(
        servers[1].required, None,
        "inherits default_required at resolve time"
    );
}

#[test]
fn memory_and_skills_config_deserialization() {
    let config: ConfigFile = toml::from_str(
        r#"
[memory]
enabled = false
inline_max_bytes = 4096

[skills]
enabled = true
"#,
    )
    .expect("failed to parse toml");
    let memory = config.memory.as_ref().expect("memory table present");
    assert_eq!(memory.enabled, Some(false));
    assert_eq!(memory.inline_max_bytes, Some(4096));
    assert_eq!(MemoryConfig::inline_max_bytes(config.memory.as_ref()), 4096);
    assert_eq!(
        MemoryConfig::inline_max_bytes(None),
        MEMORY_INLINE_MAX_BYTES_DEFAULT
    );
    assert_eq!(
        config.skills.expect("skills table present").enabled,
        Some(true)
    );
}

#[test]
fn schedule_config_deserialization() {
    let config: ConfigFile = toml::from_str(
        r#"
[schedule]
enabled = true
poll_interval = "5s"
missed_grace = "2h"
gate_timeout = "45s"
max_schedules = 10
"#,
    )
    .expect("failed to parse toml");
    let schedule = ResolvedScheduleConfig::resolve(
        config.schedule,
        crate::permission::EnabledPermissions::DEFAULT,
    );
    assert!(schedule.enabled);
    assert_eq!(schedule.poll_interval, std::time::Duration::from_secs(5));
    assert_eq!(schedule.missed_grace, std::time::Duration::from_secs(7200));
    assert_eq!(schedule.gate_timeout, std::time::Duration::from_secs(45));
    assert_eq!(schedule.max_schedules, 10);
}

#[test]
fn schedule_config_defaults_are_filled_when_absent() {
    let config: ConfigFile = toml::from_str("").expect("empty config parses");
    assert!(config.schedule.is_none());
    let schedule = ResolvedScheduleConfig::resolve(
        config.schedule,
        crate::permission::EnabledPermissions::DEFAULT,
    );
    assert!(schedule.enabled, "scheduling is on unless turned off");
    assert!(!schedule.poll_interval.is_zero());
    assert!(!schedule.gate_timeout.is_zero());
    assert!(schedule.max_schedules > 0);
}

#[test]
fn background_config_deserialization() {
    let config: ConfigFile = toml::from_str(
        "[background]
enabled = true
max_tasks = 3
",
    )
    .expect("config parses");
    let background = ResolvedBackgroundConfig::resolve(config.background);
    assert!(background.enabled);
    assert_eq!(background.max_tasks, 3);
}

#[test]
fn subagents_config_deserialization() {
    let config: ConfigFile = toml::from_str(
        r#"[subagents]
max_depth = 5
disabled_servers = ["mekabridge"]
disabled_tools = ["mcp__notion__create_page", "file_write"]
agent_chosen_profile = true
"#,
    )
    .expect("config parses");
    let subagents = ResolvedSubagentsConfig::resolve(config.subagents);
    assert_eq!(subagents.max_depth, 5);
    assert_eq!(subagents.disabled_servers, vec!["mekabridge".to_string()]);
    assert_eq!(subagents.disabled_tools, vec![
        "mcp__notion__create_page".to_string(),
        "file_write".to_string()
    ]);
    assert!(subagents.agent_chosen_profile);
}

/// Absent `[subagents]` denies nothing. What a sub-agent *receives* is not configured at all:
/// it is granted per `agent_spawn` call and defaults to nothing.
#[test]
fn subagents_defaults_deny_nothing() {
    let config: ConfigFile = toml::from_str("").expect("empty config parses");
    assert!(config.subagents.is_none());
    let subagents = ResolvedSubagentsConfig::resolve(config.subagents);
    assert_eq!(subagents.max_depth, DEFAULT_SUBAGENT_MAX_DEPTH);
    assert!(subagents.disabled_servers.is_empty());
    assert!(subagents.disabled_tools.is_empty());
    assert!(
        !subagents.agent_chosen_profile,
        "a worker runs on its parent's profile unless the operator opens the choice"
    );
}

/// `[subagents]` deliberately has no `memory` key: config withholds capabilities, and the
/// memory store is context a parent can copy into a prompt regardless. Setting one must be an
/// error rather than silently ignored.
#[test]
fn subagents_has_no_memory_key() {
    let error = toml::from_str::<ConfigFile>("[subagents]\nmemory = \"none\"\n")
        .expect_err("an unrecognized key must not be silently ignored");
    assert!(error.to_string().contains("memory"), "{error}");
}

/// Sub-agents can be granted read access but never write: a sub-agent recording what it
/// inferred from one narrow task puts it in front of every future turn.
#[test]
fn memory_grant_parsing_refuses_write() {
    assert_eq!(MemoryAccess::parse_grant("none"), Ok(MemoryAccess::None));
    assert_eq!(MemoryAccess::parse_grant("  READ "), Ok(MemoryAccess::Read));
    let error = MemoryAccess::parse_grant("write").expect_err("write is not grantable");
    assert!(error.contains("not available to sub-agents"), "{error}");
    assert!(error.contains("yourself"), "and says what to do instead");
    assert!(MemoryAccess::parse_grant("readonly").is_err());
}

#[test]
fn instruction_grant_parsing() {
    assert_eq!(
        InstructionAccess::parse_grant("inherit"),
        Ok(InstructionAccess::Inherit)
    );
    assert_eq!(
        InstructionAccess::parse_grant("None"),
        Ok(InstructionAccess::None)
    );
    assert!(InstructionAccess::parse_grant("yes").is_err());
    assert_eq!(InstructionAccess::default(), InstructionAccess::None);
}

/// `min` is "the more restrictive of two", which is what clamps a grant against what the
/// granting agent itself holds.
#[test]
fn memory_access_orders_restrictive_first() {
    assert!(MemoryAccess::None < MemoryAccess::Read);
    assert!(MemoryAccess::Read < MemoryAccess::Write);
    assert_eq!(
        MemoryAccess::Read.min(MemoryAccess::None),
        MemoryAccess::None
    );
    assert_eq!(
        InstructionAccess::Inherit.min(InstructionAccess::None),
        InstructionAccess::None
    );
}

/// The one capability block that is off unless asked for. See [`BackgroundConfig`] for why it
/// departs from `[schedule]` / `[skills]` / `[memory]`.
#[test]
fn background_is_off_by_default() {
    let config: ConfigFile = toml::from_str("").expect("empty config parses");
    assert!(config.background.is_none());
    let background = ResolvedBackgroundConfig::resolve(config.background);
    assert!(
        !background.enabled,
        "background tasks are off unless turned on"
    );
    assert!(background.max_tasks > 0);
}

#[test]
fn background_config_rejects_unknown_keys() {
    assert!(
        toml::from_str::<ConfigFile>(
            "[background]
detach = true
"
        )
        .is_err()
    );
}

#[test]
fn schedule_config_rejects_unknown_keys() {
    assert!(
        toml::from_str::<ConfigFile>(
            "[schedule]
on_exit = \"make build\"
"
        )
        .is_err()
    );
}

/// `[schedule]` refuses `max_jobs` by name rather than reading it as the limit, which is
/// `max_schedules`.
#[test]
fn the_retired_max_jobs_key_is_refused() {
    let error = toml::from_str::<ConfigFile>("[schedule]\nmax_jobs = 10\n")
        .expect_err("the retired key must not parse");
    assert!(error.to_string().contains("max_jobs"), "{error}");
}

/// A sweep queues fires and runs no turn, so there is no budget of turns per sweep: the key is
/// refused by name and line rather than read and ignored.
#[test]
fn the_retired_max_consecutive_fires_key_is_refused() {
    let error =
        toml::from_str::<ConfigFile>("[schedule]\nenabled = true\nmax_consecutive_fires = 3\n")
            .expect_err("the retired key must not parse");
    let said = error.to_string();
    assert!(
        said.contains("max_consecutive_fires") && said.contains("line 3"),
        "{said}"
    );
}

/// Absent tables must stay absent rather than deserializing to something opinionated; the
/// default-on decision lives in `ResolvedConfig::resolve`'s `unwrap_or(true)`, not in the
/// parsed shape.
#[test]
fn memory_and_skills_absent_by_default() {
    let config: ConfigFile = toml::from_str("").expect("empty config parses");
    assert!(config.memory.is_none());
    assert!(config.skills.is_none());
    assert!(MemoryConfig::default().enabled.is_none());
    assert!(SkillsConfig::default().enabled.is_none());
}

/// Both tables are `deny_unknown_fields`, so a typo is a startup error rather than a setting
/// that silently does nothing.
#[test]
fn memory_and_skills_reject_unknown_keys() {
    assert!(
        toml::from_str::<ConfigFile>(
            "[memory]
enabeld = false
"
        )
        .is_err()
    );
    assert!(
        toml::from_str::<ConfigFile>(
            "[skills]
path = \"/tmp\"
"
        )
        .is_err()
    );
}

#[test]
fn session_config_deserialization() {
    let toml_str = r#"
[session]
context_ceiling_percent = 85
retention = "90d"
"#;
    let config: ConfigFile = toml::from_str(toml_str).expect("failed to parse toml");
    let session = config.session.expect("session should be present");
    assert_eq!(session.context_ceiling_percent, Some(85));
    assert_eq!(
        session.retention,
        Some(std::time::Duration::from_secs(90 * 86_400))
    );
}

/// Load warns about every key a profile states that its backend never sends, and not about a
/// blank string, which states nothing.
#[test]
fn load_warns_about_each_stated_key_the_backend_never_sends() {
    let file: ConfigFile = toml::from_str(
        "[accounts.chat]\nbackend = \"openai-chat-completions\"\n\n[profiles.inert]\naccount = \
             \"chat\"\nmodel = \"m\"\ndeferred_tools = \"native\"\ncyber_access_program = \
             \"daybreak_blue\"\n\n[profiles.blank]\naccount = \"chat\"\nmodel = \
             \"m\"\ncyber_access_program = \" \"\n",
    )
    .expect("a config");
    let captured = crate::streams::capture::capture_logs(tracing::Level::WARN);
    warn_about_inert_profile_keys(&file.accounts, &file.profiles);
    let logged = captured.logged();
    for key in ["deferred_tools", "cyber_access_program"] {
        assert!(
            logged.contains(&format!("profile 'inert' sets `{key}`")),
            "{logged}"
        );
    }
    assert!(!logged.contains("profile 'blank'"), "{logged}");
}

/// Unset, the key takes the endpoint's answer: native where the endpoint is fixed or official,
/// append behind a `base_url`, and Chat Completions never reads it at all.
#[test]
fn deferred_tools_defaults_to_native_on_an_official_endpoint_only() {
    use Backend::*;
    for (backend, has_base_url, expected) in [
        (ClaudeSubscription, false, DeferredTools::Native),
        (ClaudeSubscription, true, DeferredTools::Native),
        (ChatGptSubscription, false, DeferredTools::Native),
        (ChatGptSubscription, true, DeferredTools::Native),
        (AnthropicMessages, false, DeferredTools::Native),
        (AnthropicMessages, true, DeferredTools::Append),
        (OpenAiResponses, false, DeferredTools::Native),
        (OpenAiResponses, true, DeferredTools::Append),
        (OpenAiChatCompletions, false, DeferredTools::Append),
        (OpenAiChatCompletions, true, DeferredTools::Append),
    ] {
        assert_eq!(
            DeferredTools::default_for(backend, has_base_url),
            expected,
            "{backend} base_url={has_base_url}"
        );
    }
    for backend in Backend::ALL {
        assert_eq!(
            backend.reads_profile_key("deferred_tools"),
            backend != OpenAiChatCompletions,
            "{backend}"
        );
    }
}

#[test]
fn the_status_row_is_a_list_of_facts_in_order() {
    let parsed = toml::from_str::<ConfigFile>("[display]\nstatus_row = [\"profile\", \"path\"]\n")
        .expect("a list of facts parses");
    assert_eq!(
        parsed.display.and_then(|display| display.status_row),
        Some(vec![StatusFact::Profile, StatusFact::Path])
    );
    let unknown = toml::from_str::<ConfigFile>("[display]\nstatus_row = [\"badge\"]\n")
        .expect_err("a word that is not a fact must not parse");
    assert!(
        unknown
            .to_string()
            .contains("'badge' is not a status row fact"),
        "{unknown}"
    );
    for retired in [
        "show_path_in_prompt",
        "show_context_in_prompt",
        "tool_params",
        "max_width",
        "show_token_usage",
    ] {
        let error = toml::from_str::<ConfigFile>(&format!("[display]\n{retired} = true\n"))
            .expect_err("the retired key must not parse");
        assert!(error.to_string().contains(retired), "{error}");
    }
    assert_eq!(
        StatusFact::DEFAULT_ROW,
        [
            StatusFact::Profile,
            StatusFact::Path,
            StatusFact::Project,
            StatusFact::Context,
            StatusFact::Tasks,
            StatusFact::Subagents
        ],
        "the default is every fact but the model, in the order each side shows them"
    );
    assert_eq!(
        "model".parse::<StatusFact>(),
        Ok(StatusFact::Model),
        "the model is a fact of its own"
    );
}

/// A config still carrying the key is refused by name, like every retired key, rather than
/// parsed and ignored: a user who set it would otherwise believe requests were still being cut.
#[test]
fn the_retired_context_messages_key_is_refused() {
    let error = toml::from_str::<ConfigFile>("[session]\ncontext_messages = 200\n")
        .expect_err("the retired key must not parse");
    assert!(error.to_string().contains("context_messages"), "{error}");
}

/// The two keys that moved out of `[session]` are refused there by name, with no alias, and
/// read in the section that governs each: the depth cap beside the other sub-agent floors, the
/// send class beside the other screen settings.
#[test]
fn the_keys_that_left_session_are_refused_there_and_read_in_their_sections() {
    for (key, value) in [("subagent_max_depth", "2"), ("send_class", "\"followup\"")] {
        let error = toml::from_str::<ConfigFile>(&format!("[session]\n{key} = {value}\n"))
            .expect_err("a moved key must not parse where it was");
        assert!(error.to_string().contains(key), "{error}");
    }
    let config: ConfigFile =
        toml::from_str("[subagents]\nmax_depth = 2\n\n[display]\nsend_class = \"followup\"\n")
            .expect("the keys parse in their sections");
    assert_eq!(
        ResolvedSubagentsConfig::resolve(config.subagents).max_depth,
        2
    );
    assert_eq!(
        config.display.and_then(|display| display.send_class),
        Some(SendClass::Followup)
    );
}

/// `[display].prompt_padding` reads its three words; a boolean is refused, naming the key,
/// rather than read as one of them.
#[test]
fn prompt_padding_reads_its_words_and_refuses_a_boolean() {
    for padding in PromptPadding::ALL {
        let config: ConfigFile =
            toml::from_str(&format!("[display]\nprompt_padding = \"{padding}\"\n"))
                .expect("each word parses");
        assert_eq!(
            config.display.and_then(|display| display.prompt_padding),
            Some(padding)
        );
    }
    for value in ["true", "false", "\"wide\""] {
        let error = toml::from_str::<ConfigFile>(&format!("[display]\nprompt_padding = {value}\n"))
            .expect_err("only the three words parse");
        assert!(error.to_string().contains("prompt_padding"), "{error}");
    }
}

/// The breakpoint key is `anthropic-messages`'s alone, which is what the two CLI write doors
/// and the load-time check all ask.
#[test]
fn only_the_messages_backend_reads_the_cache_control_key() {
    for backend in Backend::ALL {
        assert_eq!(
            backend.reads_profile_key("cache_control"),
            matches!(backend, Backend::AnthropicMessages),
            "{backend}"
        );
    }
}

/// A config that does not parse must stop Meka, not be swapped for defaults: one mistyped key
/// would otherwise silently run the agent with no profiles, no MCP servers and default
/// permissions, off one warn line among the rest of startup.
#[test]
fn unparseable_config_is_reported_not_ignored() {
    // `load_config_file` carries the parse failure; `validate` is what turns it into an exit.
    let (file, error) = {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("config.toml"), "[session]\nnot_a_key = 1\n")
            .expect("write config");
        load_config_file(&Directories::new(Some(dir.path().to_path_buf()), None))
    };
    assert!(
        file.session.is_none(),
        "a failed parse yields defaults, not partial config"
    );
    let error = error.expect("the parse failure must be reported");
    assert!(error.contains("not_a_key"), "{error}");
}

/// Session cleanup is driven by age alone, so `max_storage_bytes` is not a knob. It must be
/// rejected outright rather than parsed and ignored, which would leave a config that asks for
/// a size cap looking like it got one.
#[test]
fn size_based_cleanup_is_not_configurable() {
    let error = toml::from_str::<ConfigFile>("[session]\nmax_storage_bytes = 52428800\n")
        .expect_err("the key must not parse");
    assert!(error.to_string().contains("max_storage_bytes"), "{error}");
}

#[test]
fn session_config_partial() {
    let toml_str = r#"
[session]
context_ceiling_percent = 50
"#;
    let config: ConfigFile = toml::from_str(toml_str).expect("failed to parse toml");
    let session = config.session.expect("session should be present");
    assert_eq!(session.context_ceiling_percent, Some(50));
    assert!(session.retention.is_none());
}

#[test]
fn session_defaults_applied() {
    let file_session = SessionConfig::default();
    // Retention has no default: unset means keep every session forever.
    assert!(file_session.retention.is_none());
}

#[test]
fn mcp_config_deserialization() {
    let toml_str = r#"
[[mcp.servers]]
name = "postgres"
transport = "stdio"
command = "npx"
args = ["-y", "@modelcontextprotocol/server-postgres"]
permission = "read"

[[mcp.servers]]
name = "web-api"
transport = "http"
url = "http://localhost:8080/mcp"
permission = "workspace"
"#;
    let config: ConfigFile = toml::from_str(toml_str).expect("failed to parse toml");
    let mcp = config.mcp.expect("mcp should be present");
    let servers = mcp.servers.expect("servers should be present");
    assert_eq!(servers.len(), 2);
    assert_eq!(servers[0].name, "postgres");
    assert_eq!(servers[0].transport, McpTransport::Stdio);
    assert_eq!(servers[0].command.as_deref(), Some("npx"));
    assert_eq!(
        servers[0].args.as_deref(),
        Some(
            ["-y", "@modelcontextprotocol/server-postgres"]
                .map(String::from)
                .as_slice()
        )
    );
    assert_eq!(servers[0].permission, Some(Permission::Read));
    assert_eq!(servers[1].name, "web-api");
    assert_eq!(servers[1].transport, McpTransport::Http);
    assert_eq!(servers[1].url.as_deref(), Some("http://localhost:8080/mcp"));
    assert_eq!(servers[1].permission, Some(Permission::Workspace));
}

#[test]
fn mcp_config_empty() {
    let config: ConfigFile = toml::from_str("").expect("failed to parse empty toml");
    assert!(config.mcp.is_none());
}

#[test]
fn session_config_overrides_defaults() {
    let toml_str = r#"
[session]
context_ceiling_percent = 50
retention = "30d"
turn_retention = "36h"
"#;
    let config: ConfigFile = toml::from_str(toml_str).expect("failed to parse toml");
    let file_session = config.session.unwrap_or_default();

    assert_eq!(file_session.context_ceiling_percent, Some(50));
    assert_eq!(
        file_session.retention,
        Some(std::time::Duration::from_secs(30 * 86_400))
    );
    // The same grammar as `retention`, so a window shorter than a day is a plain string too.
    assert_eq!(
        file_session.turn_retention,
        Some(std::time::Duration::from_secs(36 * 3_600))
    );
}

#[test]
fn mcp_auth_client_credentials() {
    let toml_str = r#"
[[mcp.servers]]
name = "api"
transport = "http"
url = "https://api.example.com/mcp"

[mcp.servers.auth]
type = "client_credentials"
client_id = "my-client"
scopes = ["read", "write"]
"#;
    let config: ConfigFile = toml::from_str(toml_str).expect("failed to parse toml");
    let servers = config.mcp.unwrap().servers.unwrap();
    assert_eq!(servers.len(), 1);
    let auth = servers[0].auth.as_ref().expect("auth should be present");
    match auth {
        McpAuthConfig::ClientCredentials { client_id, scopes } => {
            assert_eq!(client_id, "my-client");
            assert_eq!(
                scopes.as_deref(),
                Some(["read".to_string(), "write".to_string()].as_slice())
            );
        }
        other => panic!("expected ClientCredentials, got {other:?}"),
    }
}

/// The resource a token is asked for is the server's own URL, which the MCP authorization
/// spec fixes, so no key states it: one written is refused by name, as every retired key is.
#[test]
fn a_resource_key_on_an_auth_block_is_refused_by_name() {
    for kind in ["client_credentials", "client_credentials_jwt"] {
        let toml_str = format!(
            r#"
[[mcp.servers]]
name = "api"
transport = "http"
url = "https://api.example.com/mcp"

[mcp.servers.auth]
type = "{kind}"
client_id = "my-client"
signing_key_path = "/path/to/key.pem"
resource = "https://api.example.com"
"#
        );
        let toml_str = if kind == "client_credentials" {
            toml_str.replace("signing_key_path = \"/path/to/key.pem\"\n", "")
        } else {
            toml_str
        };
        let error = toml::from_str::<ConfigFile>(&toml_str)
            .expect_err("a resource key is refused")
            .to_string();
        assert!(error.contains("resource"), "{kind}: {error}");
    }
}

#[test]
fn mcp_auth_client_credentials_jwt() {
    let toml_str = r#"
[[mcp.servers]]
name = "api"
transport = "http"
url = "https://api.example.com/mcp"

[mcp.servers.auth]
type = "client_credentials_jwt"
client_id = "my-client"
signing_key_path = "/path/to/key.pem"
signing_algorithm = "ES256"
scopes = ["admin"]
"#;
    let config: ConfigFile = toml::from_str(toml_str).expect("failed to parse toml");
    let servers = config.mcp.unwrap().servers.unwrap();
    let auth = servers[0].auth.as_ref().expect("auth should be present");
    match auth {
        McpAuthConfig::ClientCredentialsJwt {
            client_id,
            signing_key_path,
            signing_algorithm,
            scopes,
        } => {
            assert_eq!(client_id, "my-client");
            assert_eq!(signing_key_path, "/path/to/key.pem");
            assert_eq!(signing_algorithm.as_deref(), Some("ES256"));
            assert_eq!(scopes.as_deref(), Some(["admin".to_string()].as_slice()));
        }
        other => panic!("expected ClientCredentialsJwt, got {other:?}"),
    }
}

#[test]
fn mcp_auth_oauth() {
    let toml_str = r#"
[[mcp.servers]]
name = "github"
transport = "http"
url = "https://mcp.example.com"

[mcp.servers.auth]
type = "oauth"
client_id = "my-app"
scopes = ["repo", "user"]
redirect_port = 9000
"#;
    let config: ConfigFile = toml::from_str(toml_str).expect("failed to parse toml");
    let servers = config.mcp.unwrap().servers.unwrap();
    let auth = servers[0].auth.as_ref().expect("auth should be present");
    match auth {
        McpAuthConfig::OAuth {
            client_id,
            scopes,
            redirect_port,
        } => {
            assert_eq!(client_id.as_deref(), Some("my-app"));
            assert_eq!(
                scopes.as_deref(),
                Some(["repo".to_string(), "user".to_string()].as_slice())
            );
            assert_eq!(*redirect_port, Some(9000));
        }
        other => panic!("expected OAuth, got {other:?}"),
    }
}

#[test]
fn mcp_auth_oauth_minimal() {
    let toml_str = r#"
[[mcp.servers]]
name = "api"
transport = "http"
url = "https://api.example.com/mcp"

[mcp.servers.auth]
type = "oauth"
"#;
    let config: ConfigFile = toml::from_str(toml_str).expect("failed to parse toml");
    let servers = config.mcp.unwrap().servers.unwrap();
    let auth = servers[0].auth.as_ref().expect("auth should be present");
    match auth {
        McpAuthConfig::OAuth {
            client_id,
            scopes,
            redirect_port,
        } => {
            assert!(client_id.is_none());
            assert!(scopes.is_none());
            assert!(redirect_port.is_none());
        }
        other => panic!("expected OAuth, got {other:?}"),
    }
}

#[test]
fn mcp_no_auth() {
    let toml_str = r#"
[[mcp.servers]]
name = "simple"
transport = "http"
url = "https://api.example.com/mcp"
"#;
    let config: ConfigFile = toml::from_str(toml_str).expect("failed to parse toml");
    let servers = config.mcp.unwrap().servers.unwrap();
    assert!(servers[0].auth.is_none());
}

/// A secret in `config.toml` is refused, not ignored.
///
/// `auth_token` and `client_secret` moved into `mcp_credentials`, and the only thing standing
/// between a user with an old config and a silently unauthenticated server is
/// `deny_unknown_fields`. Dropped instead of refused, the key would parse away and the connect
/// would fail later with a 401 that names nothing; `McpAuthConfig` in particular did not carry
/// the attribute until this change, so its `client_secret` would have vanished quietly.
///
/// The message is deliberately serde's own. Naming the retired key specially would be code that
/// remembers a previous version, which only the migration ledger may do.
#[test]
fn a_secret_left_in_config_is_refused_rather_than_ignored() {
    let bearer = r#"
[[mcp.servers]]
name = "simple"
transport = "http"
url = "https://api.example.com/mcp"
auth_token = "bearer-token"
"#;
    let error = toml::from_str::<ConfigFile>(bearer).expect_err("a retired key must not parse");
    assert!(
        error.to_string().contains("auth_token"),
        "the refusal must name the offending key: {error}"
    );

    let secret = r#"
[[mcp.servers]]
name = "simple"
transport = "http"
url = "https://api.example.com/mcp"

[mcp.servers.auth]
type = "client_credentials"
client_id = "my-client"
client_secret = "my-secret"
"#;
    let error = toml::from_str::<ConfigFile>(secret).expect_err("a retired key must not parse");
    assert!(
        error.to_string().contains("client_secret"),
        "the refusal must name the offending key: {error}"
    );
}

#[test]
fn tools_config_deserialization() {
    let toml_str = r#"
[tools]
allowed_tools = ["file_read", "file_find"]
disabled_tools = ["web_fetch"]

[tools.tool_permissions]
shell_execute = "workspace"
file_read = "unrestricted"
"#;
    let config: ConfigFile = toml::from_str(toml_str).expect("failed to parse toml");
    let tools = config.tools.expect("tools should be present");
    assert_eq!(
        tools.allowed_tools.as_deref(),
        Some(["file_read".to_string(), "file_find".to_string()].as_slice())
    );
    assert_eq!(
        tools.disabled_tools.as_deref(),
        Some(["web_fetch".to_string()].as_slice())
    );
    let permissions = tools.tool_permissions.expect("tool_permissions set");
    assert_eq!(
        permissions.get("shell_execute").copied(),
        Some(Permission::Workspace)
    );
    assert_eq!(
        permissions.get("file_read").copied(),
        Some(Permission::Unrestricted)
    );
}

#[test]
fn tools_config_missing_is_none() {
    let config: ConfigFile = toml::from_str("").expect("failed to parse empty toml");
    assert!(config.tools.is_none());
}

/// A level Meka does not have is refused where the file is parsed, naming the value and the
/// levels it has, rather than dropped with a warning that leaves the tool at its built-in
/// level.
#[test]
fn a_tool_permission_level_meka_does_not_have_is_refused_at_parse() {
    let error =
        toml::from_str::<ConfigFile>("[tools.tool_permissions]\nfile_write = \"superuser\"\n")
            .expect_err("superuser is not a level")
            .to_string();
    assert!(
        error.contains("superuser") && error.contains("unrestricted"),
        "{error}"
    );
}

/// The conventional path is the tier with no configuration at all, so a regression here is
/// invisible: instructions simply stop applying and nothing says so.
#[test]
fn instructions_resolve_from_the_conventional_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("instructions.md"), "  from the file  \n")
        .expect("write instructions.md");

    let resolved = resolve_instructions(
        &StandingInstructions::select(None, &Environment::default()),
        &Directories::new(Some(dir.path().to_path_buf()), None),
    );

    let found = resolved.expect("ok").expect("some");
    assert_eq!(found.text, "from the file", "trimmed");
    assert!(matches!(
        found.source,
        crate::instructions::InstructionsSource::Files(_)
    ));
}

/// Splitting a grown `instructions.md` into a directory should be a rename, so the directory
/// has to win rather than the two silently concatenating or the file shadowing it.
#[test]
fn instructions_directory_wins_over_the_single_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("instructions.md"), "single file").expect("write file");
    std::fs::create_dir(dir.path().join("instructions")).expect("mkdir");
    std::fs::write(dir.path().join("instructions/10-a.md"), "split one").expect("write a");
    std::fs::write(dir.path().join("instructions/20-b.md"), "split two").expect("write b");

    let resolved = resolve_instructions(
        &StandingInstructions::select(None, &Environment::default()),
        &Directories::new(Some(dir.path().to_path_buf()), None),
    );

    assert_eq!(
        resolved.expect("ok").expect("some").text,
        "split one\n\nsplit two"
    );
}

/// The `mekabox` case: the config directory is mounted read-only, so the container's own
/// instructions can only arrive as a string. If the env tier ever stopped beating the
/// conventional file, that wrapper would silently run with the host's instructions instead.
#[test]
fn inline_env_beats_the_conventional_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("instructions.md"), "FROM THE FILE").expect("write");

    let environment = Environment {
        instructions: Some("FROM THE ENV".to_string()),
        ..Environment::default()
    };
    let resolved = resolve_instructions(
        &StandingInstructions::select(None, &environment),
        &Directories::new(Some(dir.path().to_path_buf()), None),
    );

    let found = resolved.expect("ok").expect("some");
    assert_eq!(found.text, "FROM THE ENV");
    assert_eq!(found.source, crate::instructions::InstructionsSource::Env);
}

#[test]
fn instructions_file_env_reads_the_named_path() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("elsewhere.md");
    std::fs::write(&path, "from the named path").expect("write");

    let environment = Environment {
        instructions_file: Some(path),
        ..Environment::default()
    };
    let resolved = resolve_instructions(
        &StandingInstructions::select(None, &environment),
        &Directories::new(None, None),
    );

    assert_eq!(
        resolved.expect("ok").expect("some").text,
        "from the named path"
    );
}

/// The tiers in order, each beating the next: the flag, the inline variable, the file variable,
/// the conventional path; and both variables at once resolve to a refusal rather than to
/// either.
#[test]
fn the_instructions_tiers_are_taken_in_order() {
    let file = Environment {
        instructions_file: Some(PathBuf::from("/somewhere.md")),
        ..Environment::default()
    };
    let both = Environment {
        instructions: Some("inline".to_string()),
        ..file.clone()
    };
    let inline = Environment {
        instructions: Some("inline".to_string()),
        ..Environment::default()
    };
    assert_eq!(
        StandingInstructions::select(None, &Environment::default()),
        StandingInstructions::Conventional
    );
    assert_eq!(
        StandingInstructions::select(None, &file),
        StandingInstructions::File(PathBuf::from("/somewhere.md"))
    );
    assert_eq!(
        StandingInstructions::select(None, &both),
        StandingInstructions::Conflict
    );
    assert_eq!(
        StandingInstructions::select(None, &inline),
        StandingInstructions::Inline("inline".to_string())
    );
    assert_eq!(
        StandingInstructions::select(Some("flag"), &inline),
        StandingInstructions::Flag("flag".to_string())
    );
}

/// The variable takes a duration string; a bare number and a zero both fall to the default
/// rather than to a timeout nobody asked for.
#[test]
fn the_tool_timeout_variable_takes_a_duration_and_nothing_else() {
    assert_eq!(
        parse_mcp_tool_timeout("90s"),
        Some(std::time::Duration::from_secs(90))
    );
    assert_eq!(
        parse_mcp_tool_timeout(" 2m "),
        Some(std::time::Duration::from_secs(120))
    );
    assert_eq!(parse_mcp_tool_timeout(""), None);
    assert_eq!(parse_mcp_tool_timeout("600000"), None);
    assert_eq!(parse_mcp_tool_timeout("0s"), None);
    assert_eq!(parse_mcp_tool_timeout("soon"), None);
}

/// The provenance a `[serve]` token reports is whether the environment supplied it: a
/// `${VAR:-default}` that fell to its default is a value written in the file, which is what the
/// inline-token warning exists to name.
#[test]
fn a_serve_value_is_env_sourced_only_when_the_environment_supplied_it() {
    let (expanded, from_environment) =
        substitute_env("${CARGO_MANIFEST_DIR}").expect("cargo sets it for every test");
    assert!(!expanded.is_empty() && from_environment);
    let (expanded, from_environment) =
        substitute_env("${MEKA_TEST_UNSET_SERVE_TOKEN:-written-in-the-file}")
            .expect("a default covers the miss");
    assert_eq!(expanded, "written-in-the-file");
    assert!(
        !from_environment,
        "the default is the file's, not the environment's"
    );
    assert!(substitute_env("${MEKA_TEST_UNSET_SERVE_TOKEN}").is_err());
}

/// A reference the grammar has no reading of is refused, never written into a token: an
/// unclosed `${`, an empty name, and a default that opens another reference all read as a
/// literal to a grammar that stops at the first `}`, and a bearer token that is a literal
/// placeholder is a guessable credential.
#[test]
fn a_malformed_reference_in_a_serve_value_is_refused() {
    for value in ["${MEKA_TOKEN", "${}", "${MEKA_TOKEN:-${MEKA_FALLBACK}}"] {
        let error = substitute_env(value).expect_err(value);
        assert!(
            error.contains("is not a `${VAR}` or `${VAR:-default}` reference"),
            "{value}: {error}"
        );
    }
}

/// No reading of "both set" means both, so resolving one silently would hide the mistake until
/// the agent behaved unexpectedly.
#[test]
fn both_instruction_env_vars_is_an_error() {
    let environment = Environment {
        instructions: Some("inline".to_string()),
        instructions_file: Some(PathBuf::from("/nonexistent.md")),
        ..Environment::default()
    };
    let resolved = resolve_instructions(
        &StandingInstructions::select(None, &environment),
        &Directories::new(None, None),
    );

    let error = resolved.expect_err("must refuse").to_string();
    assert!(error.contains("MEKA_INSTRUCTIONS"), "{error}");
    assert!(error.contains("MEKA_INSTRUCTIONS_FILE"), "{error}");
}

#[test]
fn flag_beats_every_env_tier_and_trims() {
    let environment = Environment {
        instructions: Some("from the env".to_string()),
        ..Environment::default()
    };
    let directories = Directories::new(None, None);
    let resolved = resolve_instructions(
        &StandingInstructions::select(Some("  from the flag  "), &environment),
        &directories,
    );
    let blank = resolve_instructions(
        &StandingInstructions::select(Some("   \n\t "), &environment),
        &directories,
    );

    assert_eq!(resolved.expect("ok").expect("some").text, "from the flag");
    assert!(
        blank.expect("ok").is_none(),
        "an all-whitespace flag is no instructions, not empty ones"
    );
}

/// `MEKA_INSTRUCTIONS` beats the conventional file when `--instructions` is not given.
#[test]
fn env_var_overrides_config_file_instructions() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("instructions.md"), "FROM THE FILE")
        .expect("write instructions.md");

    let environment = Environment {
        instructions: Some("FROM ENV VAR".to_string()),
        ..Environment::default()
    };
    let resolved = resolve_instructions(
        &StandingInstructions::select(None, &environment),
        &Directories::new(Some(dir.path().to_path_buf()), None),
    )
    .expect("instructions resolve");

    assert_eq!(
        resolved.as_ref().map(|found| found.text.as_str()),
        Some("FROM ENV VAR"),
        "MEKA_INSTRUCTIONS should override the conventional instructions file",
    );
}

/// One spelling per backend, as the flag and the file take it; anything else is refused
/// naming the variable and the backends, rather than dropped for the backend picked without
/// it. Blank is unset.
#[test]
fn the_sandbox_backend_variable_takes_one_spelling_and_refuses_the_rest() {
    assert_eq!(
        parse_sandbox_backend_override("landlock"),
        Ok(Some(SandboxBackend::Landlock))
    );
    assert_eq!(
        parse_sandbox_backend_override("  landlock  "),
        Ok(Some(SandboxBackend::Landlock)),
        "value is trimmed"
    );
    assert_eq!(parse_sandbox_backend_override(""), Ok(None));
    assert_eq!(parse_sandbox_backend_override("   "), Ok(None));
    for refused in ["Bubblewrap", "bubblewrap_landlock", "nonsense"] {
        let refusal = parse_sandbox_backend_override(refused).expect_err("refused");
        assert!(
            refusal.contains("MEKA_SANDBOX_BACKEND")
                && refusal.contains(refused)
                && refusal.contains(&SandboxBackend::supported()),
            "{refused}: {refusal}"
        );
    }
}

#[test]
fn sandbox_backend_from_str() {
    assert_eq!(
        "landlock".parse::<SandboxBackend>(),
        Ok(SandboxBackend::Landlock)
    );
    assert_eq!(
        "bubblewrap".parse::<SandboxBackend>(),
        Ok(SandboxBackend::Bubblewrap)
    );
    assert_eq!(
        "bubblewrap-landlock".parse::<SandboxBackend>(),
        Ok(SandboxBackend::BubblewrapLandlock)
    );
    assert!(
        "Bubblewrap".parse::<SandboxBackend>().is_err(),
        "one spelling per backend"
    );
    assert_eq!(
        "restricted-token".parse::<SandboxBackend>(),
        Ok(SandboxBackend::RestrictedToken)
    );
    assert_eq!(
        "appcontainer".parse::<SandboxBackend>(),
        Ok(SandboxBackend::AppContainer)
    );
    assert_eq!(
        SandboxBackend::supported(),
        "appcontainer, bubblewrap, bubblewrap-landlock, landlock, restricted-token",
        "the refusal lists every spelling, sorted"
    );
    // Unlike the env path, the CLI parse surfaces an error for a bad value.
    assert!("bogus".parse::<SandboxBackend>().is_err());
}

/// `write_file_atomic` makes each *write* atomic, which does nothing for a lost update: two
/// editors that each read, mutate and write back will silently discard whichever finished
/// first. The lock is what makes the read and the write one critical section.
#[tokio::test]
async fn the_config_lock_serializes_a_read_modify_write() {
    let dir = tempfile::tempdir().expect("tempdir");
    let directories = Directories::new(Some(dir.path().to_path_buf()), None);

    let path = dir.path().join("config.toml");
    std::fs::write(&path, "counter = 0\n").expect("seed");

    // Each thread does the full read-modify-write under the lock. Without it the two reads
    // race and one increment is lost; with it the file ends at 2.
    let threads: Vec<_> = (0..2)
        .map(|_| {
            let path = path.clone();
            let directories = directories.clone();
            std::thread::spawn(move || {
                let _lock = lock_config_file(&directories).expect("lock");
                let contents = std::fs::read_to_string(&path).expect("read");
                let current: u32 = contents
                    .trim()
                    .strip_prefix("counter = ")
                    .and_then(|value| value.parse().ok())
                    .expect("parse");
                // Widen the window the lock has to cover, so an unlocked version loses
                // reliably rather than occasionally.
                std::thread::sleep(std::time::Duration::from_millis(50));
                write_file_atomic(&path, &format!("counter = {}\n", current + 1)).expect("write");
            })
        })
        .collect();
    for thread in threads {
        thread.join().expect("thread");
    }

    let final_contents = std::fs::read_to_string(&path).expect("read");
    assert_eq!(
        final_contents.trim(),
        "counter = 2",
        "both increments must survive; one lost means the reads interleaved"
    );
}

/// `flock` is per open file description, so a second `open` in the same process conflicts with
/// the first exactly as another process would. Nesting is not hypothetical: `meka mcp add` on
/// an HTTPS URL holds the lock through `run_add` and then calls `persist_auth_block_for`,
/// which wants it too.
#[tokio::test]
async fn the_config_lock_can_be_taken_again_by_the_thread_already_holding_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    let directories = Directories::new(Some(dir.path().to_path_buf()), None);

    let outer = lock_config_file(&directories).expect("outer");
    let inner = lock_config_file(&directories).expect("a nested acquisition must not block");
    drop(inner);
    // Still held by the outer guard, so a third nested take is also fine.
    let another = lock_config_file(&directories).expect("still reentrant");
    drop(another);
    drop(outer);

    // Once the outermost is dropped the file is free again, so a fresh acquisition takes the
    // real lock rather than believing it is still nested.
    let reacquired = lock_config_file(&directories).expect("reacquire after full release");
    assert!(matches!(reacquired, ConfigFileLock::Held { .. }));
    drop(reacquired);
}

/// Taking the lock must not add a file to the config directory. People keep that directory in a
/// dotfiles repository, and a lock file there is a working-tree change Meka had no reason to
/// make. Windows is excluded because it writes `.config.toml.lock` there by design; see
/// [`open_config_lock_target`].
#[cfg(unix)]
#[tokio::test]
async fn taking_the_config_lock_adds_nothing_to_the_config_directory() {
    let dir = tempfile::tempdir().expect("tempdir");

    let held =
        lock_config_file(&Directories::new(Some(dir.path().to_path_buf()), None)).expect("lock");
    let entries: Vec<String> = std::fs::read_dir(dir.path())
        .expect("read config dir")
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    drop(held);

    // The directory is the lock, so a command that takes it and then bails writes nothing at
    // all, not even an empty `config.toml`.
    assert!(entries.is_empty(), "locking created {entries:?}");
}

/// A write must not end the critical section it happens inside.
///
/// Callers hold the lock past their write: `purge_server` revokes a credential over the network
/// after writing `config.toml`. Keying the lock to the file's inode would let the next arrival
/// in the instant the publishing `rename` lands, while the holder is still working.
#[tokio::test]
async fn writing_the_config_does_not_release_the_lock_held_across_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    let directories = Directories::new(Some(dir.path().to_path_buf()), None);

    let path = dir.path().join("config.toml");
    std::fs::write(&path, "counter = 0\n").expect("seed");

    let held = lock_config_file(&directories).expect("lock");
    write_file_atomic(&path, "counter = 1\n").expect("publish over the file being guarded");

    let contender = {
        let directories = directories.clone();
        std::thread::spawn(move || drop(lock_config_file(&directories).expect("contender")))
    };
    std::thread::sleep(std::time::Duration::from_millis(250));
    let contender_got_in = contender.is_finished();

    drop(held);
    contender.join().expect("contender");

    assert!(
        !contender_got_in,
        "the write let a second process in while the first was still holding the lock"
    );
}

fn enabled_set(levels: &[Permission]) -> EnabledPermissions {
    EnabledPermissions::from_levels(levels.iter().copied()).unwrap()
}

#[test]
fn resolve_permission_no_config() {
    let (permission, enabled, _requested) =
        resolve_permission(None, None, None, None).expect("resolves");
    assert_eq!(permission, Permission::Read);
    assert_eq!(enabled, EnabledPermissions::DEFAULT);
}

#[test]
fn resolve_permission_explicit_enabled_all() {
    let list = [
        Permission::None,
        Permission::Read,
        Permission::Workspace,
        Permission::Unrestricted,
    ];
    let (_permission, enabled, _requested) =
        resolve_permission(None, None, None, Some(&list)).expect("resolves");
    assert!(enabled.is_enabled(Permission::Workspace));
    assert_eq!(enabled.iter().count(), 4);
}

/// A level Meka does not have is refused where the file is parsed, with its line, the way an
/// unknown key is: `ask` above all, which the migration script rewrites, rather than dropped
/// with a warning and replaced by `read`.
#[test]
fn a_permission_level_meka_does_not_have_is_refused_at_parse() {
    let error = toml::from_str::<ConfigFile>("[permissions]\ndefault = \"ask\"\n")
        .expect_err("ask is not a level")
        .to_string();
    assert!(
        error.contains("ask") && error.contains("unrestricted"),
        "names the value and the levels Meka has: {error}"
    );
    let error = toml::from_str::<ConfigFile>("[permissions]\nenabled = [\"read\", \"lol\"]\n")
        .expect_err("lol is not a level")
        .to_string();
    assert!(error.contains("lol"), "{error}");
}

/// An empty list must not resolve to a set *wider* than the one written.
///
/// `EnabledPermissions::DEFAULT` holds four levels including `unrestricted`, so falling back to
/// it would answer `enabled = []`, which asks for nothing, with the full ladder reachable by
/// Shift+Tab. The fallback has to move down the ladder, never up.
#[test]
fn an_empty_enabled_list_falls_back_to_read_alone() {
    let list: [Permission; 0] = [];
    let (permission, enabled, _requested) =
        resolve_permission(None, None, None, Some(&list)).expect("resolves");
    assert_eq!(enabled, enabled_set(&[Permission::Read]));
    assert!(
        !enabled.is_enabled(Permission::Unrestricted),
        "an empty list must not enable a level the user did not write"
    );
    assert_eq!(permission, Permission::Read);
}

/// A `default` outside `enabled` is a file that contradicts itself, refused naming the key in
/// the words every door that sets a level uses, rather than replaced by another level.
#[test]
fn a_default_outside_the_enabled_list_is_refused() {
    let list = [Permission::Read];
    let refusal = resolve_permission(None, None, Some(Permission::Unrestricted), Some(&list))
        .expect_err("refused, not replaced");
    assert!(
        refusal.contains("`[permissions].default`")
            && refusal.contains(&disabled_level_sentence("unrestricted", &["read"])),
        "{refusal}"
    );
}

#[test]
fn resolve_permission_default_falls_to_the_lowest_level_when_read_is_not_enabled() {
    let list = [Permission::Workspace, Permission::Unrestricted];
    let (permission, _enabled, _requested) =
        resolve_permission(None, None, None, Some(&list)).expect("resolves");
    assert_eq!(permission, Permission::Workspace);
}

#[test]
fn resolve_permission_explicit_default_used() {
    let (permission, _enabled, _requested) =
        resolve_permission(None, None, Some(Permission::Unrestricted), None).expect("resolves");
    assert_eq!(permission, Permission::Unrestricted);
}

/// A start level asked for on the command line or in the environment and outside the enabled
/// set is refused, naming where it was asked, as `/permission` and `POST /v1/sessions` refuse
/// one, rather than started at the default.
#[test]
fn a_requested_level_outside_the_enabled_list_is_refused() {
    let list = [Permission::None, Permission::Read];
    for (cli, env, source) in [
        (Some(Permission::Workspace), None, "`--permission`"),
        (None, Some("workspace"), "`MEKA_PERMISSION`"),
    ] {
        let refusal = resolve_permission(cli, env, Some(Permission::Read), Some(&list))
            .expect_err("refused, not replaced");
        assert!(
            refusal.contains(source)
                && refusal.contains(&disabled_level_sentence("workspace", &["none", "read"])),
            "{source}: {refusal}"
        );
    }
}

#[test]
fn resolve_permission_cli_override_enabled_wins() {
    let list = [
        Permission::None,
        Permission::Read,
        Permission::Workspace,
        Permission::Unrestricted,
    ];
    let (permission, _enabled, _requested) =
        resolve_permission(Some(Permission::Workspace), None, None, Some(&list)).expect("resolves");
    assert_eq!(permission, Permission::Workspace);
}

#[test]
fn resolve_permission_env_override_used() {
    let (permission, _enabled, _requested) =
        resolve_permission(None, Some("unrestricted"), None, None).expect("resolves");
    assert_eq!(permission, Permission::Unrestricted);
}

/// A `MEKA_PERMISSION` that names no level is refused naming the variable, the word and the
/// levels, as `--permission` refuses one, rather than dropped for the file's default. Empty and
/// blank are unset, and a level is read trimmed.
#[test]
fn a_meka_permission_that_names_no_level_is_refused() {
    let refusal = resolve_permission(None, Some("raed"), Some(Permission::Unrestricted), None)
        .expect_err("refused, not dropped");
    assert!(
        refusal.contains("`MEKA_PERMISSION`")
            && refusal.contains("'raed'")
            && refusal.contains(&Permission::supported()),
        "{refusal}"
    );
    for unset in ["", "  "] {
        let (permission, _enabled, requested) =
            resolve_permission(None, Some(unset), Some(Permission::Workspace), None)
                .expect("blank is unset");
        assert_eq!(
            (permission, requested),
            (Permission::Workspace, None),
            "{unset:?}"
        );
    }
    let (permission, _enabled, _requested) =
        resolve_permission(None, Some(" unrestricted "), None, None).expect("trimmed");
    assert_eq!(permission, Permission::Unrestricted);
}

/// The flag wins over a variable Meka accepts, and a variable the flag overrides is not read,
/// as `MEKA_SANDBOX_BACKEND` is not under `--sandbox-backend`: one that names no level stops
/// nothing then.
#[test]
fn resolve_permission_cli_beats_env() {
    let (permission, _enabled, _requested) =
        resolve_permission(Some(Permission::None), Some("unrestricted"), None, None)
            .expect("resolves");
    assert_eq!(permission, Permission::None);
    let (permission, _enabled, requested) =
        resolve_permission(Some(Permission::Read), Some("raed"), None, None)
            .expect("a variable the flag overrides is not read");
    assert_eq!(
        (permission, requested),
        (Permission::Read, Some(Permission::Read))
    );
}

#[test]
fn permissions_config_deserialization() {
    let toml_str = r#"
[permissions]
default = "workspace"
enabled = ["read", "workspace"]
"#;
    let config: ConfigFile = toml::from_str(toml_str).expect("parse toml");
    let permissions = config.permissions.expect("permissions present");
    assert_eq!(permissions.default, Some(Permission::Workspace));
    assert_eq!(
        permissions.enabled,
        Some(vec![Permission::Read, Permission::Workspace])
    );
    assert_eq!(permissions.confine_reads, None, "off unless stated");
}

/// The read boundary is two keys in two sections: the switch is policy and sits with the
/// level; the extra paths are a fact about the machine and sit with the sandbox.
#[test]
fn the_read_boundary_is_a_permissions_switch_and_a_shell_path_list() {
    let config: ConfigFile = toml::from_str(
        r#"
[permissions]
confine_reads = true

[shell]
additional_readable_directories = ["/opt/tools", "/snap"]
"#,
    )
    .expect("parse toml");
    assert_eq!(
        config.permissions.expect("permissions").confine_reads,
        Some(true)
    );
    assert_eq!(
        config.shell.expect("shell").additional_readable_directories,
        Some(vec![PathBuf::from("/opt/tools"), PathBuf::from("/snap")])
    );
    let bare: ConfigFile = toml::from_str("").expect("parse toml");
    assert!(bare.permissions.is_none() && bare.shell.is_none());
}

/// The network is a `[permissions]` key with two spellings, since it is a boundary that
/// reaches `web_fetch` as well as the shell, and the web guard a `[web]` switch; the narrower
/// of two settings is `none` under either.
#[test]
fn the_network_is_a_permissions_key_and_the_private_guard_a_web_switch() {
    let config: ConfigFile = toml::from_str(
        r#"
[permissions]
network = "none"

[web]
refuse_private_destinations = true
"#,
    )
    .expect("parse toml");
    assert_eq!(
        config.permissions.expect("permissions").network,
        Some(Network::None)
    );
    assert!(
        toml::from_str::<ConfigFile>("[shell]\nnetwork = \"none\"\n").is_err(),
        "the key has one home"
    );
    assert_eq!(
        config.web.expect("web").refuse_private_destinations,
        Some(true)
    );
    let error = toml::from_str::<ConfigFile>("[permissions]\nnetwork = \"wifi\"\n")
        .expect_err("an unknown setting is refused")
        .to_string();
    assert!(
        error.contains("'wifi' is not a network setting") && error.contains("host, none, remote"),
        "{error}"
    );
    assert_eq!(Network::Host.narrowest(Network::Host), Network::Host);
    assert_eq!(Network::Host.narrowest(Network::None), Network::None);
    assert_eq!(Network::None.narrowest(Network::Host), Network::None);
    assert_eq!(Network::None.narrowest(Network::None), Network::None);
    // `remote` sits between the two: narrower than `host`, wider than `none`, either way
    // round.
    assert_eq!(Network::Host.narrowest(Network::Remote), Network::Remote);
    assert_eq!(Network::Remote.narrowest(Network::Host), Network::Remote);
    assert_eq!(Network::Remote.narrowest(Network::None), Network::None);
    assert_eq!(Network::None.narrowest(Network::Remote), Network::None);
    assert_eq!(Network::Remote.narrowest(Network::Remote), Network::Remote);
}

/// `sandbox_backend = "bubblewrap"` and `"landlock"` deserialize cleanly. Any other value,
/// including the obvious abbreviation `"bwrap"`, must be rejected; we don't want alias creep
/// that would silently desync generated configs from hand-edited ones.
#[test]
fn sandbox_backend_deserializes_strict_values() {
    let bubblewrap: ShellConfig =
        toml::from_str(r#"sandbox_backend = "bubblewrap""#).expect("deserialize bubblewrap");
    assert_eq!(bubblewrap.sandbox_backend, Some(SandboxBackend::Bubblewrap));
    let landlock: ShellConfig =
        toml::from_str(r#"sandbox_backend = "landlock""#).expect("deserialize landlock");
    assert_eq!(landlock.sandbox_backend, Some(SandboxBackend::Landlock));
    // No aliases / case variants accepted.
    assert!(toml::from_str::<ShellConfig>(r#"sandbox_backend = "bwrap""#).is_err());
    assert!(toml::from_str::<ShellConfig>(r#"sandbox_backend = "Bubblewrap""#).is_err());
    assert!(toml::from_str::<ShellConfig>(r#"sandbox_backend = "none""#).is_err());
}

/// When the user pins `sandbox_backend = "..."` explicitly, the resolver returns that choice
/// with `auto_resolved == false`: no silent fallback even if the probe would suggest
/// otherwise.
#[cfg(target_os = "linux")]
#[test]
fn resolve_sandbox_backend_explicit_value_is_binding() {
    let resolution = resolve_sandbox_backend(Some(SandboxBackend::Landlock));
    assert_eq!(resolution.backend, SandboxBackend::Landlock);
    assert!(!resolution.auto_resolved);
    assert!(resolution.fallback_from.is_none());

    let resolution = resolve_sandbox_backend(Some(SandboxBackend::Bubblewrap));
    assert_eq!(resolution.backend, SandboxBackend::Bubblewrap);
    assert!(!resolution.auto_resolved);
}

/// When the user has not pinned a backend, resolve_sandbox_backend must surface `auto_resolved
/// == true`. The exact backend it picks depends on whether the host has bwrap installed and
/// supports user namespaces, so we just assert the auto flag is set and one of the two backends
/// came back.
#[cfg(target_os = "linux")]
#[test]
fn resolve_sandbox_backend_auto_resolves_when_unset() {
    let resolution = resolve_sandbox_backend(None);
    assert!(resolution.auto_resolved);
    assert!(matches!(
        resolution.backend,
        SandboxBackend::Bubblewrap | SandboxBackend::Landlock
    ));
    assert_eq!(
        resolution.fallback_from.is_some(),
        resolution.backend == SandboxBackend::Landlock,
        "the fallback carries the probe that made it one"
    );
}

/// An unset value resolves to the platform's own sandbox on macOS and Windows: a probe that
/// reflects what this host has, surfaced as `Ok(...)` so the consumer can drop into the
/// platform's spawn path, or `Missing` with the reason.
#[cfg(not(target_os = "linux"))]
#[test]
fn resolve_sandbox_backend_uses_platform_sandbox_on_non_linux() {
    use crate::sandbox::{BackendProbe, SandboxCapability};

    match resolve_sandbox_backend(None).probe {
        BackendProbe::Ok(SandboxCapability::Unavailable) => {
            panic!("Ok(Unavailable) is incoherent: expected a real capability or Missing")
        }
        BackendProbe::Ok(_) | BackendProbe::Missing { .. } => {}
        other => panic!("unexpected probe variant on non-Linux: {other:?}"),
    }
}

/// `[display] stream` is the standing preference and `--no-stream` the per-run one; either
/// saying no wins.
#[test]
fn streaming_follows_the_file_and_the_flag() {
    assert!(streaming_enabled(false, None));
    assert!(!streaming_enabled(false, Some(false)));
    assert!(!streaming_enabled(true, Some(true)));
    assert!(streaming_enabled(false, Some(true)));
}

/// `meka serve` runs on the runtime for `MEKA_SERVE_ON_RUNTIME=1` alone, as the mock provider is
/// asked for: any other value, or none, keeps the host it runs today.
#[cfg(any(debug_assertions, feature = "mock-provider"))]
#[test]
fn serve_runs_on_the_runtime_only_when_its_variable_is_1() {
    let dir = tempfile::tempdir().expect("tempdir");
    let directories = Directories::new(Some(dir.path().to_path_buf()), None);
    let on_runtime = |value: Option<&str>| {
        let environment = Environment {
            serve_on_runtime: value.map(str::to_string),
            ..Environment::default()
        };
        ResolvedConfig::resolve(CliOverrides::default(), &environment, &directories)
            .serve_on_runtime
    };
    assert!(on_runtime(Some("1")));
    assert!(!on_runtime(Some("0")));
    assert!(!on_runtime(Some("")));
    assert!(!on_runtime(None));
}
