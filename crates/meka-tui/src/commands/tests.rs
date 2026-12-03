use super::*;

/// A line opens a command when a name could follow its `/`, a known one or a typo, or
/// nothing does; a path, a version and a line that opens with a space are words.
#[test]
fn only_a_line_a_command_name_could_follow_opens_a_command() {
    for line in [
        "/help",
        "/?",
        "/stauts",
        "/skill review it",
        "/etc is full",
        "/",
        "/ x",
    ] {
        assert!(opens_command(line), "{line}");
    }
    for line in [
        "/home/u/src/crypto.cpp:417:50: error: deprecated",
        "/tmp: no space left",
        "/v1.2 of the API",
        " /help",
        "\n/help",
        "help",
    ] {
        assert!(!opens_command(line), "{line}");
    }
}

/// A skill or an MCP prompt invoked with an image attached takes the image; another command
/// takes none, and a line that names no command is unknown, as it is without an image.
#[test]
fn an_invocation_line_takes_the_images_attached_to_it() {
    let image = meka_base::image::ImageSource::Blob {
        hash: "0".repeat(64),
        media_type: "image/png".into(),
        size: 3,
    };
    assert!(matches!(
        with_images("/skill review the parser", vec![image.clone()]),
        WithImages::Invocation(SlashCommand::SkillInvoke { name, extra, images })
            if name == "review" && extra == "the parser" && images == vec![image.clone()]
    ));
    assert!(matches!(
        with_images("/mcp exa:search pelicans", vec![image.clone()]),
        WithImages::Invocation(SlashCommand::McpPrompt { images, .. })
            if images == vec![image.clone()]
    ));
    assert!(matches!(
        with_images("/status", vec![image.clone()]),
        WithImages::TakesNone
    ));
    assert!(matches!(
        with_images("/home/me/shot.png what is this", vec![image]),
        WithImages::Unknown
    ));
}

#[test]
fn every_help_description_starts_in_the_same_column() {
    let text = help_command_rows();
    // A description follows the one run of two or more spaces on its row.
    let columns: std::collections::BTreeSet<usize> = text
        .lines()
        .skip(1)
        .map(|row| row.rfind("  ").map_or(0, |gap| gap + 2))
        .collect();
    assert_eq!(columns.len(), 1, "{text}");
}

#[test]
fn the_mcp_grammar_parses_every_shape_to_a_command() {
    assert!(matches!(
        parse_slash_command("/mcp"),
        Some(SlashCommand::McpList)
    ));
    assert!(matches!(
        parse_slash_command("/mcp login"),
        Some(SlashCommand::McpMissingServer { verb }) if verb == "login"
    ));
    assert!(matches!(
        parse_slash_command("/mcp exa:search a b"),
        Some(SlashCommand::McpPrompt { server, prompt, args, .. }) if server == "exa" && prompt == "search" && args.len() == 2
    ));
    assert!(matches!(
        parse_slash_command("/mcp frob"),
        Some(SlashCommand::McpUnknownVerb { verb }) if verb == "frob"
    ));
    assert!(parse_slash_command("/frob").is_none());
}

/// Every shape `/project` takes parses to its verb, and anything else is answered with the
/// usage line rather than taken as a name.
#[test]
fn the_project_grammar_parses_every_shape_to_a_verb() {
    assert!(matches!(
        parse_slash_command("/project"),
        Some(SlashCommand::Project(ProjectVerb::Picker))
    ));
    assert!(matches!(
        parse_slash_command("/project open webdev"),
        Some(SlashCommand::Project(ProjectVerb::Open(name))) if name == "webdev"
    ));
    assert!(matches!(
        parse_slash_command("/project close"),
        Some(SlashCommand::Project(ProjectVerb::Close))
    ));
    for line in [
        "/project webdev",
        "/project open",
        "/project open a b",
        "/project drop x",
    ] {
        assert!(
            matches!(
                parse_slash_command(line),
                Some(SlashCommand::Project(ProjectVerb::Unknown(_)))
            ),
            "{line}"
        );
    }
}

/// Every shape `/pin` and `/import` take parses to its verb: `/pin` bare or with any word, which
/// the screen answers, and `/import` with the whole of what follows as its file, or with none,
/// which the holder answers.
#[test]
fn the_pin_and_import_grammar_parses_every_shape_to_a_verb() {
    for (line, word) in [
        ("/pin", None),
        ("/pin on", Some("on")),
        ("/pin off", Some("off")),
        ("/pin maybe", Some("maybe")),
    ] {
        let command = parse_slash_command(line);
        assert!(
            matches!(&command, Some(SlashCommand::Pin(parsed)) if parsed.as_deref() == word),
            "{line}"
        );
        assert_eq!(
            command.map(|command| command.answered_by()),
            Some(Answerer::Screen),
            "{line}"
        );
    }
    for (line, file) in [
        ("/import", None),
        ("/import   ", None),
        ("/import archive.json", Some("archive.json")),
        ("/import my archive.json", Some("my archive.json")),
    ] {
        let command = parse_slash_command(line);
        assert!(
            matches!(&command, Some(SlashCommand::Import(parsed)) if parsed.as_deref() == file),
            "{line}"
        );
        assert_eq!(
            command.map(|command| command.answered_by()),
            Some(Answerer::Host),
            "{line}"
        );
    }
}

/// Every shape `/remove` takes parses to its verb, which the holder answers: the whole of what
/// follows as the session, an id or a prefix, or none.
#[test]
fn the_remove_grammar_parses_every_shape_to_a_verb() {
    for (line, session) in [
        ("/remove", None),
        ("/remove   ", None),
        ("/remove 7f3a", Some("7f3a")),
        (
            "/remove 550e8400-e29b-41d4-a716-446655440000",
            Some("550e8400-e29b-41d4-a716-446655440000"),
        ),
    ] {
        let command = parse_slash_command(line);
        assert!(
            matches!(&command, Some(SlashCommand::Remove(parsed)) if parsed.as_deref() == session),
            "{line}"
        );
        assert_eq!(
            command.map(|command| command.answered_by()),
            Some(Answerer::Host),
            "{line}"
        );
    }
}

/// A login from the screen that ends other than done or failed says how, where a failed one is
/// said: not completed in time, with how to start it again; no address to open; its server
/// removed. One a newer login replaced, or that leaving cut, says nothing.
#[test]
fn a_login_s_ending_is_said_where_a_failed_one_is() {
    let said = |ended| -> Vec<String> {
        login_ended("stub", ended)
            .into_iter()
            .map(|posted| match posted {
                Posted::Reply(text) => text,
                _ => panic!("a login's ending is a reply"),
            })
            .collect()
    };
    assert_eq!(said(LoginEnd::Lapsed), [
        "Login to 'stub' was not completed in time; run `/mcp login stub` again"
    ]);
    assert_eq!(said(LoginEnd::NoAddress), [
        "Login to 'stub' did not start: no address to open within a minute"
    ]);
    assert_eq!(said(LoginEnd::SubjectRemoved), [
        "Login to 'stub' ended: the server is no longer configured"
    ]);
    assert!(said(LoginEnd::Replaced).is_empty());
    assert!(said(LoginEnd::ShutDown).is_empty());
    assert_eq!(
        said(LoginEnd::Failed(MekaError::Usage("refused".to_string()))),
        ["refused"]
    );
}
