use super::*;

#[test]
fn a_backend_meka_does_not_know_is_named_with_the_parser_s_refusal() {
    let config_file: config::ConfigFile = toml::from_str(
        "[accounts.good]\nbackend = \"anthropic-messages\"\n\n[accounts.typo]\nbackend = \"anthropic\"\n",
    )
    .expect("parses");
    let unknown = unknown_backends(&config_file);
    assert_eq!(unknown.len(), 1, "{unknown:?}");
    assert_eq!(unknown[0].0, "typo");
    assert!(
        unknown[0].1.contains("'anthropic' is not a backend"),
        "{unknown:?}"
    );
}

/// What `account usage --format json` prints is what a script reads: the account, each window
/// under the provider's name for it, and the provider's response as it came, last.
#[test]
fn the_usage_json_names_each_window_and_ends_with_the_provider_s_response() {
    let usage = meka_provider::AccountUsage {
        windows: vec![meka_provider::UsageWindow {
            id: "weekly_scoped:fable".to_string(),
            label: "Weekly (Fable)".to_string(),
            used_percent: 66.3,
            resets_at: Some(1_798_722_000),
        }],
        extra_usage: None,
        note: None,
        provider_response: serde_json::json!({"limits": [{"kind": "weekly_scoped"}], "meter": null}),
    };
    let printed = serde_json::to_value(UsageOutput {
        account: "claude",
        usage: &usage,
    })
    .expect("serializes");
    assert_eq!(
        printed,
        serde_json::json!({
            "account": "claude",
            "windows": [{
                "id": "weekly_scoped:fable",
                "label": "Weekly (Fable)",
                "used_percent": 66.3,
                "resets_at": 1_798_722_000,
            }],
            "extra_usage": null,
            "note": null,
            "provider_response": {"limits": [{"kind": "weekly_scoped"}], "meter": null},
        })
    );
    let members: Vec<&String> = printed.as_object().expect("an object").keys().collect();
    assert_eq!(members, [
        "account",
        "windows",
        "extra_usage",
        "note",
        "provider_response"
    ]);
}

#[test]
fn stats_indent_the_recent_days_under_a_bare_heading() {
    let stats = meka_provider::UsageStats {
        lifetime_tokens: Some(1_200_000),
        peak_daily_tokens: None,
        current_streak_days: Some(3),
        longest_streak_days: None,
        first_used: Some("2026-04-01T17:36:16Z".to_string()),
        daily: vec![meka_provider::DailyUsage {
            date: "2026-09-10".to_string(),
            tokens: 950,
        }],
    };
    let text = format_stats_plain(&StatsOutput {
        account: "codex",
        stats: &stats,
    });
    assert_eq!(
        text,
        "account:          codex\n\
             first used:       2026-04-01\n\
             lifetime tokens:  1.2M\n\
             current streak:   3 days\n\
             recent:\n\
             \x20 2026-09-10  950\n"
    );
}

/// A view asks the account named; named nothing, the account the default profile bills, else
/// the one account; several with no default are refused by name, as is a name not configured.
#[test]
fn a_view_asks_the_named_account_else_the_default_profiles_else_the_only_one() {
    let account = |backend: &str| meka_base::config::AccountConfig {
        backend: backend.to_string(),
        ..Default::default()
    };
    let accounts: std::collections::BTreeMap<String, meka_base::config::AccountConfig> = [
        ("claude".to_string(), account("claude-subscription")),
        ("work".to_string(), account("anthropic-messages")),
    ]
    .into_iter()
    .collect();
    let profiles: std::collections::BTreeMap<String, meka_base::config::ProfileConfig> =
        [("daily".to_string(), meka_base::config::ProfileConfig {
            account: "claude".to_string(),
            ..Default::default()
        })]
        .into_iter()
        .collect();
    assert_eq!(
        account_to_ask(
            Some("work".to_string()),
            Some("daily"),
            &accounts,
            &profiles
        )
        .expect("named"),
        "work"
    );
    assert_eq!(
        account_to_ask(None, Some("daily"), &accounts, &profiles).expect("the default profile's"),
        "claude"
    );
    let refused =
        account_to_ask(None, None, &accounts, &profiles).expect_err("two accounts and no default");
    assert!(
        refused.to_string().contains("(configured: claude, work)"),
        "{refused}"
    );
    let unknown = account_to_ask(Some("nope".to_string()), None, &accounts, &profiles)
        .expect_err("not configured");
    assert!(unknown.to_string().contains("'nope'"), "{unknown}");
    let only: std::collections::BTreeMap<String, meka_base::config::AccountConfig> =
        [("work".to_string(), account("anthropic-messages"))]
            .into_iter()
            .collect();
    assert_eq!(
        account_to_ask(None, None, &only, &profiles).expect("the only one"),
        "work"
    );
}

/// A setting the backend never reads, `--interleaved-thinking` on any backend but
/// `anthropic-messages` and an OAuth override on an API-key backend, would be written and
/// never read, so `add` refuses it ahead of the key prompt, in the words the door refuses it
/// with over HTTP.
#[tokio::test]
async fn add_refuses_a_setting_the_backend_never_reads_ahead_of_the_prompts() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("config.toml"), "").expect("write config");
    let store = meka_store::Store::for_test().await.token_store();

    let directories = meka_base::paths::Directories::new(Some(dir.path().to_path_buf()), None);
    let thinking = run_add(
        AddArgs {
            name: "home",
            backend: Some("openai-responses"),
            base_url: None,
            settings: OAuthSettings::default(),
            endpoint: EndpointSettings {
                interleaved_thinking: Some(false),
                ..EndpointSettings::default()
            },
            api_key_stdin: true,
        },
        &store,
        &directories,
    )
    .await;
    let client = run_add(
        AddArgs {
            name: "home",
            backend: Some("openai-responses"),
            base_url: None,
            settings: OAuthSettings {
                oauth_token_url: None,
                client_id: Some("mine".to_string()),
            },
            endpoint: EndpointSettings::default(),
            api_key_stdin: true,
        },
        &store,
        &directories,
    )
    .await;
    for (result, key) in [(thinking, "interleaved_thinking"), (client, "client_id")] {
        let error = result
            .expect_err("refused ahead of the key prompt")
            .to_string();
        assert_eq!(
            error,
            format!("an account on 'openai-responses' never reads `{key}`; drop it")
        );
    }
}

/// The sibling of `login_refuses_a_piped_key_for_a_browser_backend`, and asserted together
/// because the two commands taking the same flag must answer it the same way. `add` knows the
/// backend too: `--api-key-stdin` requires `--backend`, so the refusal can come before the
/// browser opens rather than after a script has hung on it.
#[tokio::test]
async fn add_refuses_a_piped_key_for_a_browser_backend() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("config.toml"), "").expect("write config");
    let store = meka_store::Store::for_test().await.token_store();

    let directories = meka_base::paths::Directories::new(Some(dir.path().to_path_buf()), None);
    let result = run_add(
        AddArgs {
            name: "sub",
            backend: Some("claude-subscription"),
            base_url: None,
            settings: OAuthSettings::default(),
            endpoint: EndpointSettings::default(),
            api_key_stdin: true,
        },
        &store,
        &directories,
    )
    .await;

    let error = match result {
        Ok(()) => panic!("a piped key for an OAuth backend must be refused"),
        Err(error) => error.to_string(),
    };
    assert!(error.contains("claude-subscription"), "{error}");
    assert!(error.contains("browser"), "{error}");
    // Nothing was written: the refusal lands before the config document is even opened.
    let contents = std::fs::read_to_string(dir.path().join("config.toml")).expect("read back");
    assert!(contents.is_empty(), "{contents}");
}

/// A `chatgpt-subscription` `base_url` of neither accepted shape is refused before the browser
/// opens and before anything is written, by the same predicate the provider builds on.
#[tokio::test]
async fn add_refuses_a_chatgpt_base_url_of_neither_shape() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("config.toml"), "").expect("write config");
    let store = meka_store::Store::for_test().await.token_store();

    let directories = meka_base::paths::Directories::new(Some(dir.path().to_path_buf()), None);
    let result = run_add(
        AddArgs {
            name: "sub",
            backend: Some("chatgpt-subscription"),
            base_url: Some("https://chatgpt.com/backend-api".to_string()),
            settings: OAuthSettings::default(),
            endpoint: EndpointSettings::default(),
            api_key_stdin: false,
        },
        &store,
        &directories,
    )
    .await;

    let error = match result {
        Ok(()) => panic!("a base_url the request paths cannot be built on must be refused"),
        Err(error) => error.to_string(),
    };
    assert!(error.contains("/backend-api/codex"), "{error}");
    let contents = std::fs::read_to_string(dir.path().join("config.toml")).expect("read back");
    assert!(contents.is_empty(), "{contents}");
}

/// `acquire_credential` ignores `--api-key-stdin` for a backend that logs in through the
/// browser, so without this a script piping a key to a subscription account would sit on an
/// OAuth flow it cannot see while its key went unread. `login` knows the backend from the
/// account, so it can say so before anything opens.
#[tokio::test]
async fn login_refuses_a_piped_key_for_a_browser_backend() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        dir.path().join("config.toml"),
        "[accounts.sub]\nbackend = \"claude-subscription\"\n",
    )
    .expect("write config");
    let store = meka_store::Store::for_test().await.token_store();

    let directories = meka_base::paths::Directories::new(Some(dir.path().to_path_buf()), None);
    let result = run_login("sub", true, &store, &directories).await;

    let error = match result {
        Ok(()) => panic!("a piped key for an OAuth backend must be refused"),
        Err(error) => error.to_string(),
    };
    assert!(error.contains("claude-subscription"), "{error}");
    assert!(error.contains("browser"), "{error}");
}

/// The read-only views fail on an unreadable `config.toml` the way every sibling does, rather
/// than reading its empty parse as "no accounts configured" and sending the user to add one.
#[tokio::test]
async fn an_introspection_command_reports_an_unreadable_config_rather_than_a_missing_account() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (runtime, _) = crate::cli::tests::commands_runtime_over(dir.path(), "bogus = 1\n").await;
    let cli = <crate::cli::Cli as clap::Parser>::parse_from(["meka"]);
    let action = crate::cli::AccountAction::Whoami {
        name: None,
        format: crate::cli::OutputFormat::Plain,
    };

    let result = run_introspection(&runtime, &action, &cli).await;

    let error = match result {
        Ok(()) => panic!("an unreadable config must fail the command"),
        Err(error) => error.to_string(),
    };
    assert!(
        error.contains("failed to parse") && error.contains("bogus"),
        "the parse error is the answer: {error}"
    );
    assert!(
        !error.contains("meka account add"),
        "an unreadable file is not a missing profile: {error}"
    );
}

/// Every supported backend must be offered by the interactive menu.
///
/// `meka account add` with no `--backend` is how most people meet the backend list, and a name
/// missing from the menu is unreachable that way while failing nothing: no error, no warning,
/// just a backend the wizard never mentions.
#[test]
fn every_supported_backend_is_offered_by_the_menu() {
    let offered: Vec<config::Backend> = backend_menu().iter().map(|(id, _)| *id).collect();
    for backend in config::Backend::ALL {
        assert!(
            offered.contains(&backend),
            "{backend} is supported but is not in the `account add` menu"
        );
    }
    assert_eq!(
        offered.len(),
        config::Backend::ALL.len(),
        "the menu offers a backend twice: {offered:?}"
    );
}
