use super::*;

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

/// The bare positional is gone: a mistyped subcommand is an error, not a session opened with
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
    let refused: [&[&str]; 6] = [
        &["meka", "session", "export", "x", "--format", "md"],
        &["meka", "session", "export", "x", "--format", "JSON"],
        &["meka", "--oneshot", "-p", "x", "--format", "Json"],
        &["meka", "--sandbox-backend", "Landlock", "-p", "x"],
        &["meka", "--permission", "Read", "-p", "x"],
        &["meka", "mcp", "add", "s", "http://x", "--transport", "HTTP"],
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
                transport: Some(crate::config::McpTransport::Stdio),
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
    let commands: [&[&str]; 20] = [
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
        // assertion shape for twenty variants.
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
