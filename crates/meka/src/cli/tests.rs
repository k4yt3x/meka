use std::path::PathBuf;

use meka_base::{
    config::{
        AccountConfig, ConfigFile, DEFAULT_CONTEXT_CEILING_PERCENT, DEFAULT_MCP_TOOL_TIMEOUT,
        Deferral, DeferredTools, Environment, MEMORY_INLINE_MAX_BYTES_DEFAULT, McpServerConfig,
        McpTransport, ProfileConfig, ResolvedConfig, SandboxBackend, SessionResume, ThinkingMode,
        TurnEndFact, resolve_profile, testing::disabled_level_sentence, validate_fallback_chains,
        validate_fallback_names,
    },
    paths::Directories,
};

use super::*;

/// A process for one shell command over a store of its own and the installation whose
/// configuration directory is `directory`, its `config.toml` saying `config`, resolved as a
/// command line with no flags resolves it; with the store, for a test to plant and read what the
/// command acts on.
pub(crate) async fn commands_runtime_over(
    directory: &std::path::Path,
    config: &str,
) -> (meka_runtime::process::Runtime, meka_store::Store) {
    std::fs::create_dir_all(directory).expect("a configuration directory");
    std::fs::write(directory.join("config.toml"), config).expect("config.toml");
    let directories = Directories::new(Some(directory.to_path_buf()), None);
    let store = meka_store::Store::for_test().await;
    let config = ResolvedConfig::resolve(
        meka_base::config::CliOverrides::default(),
        &Environment::default(),
        &directories,
    );
    (
        meka_runtime::process::Runtime::for_commands(config, store.clone()),
        store,
    )
}

#[test]
fn cli_defaults() {
    let cli = Cli::parse_from(["meka"]);
    assert!(cli.command.is_none());
    assert!(cli.prompt.is_none());
    assert!(!cli.continue_last);
    assert!(cli.resume.is_none());
    assert!(cli.permission.is_none());
    assert!(cli.profile.is_none());
    assert_eq!(cli.format, OutputFormat::Plain);
    assert!(!cli.no_stream);
    assert!(cli.skill.is_none());
    assert!(!cli.oneshot);
    assert!(cli.eager_load_tool.is_empty());
    assert_eq!(cli.verbosity, 0);
}

#[test]
fn cli_eager_load_tool_repeatable() {
    let cli = Cli::parse_from([
        "meka",
        "--eager-load-tool",
        "notion:search",
        "--eager-load-tool",
        "github:create_issue",
    ]);
    assert_eq!(cli.eager_load_tool, vec![
        "notion:search".to_string(),
        "github:create_issue".to_string()
    ]);
}

#[test]
fn cli_oneshot_flag() {
    let cli = Cli::parse_from(["meka", "--oneshot", "-p", "do thing"]);
    assert!(cli.oneshot);
    assert_eq!(cli.prompt.as_deref(), Some("do thing"));
    let cli = Cli::parse_from(["meka", "--oneshot", "-p", "do thing", "--format", "json"]);
    assert_eq!(cli.format, OutputFormat::Json);
}

#[test]
fn cli_prompt_flag() {
    let cli = Cli::parse_from(["meka", "--prompt", "hello world"]);
    assert_eq!(cli.prompt.as_deref(), Some("hello world"));
}

/// There is no bare positional: a mistyped subcommand is an error, not a session opened with
/// the typo as its first turn.
#[test]
fn an_unknown_subcommand_is_refused_rather_than_taken_as_a_prompt() {
    assert!(Cli::try_parse_from(["meka", "unknowncommand"]).is_err());
    assert!(Cli::try_parse_from(["meka", "hello world"]).is_err());
}

#[test]
fn cli_skill_flag_alone() {
    let cli = Cli::parse_from(["meka", "--skill", "demo"]);
    assert_eq!(cli.skill.as_deref(), Some("demo"));
    assert!(cli.prompt.is_none());
}

#[test]
fn cli_skill_flag_with_extra_prompt() {
    let cli = Cli::parse_from(["meka", "--skill", "demo", "-p", "extra context"]);
    assert_eq!(cli.skill.as_deref(), Some("demo"));
    assert_eq!(cli.prompt.as_deref(), Some("extra context"));
}

/// A value may be a negative number, as a penalty often is, and `--unset` after the key stays
/// the flag.
#[test]
fn profile_set_takes_a_negative_value_and_unset_stays_a_flag() {
    let cli = Cli::try_parse_from([
        "meka",
        "profile",
        "set",
        "q",
        "parameters.presence_penalty",
        "-0.5",
    ])
    .expect("a negative value parses");
    assert!(matches!(
        cli.command,
        Some(Command::Profile {
            action: ProfileAction::Set {
                value: Some(ref value),
                unset: false,
                ..
            }
        }) if value == "-0.5"
    ));
    let cli = Cli::try_parse_from(["meka", "profile", "set", "q", "effort", "--unset"])
        .expect("`--unset` parses");
    assert!(matches!(
        cli.command,
        Some(Command::Profile {
            action: ProfileAction::Set {
                value: None,
                unset: true,
                ..
            }
        })
    ));
}

#[test]
fn session_set_and_search_parse_and_an_unknown_field_is_refused() {
    let cli = Cli::parse_from(["meka", "session", "set", "abc", "title", "My  title"]);
    match cli.command {
        Some(Command::Session {
            action:
                SessionAction::Set {
                    session_id,
                    field,
                    value,
                },
        }) => {
            assert_eq!(session_id, "abc");
            assert_eq!(field, SessionField::Title);
            assert_eq!(value, "My  title");
        }
        other => panic!("expected `session set`, got {other:?}"),
    }
    let cli = Cli::parse_from(["meka", "session", "set", "abc", "pinned", "true"]);
    assert!(matches!(
        cli.command,
        Some(Command::Session {
            action: SessionAction::Set {
                field: SessionField::Pinned,
                ..
            }
        })
    ));
    let error = Cli::try_parse_from(["meka", "session", "set", "abc", "color", "x"])
        .expect_err("an unknown field must not parse")
        .to_string();
    assert!(error.contains("pinned, title"), "{error}");

    let cli = Cli::parse_from([
        "meka",
        "session",
        "search",
        "blind spot",
        "-n",
        "5",
        "--include-children",
    ]);
    match cli.command {
        Some(Command::Session {
            action:
                SessionAction::Search {
                    query,
                    limit,
                    include_children,
                    format,
                },
        }) => {
            assert_eq!(query, "blind spot");
            assert_eq!(limit, 5);
            assert!(include_children);
            assert_eq!(format, OutputFormat::Plain);
        }
        other => panic!("expected `session search`, got {other:?}"),
    }
}

#[test]
fn cli_continue_last() {
    let cli = Cli::parse_from(["meka", "-c"]);
    assert!(cli.continue_last);
    assert!(cli.resume.is_none());
}

#[test]
fn cli_resume_specific_session() {
    let cli = Cli::parse_from(["meka", "-r", "550e8400-e29b-41d4-a716-446655440000"]);
    assert_eq!(
        cli.resume,
        Some(Some("550e8400-e29b-41d4-a716-446655440000".to_string()))
    );
    assert!(!cli.continue_last);
}

/// `-r` alone asks for the picker. The value can be optional because the root command has
/// no positional: the prompt is `-p`, so nothing after a bare `-r` is mistaken for a session.
#[test]
fn cli_bare_resume_asks_for_the_picker() {
    let cli = Cli::parse_from(["meka", "-r"]);
    assert_eq!(cli.resume, Some(None));
    let cli = Cli::parse_from(["meka", "-r", "-p", "hi"]);
    assert_eq!(cli.resume, Some(None));
    assert_eq!(cli.prompt.as_deref(), Some("hi"));
}

/// `-c` takes no value: it would otherwise be the only root flag that could swallow the next
/// argument, and a prompt after it would be read as a session prefix.
#[test]
fn cli_continue_does_not_consume_the_prompt() {
    let cli = Cli::parse_from(["meka", "-c", "-p", "fix the bug"]);
    assert!(cli.continue_last);
    assert_eq!(cli.prompt.as_deref(), Some("fix the bug"));
}

#[test]
fn cli_resume_takes_the_id_and_leaves_the_prompt() {
    let cli = Cli::parse_from(["meka", "-r", "550e8400", "-p", "fix the bug"]);
    assert_eq!(
        cli.resume.as_ref().and_then(|given| given.as_deref()),
        Some("550e8400")
    );
    assert_eq!(cli.prompt.as_deref(), Some("fix the bug"));
}

#[test]
fn cli_continue_and_resume_are_mutually_exclusive() {
    assert!(Cli::try_parse_from(["meka", "-c", "-r", "550e8400"]).is_err());
}

#[test]
fn cli_flags() {
    let cli = Cli::parse_from(["meka", "--profile", "work", "--no-stream", "-c", "-vv"]);
    assert_eq!(cli.profile.as_deref(), Some("work"));
    assert!(cli.no_stream);
    assert!(cli.continue_last);
    assert_eq!(cli.verbosity, 2);
}

/// `-p` is the prompt, and the profile has no short form: were the two one letter apart, a
/// `-p work` meant to pick a profile would become a turn that said "work".
#[test]
fn cli_prompt_short_form_and_profile_long_form() {
    let cli = Cli::parse_from(["meka", "-p", "fix the bug", "--profile", "work"]);
    assert_eq!(cli.profile.as_deref(), Some("work"));
    assert_eq!(cli.prompt.as_deref(), Some("fix the bug"));
}

#[test]
fn cli_permission_flag() {
    let cli = Cli::parse_from(["meka", "--permission", "workspace"]);
    assert_eq!(cli.permission, Some(Permission::Workspace));
    let cli = Cli::parse_from(["meka", "--permission", "unrestricted"]);
    assert_eq!(cli.permission, Some(Permission::Unrestricted));
    // One spelling per level: the prompt's indicator character is display, not a name the
    // flag takes.
    assert!(Cli::try_parse_from(["meka", "--permission", "u"]).is_err());
}

/// One spelling per value on every flag that takes an enum: an `md` alias and a case variant
/// are refused, and the refusal lists what would have been accepted.
#[test]
fn every_enum_flag_takes_one_spelling_and_refuses_the_rest() {
    let cli = Cli::parse_from(["meka", "session", "export", "x", "--format", "json"]);
    assert!(matches!(
        cli.command,
        Some(Command::Session {
            action: SessionAction::Export {
                format: SessionExportFormat::Json,
                ..
            }
        })
    ));
    let refused: [&[&str]; 7] = [
        &["meka", "session", "export", "x", "--format", "md"],
        &["meka", "session", "export", "x", "--format", "JSON"],
        &["meka", "--oneshot", "-p", "x", "--format", "Json"],
        &["meka", "--sandbox-backend", "Landlock", "-p", "x"],
        &["meka", "--permission", "Read", "-p", "x"],
        &["meka", "mcp", "add", "s", "http://x", "--transport", "HTTP"],
        &["meka", "task", "list", "--status", "Running"],
    ];
    for arguments in refused {
        let error = Cli::try_parse_from(arguments)
            .expect_err("a second spelling must not parse")
            .to_string();
        assert!(error.contains("Supported:"), "{arguments:?}: {error}");
    }
    let cli = Cli::parse_from(["meka", "mcp", "add", "s", "x", "--transport", "stdio"]);
    assert!(matches!(
        cli.command,
        Some(Command::Mcp {
            action: McpAction::Add {
                transport: Some(meka_base::config::McpTransport::Stdio),
                ..
            }
        })
    ));
}

/// A level Meka does not have must fail *loudly* at the CLI rather than resolve to anything.
///
/// This is the surface where an invocation is most likely to be automated, and a hard exit is
/// the good outcome there: a nonzero status stops a script, where quietly picking a level would
/// let it run on with authority nobody chose.
#[test]
fn the_permission_flag_refuses_a_level_meka_does_not_have() {
    let error = Cli::try_parse_from(["meka", "--permission", "elevated"])
        .expect_err("an unknown level must not parse");
    let rendered = error.to_string();
    for level in ["none", "read", "workspace", "unrestricted"] {
        assert!(
            rendered.contains(level),
            "clap must list {level}: {rendered}"
        );
    }
}

#[test]
fn cli_continue_long_form() {
    let cli = Cli::parse_from(["meka", "--continue"]);
    assert!(cli.continue_last);
}

#[test]
fn cli_resume_long_form() {
    let cli = Cli::parse_from(["meka", "--resume", "550e8400-e29b-41d4-a716-446655440000"]);
    assert_eq!(
        cli.resume.as_ref().and_then(|given| given.as_deref()),
        Some("550e8400-e29b-41d4-a716-446655440000")
    );
}

#[test]
fn cli_account_add_subcommand() {
    let cli = Cli::parse_from([
        "meka",
        "account",
        "add",
        "work",
        "--backend",
        "claude-subscription",
    ]);
    match cli.command {
        Some(Command::Account {
            action: AccountAction::Add { name, backend, .. },
        }) => {
            assert_eq!(name, "work");
            assert_eq!(backend.as_deref(), Some("claude-subscription"));
        }
        other => panic!("expected account add, got {other:?}"),
    }
}

#[test]
fn cli_profile_add_subcommand() {
    let cli = Cli::parse_from([
        "meka",
        "profile",
        "add",
        "daily",
        "--account",
        "work",
        "--model",
        "claude-opus-5-5",
    ]);
    match cli.command {
        Some(Command::Profile {
            action:
                ProfileAction::Add {
                    name,
                    account,
                    model,
                    ..
                },
        }) => {
            assert_eq!(name, "daily");
            assert_eq!(account.as_deref(), Some("work"));
            assert_eq!(model.as_deref(), Some("claude-opus-5-5"));
        }
        other => panic!("expected profile add, got {other:?}"),
    }
}

#[test]
fn cli_session_list_subcommand() {
    let cli = Cli::parse_from(["meka", "session", "list"]);
    match cli.command {
        Some(Command::Session {
            action:
                SessionAction::List {
                    limit,
                    include_children,
                    project,
                    format,
                },
        }) => {
            assert_eq!(limit, 20);
            assert!(project.is_none());
            assert!(!include_children);
            assert_eq!(format, OutputFormat::Plain);
        }
        other => panic!("expected session list, got {other:?}"),
    }
}

/// Every listing and `show` command takes `--format` with the one vocabulary `OutputFormat`
/// has, defaulting to plain, and refuses a spelling it does not have.
#[test]
fn every_listing_and_show_command_takes_the_same_format_flag() {
    let commands: [&[&str]; 23] = [
        &["session", "list"],
        &["session", "show", "0e5f"],
        &["account", "list"],
        &["account", "usage"],
        &["account", "whoami"],
        &["account", "stats"],
        &["profile", "list"],
        &["mcp", "list"],
        &["mcp", "get", "s"],
        &["mcp", "tools", "s"],
        &["schedule", "list"],
        &["schedule", "show", "7f3a"],
        &["task", "list"],
        &["task", "show", "7f3a"],
        &["inbox", "list", "0e5f"],
        &["memory", "list"],
        &["memory", "get", "m"],
        &["memory", "show", "m"],
        &["tool", "list"],
        &["recall", "list"],
        &["skill", "list"],
        &["skill", "get", "s"],
        &["skill", "show", "s"],
    ];
    for command in commands {
        let mut arguments = vec!["meka"];
        arguments.extend_from_slice(command);
        let plain = Cli::try_parse_from(&arguments)
            .unwrap_or_else(|error| panic!("{command:?} must parse without the flag: {error}"));
        arguments.extend_from_slice(&["--format", "json"]);
        let json = Cli::try_parse_from(&arguments)
            .unwrap_or_else(|error| panic!("{command:?} must take --format json: {error}"));
        // The flag is inside each variant, so its value is read back through `Debug`: one
        // assertion shape for every variant.
        assert!(
            format!("{:?}", plain.command).contains("format: Plain"),
            "{command:?} must default to plain: {:?}",
            plain.command
        );
        assert!(
            format!("{:?}", json.command).contains("format: Json"),
            "{command:?} must record json: {:?}",
            json.command
        );
        arguments.pop();
        arguments.push("JSON");
        let refused = Cli::try_parse_from(&arguments)
            .expect_err("a second spelling must not parse")
            .to_string();
        assert!(refused.contains("Supported:"), "{command:?}: {refused}");
    }
}

/// `meka task`'s, `meka inbox`'s and `meka session compact`'s `-h` pages fit 120 columns as
/// written, unwrapped, with the status list and the format list each on its flag's line.
#[test]
fn every_task_inbox_and_compact_help_page_fits_120_columns() {
    use clap::CommandFactory;
    for page in [
        &["meka", "task", "-h"][..],
        &["meka", "task", "list", "-h"],
        &["meka", "task", "show", "-h"],
        &["meka", "inbox", "-h"],
        &["meka", "inbox", "list", "-h"],
        &["meka", "inbox", "add", "-h"],
        &["meka", "inbox", "withdraw", "-h"],
        &["meka", "session", "compact", "-h"],
    ] {
        let help = Cli::command()
            .term_width(0)
            .try_get_matches_from(page)
            .expect_err("`-h` answers with the page")
            .render()
            .to_string();
        for line in help.lines() {
            assert!(
                meka_base::text::display_width(line) <= meka_base::text::TABLE_WIDTH,
                "{page:?}: {line:?}"
            );
        }
        assert!(help.lines().count() > 3, "{page:?} rendered a page: {help}");
    }
}

/// `session compact` takes what the summary should keep in mind as its second positional, since
/// `--instructions` is the run's standing instructions.
#[test]
fn session_compact_takes_its_instructions_as_a_positional() {
    for (arguments, instructions) in [
        (&["meka", "session", "compact", "0e5f"][..], None),
        (
            &["meka", "session", "compact", "0e5f", "keep the tests"],
            Some("keep the tests"),
        ),
    ] {
        let cli = Cli::try_parse_from(arguments).expect("parses");
        let Some(Command::Session {
            action:
                SessionAction::Compact {
                    session_id,
                    instructions: given,
                },
        }) = cli.command
        else {
            panic!("{arguments:?}: {:?}", cli.command);
        };
        assert_eq!(
            (session_id.as_str(), given.as_deref()),
            ("0e5f", instructions)
        );
    }
}

#[test]
fn cli_session_remove_all_subcommand() {
    let cli = Cli::parse_from(["meka", "session", "remove", "--all"]);
    match cli.command {
        Some(Command::Session {
            action: SessionAction::Remove {
                session_ids, all, ..
            },
        }) => {
            assert!(session_ids.is_empty());
            assert!(all);
        }
        other => panic!("expected session remove, got {other:?}"),
    }
}

/// Naming sessions and then asking for every session are two different requests.
///
/// Taking both and quietly honoring the wider one would let `meka session remove "$ID" --all`
/// with `$ID` unset delete the store and report the empty id as a failure: a complete success
/// reported as an error, over work nobody asked for. Same reasoning as the `--older-than-days`
/// conflicts beside it.
#[test]
fn cli_session_remove_all_conflicts_with_explicit_ids() {
    let id = "550e8400-e29b-41d4-a716-446655440000";
    assert!(
        Cli::try_parse_from(["meka", "session", "remove", id, "--all"]).is_err(),
        "naming an id and asking for --all must be refused"
    );
}

/// The manual counterpart to `[session].retention`, so it has to actually parse.
#[test]
fn cli_session_remove_older_than_days() {
    let cli = Cli::parse_from(["meka", "session", "remove", "--older-than-days", "90"]);
    match cli.command {
        Some(Command::Session {
            action:
                SessionAction::Remove {
                    session_ids,
                    all,
                    older_than_days,
                },
        }) => {
            assert!(session_ids.is_empty());
            assert!(!all);
            assert_eq!(older_than_days, Some(90));
        }
        other => panic!("expected session remove, got {other:?}"),
    }
}

/// Both other selectors must be refused alongside it. `--all` because the two windows
/// disagree, and explicit ids because a listed session younger than the window would be
/// silently spared while the user watched a different count come back.
#[test]
fn cli_session_remove_older_than_days_conflicts() {
    let id = "550e8400-e29b-41d4-a716-446655440000";
    for arguments in [
        vec![
            "meka",
            "session",
            "remove",
            "--older-than-days",
            "90",
            "--all",
        ],
        vec!["meka", "session", "remove", "--older-than-days", "90", id],
    ] {
        assert!(
            Cli::try_parse_from(&arguments).is_err(),
            "{arguments:?} must be refused"
        );
    }
}

#[test]
fn cli_session_export_stdout_subcommand() {
    let id = "550e8400-e29b-41d4-a716-446655440000";
    let cli = Cli::parse_from(["meka", "session", "export", id, "-o", "-"]);
    match cli.command {
        Some(Command::Session {
            action: SessionAction::Export { output, .. },
        }) => assert_eq!(output.as_deref(), Some("-")),
        other => panic!("expected session export, got {other:?}"),
    }
}

#[test]
fn cli_session_fork_subcommand() {
    let id = "550e8400-e29b-41d4-a716-446655440000";
    let cli = Cli::parse_from(["meka", "session", "fork", id]);
    match cli.command {
        Some(Command::Session {
            action: SessionAction::Fork { session_id },
        }) => assert_eq!(session_id, id),
        other => panic!("expected session fork, got {other:?}"),
    }
}

#[test]
fn cli_recall_list_subcommand() {
    let cli = Cli::parse_from(["meka", "recall", "list", "-n", "10"]);
    match cli.command {
        Some(Command::Recall {
            action: RecallAction::List { limit, .. },
        }) => assert_eq!(limit, 10),
        other => panic!("expected recall list, got {other:?}"),
    }
}

#[test]
fn cli_recall_clear_subcommand() {
    let cli = Cli::parse_from(["meka", "recall", "clear"]);
    assert!(matches!(
        cli.command,
        Some(Command::Recall {
            action: RecallAction::Clear
        })
    ));
}

/// A zero timeout fails every request before it is sent. The integer keys read `0` as "the
/// default", which is a guess a file that says zero never asked for; each of the three is
/// refused by name instead.
#[test]
fn a_zero_web_timeout_is_refused_at_startup() {
    for key in ["request_timeout", "connect_timeout", "read_timeout"] {
        let resolved = resolve_with_config(&format!(
            r#"
default_profile = "p"

[accounts.p]
backend = "openai-chat-completions"

[profiles.p]
account = "p"
model = "m"

[web]
{key} = "0s"
"#
        ));
        let error = resolved
            .validate()
            .expect_err("a zero timeout must not be accepted");
        assert!(
            error.to_string().contains(&format!("[web].{key}")),
            "{error}"
        );
    }
    let resolved = resolve_with_config(
        r#"
default_profile = "p"

[accounts.p]
backend = "openai-chat-completions"

[profiles.p]
account = "p"
model = "m"

[web]
request_timeout = "45s"
"#,
    );
    resolved.validate().expect("a positive timeout is fine");
    assert_eq!(
        resolved.web_client.request_timeout,
        std::time::Duration::from_secs(45)
    );
}

/// The two limits reach the connector from the file, with their documented defaults, and a
/// zero is refused: `buffer_unordered(0)` would wait forever for the first server.
#[test]
fn mcp_concurrency_comes_from_the_file_and_zero_is_refused() {
    let provider = r#"
default_profile = "p"

[accounts.p]
backend = "openai-chat-completions"

[profiles.p]
account = "p"
model = "m"
"#;
    let resolved = resolve_with_config(provider);
    assert_eq!(resolved.mcp_stdio_concurrency, 3);
    assert_eq!(resolved.mcp_http_concurrency, 20);
    let resolved = resolve_with_config(&format!(
        "{provider}\n[mcp]\nstdio_concurrency = 1\nhttp_concurrency = 5\n"
    ));
    resolved.validate().expect("positive limits are fine");
    let runtime = meka_mcp::McpRuntimeConfig::from_config(&resolved);
    assert_eq!(runtime.stdio_concurrency, 1);
    assert_eq!(runtime.http_concurrency, 5);
    for key in ["stdio_concurrency", "http_concurrency"] {
        let resolved = resolve_with_config(&format!("{provider}\n[mcp]\n{key} = 0\n"));
        let error = resolved.validate().expect_err("zero must be refused");
        assert!(
            error.to_string().contains(&format!("[mcp].{key}")),
            "{error}"
        );
    }
}

/// The inline budget comes from the file with a default, and zero is refused at startup: it
/// would refuse every inline write while the model is still offered the load.
#[test]
fn the_inline_budget_comes_from_the_file_and_zero_is_refused() {
    let provider = r#"
default_profile = "p"

[accounts.p]
backend = "openai-chat-completions"

[profiles.p]
account = "p"
model = "m"
"#;
    let resolved = resolve_with_config(provider);
    assert_eq!(
        resolved.memory_inline_max_bytes,
        MEMORY_INLINE_MAX_BYTES_DEFAULT
    );
    let resolved = resolve_with_config(&format!("{provider}\n[memory]\ninline_max_bytes = 4096\n"));
    assert_eq!(resolved.memory_inline_max_bytes, 4096);
    resolved.validate().expect("a positive budget is fine");

    let resolved = resolve_with_config(&format!("{provider}\n[memory]\ninline_max_bytes = 0\n"));
    let error = resolved.validate().expect_err("zero must be refused");
    assert!(
        error.to_string().contains("[memory].inline_max_bytes"),
        "{error}"
    );
}

/// A zero connect timeout fails every server before it connects; unlike `grace`, where zero
/// means "do not wait", there is no reading of it anyone wants.
#[test]
fn a_zero_mcp_connect_timeout_is_refused_and_a_zero_grace_is_not() {
    let provider = r#"
default_profile = "p"

[accounts.p]
backend = "openai-chat-completions"

[profiles.p]
account = "p"
model = "m"
"#;
    let resolved = resolve_with_config(&format!("{provider}\n[mcp]\nconnect_timeout = \"0s\"\n"));
    let error = resolved.validate().expect_err("zero must be refused");
    assert!(
        error.to_string().contains("[mcp].connect_timeout"),
        "{error}"
    );
    let resolved = resolve_with_config(&format!("{provider}\n[mcp]\ngrace = \"0s\"\n"));
    resolved.validate().expect("a zero grace skips the wait");
    assert!(resolved.mcp_grace.is_zero());
}

/// Builds a `ResolvedConfig` from a real config file, so the resolution steps in
/// `ResolvedConfig::resolve` are exercised rather than re-implemented in the test.
fn resolve_with_config(body: &str) -> ResolvedConfig {
    use clap::Parser;
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("config.toml"), body).expect("write config");
    ResolvedConfig::resolve(
        crate::cli::Cli::parse_from(["meka"]).overrides(),
        &Environment::default(),
        &Directories::new(Some(dir.path().to_path_buf()), None),
    )
}

/// A default the catalog refuses stops a run that needs it now, and is deferred for a resume,
/// whose row holds the answer, and for a host that names a profile per session when none was
/// asked for on the command line.
#[test]
fn a_refused_default_is_deferred_only_where_the_profile_comes_later() {
    let mut config = resolve_with_config(
        "default_profile = \"missing\"\n[accounts.a]\nbackend = \
             \"openai-chat-completions\"\nbase_url = \"http://127.0.0.1:9/\"\n[profiles.p]\naccount \
             = \"a\"\nmodel = \"m\"\n",
    );
    assert!(
        config.catalog.default_profile.is_err(),
        "a default naming no profile is held as the refusal"
    );
    assert!(config.validate_default_profile().is_err());
    config.request.profile_named_per_session = true;
    config.request.requested_profile = None;
    assert!(config.validate_default_profile().is_ok());
    config.request.requested_profile = Some("p".to_string());
    assert!(config.validate_default_profile().is_err());
    config.request.profile_named_per_session = false;
    config.request.requested_profile = None;
    config.request.session_resume = Some(SessionResume::Last);
    assert!(config.validate_default_profile().is_ok());
}

/// The registry gating is tested in `meka_tools`, but nothing there joins the two: a key that
/// never reaches `ResolvedConfig` leaves the tools correctly gated on a flag that is always
/// false, and every test on either side still passes.
#[test]
fn skills_agent_managed_resolves_from_the_config_file() {
    let resolved = resolve_with_config("");
    assert!(resolved.skills_enabled, "skills default on");
    assert!(
        !resolved.skills_agent_managed,
        "authoring must be off unless asked for"
    );

    let resolved = resolve_with_config(
        r#"
[skills]
agent_managed = true
"#,
    );
    assert!(resolved.skills_agent_managed);
    assert!(
        resolved.skills_enabled,
        "agent_managed alone must not disturb the enabled default"
    );
}

/// Empty unless written: a relative entry reads whatever sits in a session's directory into
/// the system prompt, so nothing may put one there but the operator.
#[test]
fn instruction_files_are_empty_unless_the_config_file_names_them() {
    assert!(resolve_with_config("").instruction_files.is_empty());
    let resolved =
        resolve_with_config("[instructions]\nfiles = [\"AGENTS.md\", \"/srv/notes/site.md\"]\n");
    assert_eq!(resolved.instruction_files, vec![
        PathBuf::from("AGENTS.md"),
        PathBuf::from("/srv/notes/site.md")
    ]);
}

/// `default_required` is carried for the manager to settle onto every entry it makes, where
/// the per-server flag is read; the servers keep what they state, so the entry as the file
/// states it is what a reload compares. The settling itself is pinned beside the manager.
#[test]
fn default_required_is_carried_and_each_server_keeps_its_own_word() {
    let resolved = resolve_with_config(
        r#"
[mcp]
default_required = true

[[mcp.servers]]
name = "gates"
transport = "http"
url = "http://localhost/mcp"

[[mcp.servers]]
name = "optout"
transport = "http"
url = "http://localhost/mcp"
required = false
"#,
    );
    let by_name = |n: &str| {
        resolved
            .mcp_servers
            .iter()
            .find(|s| s.name == n)
            .unwrap_or_else(|| panic!("{n} present"))
            .required
    };
    assert_eq!(by_name("gates"), None, "left for the manager to settle");
    assert_eq!(
        by_name("optout"),
        Some(false),
        "an explicit opt-out is the file's word"
    );
    assert!(resolved.mcp_overlay.required);
}

/// `[mcp].deferral` is carried for the manager to settle onto every entry it makes and for
/// the meta-tools; the servers keep what they state, so the entry as the file states it is
/// what a reload compares. Unset, everything defers.
#[test]
fn deferral_is_carried_and_each_server_keeps_its_own_word() {
    let resolved = resolve_with_config(
        r#"
[mcp]
deferral = "eager"

[[mcp.servers]]
name = "follows"
transport = "http"
url = "http://localhost/mcp"

[[mcp.servers]]
name = "locked"
transport = "http"
url = "http://localhost/mcp"
deferral = "hidden"
"#,
    );
    let by_name = |n: &str| {
        resolved
            .mcp_servers
            .iter()
            .find(|s| s.name == n)
            .unwrap_or_else(|| panic!("{n} present"))
            .deferral
    };
    assert_eq!(by_name("follows"), None, "left for the manager to settle");
    assert_eq!(by_name("locked"), Some(Deferral::Hidden));
    assert_eq!(resolved.mcp_overlay.deferral, Deferral::Eager);

    let unset = resolve_with_config(
        r#"
[[mcp.servers]]
name = "plain"
transport = "http"
url = "http://localhost/mcp"
"#,
    );
    assert_eq!(unset.mcp_servers[0].deferral, None);
    assert_eq!(unset.mcp_overlay.deferral, Deferral::Deferred);
    assert!(
        toml::from_str::<McpServerConfig>(
            "name = \"s\"\ntransport = \"http\"\nderferral = \"eager\""
        )
        .is_err(),
        "an unknown key is refused"
    );
    let refused = toml::from_str::<McpServerConfig>(
        "name = \"s\"\ntransport = \"http\"\ndeferral = \"lazy\"",
    )
    .expect_err("a spelling outside the three is refused");
    assert!(
        refused
            .to_string()
            .contains("Supported: deferred, eager, hidden"),
        "{refused}"
    );
}

/// The default is off: an unavailable server degrades the session instead of stopping it.
#[test]
fn servers_are_optional_without_default_required() {
    let resolved = resolve_with_config(
        r#"
[[mcp.servers]]
name = "ida"
transport = "stdio"
command = "ida-mcp"
"#,
    );
    assert_eq!(resolved.mcp_servers[0].required, None);
    assert!(!resolved.mcp_overlay.required);
    assert!(resolved.retention.is_none(), "no cleanup by default");
    assert!(
        resolved.turn_retention.is_none(),
        "no turn cleanup by default"
    );
}

/// The status row's facts come from the list, in its order; a word that is not a fact is
/// refused by name.
#[test]
fn the_turn_end_summary_is_a_list_of_facts_in_order() {
    let parsed = toml::from_str::<ConfigFile>(
        "[display]\nturn_end_summary = [\"usage\", \"time\", \"duration\"]\n",
    )
    .expect("a list of facts parses");
    assert_eq!(
        parsed.display.and_then(|display| display.turn_end_summary),
        Some(vec![
            TurnEndFact::Usage,
            TurnEndFact::Time,
            TurnEndFact::Duration
        ])
    );
    let empty = toml::from_str::<ConfigFile>("[display]\nturn_end_summary = []\n")
        .expect("an empty list parses");
    assert_eq!(
        empty.display.and_then(|display| display.turn_end_summary),
        Some(Vec::new())
    );
    let unknown = toml::from_str::<ConfigFile>("[display]\nturn_end_summary = [\"cost\"]\n")
        .expect_err("a word that is not a fact must not parse");
    assert!(
        unknown
            .to_string()
            .contains("'cost' is not a turn end summary fact"),
        "{unknown}"
    );
    assert_eq!(
        resolve_with_config("[display]\n").turn_end_summary,
        TurnEndFact::DEFAULT_SUMMARY.to_vec()
    );
    assert_eq!(
        TurnEndFact::DEFAULT_SUMMARY.to_vec(),
        TurnEndFact::ALL
            .iter()
            .copied()
            .filter(|fact| *fact != TurnEndFact::Usage)
            .collect::<Vec<_>>(),
        "the default is every fact but the usage, which stays opt-in"
    );
}

/// The percent is the user's and reaches the agent beside the switch; the two keys are checked
/// together so a value that parses cannot arrive as the default, and the switch cannot move
/// the line.
#[test]
fn context_ceiling_percent_is_configurable_and_bounded() {
    let usable = r#"
default_profile = "p"

[accounts.p]
backend = "openai-chat-completions"

[profiles.p]
account = "p"
model = "m"
"#;
    let resolved = resolve_with_config(usable);
    assert_eq!(
        DEFAULT_CONTEXT_CEILING_PERCENT, 85,
        "the documented default"
    );
    assert_eq!(
        resolved.context_ceiling_percent,
        DEFAULT_CONTEXT_CEILING_PERCENT
    );
    let options = meka_tools::session::AgentOptions::from_config(&resolved, false, None, None);
    assert_eq!(
        options.context_ceiling_percent,
        DEFAULT_CONTEXT_CEILING_PERCENT
    );
    assert!(options.auto_compact);

    let resolved = resolve_with_config(&format!(
        "{usable}[session]\ncontext_ceiling_percent = 50\n"
    ));
    assert_eq!(resolved.context_ceiling_percent, 50);
    resolved.validate().expect("50 is in range");
    assert_eq!(
        meka_tools::session::AgentOptions::from_config(&resolved, false, None, None)
            .context_ceiling_percent,
        50
    );

    let resolved = resolve_with_config(&format!(
        "{usable}[session]\nauto_compact = false\ncontext_ceiling_percent = 50\n"
    ));
    let options = meka_tools::session::AgentOptions::from_config(&resolved, false, None, None);
    assert!(!options.auto_compact);
    assert_eq!(
        options.context_ceiling_percent, 50,
        "the switch off leaves the line where the percent put it"
    );

    for out_of_range in [0, 101] {
        let resolved = resolve_with_config(&format!(
            "{usable}[session]\ncontext_ceiling_percent = {out_of_range}\n"
        ));
        let error = resolved
            .validate()
            .expect_err("out of range is refused")
            .to_string();
        assert!(
            error.contains("`[session].context_ceiling_percent = ") && error.contains("1 and 100"),
            "{error}"
        );
    }
}

/// An account states whether its endpoint takes the interleaved-thinking beta; unset is the
/// direct API's answer, and the resolved profile carries it to the backend.
#[test]
fn an_account_s_interleaved_thinking_reaches_the_resolved_profile() {
    let usable = "default_profile = \"p\"\n\n[profiles.p]\naccount = \"p\"\nmodel = \"m\"\n\n";
    for (written, resolved_to) in [
        ("", true),
        ("interleaved_thinking = false\n", false),
        ("interleaved_thinking = true\n", true),
    ] {
        let resolved = resolve_with_config(&format!(
            "{usable}[accounts.p]\nbackend = \"anthropic-messages\"\n{written}"
        ));
        let settings = resolve_profile(
            &resolved.profiles["p"],
            &resolved.accounts["p"],
            None,
            None,
            String::new(),
        )
        .expect("resolves");
        assert_eq!(settings.interleaved_thinking, resolved_to, "{written:?}");
    }
}

/// A profile states whether its requests carry the moving cache breakpoint; unset is the
/// direct API's answer, and the resolved profile carries it to the backend.
#[test]
fn a_profile_s_cache_control_reaches_the_resolved_profile() {
    let account = "[accounts.p]\nbackend = \"anthropic-messages\"\n\n";
    for (written, resolved_to) in [
        ("", true),
        ("cache_control = false\n", false),
        ("cache_control = true\n", true),
    ] {
        let resolved = resolve_with_config(&format!(
            "default_profile = \"p\"\n\n{account}[profiles.p]\naccount = \"p\"\nmodel = \
                 \"m\"\n{written}"
        ));
        let settings = resolve_profile(
            &resolved.profiles["p"],
            &resolved.accounts["p"],
            None,
            None,
            String::new(),
        )
        .expect("resolves");
        assert_eq!(settings.cache_control, resolved_to, "{written:?}");
    }
}

/// `[background] max_tasks = 0` with the switch on would offer `background` to the model and
/// refuse every call it made, so it is refused at startup like every other zero that means
/// nothing; with the switch off the ceiling is inert and the file is left alone.
#[test]
fn a_zero_background_ceiling_is_refused_while_the_switch_is_on() {
    let usable = "default_profile = \"p\"\n\n[accounts.p]\nbackend = \
                      \"openai-chat-completions\"\n\n[profiles.p]\naccount = \"p\"\nmodel = \
                      \"m\"\n\n";
    let resolved = resolve_with_config(&format!(
        "{usable}[background]\nenabled = true\nmax_tasks = 0\n"
    ));
    let error = resolved
        .validate()
        .expect_err("zero is refused")
        .to_string();
    assert!(error.contains("`[background].max_tasks = 0`"), "{error}");
    let resolved = resolve_with_config(&format!(
        "{usable}[background]\nenabled = false\nmax_tasks = 0\n"
    ));
    resolved.validate().expect("inert while the switch is off");
}

#[test]
fn a_zero_retention_is_refused() {
    // Needs a usable provider: `validate` reports a missing one first, and rightly so - it
    // blocks the run outright, where retention only bites at the next startup sweep.
    let resolved = resolve_with_config(
        r#"
default_profile = "p"

[accounts.p]
backend = "openai-chat-completions"

[profiles.p]
account = "p"
model = "m"

[session]
retention = "0s"
"#,
    );
    assert_eq!(
        resolved.retention,
        Some(std::time::Duration::ZERO),
        "fixture must actually set it"
    );
    let error = resolved
        .validate()
        .expect_err("retention = \"0s\" must not be accepted");
    assert!(error.to_string().contains("[session].retention"), "{error}");
}

#[test]
fn a_zero_turn_retention_is_refused() {
    let resolved = resolve_with_config(
        r#"
default_profile = "p"

[accounts.p]
backend = "openai-chat-completions"

[profiles.p]
account = "p"
model = "m"

[session]
turn_retention = "0s"
"#,
    );
    assert_eq!(
        resolved.turn_retention,
        Some(std::time::Duration::ZERO),
        "fixture must actually set it"
    );
    let error = resolved
        .validate()
        .expect_err("turn_retention = \"0s\" must not be accepted");
    assert!(
        error.to_string().contains("[session].turn_retention"),
        "{error}"
    );
}

#[test]
fn turn_retention_needs_auto_compaction() {
    let resolved = resolve_with_config(
        r#"
default_profile = "p"

[accounts.p]
backend = "openai-chat-completions"

[profiles.p]
account = "p"
model = "m"

[session]
turn_retention = "90d"
auto_compact = false
"#,
    );
    let error = resolved
        .validate()
        .expect_err("a window nothing can keep must not be accepted");
    assert!(error.to_string().contains("auto_compact = true"), "{error}");

    let resolved = resolve_with_config(
        r#"
default_profile = "p"

[accounts.p]
backend = "openai-chat-completions"

[profiles.p]
account = "p"
model = "m"

[session]
turn_retention = "90d"
"#,
    );
    resolved
        .validate()
        .expect("the default auto_compact keeps the window");
}

/// `tokio::time::interval` panics on a zero period, so without this check a config value takes
/// the whole process down at scheduler startup rather than merely behaving oddly.
#[test]
fn schedule_poll_interval_zero_is_rejected() {
    let resolved = resolve_with_config(
        r#"
default_profile = "p"

[accounts.p]
backend = "openai-chat-completions"

[profiles.p]
account = "p"
model = "m"

[schedule]
poll_interval = "0s"
"#,
    );
    assert!(
        resolved.schedule.poll_interval.is_zero(),
        "fixture must actually set it"
    );
    let error = resolved
        .validate()
        .expect_err("a zero poll interval must not be accepted");
    assert!(error.to_string().contains("poll_interval"), "{error}");
}

/// The wheel moves one row per event unless the file says otherwise, and a zero, which would
/// keep it from scrolling, is refused naming the key.
#[test]
fn wheel_rows_defaults_to_one_and_refuses_zero() {
    let profile = r#"
default_profile = "p"

[accounts.p]
backend = "openai-chat-completions"

[profiles.p]
account = "p"
model = "m"
"#;
    assert_eq!(resolve_with_config(profile).wheel_rows, 1);
    assert_eq!(
        resolve_with_config(&format!("{profile}\n[display]\nwheel_rows = 3\n")).wheel_rows,
        3
    );
    let error = resolve_with_config(&format!("{profile}\n[display]\nwheel_rows = 0\n"))
        .validate()
        .expect_err("a zero must not be accepted");
    assert!(error.to_string().contains("wheel_rows"), "{error}");
}

/// A list of facts for a row that names one twice is refused naming the key and the fact,
/// since the row would say it twice; each list on its own.
#[test]
fn a_display_list_naming_a_fact_twice_is_refused() {
    let profile = r#"
default_profile = "p"

[accounts.p]
backend = "openai-chat-completions"

[profiles.p]
account = "p"
model = "m"
"#;
    for (key, list, fact) in [
        (
            "status_row",
            r#"["profile", "context", "profile"]"#,
            "profile",
        ),
        ("turn_end_summary", r#"["time", "usage", "time"]"#, "time"),
    ] {
        let error = resolve_with_config(&format!("{profile}\n[display]\n{key} = {list}\n"))
            .validate()
            .expect_err("a fact named twice must not be accepted");
        assert!(
            error.to_string().contains(key) && error.to_string().contains(&format!("'{fact}'")),
            "{error}"
        );
    }
    resolve_with_config(&format!(
        "{profile}\n[display]\nstatus_row = [\"profile\", \"context\"]\n"
    ))
    .validate()
    .expect("each fact once");
}

#[test]
fn schedule_gate_timeout_and_max_schedules_zero_are_rejected() {
    for (key, value, needle) in [
        ("gate_timeout", "\"0s\"", "gate_timeout"),
        ("max_schedules", "0", "max_schedules"),
    ] {
        let resolved = resolve_with_config(&format!(
            r#"
default_profile = "p"

[accounts.p]
backend = "openai-chat-completions"

[profiles.p]
account = "p"
model = "m"

[schedule]
{key} = {value}
"#
        ));
        let error = resolved
            .validate()
            .expect_err("a zero value must not be accepted");
        assert!(error.to_string().contains(needle), "{key}: {error}");
    }
}

/// The claim lease must outlast the gate budget.
///
/// Zero is the obvious mistake and is not the only one: any lease shorter than the gate budget
/// can expire while the host that took it is still running its own probe, which hands the same
/// occurrence to a second host. The session lock stops that becoming a second turn, but only
/// after the occurrence has been round-tripped and the probe re-run.
#[test]
fn schedule_claim_lease_must_outlast_the_gate_budget() {
    for (lease, accepted) in [("\"0s\"", false), ("\"10s\"", false), ("\"90s\"", true)] {
        let resolved = resolve_with_config(&format!(
            r#"
default_profile = "p"

[accounts.p]
backend = "openai-chat-completions"

[profiles.p]
account = "p"
model = "m"

[schedule]
gate_timeout = "30s"
claim_lease = {lease}
"#
        ));
        match accepted {
            true => assert!(
                resolved.validate().is_ok(),
                "{lease}: a lease with room for the probe and a turn is fine"
            ),
            false => {
                let error = resolved
                    .validate()
                    .expect_err("a lease that cannot outlast its own gate must not be accepted");
                assert!(
                    error.to_string().contains("claim_lease"),
                    "{lease}: {error}"
                );
            }
        }
    }
}

/// A `fallbacks` list names other configured profiles, each once; the startup check and the
/// write doors share the predicate, so the three refusals are pinned here once.
#[test]
fn fallbacks_must_name_another_configured_profile_once() {
    let profiles = ["main".to_string(), "backup".to_string()];
    let check = |list: &[&str]| {
        validate_fallback_names(
            "main",
            &list.iter().map(|name| name.to_string()).collect::<Vec<_>>(),
            profiles.iter(),
        )
    };
    check(&["backup"]).expect("a good list");
    check(&[]).expect("an empty list");
    assert!(check(&["main"]).expect_err("itself").contains("itself"));
    assert!(
        check(&["nowhere"])
            .expect_err("unknown")
            .contains("nowhere")
    );
    assert!(
        check(&["backup", "backup"])
            .expect_err("twice")
            .contains("twice")
    );

    let resolved = resolve_with_config(
        "[accounts.a]\nbackend = \"anthropic-messages\"\n\n[profiles.main]\naccount = \"a\"\n\
             model = \"m\"\nfallbacks = [\"nowhere\"]\n",
    );
    let error = resolved
        .validate()
        .expect_err("a list naming nothing must not start the agent");
    assert!(error.to_string().contains("nowhere"), "{error}");
}

/// A fallback carries what a session of its profile may hold: the same `vision`, a window and
/// a request cap no smaller, each resolved as a session resolves it, through
/// `[session].context_window`, the documented window default and the backend's own cap. It also
/// calls a loaded tool the way its profile does: `indirect` on one and not the other is refused
/// either way, while `native` and `append`, which differ only in where a schema travels, mix.
#[test]
fn a_fallback_must_carry_what_its_profile_holds() {
    let chains = |main: &str, backup: &str, session: &str| {
        resolve_with_config(&format!(
            "default_profile = \"main\"\n\n[accounts.a]\nbackend = \"anthropic-messages\"\n\n\
                 [accounts.o]\nbackend = \"openai-responses\"\n\n[profiles.main]\n\
                 fallbacks = [\"backup\"]\nmodel = \"m\"\n{main}\n\n[profiles.backup]\n\
                 model = \"m\"\n{backup}\n{session}"
        ))
        .validate()
        .map_err(|error| error.to_string())
    };
    let anthropic = "account = \"a\"";
    let openai = "account = \"o\"";
    chains(anthropic, anthropic, "").expect("alike");

    let error = chains(anthropic, "account = \"a\"\nvision = false", "").expect_err("vision off");
    assert!(error.contains("`vision = false`"), "{error}");
    let error = chains("account = \"a\"\nvision = false", anthropic, "").expect_err("vision on");
    assert!(error.contains("`vision = true`"), "{error}");

    let indirect = "account = \"a\"\ndeferred_tools = \"indirect\"";
    let error = chains(indirect, anthropic, "").expect_err("a fallback that is not indirect");
    assert!(
        error.contains("'backup' does not have `deferred_tools = \"indirect\"`")
            && error.contains("'main' does"),
        "{error}"
    );
    let error = chains(anthropic, indirect, "").expect_err("a fallback that alone is indirect");
    assert!(
        error.contains("'backup' has `deferred_tools = \"indirect\"`")
            && error.contains("'main' does not"),
        "{error}"
    );
    chains(indirect, indirect, "").expect("indirect on both");
    // An account the file does not have says nothing of how its profile calls a loaded tool, so the
    // refusal is the account's.
    let error = chains("account = \"ghost\"", indirect, "").expect_err("no such account");
    assert!(
        error.contains("ghost") && !error.contains("deferred_tools"),
        "{error}"
    );
    chains(
        "account = \"a\"\ndeferred_tools = \"native\"",
        "account = \"a\"\ndeferred_tools = \"append\"",
        "",
    )
    .expect("native behind append");
    chains(
        "account = \"a\"\ndeferred_tools = \"append\"",
        anthropic,
        "",
    )
    .expect("append behind the default");

    let error = chains(anthropic, "account = \"a\"\ncontext_window = 200000", "")
        .expect_err("200k behind the 1M default");
    assert!(
        error.contains("200000") && error.contains("1000000"),
        "{error}"
    );
    chains("account = \"a\"\ncontext_window = 200000", anthropic, "")
        .expect("the 1M default behind 200k");
    chains(
        anthropic,
        "account = \"a\"\ncontext_window = 200000",
        "\n[session]\ncontext_window = 200000\n",
    )
    .expect("the session window is what the primary gauges against");

    let error = chains(openai, anthropic, "").expect_err("30 MiB behind no cap");
    assert!(error.contains("caps none"), "{error}");
    chains(anthropic, openai, "").expect("no cap behind 30 MiB");
    let error = chains(
        anthropic,
        "account = \"a\"\nmax_request_bytes = 8388608",
        "",
    )
    .expect_err("8 MiB behind 30 MiB");
    assert!(
        error.contains("8.0 MiB") && error.contains("30.0 MiB"),
        "{error}"
    );

    // A profile whose account is missing has no cap to compare: that account is reported on
    // its own, and the chain rule must not dress it up as an uncapped wire.
    let account = |backend: &str| AccountConfig {
        backend: backend.to_string(),
        ..Default::default()
    };
    let profile = |account: &str, fallbacks: &[&str]| ProfileConfig {
        account: account.to_string(),
        model: Some("m".to_string()),
        fallbacks: fallbacks.iter().map(|name| name.to_string()).collect(),
        ..Default::default()
    };
    let accounts = [("a".to_string(), account("anthropic-messages"))]
        .into_iter()
        .collect();
    let profiles = [
        ("main".to_string(), profile("ghost", &["backup"])),
        ("backup".to_string(), profile("a", &[])),
    ]
    .into_iter()
    .collect();
    validate_fallback_chains(&accounts, &profiles, None)
        .expect("an unknown wire is compared to nothing");
}

/// Carrying the parse failure is only half of it: `validate` is what turns it into an exit.
/// Without this, deleting the `config_error` arm leaves the whole suite green while Meka
/// silently runs the agent on defaults.
#[test]
fn validate_rejects_an_unparseable_config() {
    let resolved = resolve_with_config("[session]\nnot_a_key = 1\n");
    let error = resolved
        .validate()
        .expect_err("an unparseable config must not start the agent");
    assert!(error.to_string().contains("not_a_key"), "{error}");
    // Ahead of the provider check: this fixture has no profiles either, and "no provider
    // configured" would send the user chasing the wrong problem.
    assert!(
        resolved.catalog.default_profile.is_err(),
        "fixture has no profiles"
    );
}

#[test]
fn the_resume_selector_follows_the_continue_and_resume_flags() {
    use clap::Parser as _;

    let parse = |args: &[&str]| {
        let overrides = crate::cli::Cli::parse_from(args).overrides();
        SessionResume::from_flags(overrides.resume, overrides.continue_last)
    };

    assert_eq!(parse(&["meka"]), None);
    assert_eq!(parse(&["meka", "-r"]), Some(SessionResume::Pick));
    assert_eq!(parse(&["meka", "-c"]), Some(SessionResume::Last));
    assert_eq!(
        parse(&["meka", "-r", "550e8400"]),
        Some(SessionResume::Id("550e8400".to_string())),
    );
    // A prompt alongside either flag is a prompt, not a session; that ambiguity is why `-c`
    // takes no value.
    assert_eq!(
        parse(&["meka", "-c", "-p", "fix the bug"]),
        Some(SessionResume::Last)
    );
    assert_eq!(
        parse(&["meka", "-r", "550e8400", "-p", "fix the bug"]),
        Some(SessionResume::Id("550e8400".to_string())),
    );
}

/// A directory the command line names is pinned where it was named, through every directory of
/// it that exists then, one not there yet included: the run holds what a link led to then, not
/// what a link made there later leads to.
#[cfg(unix)]
#[test]
fn a_directory_the_command_line_names_is_pinned_where_it_was_named() {
    use clap::Parser as _;

    let temp = tempfile::tempdir().expect("tempdir");
    let base = meka_base::workspace::canonical_for_test(temp.path());
    let (real, link) = (base.join("real"), base.join("link"));
    std::fs::create_dir(&real).expect("real");
    std::os::unix::fs::symlink(&real, &link).expect("link");
    let named = |path: &std::path::Path| path.to_str().expect("a Unicode path").to_string();

    let overrides = crate::cli::Cli::parse_from([
        "meka".to_string(),
        "--additional-workspace-directory".to_string(),
        named(&link.join("build")),
        "--additional-readable-directory".to_string(),
        named(&link),
    ])
    .overrides();

    assert_eq!(overrides.additional_workspace_directories, [
        real.join("build")
    ]);
    assert_eq!(overrides.additional_readable_directories, [real]);
}

/// The variable is read once, into the resolved config, and the default stands when it is
/// unset.
#[test]
fn the_tool_timeout_variable_reaches_the_resolved_config() {
    use clap::Parser;
    let dir = tempfile::tempdir().expect("tempdir");
    let directories = Directories::new(Some(dir.path().to_path_buf()), None);
    let overridden = ResolvedConfig::resolve(
        crate::cli::Cli::parse_from(["meka"]).overrides(),
        &Environment {
            mcp_tool_timeout: Some("90s".to_string()),
            ..Environment::default()
        },
        &directories,
    );
    let unset = ResolvedConfig::resolve(
        crate::cli::Cli::parse_from(["meka"]).overrides(),
        &Environment::default(),
        &directories,
    );
    assert_eq!(
        overridden.mcp_tool_timeout,
        std::time::Duration::from_secs(90)
    );
    assert_eq!(unset.mcp_tool_timeout, DEFAULT_MCP_TOOL_TIMEOUT);
}

#[test]
fn a_profiles_thinking_mode_reaches_the_resolved_config() {
    // The resolution step, not the parse: `ProfileConfig.thinking` deserializing is separate
    // from `ResolvedConfig::resolve` actually consulting it, and dropping the profile arm here
    // is invisible to every wire-level test: those construct providers directly.
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        dir.path().join("config.toml"),
        r#"
default_profile = "local"

[accounts.local]
backend = "anthropic-messages"

[profiles.local]
account = "local"
model = "some-local-model"
thinking = "budgeted"
"#,
    )
    .expect("write config.toml");

    use clap::Parser;
    let from_profile = ResolvedConfig::resolve(
        crate::cli::Cli::parse_from(["meka"]).overrides(),
        &Environment::default(),
        &Directories::new(Some(dir.path().to_path_buf()), None),
    );

    let settings = resolve_profile(
        &from_profile.profiles["local"],
        &from_profile.accounts["local"],
        from_profile.session_context_window,
        from_profile.default_thinking_budget,
        String::new(),
    )
    .expect("the profile resolves");
    assert_eq!(
        settings.thinking,
        meka_base::config::ThinkingMode::Budgeted,
        "the profile's thinking mode is the only thing that decides this now"
    );
}

/// Every value enum with a wire spelling follows `Backend`: `name()` round-trips through
/// `FromStr` and `Display`, and a case variant is refused rather than folded, so the flag, the
/// variable and the file cannot each accept a different form of the same value.
#[test]
fn every_value_enum_has_one_spelling_and_refuses_the_rest() {
    fn check<T>(all: &[T], name: fn(T) -> &'static str)
    where
        T: Copy + PartialEq + std::fmt::Debug + std::fmt::Display + std::str::FromStr,
        T::Err: std::fmt::Debug,
    {
        for value in all.iter().copied() {
            assert_eq!(name(value).parse::<T>().ok(), Some(value));
            assert_eq!(value.to_string(), name(value));
            assert!(
                name(value).to_uppercase().parse::<T>().is_err(),
                "{} must be the only spelling of {value:?}",
                name(value)
            );
        }
        assert!("nonsense".parse::<T>().is_err());
    }
    check(&ThinkingMode::ALL, ThinkingMode::name);
    check(&McpTransport::ALL, McpTransport::name);
    check(&Deferral::ALL, Deferral::name);
    check(&DeferredTools::ALL, DeferredTools::name);
    check(&OutputFormat::ALL, OutputFormat::name);
    check(
        &meka_host::render::export::SessionExportFormat::ALL,
        meka_host::render::export::SessionExportFormat::name,
    );
    check(
        &meka_base::task::TaskStatus::ALL,
        meka_base::task::TaskStatus::name,
    );
    // The sandbox backend displays its brand case for prose; the wire spelling still
    // round-trips and nothing else is taken.
    for backend in SandboxBackend::ALL {
        assert_eq!(backend.name().parse::<SandboxBackend>(), Ok(backend));
        assert!(backend.display_name().parse::<SandboxBackend>().is_err());
        assert_eq!(backend.to_string(), backend.display_name());
    }
    assert!(toml::from_str::<McpServerConfig>("name = \"s\"\ntransport = \"HTTP\"").is_err());
}

/// Every place a start level or a sandbox backend is stated reaches `validate()` with its
/// refusal, and the level a refused config carries is `none`, for a reader that never asks
/// `validate()`.
#[test]
fn a_level_or_backend_no_run_can_start_on_is_refused_by_validate() {
    use clap::Parser;
    const CONSISTENT: &str = "default = \"unrestricted\"\nenabled = [\"workspace\", \
                                  \"unrestricted\"]";
    let dir = tempfile::tempdir().expect("tempdir");
    let resolve = |arguments: &[&str], permissions: &str, variable: Option<(&str, &str)>| {
        std::fs::write(
            dir.path().join("config.toml"),
            format!("[permissions]\n{permissions}\n"),
        )
        .expect("write config");
        let mut environment = Environment::default();
        match variable {
            Some(("MEKA_PERMISSION", value)) => environment.permission = Some(value.to_string()),
            Some(("MEKA_SANDBOX_BACKEND", value)) => {
                environment.sandbox_backend = Some(value.to_string());
            }
            Some((name, _)) => panic!("no field of `Environment` holds {name}"),
            None => {}
        }
        ResolvedConfig::resolve(
            crate::cli::Cli::parse_from(arguments).overrides(),
            &environment,
            &Directories::new(Some(dir.path().to_path_buf()), None),
        )
    };

    let read_is_disabled = disabled_level_sentence("read", &["workspace", "unrestricted"]);
    for (arguments, permissions, variable, source) in [
        (
            &["meka"][..],
            CONSISTENT,
            Some(("MEKA_PERMISSION", "read")),
            "`MEKA_PERMISSION`",
        ),
        (
            &["meka", "--permission", "read"][..],
            CONSISTENT,
            None,
            "`--permission`",
        ),
        (
            &["meka"][..],
            "default = \"read\"\nenabled = [\"workspace\", \"unrestricted\"]",
            None,
            "`[permissions].default`",
        ),
    ] {
        let resolved = resolve(arguments, permissions, variable);
        assert_eq!(resolved.permission, Permission::None, "{source}");
        let refusal = resolved.validate().expect_err(source).to_string();
        assert!(
            refusal.contains(source) && refusal.contains(&read_is_disabled),
            "{refusal}"
        );
    }

    let resolved = resolve(&["meka"], CONSISTENT, Some(("MEKA_PERMISSION", "raed")));
    assert_eq!(resolved.permission, Permission::None);
    let refusal = resolved
        .validate()
        .expect_err("a word that is no level")
        .to_string();
    assert!(
        refusal.contains("`MEKA_PERMISSION`") && refusal.contains("'raed'"),
        "{refusal}"
    );
    let refusal = resolve(
        &["meka"],
        CONSISTENT,
        Some(("MEKA_SANDBOX_BACKEND", "landlok")),
    )
    .validate()
    .expect_err("a word that is no backend")
    .to_string();
    assert!(
        refusal.contains("`MEKA_SANDBOX_BACKEND`") && refusal.contains("'landlok'"),
        "{refusal}"
    );

    for variable in ["MEKA_PERMISSION", "MEKA_SANDBOX_BACKEND"] {
        for unset in ["", "  "] {
            let resolved = resolve(&["meka"], CONSISTENT, Some((variable, unset)));
            assert_eq!(resolved.config_error, None, "{variable}={unset:?}");
            assert_eq!(resolved.permission, Permission::Unrestricted);
            assert_eq!(resolved.sandbox_backend, None);
        }
    }
}

/// The selected profile's window must not become every other profile's fallback.
///
/// `session_context_window` is the seed `ProviderRegistry` hands `resolve_profile` for *each*
/// profile, so folding the selected profile into it here applies that profile twice: a profile
/// stating no window would inherit the default profile's, which is the exact defect per-profile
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
