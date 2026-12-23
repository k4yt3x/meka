use super::*;

const TWO_ACCOUNTS: &str = "[accounts.work]\nbackend = \"anthropic-messages\"\n\n\
                                [accounts.oai]\nbackend = \"openai-responses\"\n\n";

/// `use` is the one command that sets `default_profile`, and it refuses a name that is not a
/// profile rather than writing a pointer at nothing.
#[test]
fn use_sets_the_default_and_refuses_an_unknown_profile() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        dir.path().join("config.toml"),
        format!(
            "{TWO_ACCOUNTS}[profiles.work]\naccount = \"work\"\nmodel = \"m\"\n\n\
                 [profiles.personal]\naccount = \"work\"\nmodel = \"m\"\n"
        ),
    )
    .expect("write config");
    let directories = meka_base::paths::Directories::new(Some(dir.path().to_path_buf()), None);
    let refused = run_use("ghost", &directories);
    let set = run_use("personal", &directories);
    assert!(refused.is_err(), "an unknown profile is not a default");
    set.expect("a configured profile becomes the default");
    let contents = std::fs::read_to_string(dir.path().join("config.toml")).expect("read back");
    assert!(
        contents.contains("default_profile = \"personal\""),
        "{contents}"
    );
}

#[test]
fn default_model_for_known_backends() {
    assert_eq!(
        default_model_for(config::Backend::AnthropicMessages),
        "claude-opus-5-5"
    );
    assert_eq!(
        default_model_for(config::Backend::ClaudeSubscription),
        "claude-opus-5-5"
    );
    assert_eq!(
        default_model_for(config::Backend::OpenAiChatCompletions),
        "gpt-6-astra"
    );
    assert_eq!(
        default_model_for(config::Backend::ChatGptSubscription),
        "gpt-6-astra"
    );
}

/// A flag the account's backend never sends is refused before anything is asked or written,
/// naming it, as the door refuses the key over HTTP; the same flag on a backend that sends it
/// is kept.
#[test]
fn a_flag_the_backend_never_sends_is_refused_and_one_it_sends_is_kept() {
    let thinking = || ProfileTuning {
        thinking: Some(config::ThinkingMode::Budgeted),
        thinking_budget: Some(2_048),
        context_window: Some(1_024),
        effort: Some("low".to_string()),
        ..Default::default()
    };
    // Every setting is pinned, so this returns before any prompt: no stdin involved.
    let Err(refused) = resolve_tuning(
        thinking(),
        config::Backend::OpenAiChatCompletions,
        "oai",
        None,
        None,
    ) else {
        panic!("thinking on an OpenAI profile was kept");
    };
    assert!(
        refused
            .to_string()
            .contains("--thinking, --thinking-budget"),
        "{refused}"
    );
    let claude = resolve_tuning(
        thinking(),
        config::Backend::AnthropicMessages,
        "work",
        None,
        None,
    )
    .expect("a Claude profile takes thinking");
    assert_eq!(claude.thinking, Some(config::ThinkingMode::Budgeted));
    assert_eq!(claude.thinking_budget, Some(2_048));

    // `thinking_display` gates a beta header only `claude-subscription` sends.
    let display = || ProfileTuning {
        thinking_display: Some(meka_base::config::ThinkingDisplay::Redacted),
        ..thinking()
    };
    let Err(refused) = resolve_tuning(
        display(),
        config::Backend::AnthropicMessages,
        "work",
        None,
        None,
    ) else {
        panic!("anthropic-messages never sends the redaction beta, and kept the flag");
    };
    assert!(
        refused.to_string().contains("--thinking-display"),
        "{refused}"
    );
    let subscription = resolve_tuning(
        display(),
        config::Backend::ClaudeSubscription,
        "work",
        None,
        None,
    )
    .expect("the one backend that sends it");
    assert_eq!(
        subscription.thinking_display,
        Some(meka_base::config::ThinkingDisplay::Redacted)
    );

    // A parameter the backend writes itself is refused here too, in the words load uses.
    let Err(refused) = resolve_tuning(
        ProfileTuning {
            context_window: Some(1_024),
            effort: Some("low".to_string()),
            parameters: vec![("stream".to_string(), toml_edit::Value::from(false))],
            ..Default::default()
        },
        config::Backend::OpenAiChatCompletions,
        "oai",
        None,
        None,
    ) else {
        panic!("a field Meka writes was kept");
    };
    assert_eq!(
        refused.to_string(),
        "profile 'oai': `parameters.stream` is written by Meka on 'openai-chat-completions'; \
             remove it"
    );
}

/// Every key a profile states, in the file's order, names a `profile add` flag, so the early
/// refusal names what was typed.
#[test]
fn every_stated_key_names_a_profile_add_flag() {
    use clap::CommandFactory;
    let command = crate::cli::Cli::command();
    let add = command
        .find_subcommand("profile")
        .and_then(|profile| profile.find_subcommand("add"))
        .expect("`profile add`");
    let flags: Vec<String> = add
        .get_arguments()
        .filter_map(|argument| argument.get_long().map(|long| format!("--{long}")))
        .collect();
    let every = ProfileTuning {
        fallbacks: vec!["backup".to_string()],
        context_window: Some(1_024),
        max_output_tokens: Some(1_024),
        max_request_bytes: Some(1_024),
        effort: Some("low".to_string()),
        vision: Some(true),
        deferred_tools: Some(config::DeferredTools::Native),
        thinking: Some(config::ThinkingMode::Off),
        thinking_budget: Some(1_024),
        cache_control: Some(true),
        thinking_display: Some(config::ThinkingDisplay::Updates),
        encrypted_reasoning: Some(true),
        reasoning_summary: Some(true),
        cyber_access_program: Some("standard".to_string()),
        parameters: vec![("seed".to_string(), toml_edit::Value::from(1))],
    };
    let keys = every.stated_keys();
    assert_eq!(keys, config::PROFILE_KEY_ORDER[2..]);
    for key in keys {
        assert!(flags.contains(&add_flag(key)), "{key}: {flags:?}");
    }
}

/// `--cache-control` is read on `anthropic-messages` alone: the OpenAI wires have no
/// breakpoint to withhold, and `claude-subscription` pins its own to the captured wire.
#[test]
fn a_cache_control_flag_is_kept_only_where_it_is_read() {
    for backend in config::Backend::ALL {
        let flags = ProfileTuning {
            cache_control: Some(false),
            thinking: backend
                .takes_thinking()
                .then_some(config::ThinkingMode::Off),
            context_window: Some(1_024),
            effort: backend
                .reads_profile_key("effort")
                .then(|| "low".to_string()),
            ..Default::default()
        };
        // Every prompted setting is pinned, so this returns before any prompt: no stdin.
        let resolved = resolve_tuning(flags, backend, "work", None, None);
        if backend == config::Backend::AnthropicMessages {
            assert_eq!(resolved.expect("read").cache_control, Some(false));
        } else {
            assert!(resolved.is_err(), "{backend} kept a flag it never sends");
        }
    }
}

/// Chat Completions and Cloud Code load a tool through the array alone, so `--deferred-tools
/// native` is refused there ahead of any prompt, naming the profile and the backend, and kept on
/// the five backends whose endpoint has a way of its own; `indirect` is kept on all seven.
#[test]
fn a_native_deferred_tools_flag_is_refused_only_where_there_is_no_mechanism() {
    for backend in config::Backend::ALL {
        let resolve = |setting: config::DeferredTools| {
            let flags = ProfileTuning {
                deferred_tools: Some(setting),
                thinking: backend
                    .takes_thinking()
                    .then_some(config::ThinkingMode::Off),
                context_window: Some(1_024),
                effort: backend
                    .reads_profile_key("effort")
                    .then(|| "low".to_string()),
                ..Default::default()
            };
            // Every prompted setting is pinned, so this returns before any prompt: no stdin.
            resolve_tuning(flags, backend, "work", None, None)
                .map(|tuning| tuning.deferred_tools)
                .map_err(|error| error.to_string())
        };
        assert_eq!(
            resolve(config::DeferredTools::Indirect),
            Ok(Some(config::DeferredTools::Indirect)),
            "{backend}"
        );
        let native = resolve(config::DeferredTools::Native);
        if backend.loads_deferred_tools_natively() {
            assert_eq!(native, Ok(Some(config::DeferredTools::Native)), "{backend}");
        } else {
            let refusal = native.expect_err("no mechanism to ask for");
            assert!(
                ["profile 'work'", "'native'", backend.name()]
                    .iter()
                    .all(|said| refusal.contains(said)),
                "{backend}: {refusal}"
            );
        }
    }
}

/// A `google-ai-subscription` profile has no effort to state: its model id carries the tier. With
/// the window pinned nothing is left to ask, so no prompt opens, and the flag itself is refused
/// like any other the backend never sends.
#[test]
fn a_google_ai_subscription_profile_is_neither_asked_for_an_effort_nor_takes_one() {
    let backend = config::Backend::GoogleAiSubscription;
    let pinned = ProfileTuning {
        context_window: Some(1_024),
        ..Default::default()
    };
    // Returns before any prompt, so no stdin is read.
    let resolved =
        resolve_tuning(pinned, backend, "work", None, None).expect("nothing is left to ask");
    assert_eq!(resolved.effort, None);

    let stated = ProfileTuning {
        context_window: Some(1_024),
        effort: Some("high".to_string()),
        ..Default::default()
    };
    let Err(refused) = resolve_tuning(stated, backend, "work", None, None) else {
        panic!("an effort is never sent");
    };
    let refused = refused.to_string();
    assert_eq!(
        refused,
        "a 'google-ai-subscription' account never sends --effort; nothing was written"
    );
}

/// The defaults line names what is still unset, and nothing else.
///
/// It is the only thing that tells a user these settings exist: Meka never infers them, so
/// nothing else in the run mentions them. Naming one the flags already pinned would state a
/// default that contradicts the file being written in the same breath.
#[test]
fn the_defaults_line_reports_only_the_settings_still_unset() {
    let bare = ProfileTuning::default();
    let claude = unset_defaults_summary(&bare, config::Backend::ClaudeSubscription, 1_000_000)
        .expect("something is unset");
    assert!(claude.contains("thinking adaptive"), "{claude}");
    assert!(claude.contains("context window 1000000"), "{claude}");
    assert!(claude.contains("reasoning effort"), "{claude}");

    // No thinking on a backend that has no such field, so it is not reported either.
    let openai = unset_defaults_summary(&bare, config::Backend::OpenAiResponses, 1_000_000)
        .expect("something is unset");
    assert!(!openai.contains("thinking"), "{openai}");

    // No effort either on the backend whose model id carries its tier.
    let google_ai_subscription =
        unset_defaults_summary(&bare, config::Backend::GoogleAiSubscription, 1_000_000);
    assert_eq!(
        google_ai_subscription.as_deref(),
        Some("context window 1000000")
    );

    // The window reported is the one an unset profile would actually budget against, which is
    // `[session].context_window` when the user already set one.
    let session_window =
        unset_defaults_summary(&bare, config::Backend::OpenAiResponses, 262_144).expect("unset");
    assert!(
        session_window.contains("context window 262144"),
        "{session_window}"
    );

    // A pinned setting is not reported as a default.
    let pinned = ProfileTuning {
        thinking: Some(config::ThinkingMode::Off),
        context_window: Some(8_192),
        effort: None,
        ..Default::default()
    };
    let partial = unset_defaults_summary(&pinned, config::Backend::ClaudeSubscription, 1_000_000)
        .expect("effort is unset");
    assert!(!partial.contains("thinking"), "{partial}");
    assert!(!partial.contains("context window"), "{partial}");
    assert!(partial.contains("reasoning effort"), "{partial}");

    // Nothing unset, nothing to say.
    assert_eq!(
        unset_defaults_summary(
            &ProfileTuning {
                thinking: Some(config::ThinkingMode::Off),
                context_window: Some(8_192),
                effort: Some("low".to_string()),
                ..Default::default()
            },
            config::Backend::ClaudeSubscription,
            1_000_000,
        ),
        None
    );
}

/// `--model ""` is refused at the flag, ahead of the prompts and with the flag as the remedy.
///
/// The write door refuses it too, but its remedy is `meka profile set <name> model`, on a
/// profile this command has not created.
#[test]
fn add_refuses_an_empty_model_flag_before_anything_is_written() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("config.toml"), TWO_ACCOUNTS).expect("write config");
    // Every prompted setting is pinned, so `resolve_tuning` would return before any prompt if
    // the refusal were missing: no stdin involved either way.
    let pinned = ProfileTuning {
        context_window: Some(1_000),
        effort: Some("low".to_string()),
        thinking: Some(config::ThinkingMode::Off),
        ..Default::default()
    };

    let directories = meka_base::paths::Directories::new(Some(dir.path().to_path_buf()), None);
    let result = run_add(
        "blank",
        Some("work"),
        Some(String::new()),
        &directories,
        pinned,
    );

    let error = result.expect_err("an empty model").to_string();
    assert!(error.contains("--model"), "the remedy is the flag: {error}");
    let contents = std::fs::read_to_string(dir.path().join("config.toml")).expect("read back");
    assert!(!contents.contains("blank"), "{contents}");
}

/// Plain and JSON mark the same profile as the default: the one the selection rule picks, so a
/// sole profile with no `default_profile` is marked under both rather than only under JSON.
#[test]
fn the_default_marker_follows_the_selection_rule_under_either_format() {
    let sole: config::ConfigFile = toml::from_str(&format!(
        "{TWO_ACCOUNTS}[profiles.work]\naccount = \"work\"\nmodel = \"m\"\n"
    ))
    .expect("parse");
    let views = profile_views(&sole);
    assert_eq!(views.len(), 1);
    assert!(
        views[0].default,
        "a sole profile is the default by the selection rule"
    );

    let two: config::ConfigFile = toml::from_str(&format!(
        "{TWO_ACCOUNTS}[profiles.work]\naccount = \"work\"\nmodel = \"m\"\n\n\
             [profiles.side]\naccount = \"oai\"\nmodel = \"m\"\n"
    ))
    .expect("parse");
    assert!(
        profile_views(&two).iter().all(|view| !view.default),
        "two profiles and no `default_profile` pick nothing"
    );

    let pointed: config::ConfigFile = toml::from_str(&format!(
        "default_profile = \"side\"\n\n{TWO_ACCOUNTS}[profiles.work]\naccount = \
             \"work\"\nmodel = \"m\"\n\n[profiles.side]\naccount = \"oai\"\nmodel = \"m\"\n"
    ))
    .expect("parse");
    let defaults: Vec<String> = profile_views(&pointed)
        .into_iter()
        .filter(|view| view.default)
        .map(|view| view.name)
        .collect();
    assert_eq!(defaults, ["side"]);
}

/// Every settable key parses its own value type, and refuses what it cannot mean.
#[test]
fn each_profile_key_parses_the_way_its_add_flag_does() {
    let parsed = |key: &str, value: &str| parse_profile_change(key, Some(value)).expect(key);
    assert_eq!(
        parsed("model", "claude-opus-5-5").model,
        Patch::Set("claude-opus-5-5".to_string())
    );
    assert_eq!(
        parsed("context_window", "200000").context_window,
        Patch::Set(200_000)
    );
    assert!(parse_profile_change("context_window", Some("lots")).is_err());
    assert_eq!(parsed("vision", "false").vision, Patch::Set(false));
    assert!(parse_profile_change("vision", Some("no")).is_err());
    assert_eq!(
        parsed("thinking", "budgeted").thinking,
        Patch::Set(meka_base::config::ThinkingMode::Budgeted)
    );
    assert!(parse_profile_change("thinking", Some("sideways")).is_err());
    assert_eq!(
        parsed("thinking_budget", "2048").thinking_budget,
        Patch::Set(2048)
    );
    assert_eq!(
        parse_profile_change("effort", None).expect("unset").effort,
        Patch::Remove
    );

    // Every key in the advertised list has an arm. A key listed but unhandled would fall to the
    // catch-all and be refused as unknown, which reads as Meka having forgotten its own field.
    for key in SETTABLE_PROFILE_KEYS {
        let sample = match *key {
            "context_window" | "max_output_tokens" | "thinking_budget" | "max_request_bytes" => {
                "1000"
            }
            "vision" | "cache_control" | "encrypted_reasoning" | "reasoning_summary" => "true",
            "thinking_display" => "updates",
            "thinking" => "adaptive",
            "deferred_tools" => "native",
            "fallbacks" => "backup",
            // Set a field at a time, and removed whole.
            "parameters" => {
                assert!(parse_profile_change("parameters.seed", Some("1")).is_ok());
                assert!(parse_profile_change(key, None).is_ok());
                continue;
            }
            _ => "value",
        };
        assert!(
            parse_profile_change(key, Some(sample)).is_ok(),
            "'{key}' is advertised as settable but does not parse"
        );
    }
}

/// `parameters.<field>` sets or removes one top-level field, its value a TOML literal; the
/// table goes whole with `--unset parameters`, and a dotted field, a value for the whole table
/// and a malformed `--parameter` are refused with the spelling that works.
#[test]
fn a_parameter_is_set_one_field_at_a_time() {
    let change = |key: &str, value: Option<&str>| {
        parse_profile_change(key, value)
            .map(|changes| changes.parameters)
            .map_err(|error| error.to_string())
    };
    assert!(matches!(
        change("parameters.temperature", Some("0.6")),
        Ok(ParametersChange::Field(field, Some(value)))
            if field == "temperature" && value.as_float() == Some(0.6)
    ));
    assert!(matches!(
        change("parameters.temperature", None),
        Ok(ParametersChange::Field(field, None)) if field == "temperature"
    ));
    assert!(matches!(
        change("parameters", None),
        Ok(ParametersChange::Remove)
    ));
    ensure_settable_key("parameters.temperature").expect("settable");
    ensure_settable_key("parameters").expect("removable");

    let refused = |key: &str, value: Option<&str>| change(key, value).expect_err("refused");
    assert!(
        refused("parameters.provider.order", Some("[\"x\"]"))
            .contains("set `parameters.provider` whole")
    );
    assert!(refused("parameters", Some("1")).contains("`parameters.<field> <value>`"));
    assert!(refused("parameters.", Some("1")).contains("needs a field name"));
    assert!(refused("parameters.provider", Some("deepinfra")).contains("takes quotes"));

    let flags = parameter_flags(&["temperature=0.6".to_string(), "stop=[\"a=b\"]".to_string()])
        .expect("flags");
    assert_eq!(
        flags
            .iter()
            .map(|(field, value)| format!("{field} = {value}"))
            .collect::<Vec<_>>(),
        ["temperature = 0.6", "stop = [\"a=b\"]"]
    );
    for flag in ["temperature", "=1"] {
        let message = parameter_flags(&[flag.to_string()])
            .expect_err("no field and value")
            .to_string();
        assert!(
            message.contains("`--parameter` takes FIELD=VALUE"),
            "{message}"
        );
    }
}

/// An unknown key is refused whichever way it arrived, including behind `--unset`.
///
/// The refusal must not live inside the value branch, where `--unset modle` skips it entirely:
/// the command exits 0, removes nothing, and tells the user nothing. Nothing else would notice,
/// because the write it did not do is indistinguishable from a key that was already absent.
#[test]
fn an_unknown_key_is_refused_whether_or_not_a_value_came_with_it() {
    let error = ensure_settable_key("modle").expect_err("a typo is not a setting");
    assert!(
        error.to_string().contains("is not a profile setting"),
        "{}",
        error
    );
    for key in SETTABLE_PROFILE_KEYS {
        assert!(
            ensure_settable_key(key).is_ok(),
            "'{key}' is advertised as settable but the door refuses it"
        );
    }
    assert!(
        ensure_settable_key("account").is_err() && ensure_settable_key("base_url").is_err(),
        "the deliberate exclusions are refused by the same door"
    );
}

/// The advanced step asks for a budget exactly when one will be sent, and never otherwise.
///
/// `adaptive` and `off` send no `budget_tokens` at all, so a budget collected under them is a
/// question asked for nothing and a key written into the profile that does nothing. Inverting
/// this, or pinning it to `true`, is invisible to every other test: the prompt is the one part
/// of `resolve_tuning` a test cannot drive.
#[test]
fn the_budget_is_asked_for_under_budgeted_and_nothing_else() {
    use meka_base::config::ThinkingMode;
    assert!(budget_is_worth_asking_about(Some(ThinkingMode::Budgeted)));
    assert!(!budget_is_worth_asking_about(Some(ThinkingMode::Adaptive)));
    assert!(!budget_is_worth_asking_about(Some(ThinkingMode::Off)));
    assert!(
        !budget_is_worth_asking_about(None),
        "an unstated thinking mode takes the default, which is adaptive and sends no budget"
    );
}

/// `account` is refused with the reason, not merely omitted from the list, and an account key
/// says where it lives.
///
/// A user who typed it did not typo, so "settable: model, effort, …" on its own would read as
/// an oversight rather than a decision, and the obvious next move would be to hand-edit the key
/// that Meka is declining to change for them.
#[test]
fn changing_a_profiles_account_is_refused_with_its_reason() {
    let error = parse_profile_change("account", Some("oai"))
        .expect_err("the account is not settable in place");
    let message = error.to_string();
    assert!(
        message.contains("credential") && message.contains("add a profile"),
        "the refusal must say why and where to go: {message}"
    );

    let base_url = parse_profile_change("base_url", Some("https://x.invalid"))
        .expect_err("an account setting is not a profile setting");
    assert!(
        base_url.to_string().contains("[accounts.<name>]"),
        "{}",
        base_url.to_string()
    );
}

/// The advanced prompt covers exactly its three settings.
///
/// `complete` is what decides whether the prompt fires at all. Widening it to the flag-only
/// settings would mean `--vision false` silently skips the thinking / window / effort
/// questions, so a user who set one advanced thing would never be asked about the three that
/// matter most, and would get their defaults without being told. Nothing else would fail.
#[test]
fn a_flag_only_setting_does_not_suppress_the_advanced_prompt() {
    let all_three = ProfileTuning {
        thinking: Some(config::ThinkingMode::Off),
        context_window: Some(1_000),
        effort: Some("low".to_string()),
        ..Default::default()
    };
    assert!(
        unset_defaults_summary(&all_three, config::Backend::ClaudeSubscription, 1_000).is_none(),
        "with the prompted three set there is no default left to report"
    );

    let only_flag_only = ProfileTuning {
        vision: Some(false),
        max_request_bytes: Some(1_024),
        ..Default::default()
    };
    let summary =
        unset_defaults_summary(&only_flag_only, config::Backend::ClaudeSubscription, 1_000)
            .expect("the prompted three are still unset, so their defaults are still worth naming");
    for expected in ["thinking", "context window", "reasoning effort"] {
        assert!(
            summary.contains(expected),
            "'{expected}' missing from: {summary}"
        );
    }
}

/// A `fallbacks` value on the command line is comma-separated, blanks dropped, and an empty
/// one is refused rather than written as `[]`.
#[test]
fn a_fallbacks_value_is_a_comma_separated_list() {
    let parsed = parse_profile_change("fallbacks", Some(" backup, last ,")).expect("list");
    assert_eq!(
        parsed.fallbacks,
        Patch::Set(vec!["backup".to_string(), "last".to_string()])
    );
    let error = parse_profile_change("fallbacks", Some(" , ")).expect_err("empty");
    assert!(error.to_string().contains("--unset"), "{error}");
}

/// The two key lists cannot drift, because one is stated as a function of the other; two
/// separate lists in separate files diverge, under a doc comment claiming they match.
#[test]
fn the_settable_keys_are_the_canonical_order_minus_what_set_refuses() {
    let expected: Vec<&str> = meka_base::config::PROFILE_KEY_ORDER
        .iter()
        .copied()
        .filter(|key| *key != "account")
        .collect();
    assert_eq!(SETTABLE_PROFILE_KEYS, expected.as_slice());
}
