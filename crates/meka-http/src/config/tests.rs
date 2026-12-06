use meka_base::config::{McpAuthConfig, testing::fixture_server};

use super::*;

/// Resolving `[serve]` says nothing, since serving the file asks it again on every write; what
/// it finds worth saying comes back as the advisories `meka serve` logs once at startup: a
/// token file or a signing key's file others can read, a webhook unsigned and in plaintext, each
/// named by its place in the file and a webhook by its host besides, never its URL.
#[test]
fn resolving_serve_says_nothing_and_answers_its_advisories() {
    let dir = tempfile::tempdir().expect("tempdir");
    let token_file = dir.path().join("token");
    std::fs::write(&token_file, "tok-not-real").expect("write");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&token_file, std::fs::Permissions::from_mode(0o644))
            .expect("chmod");
    }
    let raw: ServeConfig = toml::from_str(&format!(
        "[[tokens]]\ntoken_file = {path:?}\nscopes = [\"sessions:w\"]\n\n[[webhooks]]\nurl \
             = \"http://hooks.example/services/SECRET\"\nevents = \
         [\"turn.finished\"]\n\n[[webhooks]]\nurl = \
         \"https://keyed.example/services/SECRET\"\nsecret_file = {path:?}\nevents = \
         [\"turn.finished\"]\n",
        path = token_file.to_string_lossy()
    ))
    .expect("a [serve] table");
    let logs = meka_base::streams::capture::capture_logs(tracing::Level::WARN);
    let resolved = ResolvedServeConfig::resolve(Some(raw)).expect("resolves");
    assert_eq!(logs.logged(), "", "resolving logs nothing");
    let advisories = resolved.advisories();
    #[cfg(unix)]
    assert!(
        advisories
            .iter()
            .any(|line| line.contains("token_file") && line.contains("0644")),
        "{advisories:?}"
    );
    assert!(
        advisories.iter().any(|line| line.contains("unsigned"))
            && advisories
                .iter()
                .any(|line| line.contains("plaintext http")),
        "{advisories:?}"
    );
    assert!(
        advisories.iter().all(|line| !line.contains(" signed")),
        "an unsigned webhook is never called signed: {advisories:?}"
    );
    assert!(
        advisories.iter().all(|line| !line.contains("SECRET")),
        "a webhook is never named by its URL: {advisories:?}"
    );
    #[cfg(unix)]
    assert!(
        advisories
            .iter()
            .any(|line| line.starts_with("`[[serve.tokens]]` entry 1: `token_file`"))
            && advisories.iter().any(|line| line.starts_with(
                "`[[serve.webhooks]]` entry 2 (https://keyed.example): `secret_file`"
            )),
        "{advisories:?}"
    );
    assert_eq!(
        advisories
            .iter()
            .filter(|line| line.starts_with("`[[serve.webhooks]]` entry 1 (http://hooks.example) "))
            .count(),
        2,
        "{advisories:?}"
    );
}

/// An entry `[serve]` refuses is named by its place in the file, which tells two webhooks on one
/// host apart and names one whose URL does not parse, and never by its URL: the refusal reaches
/// the server's log, and the URL can be the endpoint's whole credential.
#[test]
fn a_refused_serve_entry_is_named_by_its_place_and_never_by_its_url() {
    let first = "[[webhooks]]\nurl = \"https://hooks.example/services/FIRST\"\nevents = \
                 [\"turn.finished\"]\nsecret = \"k\"\n\n";
    for (second, reason) in [
        (
            "url = \"hooks.example/services/SECRET\"\nevents = [\"turn.finished\"]\n",
            "`url` must start with",
        ),
        (
            "url = \"https://hooks.example/services/SECRET\"\nevents = []\n",
            "`events` is empty",
        ),
        (
            "url = \"https://hooks.example/services/SECRET\"\nevents = \
             [\"turn.finished\"]\nsecret = \"\"\n",
            "the resolved secret is empty",
        ),
        (
            "url = \"https://hooks.example/services/SECRET\"\nevents = \
             [\"turn.finished\"]\ntimeout = \"0s\"\n",
            "`timeout = \"0s\"`",
        ),
        (
            "url = \"https://hooks.example/services/SECRET\"\nevents = [\"turn.finishd\"]\n",
            "'turn.finishd'",
        ),
        (
            "url = \"https://hooks.example/services/SECRET\"\nevents = \
             [\"turn.finished\"]\nsecret = \"k\"\nsecret_file = \"/nowhere\"\n",
            "pick one",
        ),
        (
            "url = \"https://hooks.example/services/${UNCLOSED/SECRET\"\nevents = \
             [\"turn.finished\"]\n",
            "`url` holds a reference",
        ),
        (
            "url = \"https://hooks.example/services/SECRET\"\nevents = \
             [\"turn.finished\"]\nsecret = \"key-${SECRET\"\n",
            "`secret` holds a reference",
        ),
    ] {
        let raw: ServeConfig =
            toml::from_str(&format!("{first}[[webhooks]]\n{second}")).expect("a [serve] table");
        let Err(refusal) = ResolvedServeConfig::resolve(Some(raw)) else {
            panic!("refused: {second}");
        };
        assert!(
            refusal.starts_with("`[[serve.webhooks]]` entry 2: ") && refusal.contains(reason),
            "{refusal}"
        );
        assert!(
            !refusal.contains("SECRET") && !refusal.contains("hooks.example"),
            "{refusal}"
        );
    }

    let raw: ServeConfig = toml::from_str(
        "[[tokens]]\ntoken = \"tok-not-real\"\nscopes = [\"sessions:r\"]\n\n[[tokens]]\nscopes = \
         [\"sessions:r\"]\n",
    )
    .expect("a [serve] table");
    let Err(refusal) = ResolvedServeConfig::resolve(Some(raw)) else {
        panic!("a token entry holding no token is refused");
    };
    assert!(
        refusal.starts_with("`[[serve.tokens]]` entry 2: "),
        "{refusal}"
    );
}

/// A token naming a scope Meka does not have is refused where `[serve]` is resolved, with the
/// scopes there are, as a webhook's unknown event is: granted nothing instead, a typo would
/// start the server with a token that holds less than its file says.
#[test]
fn a_token_naming_a_scope_meka_does_not_have_is_refused() {
    let raw: ServeConfig = toml::from_str(
        "[[tokens]]\ntoken = \"tok-not-real\"\nscopes = [\"sessions:r\", \"sessions:write\"]\n",
    )
    .expect("a [serve] table");
    let Err(refusal) = ResolvedServeConfig::resolve(Some(raw)) else {
        panic!("a scope Meka does not have must refuse the table");
    };
    assert!(
        refusal.contains("'sessions:write'") && refusal.contains("sessions:w"),
        "names the scope and the scopes there are: {refusal}"
    );
}

/// Each configured origin ends up as the string a browser sends in `Origin`, so the exact
/// match at the router compares like with like.
#[test]
fn a_cors_origin_is_normalized_to_what_a_browser_sends() {
    for (raw, expected) in [
        ("https://owner.github.io/", "https://owner.github.io"),
        ("HTTPS://MekaWeb.Example:443", "https://mekaweb.example"),
        ("http://localhost:80", "http://localhost"),
        ("http://localhost:5173", "http://localhost:5173"),
        ("https://[0:0:0:0:0:0:0:1]:8443/", "https://[::1]:8443"),
        ("https://bücher.example", "https://xn--bcher-kva.example"),
        ("  https://x.example  ", "https://x.example"),
    ] {
        assert_eq!(
            resolve_cors_origin(raw).as_deref(),
            Ok(expected),
            "normalizing {raw}"
        );
    }
}

/// What the URL parser accepts and a browser never sends is refused, and the message names
/// what is wrong with the entry.
#[test]
fn a_cors_entry_that_is_not_an_exact_origin_is_refused() {
    for (raw, probe) in [
        ("", "empty"),
        ("   ", "empty"),
        ("null", "opaque"),
        ("not an origin at all", "not an origin"),
        ("https://x.example:65536", "not an origin"),
        ("ws://x.example", "https://"),
        ("file:///tmp", "https://"),
        ("https://*.example.com", "pattern"),
        ("https://user:pw@x.example", "credentials"),
        ("https://x.example/app", "a path"),
        ("https://x.example/?q", "a query"),
        ("https://x.example/#f", "a fragment"),
    ] {
        let error = resolve_cors_origin(raw).expect_err(raw);
        assert!(error.contains(probe), "{raw:?}: {error}");
    }
}

/// The list resolves to off, any, or an exact set; `*` hiding inside a list is refused.
#[test]
fn the_cors_list_resolves_to_off_any_or_exact() {
    assert_eq!(CorsOrigins::resolve(None), Ok(None));
    assert_eq!(CorsOrigins::resolve(Some(Vec::new())), Ok(None));
    assert_eq!(
        CorsOrigins::resolve(Some(vec!["*".to_string()])),
        Ok(Some(CorsOrigins::Any))
    );
    assert_eq!(
        CorsOrigins::resolve(Some(vec![
            "https://b.example/".to_string(),
            "https://a.example".to_string(),
            "https://B.example".to_string(),
        ])),
        Ok(Some(CorsOrigins::Exact(vec![
            "https://a.example".to_string(),
            "https://b.example".to_string(),
        ])))
    );
    let error = CorsOrigins::resolve(Some(vec!["*".to_string(), "https://a.example".to_string()]))
        .expect_err("mixed");
    assert!(error.contains("only entry"), "{error}");
}

/// The webhook redactor keeps the scheme, host and port, and nothing else.
///
/// Every case below is one a splitting implementation lets through, and each reaches a `warn!`
/// at default verbosity. The query one is the sharpest: a webhook URL with no path has no `/`
/// to split on.
#[test]
fn webhook_host_keeps_only_the_origin() {
    for (url, expected) in [
        (
            "https://hooks.example.com/services/T00/B00/XXXX",
            "https://hooks.example.com",
        ),
        // No path, so nothing for a `'/'` split to cut.
        (
            "https://hooks.example.com?token=SECRET",
            "https://hooks.example.com",
        ),
        (
            "https://hooks.example.com/path?token=SECRET",
            "https://hooks.example.com",
        ),
        (
            "https://hooks.example.com#SECRET",
            "https://hooks.example.com",
        ),
        // Userinfo is part of the authority, and must not survive as part of the host.
        (
            "https://user:pass@hooks.example.com/x",
            "https://hooks.example.com",
        ),
        // A port distinguishes two endpoints and is not a secret, so it is kept.
        ("http://127.0.0.1:8080/hook", "http://127.0.0.1:8080"),
        ("not a url", "<malformed>"),
    ] {
        let rendered = webhook_host(url);
        assert_eq!(rendered, expected, "redacting {url}");
        for secret in ["SECRET", "pass", "T00", "XXXX"] {
            assert!(
                !rendered.contains(secret),
                "{rendered} still carries `{secret}` from {url}"
            );
        }
    }
}

/// The redacting `Debug` impls exist to keep a secret out of a log; without this, each could be
/// deleted and the suite would stay green while `{:?}` started printing secrets again.
///
/// `McpAuthConfig` is not among them and needs no redaction: its secret lives in
/// `mcp_credentials`, so every field it carries is public configuration.
#[test]
fn a_secret_never_reaches_a_debug_rendering() {
    use crate::config::{ResolvedServeToken, TokenSource};
    let mut server = fixture_server("s");
    server.headers = Some(std::collections::HashMap::from([(
        "Authorization".to_string(),
        "Bearer HEADERSECRET".to_string(),
    )]));
    server.env = Some(std::collections::HashMap::from([(
        "API_KEY".to_string(),
        "ENVSECRET".to_string(),
    )]));
    server.auth = Some(McpAuthConfig::ClientCredentials {
        client_id: "public-client-id".to_string(),
        scopes: None,
    });

    let rendered = format!("{server:?}");
    for secret in ["HEADERSECRET", "ENVSECRET"] {
        assert!(
            !rendered.contains(secret),
            "'{secret}' leaked into {rendered}"
        );
    }
    // The names around the secrets are the diagnostic, and must survive.
    assert!(rendered.contains("Authorization"), "{rendered}");
    assert!(rendered.contains("API_KEY"), "{rendered}");
    assert!(rendered.contains("public-client-id"), "{rendered}");
    assert!(rendered.contains("REDACTED"), "{rendered}");

    let serve_token = ResolvedServeToken {
        position: 1,
        token: "SERVETOKEN".to_string(),
        description: None,
        scopes: Default::default(),
        source: TokenSource::Inline,
    };
    let rendered = format!("{serve_token:?}");
    assert!(!rendered.contains("SERVETOKEN"), "{rendered}");

    // The *raw* config form too, and by the route that actually reaches a log: `ResolvedConfig`
    // derives `Debug` and owns the whole `[serve]` table, so redacting only the resolved token
    // would leave every configured bearer token one `{:?}` away. Asserting on the raw struct alone
    // would not have caught that; this walks the containment chain.
    let raw_token = ServeTokenConfig {
        token: Some("RAWSERVETOKEN".to_string()),
        token_file: None,
        description: Some("ci".to_string()),
        scopes: vec!["sessions:r".to_string()],
    };
    let rendered = format!("{raw_token:?}");
    assert!(!rendered.contains("RAWSERVETOKEN"), "{rendered}");
    assert!(
        rendered.contains("ci"),
        "the label must survive: {rendered}"
    );

    let serve = ServeConfig {
        tokens: Some(vec![raw_token]),
        ..Default::default()
    };
    let rendered = format!("{serve:?}");
    assert!(
        !rendered.contains("RAWSERVETOKEN"),
        "a token must not reach a log through the enclosing [serve] table: {rendered}"
    );

    let webhook = WebhookConfig {
        url: "https://example/hook".to_string(),
        secret: Some("WEBHOOKSECRET".to_string()),
        secret_file: None,
        events: Vec::new(),
        timeout: None,
        max_retries: None,
    };
    let rendered = format!("{webhook:?}");
    assert!(!rendered.contains("WEBHOOKSECRET"), "{rendered}");
}
