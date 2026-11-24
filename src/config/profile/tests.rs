use super::*;

/// A model is a non-empty name. `""` is the half `is_none()` misses, and the half that would
/// otherwise be written by `profile set` and sent to the provider verbatim.
#[test]
fn a_profile_needs_a_model_that_is_not_empty() {
    assert_eq!(
        require_model("work", Some("claude-opus-5-5")).expect("a model"),
        "claude-opus-5-5"
    );
    for missing in [None, Some(""), Some("   ")] {
        let message = require_model("work", missing)
            .expect_err("no model to run on")
            .to_string();
        assert!(
            message.contains("'work'") && message.contains("meka profile set work model"),
            "the refusal names the profile and the command that fixes it: {message}"
        );
    }
}

fn parameters(text: &str) -> toml::Table {
    toml::from_str(text).expect("a parameters table")
}

/// Every value goes out as written, nested ones included, on each backend that reads them; a
/// field the backend writes itself is refused naming what decides it, or with "remove it"
/// where nothing does; a subscription carries none.
#[test]
fn parameters_go_out_as_written_and_a_field_meka_writes_is_refused() {
    let table = parameters(
        "temperature = 0.6\ntop_k = 20\nlogprobs = true\nstop = [\"a\", \"b\"]\n\
             provider = { order = [\"deepinfra\"], allow_fallbacks = false }\n",
    );
    for backend in [
        Backend::AnthropicMessages,
        Backend::OpenAiChatCompletions,
        Backend::OpenAiResponses,
    ] {
        let sent = request_parameters(backend, Some(&table)).expect("parameters");
        assert_eq!(
            serde_json::Value::Object(sent),
            serde_json::json!({
                "temperature": 0.6,
                "top_k": 20,
                "logprobs": true,
                "stop": ["a", "b"],
                "provider": {"order": ["deepinfra"], "allow_fallbacks": false},
            }),
            "{backend}"
        );
    }
    for backend in [Backend::ClaudeSubscription, Backend::ChatGptSubscription] {
        assert!(
            request_parameters(backend, Some(&table))
                .expect("inert")
                .is_empty(),
            "{backend} copies an official client's request"
        );
    }

    let refused = |backend: Backend, field: &str| {
        request_parameters(backend, Some(&parameters(&format!("{field} = 1"))))
            .expect_err("a field Meka writes")
    };
    assert_eq!(
        refused(Backend::OpenAiChatCompletions, "max_completion_tokens"),
        "`parameters.max_completion_tokens` is written by Meka on 'openai-chat-completions'; \
             set the profile's `max_output_tokens` instead"
    );
    assert_eq!(
        refused(Backend::OpenAiResponses, "reasoning"),
        "`parameters.reasoning` is written by Meka on 'openai-responses'; set the profile's \
             `effort` and `reasoning_summary` instead"
    );
    assert_eq!(
        refused(Backend::AnthropicMessages, "stream"),
        "`parameters.stream` is written by Meka on 'anthropic-messages'; remove it"
    );
    // A server's synonym for a field Meka writes is the server's to read.
    assert!(
        request_parameters(
            Backend::OpenAiChatCompletions,
            Some(&parameters("max_tokens = 100"))
        )
        .is_ok()
    );
}

/// A value JSON has no form for is refused naming where it sits, never sent as something else.
#[test]
fn a_parameter_a_request_cannot_carry_is_refused() {
    let refused = |text: &str| {
        request_parameters(Backend::OpenAiChatCompletions, Some(&parameters(text)))
            .expect_err("a value a request cannot carry")
    };
    assert_eq!(
        refused("when = 1979-05-27"),
        "`parameters.when` is a date or time, which a request cannot carry"
    );
    assert_eq!(
        refused("top_p = nan"),
        "`parameters.top_p` is not a finite number"
    );
    assert_eq!(
        refused("provider = { weights = [1.0, inf] }"),
        "`parameters.provider.weights[1]` is not a finite number"
    );
    assert_eq!(refused("\" \" = 1"), "a field of `parameters` needs a name");
    // On a backend that never sends the table too, so whatever a profile states can be shown.
    for backend in Backend::ALL {
        assert_eq!(
            request_parameters(backend, Some(&parameters("when = 1979-05-27")))
                .expect_err("a date"),
            "`parameters.when` is a date or time, which a request cannot carry",
            "{backend}"
        );
    }
}

fn profiles_from(backends: &[(&str, &str)]) -> std::collections::BTreeMap<String, ProfileConfig> {
    backends
        .iter()
        .map(|(name, _backend)| {
            (name.to_string(), ProfileConfig {
                account: name.to_string(),
                ..Default::default()
            })
        })
        .collect()
}

fn account_on(backend: &str) -> AccountConfig {
    AccountConfig {
        backend: backend.to_string(),
        ..Default::default()
    }
}

/// An override beats the profile, and an absent one leaves the profile's value alone.
///
/// The two fields that default *on*, and the one that falls back to `[session]`.
///
/// A profile saying nothing must resolve the way a profile-less run did, or switching a session
/// onto a bare profile would silently turn images or redacted thinking off.
#[test]
fn an_unstated_profile_resolves_to_the_documented_defaults() {
    let bare = ProfileConfig::default();
    let settings = resolve_profile(
        &bare,
        &account_on("openai-chat-completions"),
        Some(200_000),
        None,
        String::new(),
    )
    .expect("resolves");

    assert!(settings.vision, "vision defaults on");
    assert_eq!(
        settings.thinking_display,
        crate::config::ThinkingDisplay::Summarized,
        "thinking display defaults to summaries"
    );
    assert_eq!(
        settings.context_window,
        Some(200_000),
        "falls back to `[session].context_window`"
    );
    assert_eq!(settings.effort, None, "no effort means the provider's own");
}

/// A program is sent trimmed, and a blank one is no program at all.
#[test]
fn a_cyber_access_program_resolves_trimmed_and_a_blank_one_to_none() {
    let resolve = |program: &str| {
        let profile = ProfileConfig {
            cyber_access_program: Some(program.to_string()),
            ..Default::default()
        };
        resolve_profile(
            &profile,
            &account_on("chatgpt-subscription"),
            None,
            None,
            String::new(),
        )
        .expect("resolves")
        .cyber_access_program
    };
    assert_eq!(resolve(" daybreak_blue ").as_deref(), Some("daybreak_blue"));
    assert_eq!(resolve("  "), None);
}

/// An account's tool-name cap is the wire's own limit unless the account states the
/// endpoint's, and one too small to hold a cut name is refused where the file is read.
#[test]
fn the_tool_name_cap_is_the_wire_s_unless_the_account_states_one() {
    let bare = ProfileConfig::default();
    let resolve = |account: &AccountConfig| {
        resolve_profile(&bare, account, None, None, String::new())
            .expect("resolves")
            .max_tool_name_bytes
    };
    assert_eq!(resolve(&account_on("anthropic-messages")), 128);
    assert_eq!(resolve(&account_on("openai-chat-completions")), 64);
    let mut gateway = account_on("anthropic-messages");
    gateway.max_tool_name_bytes = Some(64);
    assert_eq!(resolve(&gateway), 64);
    let mut subscription = account_on("claude-subscription");
    subscription.max_tool_name_bytes = Some(20);
    assert_eq!(
        resolve(&subscription),
        128,
        "a backend that never reads the key keeps its own cap"
    );

    let refused = toml::from_str::<AccountConfig>(
        "backend = \"anthropic-messages\"\nmax_tool_name_bytes = 8\n",
    )
    .expect_err("too small for a cut name");
    assert!(refused.to_string().contains("at least 16"), "{refused}");
}

/// The key resolves to the endpoint's default when unset, and to what the profile says
/// otherwise.
#[test]
fn deferred_tools_resolves_to_the_endpoint_s_default_unless_stated() {
    use crate::config::DeferredTools;
    let resolve = |backend: &str, base_url: Option<&str>, stated: Option<DeferredTools>| {
        let mut account = account_on(backend);
        account.base_url = base_url.map(str::to_string);
        let profile = ProfileConfig {
            deferred_tools: stated,
            ..ProfileConfig::default()
        };
        resolve_profile(&profile, &account, None, None, String::new())
            .expect("resolves")
            .deferred_tools
    };
    assert_eq!(
        resolve("anthropic-messages", None, None),
        DeferredTools::Native
    );
    assert_eq!(
        resolve(
            "anthropic-messages",
            Some("https://openrouter.ai/api/v1"),
            None
        ),
        DeferredTools::Append
    );
    assert_eq!(
        resolve(
            "anthropic-messages",
            Some("https://openrouter.ai/api/v1"),
            Some(DeferredTools::Native)
        ),
        DeferredTools::Native
    );
    assert_eq!(
        resolve("claude-subscription", None, Some(DeferredTools::Append)),
        DeferredTools::Append
    );
    assert_eq!(
        resolve("openai-chat-completions", None, None),
        DeferredTools::Append
    );
}

/// A profile's own window beats `[session].context_window`, which is the whole reason a
/// per-profile value exists: one small model among several must not drag the rest down.
#[test]
fn a_profiles_context_window_beats_the_session_default() {
    let profile = ProfileConfig {
        context_window: Some(32_000),
        ..Default::default()
    };
    let settings = resolve_profile(
        &profile,
        &account_on("anthropic-messages"),
        Some(1_000_000),
        None,
        String::new(),
    )
    .expect("resolves");
    assert_eq!(settings.context_window, Some(32_000));
}

/// The budget resolves like the window: profile first, then the installation-wide fallback,
/// then the built-in default.
///
/// The middle rung is the one worth pinning. Dropping it silently sends every profile the
/// built-in 16000 and ignores the `[thinking].budget` most configs state, which no request
/// would refuse and no other test would notice.
#[test]
fn a_profiles_thinking_budget_beats_the_installation_fallback() {
    let budgeted = |thinking_budget| ProfileConfig {
        thinking_budget,
        ..Default::default()
    };
    let resolve = |profile: &ProfileConfig, fallback| {
        resolve_profile(
            profile,
            &account_on("anthropic-messages"),
            None,
            fallback,
            String::new(),
        )
        .expect("resolves")
        .thinking_budget
    };

    assert_eq!(
        resolve(&budgeted(Some(8_000)), Some(64_000)),
        8_000,
        "the profile's own budget wins over `[thinking].budget`"
    );
    assert_eq!(
        resolve(&budgeted(None), Some(64_000)),
        64_000,
        "a profile stating none falls back to `[thinking].budget`"
    );
    assert_eq!(
        resolve(&budgeted(None), None),
        DEFAULT_THINKING_BUDGET_TOKENS,
        "with neither stated, the documented default"
    );
}

/// Two profiles resolve two budgets from one registry, so [`validate_max_output_tokens`] judges
/// each against its own number rather than one the process holds for both.
#[test]
fn two_profiles_can_hold_different_thinking_budgets() {
    let big = ProfileConfig {
        thinking_budget: Some(60_000),
        ..Default::default()
    };
    let small = ProfileConfig {
        thinking_budget: Some(2_048),
        ..Default::default()
    };
    let resolve = |profile: &ProfileConfig| {
        resolve_profile(
            profile,
            &account_on("anthropic-messages"),
            None,
            Some(16_000),
            String::new(),
        )
        .expect("resolves")
        .thinking_budget
    };
    assert_eq!(resolve(&big), 60_000);
    assert_eq!(resolve(&small), 2_048);
}

/// A profile is judged against its own budget, not the installation's.
///
/// `max_output_tokens = 8000` is fine beside a 2048 budget and impossible beside a 64000 one,
/// and the second profile's number must not decide the first profile's fate.
#[test]
fn max_output_tokens_is_checked_against_the_profiles_own_budget() {
    let check = |thinking_budget| {
        validate_max_output_tokens(
            "work",
            Some(Backend::AnthropicMessages),
            Some(8_000),
            crate::config::ThinkingMode::Budgeted,
            thinking_budget,
        )
    };
    assert!(
        check(2_048).is_ok(),
        "8000 output over a 2048 budget is fine"
    );
    let error = check(64_000).expect_err("8000 output cannot carry a 64000 budget");
    let message = error.to_string();
    assert!(
        message.contains("[profiles.work]"),
        "the remedy names the profile's own table, not a global: {message}"
    );
    assert!(
        !message.contains("[thinking].budget"),
        "fixing one profile must not be described as editing every profile's fallback: \
             {message}"
    );
}

#[test]
fn select_active_profile_explicit_request_wins() {
    let providers = profiles_from(&[
        ("work", "claude-subscription"),
        ("personal", "openai-chat-completions"),
    ]);
    let (active, error) = select_profile(
        Some("personal".to_string()),
        ProfileRequest::Flag,
        &providers,
    );
    assert_eq!(active.as_deref(), Some("personal"));
    assert!(error.is_none());
}

#[test]
fn select_active_profile_sole_profile_when_no_request() {
    let providers = profiles_from(&[("only", "anthropic-messages")]);
    let (active, error) = select_profile(None, ProfileRequest::DefaultProfile, &providers);
    assert_eq!(active.as_deref(), Some("only"));
    assert!(error.is_none());
}

#[test]
fn select_active_profile_zero_profiles_errors() {
    let providers = profiles_from(&[]);
    let (active, error) = select_profile(None, ProfileRequest::DefaultProfile, &providers);
    assert!(active.is_none());
    assert!(
        error
            .expect("error expected")
            .to_string()
            .contains("profile add")
    );
}

#[test]
fn select_active_profile_ambiguous_without_default_errors() {
    let providers = profiles_from(&[
        ("work", "claude-subscription"),
        ("personal", "openai-chat-completions"),
    ]);
    let (active, error) = select_profile(None, ProfileRequest::DefaultProfile, &providers);
    assert!(active.is_none());
    let error = error.expect("error expected").to_string();
    assert!(error.contains("multiple profiles"));
    // The error lists the configured names so the user knows what to pick.
    assert!(error.contains("work") && error.contains("personal"));
}

#[test]
fn select_active_profile_unknown_name_errors() {
    let providers = profiles_from(&[("work", "claude-subscription")]);
    let (active, error) = select_profile(
        Some("missing".to_string()),
        ProfileRequest::Flag,
        &providers,
    );
    assert!(active.is_none());
    assert!(
        error
            .expect("error expected")
            .to_string()
            .contains("no profile named 'missing'")
    );
}

#[test]
fn a_device_id_is_empty_for_every_backend_but_claude_subscription() {
    // Should not generate / persist anything when the provider doesn't need a device_id. Empty
    // string flows through but is ignored by non-claude-subscription providers.
    let none = Directories::new(None, None);
    assert_eq!(
        device_id::resolve(
            &none,
            Some(Backend::OpenAiChatCompletions),
            Some("work"),
            None
        )
        .expect("resolve"),
        ""
    );
    assert_eq!(
        device_id::resolve(&none, Some(Backend::AnthropicMessages), Some("work"), None)
            .expect("resolve"),
        ""
    );
    assert_eq!(
        device_id::resolve(&none, None, None, None).expect("resolve"),
        ""
    );
    // Even an explicit configured value is suppressed when the provider isn't
    // claude-subscription; the field is provider-scoped.
    assert_eq!(
        device_id::resolve(
            &none,
            Some(Backend::OpenAiChatCompletions),
            Some("work"),
            Some("explicit")
        )
        .expect("resolve"),
        ""
    );
}

#[test]
fn resolve_device_id_uses_configured_value_for_claude_oauth() {
    // A configured value returns before the persist branch, so this never touches the FS.
    let id = "deadbeef".repeat(8);
    assert_eq!(
        device_id::resolve(
            &Directories::new(None, None),
            Some(Backend::ClaudeSubscription),
            Some("work"),
            Some(&id)
        )
        .expect("resolve"),
        id,
        "configured value must be used verbatim for claude-subscription"
    );
}

/// Every key in [`ACCOUNT_KEY_ORDER`] and [`PROFILE_KEY_ORDER`] is one the matching struct
/// actually models, in order.
///
/// `deny_unknown_fields` does the proving: a list naming a key the struct has since renamed or
/// dropped stops this fixture parsing. Without that, the sorter would quietly treat the real
/// key as unmodeled and file it last, a drift that surfaces as a diff nobody asked for rather
/// than as an error, which is the hardest kind to trace back.
///
/// The fixture is also the order, written out, so each list has one readable statement of
/// itself that a person can check against the reference without running anything.
#[test]
fn every_canonical_key_is_one_the_tables_model() {
    let fixture = concat!(
        "[accounts.work]\n",
        "backend = \"claude-subscription\"\n",
        "base_url = \"https://api.anthropic.com\"\n",
        "oauth_token_url = \"https://example.invalid/token\"\n",
        "client_id = \"a-client\"\n",
        "interleaved_thinking = false\n",
        "prompt_cache_key = false\n",
        "stream_usage = false\n",
        "max_tool_name_bytes = 64\n",
        "device_id = \"a-device\"\n",
        "\n",
        "[profiles.work]\n",
        "account = \"work\"\n",
        "model = \"claude-opus-5-5\"\n",
        "fallbacks = [\"backup\"]\n",
        "context_window = 200000\n",
        "max_output_tokens = 64000\n",
        "max_request_bytes = 8388608\n",
        "effort = \"high\"\n",
        "vision = true\n",
        "deferred_tools = \"append\"\n",
        "thinking = \"budgeted\"\n",
        "thinking_budget = 32000\n",
        "cache_control = false\n",
        "thinking_display = \"redacted\"\n",
        "encrypted_reasoning = false\n",
        "reasoning_summary = false\n",
        "cyber_access_program = \"daybreak_blue\"\n",
        "parameters = { temperature = 0.6 }\n",
    );

    let parsed: ConfigFile =
        toml::from_str(fixture).expect("every canonical key must be one the tables model");
    assert!(parsed.accounts.contains_key("work"));
    assert!(parsed.profiles.contains_key("work"));

    let document: toml_edit::DocumentMut = fixture.parse().expect("parse");
    let keys_of = |table: &str| -> Vec<String> {
        document[table]["work"]
            .as_table()
            .expect("the table")
            .iter()
            .map(|(key, _)| key.to_string())
            .collect()
    };
    assert_eq!(
        keys_of("accounts"),
        ACCOUNT_KEY_ORDER,
        "the fixture must cover the account list exactly, in order"
    );
    assert_eq!(
        keys_of("profiles"),
        PROFILE_KEY_ORDER,
        "the fixture must cover the profile list exactly, in order"
    );
    assert_eq!(
        parsed.profiles["work"].stated_keys(),
        PROFILE_KEY_ORDER[2..],
        "every key after `account` and `model` is one a profile can state"
    );
}

/// A scrambled profile comes back in [`PROFILE_KEY_ORDER`], with its annotations intact.
///
/// The comments are the point, not decoration. Sorting moves whole entries, and `toml_edit`
/// hangs a whole-line comment off the *following* key's `leaf_decor` and a trailing one off the
/// value, so if either were held somewhere else, sorting would silently re-attach a user's
/// explanation to a different setting. That is a worse failure than the disorder it fixes,
/// because the file still parses and still reads as if it meant something.
#[test]
fn sorting_a_profile_orders_its_keys_and_carries_the_comments_with_them() {
    let mut document: toml_edit::DocumentMut = concat!(
        "[profiles.work]\n",
        "thinking_display = \"summarized\"\n",
        "\n",
        "# the window this model really has\n",
        "context_window = 200000\n",
        "model = \"claude-opus-5-5\" # pinned deliberately\n",
        "account = \"work\"\n",
    )
    .parse()
    .expect("parse");

    let profile = document
        .get_mut("profiles")
        .and_then(|profiles| profiles.get_mut("work"))
        .expect("the profile table");
    sort_profile_keys(profile);

    let rendered = document.to_string();
    let keys: Vec<&str> = rendered
        .lines()
        .filter_map(|line| line.split_once(" = "))
        .map(|(key, _)| key.trim())
        .collect();
    assert_eq!(
        keys,
        ["account", "model", "context_window", "thinking_display"],
        "keys should follow PROFILE_KEY_ORDER: {rendered}"
    );
    assert!(
        rendered.contains("# the window this model really has\ncontext_window = 200000"),
        "the comment should still sit above the key it explains: {rendered}"
    );
    assert!(
        rendered.contains("model = \"claude-opus-5-5\" # pinned deliberately"),
        "a trailing comment should still sit beside its value: {rendered}"
    );
}

/// The account sorter is the profile sorter's twin: a scrambled account comes back in
/// [`ACCOUNT_KEY_ORDER`], with its annotations still on the keys they explain.
#[test]
fn sorting_an_account_orders_its_keys_and_carries_the_comments_with_them() {
    let mut document: toml_edit::DocumentMut = concat!(
        "[accounts.work]\n",
        "device_id = \"a-device\"\n",
        "\n",
        "# the endpoint this account bills\n",
        "base_url = \"https://api.anthropic.com\"\n",
        "backend = \"anthropic-messages\" # pinned deliberately\n",
    )
    .parse()
    .expect("parse");

    let account = document
        .get_mut("accounts")
        .and_then(|accounts| accounts.get_mut("work"))
        .expect("the account table");
    sort_account_keys(account);

    let rendered = document.to_string();
    let keys: Vec<&str> = rendered
        .lines()
        .filter_map(|line| line.split_once(" = "))
        .map(|(key, _)| key.trim())
        .collect();
    assert_eq!(
        keys,
        ["backend", "base_url", "device_id"],
        "keys should follow ACCOUNT_KEY_ORDER: {rendered}"
    );
    assert!(
        rendered.contains(
            "# the endpoint this account bills\nbase_url = \"https://api.anthropic.com\""
        ),
        "the comment should still sit above the key it explains: {rendered}"
    );
    assert!(
        rendered.contains("backend = \"anthropic-messages\" # pinned deliberately"),
        "a trailing comment should still sit beside its value: {rendered}"
    );
}

/// A key this build does not model sorts last rather than wherever the sort left it.
///
/// `deny_unknown_fields` means it cannot survive a load, so this pins what an unreachable case
/// looks like. Worth pinning anyway: the alternative is a write whose output depends on the
/// sort's internals, which is the kind of thing that produces a diff on a file nobody edited.
#[test]
fn an_unmodeled_profile_key_sorts_last() {
    let mut document: toml_edit::DocumentMut =
        "[profiles.work]\nzzz_future = 1\nmodel = \"m\"\naaa_future = 2\naccount = \"a\"\n"
            .parse()
            .expect("parse");
    let profile = document
        .get_mut("profiles")
        .and_then(|profiles| profiles.get_mut("work"))
        .expect("the profile table");
    sort_profile_keys(profile);

    let rendered = document.to_string();
    let keys: Vec<&str> = rendered
        .lines()
        .filter_map(|line| line.split_once(" = "))
        .map(|(key, _)| key.trim())
        .collect();
    assert_eq!(
        keys,
        ["account", "model", "aaa_future", "zzz_future"],
        "{rendered}"
    );
}

#[test]
fn persist_device_id_writes_into_account_table() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("config.toml");
    std::fs::write(
        &path,
        "default_profile = \"work\"\n\n[accounts.work]\nbackend = \"claude-subscription\"\n\n[profiles.work]\naccount = \"work\"\nmodel = \"claude-opus-4-8\"\n",
    )
    .expect("seed config");

    let directories = Directories::new(Some(dir.path().to_path_buf()), None);
    device_id::persist(&directories, &path, "work", "abc123").expect("persist");

    let contents = std::fs::read_to_string(&path).expect("read back");
    let config: ConfigFile = toml::from_str(&contents).expect("re-parse");
    let persisted = config
        .accounts
        .get("work")
        .and_then(|account| account.device_id.as_deref());
    assert_eq!(
        persisted,
        Some("abc123"),
        "device_id must be stored under the account"
    );
    // Existing account fields are preserved.
    assert_eq!(
        config
            .accounts
            .get("work")
            .map(|account| account.backend.as_str()),
        Some("claude-subscription")
    );
    // Closing the loop: the reader feeds the persisted value back through `resolve`, which must
    // return it verbatim rather than regenerate a fresh id on the next run.
    assert_eq!(
        device_id::resolve(
            &directories,
            Some(Backend::ClaudeSubscription),
            Some("work"),
            persisted
        )
        .expect("resolve"),
        "abc123",
        "a persisted device_id must be picked up on the next run, not regenerated"
    );
}

#[test]
fn read_user_id_from_valid_claude_json() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("claude.json");
    std::fs::write(
        &path,
        r#"{"userID": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef", "other": "stuff"}"#,
    )
    .expect("write");
    assert_eq!(
        device_id::read_user_id_from(&path).as_deref(),
        Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
    );
}

#[test]
fn read_user_id_from_missing_file_returns_none() {
    let path = std::path::Path::new("/nonexistent/path/claude.json");
    assert!(device_id::read_user_id_from(path).is_none());
}

#[test]
fn read_user_id_from_malformed_json_returns_none() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("claude.json");
    std::fs::write(&path, "{not valid json").expect("write");
    assert!(device_id::read_user_id_from(&path).is_none());
}

#[test]
fn read_user_id_from_missing_field_returns_none() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("claude.json");
    std::fs::write(&path, r#"{"foo": "bar"}"#).expect("write");
    assert!(device_id::read_user_id_from(&path).is_none());
}

#[test]
fn read_user_id_from_empty_string_returns_none() {
    // An empty `userID` in claude.json shouldn't override Meka's own random-generation
    // fallback; treat it as "not configured".
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("claude.json");
    std::fs::write(&path, r#"{"userID": ""}"#).expect("write");
    assert!(device_id::read_user_id_from(&path).is_none());
}

#[test]
fn read_user_id_from_whitespace_only_returns_none() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("claude.json");
    std::fs::write(&path, r#"{"userID": "   "}"#).expect("write");
    assert!(device_id::read_user_id_from(&path).is_none());
}

#[test]
fn read_user_id_from_non_string_returns_none() {
    // A non-string `userID` (number, object, …) shouldn't crash; just decline to use the
    // value.
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("claude.json");
    std::fs::write(&path, r#"{"userID": 12345}"#).expect("write");
    assert!(device_id::read_user_id_from(&path).is_none());
}

#[test]
fn read_user_id_from_trims_surrounding_whitespace() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("claude.json");
    std::fs::write(&path, r#"{"userID": "  abcdef123  "}"#).expect("write");
    assert_eq!(
        device_id::read_user_id_from(&path).as_deref(),
        Some("abcdef123")
    );
}

/// A generated device id has the shape of the one it stands in for, and no two runs share one.
#[test]
fn a_generated_device_id_is_64_lowercase_hex_characters_and_never_repeats() {
    let first = device_id::generate().expect("generate");
    let second = device_id::generate().expect("generate");
    for id in [&first, &second] {
        assert_eq!(id.len(), 64, "{id}");
        assert!(
            id.chars()
                .all(|character| matches!(character, '0'..='9' | 'a'..='f')),
            "{id}"
        );
    }
    assert_ne!(first, second);
}

/// Claude Code's id comes from the `.claude.json` in the home directory and from nowhere else:
/// a machine without one yields nothing, never a placeholder.
#[test]
fn claude_code_s_user_id_is_read_from_the_home_directory_only_when_the_file_is_there() {
    let home = tempfile::tempdir().expect("tempdir");
    let under_home = || Some(home.path().to_path_buf());
    assert_eq!(device_id::read_claude_code_user_id(under_home()), None);
    assert_eq!(device_id::read_claude_code_user_id(None), None);

    std::fs::write(home.path().join(".claude.json"), r#"{"userID": "abc123"}"#).expect("write");
    assert_eq!(
        device_id::read_claude_code_user_id(under_home()).as_deref(),
        Some("abc123")
    );
}

#[test]
fn the_budget_invariant_is_checked_only_under_budgeted_thinking() {
    // Budgeted draws the thinking budget out of `max_tokens`, so a cap at or below it can only
    // produce a 400. Catch it at config load, where the message can say what to change.
    //
    // Both Anthropic Messages backends, because the invariant belongs to the protocol rather
    // than to the account: dropping either from the gate is invisible until a real request is
    // rejected mid-turn, which is exactly what this check exists to pre-empt.
    for backend in [Backend::ClaudeSubscription, Backend::AnthropicMessages] {
        let result = validate_max_output_tokens(
            "work",
            Some(backend),
            Some(5_000),
            ThinkingMode::Budgeted,
            10_000,
        );
        assert!(result.is_err(), "{backend}");
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("`thinking_budget`"),
            "{backend}: the error must name the budget it conflicts with"
        );
    }
    assert!(
        validate_max_output_tokens(
            "work",
            Some(Backend::ClaudeSubscription),
            Some(20_000),
            ThinkingMode::Budgeted,
            10_000
        )
        .is_ok()
    );

    // The other two modes send no `budget_tokens` at all, so the same cap is fine. Reading the
    // mode rather than guessing it from the model name is the point: a budget-free request is
    // stated, not inferred.
    for mode in [ThinkingMode::Adaptive, ThinkingMode::Off] {
        assert!(
            validate_max_output_tokens(
                "work",
                Some(Backend::ClaudeSubscription),
                Some(5_000),
                mode,
                10_000
            )
            .is_ok(),
            "{mode:?}"
        );
    }
    // Non-Claude backends have no such constraint either, whatever the mode.
    assert!(
        validate_max_output_tokens(
            "work",
            Some(Backend::OpenAiChatCompletions),
            Some(100),
            ThinkingMode::Budgeted,
            10_000
        )
        .is_ok()
    );
    // No override at all.
    assert!(
        validate_max_output_tokens(
            "work",
            Some(Backend::AnthropicMessages),
            None,
            ThinkingMode::Budgeted,
            10_000
        )
        .is_ok()
    );
}

/// The selected profile's window must not become every other profile's fallback.
///
/// `session_context_window` is the seed `ProviderRegistry` hands `resolve_profile` for *each*
/// profile, so folding the selected profile into it here applies that profile twice: a profile
/// stating no window inherited the default profile's, which is the exact defect per-profile
/// windows exist to prevent, observable as `GET /v1/sessions/{id}/context` reporting the
/// default profile's number for a session on another profile.
#[test]
fn the_session_window_seed_is_not_the_active_profiles_window() {
    use clap::Parser;

    let resolve_with = |config: &str| {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("config.toml"), config).expect("write config.toml");
        ResolvedConfig::resolve(
            crate::cli::Cli::parse_from(["meka"]).overrides(),
            &Environment::default(),
            &Directories::new(Some(dir.path().to_path_buf()), None),
        )
    };

    let profile_only = resolve_with(
        r#"
default_profile = "big"

[accounts.big]
backend = "anthropic-messages"

[profiles.big]
account = "big"
model = "big-model"
context_window = 999000

[accounts.small]
backend = "anthropic-messages"

[profiles.small]
account = "small"
model = "small-model"
"#,
    );
    assert_eq!(
        profile_only.session_context_window, None,
        "a profile's own window is not a `[session]` default for the other profiles"
    );
    assert_eq!(
        profile_only
            .profiles
            .get("small")
            .map(|profile| resolve_profile(
                profile,
                profile_only.accounts.get("small").expect("the account"),
                profile_only.session_context_window,
                profile_only.default_thinking_budget,
                String::new(),
            )
            .expect("resolves"))
            .and_then(|settings| settings.context_window),
        None,
        "a profile stating no window resolves to none, so the documented default applies"
    );

    let with_session_block = resolve_with(
        r#"
default_profile = "big"

[session]
context_window = 200000

[accounts.big]
backend = "anthropic-messages"

[profiles.big]
account = "big"
model = "big-model"
context_window = 999000
"#,
    );
    assert_eq!(
        with_session_block.session_context_window,
        Some(200_000),
        "`[session].context_window` is still carried through for profiles that state none"
    );
}
