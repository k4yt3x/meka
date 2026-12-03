use super::*;

/// A pick of the URL picker answers the server with what was picked, and only the first opens
/// the URL; that it opens once the session has taken the answer is the holder's
/// (`an_answer_opens_its_link_once_the_session_has_taken_it`).
#[test]
fn a_url_pick_answers_the_server_and_only_the_first_opens() {
    assert!(matches!(
        url_pick(0),
        (ElicitationResponse::Accept { content: None }, true)
    ));
    for (index, declines) in [(1, false), (2, true)] {
        let (answer, opens) = url_pick(index);
        assert!(!opens, "only the first pick opens");
        assert_eq!(matches!(answer, ElicitationResponse::Decline), declines);
    }
}

/// A whole number typed for an `integer` field goes to the server as a JSON integer, which a
/// server reading the field into an integer type takes, however it is spelled: with a point
/// or an exponent it is still one JSON Schema's `integer` matches. Anything else stays the
/// text typed. A `number` field's answer goes as a float.
#[test]
fn an_integer_field_s_whole_number_is_sent_as_an_integer() {
    let answer = field_value("integer", "42".to_string());
    assert_eq!(answer, serde_json::json!(42));
    assert!(!answer.is_f64(), "{answer}");
    assert_eq!(
        field_value("integer", "-7".to_string()),
        serde_json::json!(-7)
    );
    for (typed, whole) in [("42.0", 42), ("1e3", 1000), ("-7.00", -7)] {
        let answer = field_value("integer", typed.to_string());
        assert_eq!(answer, serde_json::json!(whole), "{typed}");
        assert!(!answer.is_f64(), "{typed}: {answer}");
    }
    for typed in ["42.5", "abc", "inf", "NaN", "1e30"] {
        assert_eq!(
            field_value("integer", typed.to_string()),
            serde_json::json!(typed)
        );
    }
    let answer = field_value("number", "42".to_string());
    assert_eq!(answer, serde_json::json!(42.0));
    assert!(answer.is_f64(), "{answer}");
}

/// A sub-agent's approval prompt reaches the screen with the sub-agent asking, and the
/// panel's heading names it ahead of the tool; the session's own prompt is headed by the
/// call's row alone.
#[test]
fn an_approval_panel_names_the_sub_agent_asking() {
    let session = uuid::Uuid::parse_str("9d0c0000-0000-4000-8000-000000000000").expect("id");
    let worker = uuid::Uuid::parse_str("3e9b51d0-0000-4000-8000-000000000000").expect("id");
    for (asked_by, subagent_id, expected) in [
        (worker, Some(worker), "Sub-agent 3e9b51d0: file_write"),
        (session, None, "file_write"),
    ] {
        let prompt = meka_runtime::event::Prompt {
            id: PromptId(uuid::Uuid::new_v4()),
            asked_by,
            turn_id: None,
            opened_at: chrono::Utc::now(),
            expires_at: None,
            kind: PromptKind::Approval {
                tool_name: "file_write".to_string(),
                input: serde_json::json!({ "path": "notes.txt" }),
                primary_param: None,
                call: None,
            },
        };
        let Question::Approval(request) = question_of(prompt, Some(session)) else {
            panic!("the screen is asked an approval");
        };
        let heading: String = approval_title(&request, 80)
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert_eq!(
            heading,
            format!("{:<TEXT_EDGE$}{expected}", draw::ACT_GLYPH),
            "the heading of a prompt asked by {subagent_id:?}"
        );
    }
}

/// The asker stands ahead of the tool's name as a span of its own, so the name is drawn as on
/// the session's own prompt: an MCP tool's server prefix dimmed, its own name in the accent.
#[test]
fn a_sub_agent_s_heading_draws_the_tool_s_name_as_the_session_s_own_does() {
    let title = |subagent_id| {
        approval_title(
            &ApprovalRequest {
                tool_name: "mcp__exa__web_search".to_string(),
                input: serde_json::Value::Null,
                subagent_id,
                prompt: PromptId(uuid::Uuid::new_v4()),
                turn: None,
            },
            80,
        )
    };
    let own = title(None);
    let worker = uuid::Uuid::parse_str("3e9b51d0-0000-4000-8000-000000000000").expect("id");
    let asked = title(Some(worker));
    assert_eq!(
        asked.spans.get(1).map(|span| span.content.as_ref()),
        Some("Sub-agent 3e9b51d0: ")
    );
    assert_eq!(asked.spans.get(2..), own.spans.get(1..), "{asked:?}");
    assert_eq!(
        own.spans.len(),
        3,
        "the glyph, the server's prefix, the name: {own:?}"
    );
}

/// Within the grace a question takes no answer, but a form's field takes its text: a key
/// swallowed there is gone, while the Enter that would send it is the one that waits. A
/// panel's letters are picks, and wait like the Enter. With no question on screen, nothing
/// is held.
#[test]
fn the_grace_holds_a_question_s_answer_and_not_a_form_s_text() {
    let just_opened = Some(Instant::now());
    let held = |focus, action| held_by_question_grace(true, just_opened, focus, action);
    assert!(held(Focus::Question, Action::Submit));
    assert!(!held(Focus::Question, Action::Edit));
    assert!(held(Focus::Panel, Action::Edit));
    assert!(held(Focus::Panel, Action::Submit));
    assert!(!held(Focus::Question, Action::Escape));
    assert!(!held(Focus::Panel, Action::Interrupt));
    assert!(!held_by_question_grace(
        false,
        just_opened,
        Focus::Question,
        Action::Submit
    ));

    let long_ago = Some(Instant::now() - QUESTION_GRACE * 2);
    assert!(!held_by_question_grace(
        true,
        long_ago,
        Focus::Question,
        Action::Submit
    ));
    assert!(!held_by_question_grace(
        true,
        None,
        Focus::Panel,
        Action::Submit
    ));
}

/// A paste that is one path to an existing image file names the file, quoted or escaped as
/// a file manager drops it; words, a missing file or a file that is not an image do not.
#[test]
fn a_paste_that_is_one_image_path_names_the_file() {
    let temp = tempfile::tempdir().expect("tempdir");
    let png = temp.path().join("shot one.png");
    std::fs::write(&png, b"bytes").expect("write");
    let shown = png.display().to_string();
    assert_eq!(pasted_image_path(&format!("'{shown}'")), Some(png.clone()));
    assert_eq!(
        pasted_image_path(&shown.replace(' ', "\\ ")),
        Some(png.clone())
    );
    assert_eq!(
        pasted_image_path(&format!("{shown}\n")),
        Some(png.clone()),
        "the newline a paste ends in is trimmed"
    );
    assert_eq!(pasted_image_path("some words"), None);
    assert_eq!(
        pasted_image_path(&temp.path().join("missing.png").display().to_string()),
        None
    );
    let notes = temp.path().join("notes.txt");
    std::fs::write(&notes, "x").expect("write");
    assert_eq!(pasted_image_path(&notes.display().to_string()), None);
}

/// A picker's fact columns are as wide as their longest values, the directory capped at its
/// share of the row and the profile at a name's width, and the title has the rest; a row too
/// narrow for the title's floor drops the directory column, then the profile.
#[test]
fn a_picker_s_columns_fit_the_row() {
    let columns = SessionColumns::fit(180, 20, 17, 6);
    assert_eq!(
        (columns.directory, columns.profile, columns.age),
        (20, 17, 6)
    );
    assert_eq!(
        columns.title,
        180 - TEXT_EDGE - 2 - (20 + 2 + 17 + 2 + 6) - 1
    );
    assert_eq!(
        SessionColumns::fit(180, 80, 17, 6).directory,
        45,
        "a long directory has a quarter of the row"
    );
    assert_eq!(
        SessionColumns::fit(180, 20, 40, 6).profile,
        meka_base::text::NAME_WIDTH
    );
    let narrow = SessionColumns::fit(60, 20, 17, 6);
    assert_eq!(narrow.directory, 0, "too narrow for a directory column");
    assert_eq!(narrow.title, 60 - TEXT_EDGE - 2 - (17 + 2 + 6) - 1);
    let narrower = SessionColumns::fit(30, 20, 17, 6);
    assert_eq!((narrower.directory, narrower.profile), (0, 0));
    assert_eq!(narrower.title, 30 - TEXT_EDGE - 2 - 6 - 1);
    assert_eq!(
        columns.facts(
            "~/.config/config/usr/local/bin/i3blocks",
            "claude-opus-5-5",
            "1w ago"
        ),
        "…/local/bin/i3blocks  claude-opus-5-5    1w ago"
    );
    assert_eq!(
        narrow.facts("~/.config/config", "claude-opus-5-5", "1w ago"),
        "claude-opus-5-5    1w ago",
        "a dropped column leaves no blank behind"
    );
    assert_eq!(
        columns.facts("", "default", "just now"),
        format!("{:20}  {:17}  just now", "", "default"),
        "a session without a directory keeps its column blank"
    );
}

/// A selection copies the rows between its ends, the end rows cut at their columns, each from
/// the text edge, without the gutter's marks or the blanks a row was padded with.
#[test]
fn a_selection_is_the_text_between_its_ends() {
    let rows = |rows: &[&str]| -> Vec<(Vec<String>, draw::RowCopy)> {
        rows.iter()
            .map(|row| (row.chars().map(String::from).collect(), draw::RowCopy::Text))
            .collect()
    };
    let all = rows(&["> hi      ", "          ", "  First   ", "  answer. "]);
    assert_eq!(text_between(&all[2..=2], 2, 6), "First");
    assert_eq!(text_between(&all, 0, 3), "hi\n\nFirst\nan");
    assert_eq!(
        text_between(&all[2..=2], 4, 40),
        "rst",
        "a column past the row's end"
    );
}

/// A code row copies its code alone, without the text edge and the shade's margin, and a line
/// folded at the width copies as the one line it is; the block's padding copies as nothing.
#[test]
fn a_folded_code_row_copies_as_the_line_it_was() {
    let code = |row: &str, columns: usize, continues: bool| {
        (
            row.chars().map(String::from).collect::<Vec<_>>(),
            draw::RowCopy::Code {
                from: 3,
                columns,
                continues,
            },
        )
    };
    let padding = (vec![" ".to_string(); 12], draw::RowCopy::Padding);
    let selected = vec![
        (
            "  Run:      ".chars().map(String::from).collect(),
            draw::RowCopy::Text,
        ),
        (vec![String::new(); 12], draw::RowCopy::Text),
        padding.clone(),
        code("   if x { la ", 9, false),
        code("   st = y }  ", 8, true),
        code("     go()    ", 6, false),
        padding,
    ];
    assert_eq!(
        text_between(&selected, 0, 12),
        "Run:\n\nif x { last = y }\n  go()"
    );
}

/// Clipboard pixels become a PNG the image door recognizes.
#[test]
fn clipboard_pixels_become_a_png() {
    let png = png_from_rgba(2, 1, vec![255, 0, 0, 255, 0, 0, 255, 255]).expect("a png");
    assert!(matches!(
        meka_base::image::classify_bytes(&png),
        meka_base::image::ImageHandling::PassThrough(image::ImageFormat::Png)
    ));
    assert!(
        png_from_rgba(2, 2, vec![0; 4]).is_err(),
        "a size its pixels do not fill"
    );
}

fn line(level: tracing::Level, message: &str) -> meka_host::relay::LogLine {
    meka_host::relay::LogLine {
        at: chrono::Utc::now(),
        level,
        target: "meka::agent::turn".to_string(),
        message: message.to_string(),
        shown: true,
    }
}

/// An error is an error row, a warning a warning, and anything quieter a dimmed row that
/// names the module, since those only show under `-v`.
#[test]
fn a_log_line_becomes_the_row_its_level_asks_for() {
    assert_eq!(
        log_item(line(tracing::Level::ERROR, "stream error")),
        Item::Error("stream error".to_string())
    );
    assert_eq!(
        log_item(line(tracing::Level::WARN, "retrying")),
        Item::Notice {
            level: meka_base::ports::NoticeLevel::Warn,
            text: "retrying".to_string(),
        }
    );
    assert_eq!(
        log_item(line(tracing::Level::INFO, "turn started")),
        Item::Log {
            target: "meka::agent::turn".to_string(),
            message: "turn started".to_string(),
        }
    );
}

/// A page of the log holds its images as references into the store, and the loader reads and
/// decodes each, so the screen draws a resumed session's images as the live one did.
#[tokio::test]
async fn a_page_s_pictures_are_read_from_the_store() {
    let (_root, runtime) = super::super::model::rows::runtime_for_test(
        "default_profile = \"mock\"\n\n[accounts.mock]\nbackend = \"openai-chat-completions\"\n\
         base_url = \"http://127.0.0.1:9/\"\n\n[profiles.mock]\naccount = \"mock\"\nmodel = \
         \"mock-model\"\n",
        meka_base::clock::Clock::system(),
        meka_runtime::process::Serves::Nothing,
        None,
        Vec::new(),
    )
    .await;
    let store = runtime.store_for_test();
    let session = store
        .create_session(None, "mock".to_string())
        .await
        .expect("session");
    let mut png = Vec::new();
    image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
        4,
        4,
        image::Rgba([9, 9, 9, 255]),
    ))
    .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
    .expect("encode");
    let message = meka_base::conversation::Message::user_with_images("look", vec![
        meka_base::image::ImageSource::Base64 {
            media_type: "image/png".into(),
            data: base64::engine::general_purpose::STANDARD.encode(&png),
        },
    ]);
    store
        .save_event_marking_inbox(
            session,
            &meka_base::conversation::Event::Append(message),
            &[],
            None,
        )
        .await
        .expect("save");
    let page = runtime
        .catalog()
        .history(session, HistoryEdge::Before(None), 10)
        .await
        .expect("page");
    let pictures = page_pictures(&runtime, session, &page).await;
    assert_eq!(pictures.into_values().collect::<Vec<_>>(), vec![
        draw::Picture::from_bytes(&png)
    ]);
}

/// A command that exits while something it started still holds its output shows what it
/// printed: the screen waits only so long for the rest, and keeps what it has read.
#[cfg(unix)]
#[tokio::test]
async fn a_command_whose_output_outlives_it_keeps_what_it_printed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let held_by = dir.path().join("held-by");
    let child = spawn_shell_command(
        &format!("echo printed; sleep 30 & echo $! > '{}'", held_by.display()),
        dir.path(),
    )
    .expect("the command starts");
    let output = wait_for_shell_command(child, tokio_util::sync::CancellationToken::new()).await;
    // The `sleep` outlives a command that exited on its own, so it is ended here, by the pid it
    // wrote, rather than left for its 30 seconds.
    let pid: libc::pid_t = std::fs::read_to_string(&held_by)
        .expect("the command wrote the pid")
        .trim()
        .parse()
        .expect("a pid");
    // SAFETY: `kill(2)` has no preconditions.
    unsafe { libc::kill(pid, libc::SIGKILL) };

    let output = output.expect("the command ran");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "printed\n");
    assert!(
        matches!(output.ended, meka_base::process::Ended::Exited(status) if status.success()),
        "{:?}",
        output.ended
    );
}

/// Lines past the cap go from the front, whole lines only, trailing newline or not.
#[test]
fn a_command_s_output_keeps_its_last_lines() {
    let mut text = "a\nb\nc\n".to_string();
    assert!(keep_last_lines(&mut text, 2));
    assert_eq!(text, "b\nc\n");
    let mut text = "a\nb\nc".to_string();
    assert!(keep_last_lines(&mut text, 2));
    assert_eq!(text, "b\nc");
    let mut text = "a\nb".to_string();
    assert!(!keep_last_lines(&mut text, 5));
    assert_eq!(text, "a\nb");
}

/// A runtime that serves the sessions a host holds, over a temporary installation whose sessions
/// a script with no rounds answers; the session held as the screen holds it; and the screen's
/// channel, which the holder posts to.
async fn held_for_test() -> (
    tempfile::TempDir,
    Held,
    Box<Snapshot>,
    meka_base::sandbox::SandboxState,
    tokio::sync::mpsc::UnboundedReceiver<UiEvent>,
    UiSender,
) {
    held_on_for_test(false).await
}

/// [`held_for_test`], holding a stored session whose history holds one prompt when `stored`, and
/// a new one otherwise.
async fn held_on_for_test(
    stored: bool,
) -> (
    tempfile::TempDir,
    Held,
    Box<Snapshot>,
    meka_base::sandbox::SandboxState,
    tokio::sync::mpsc::UnboundedReceiver<UiEvent>,
    UiSender,
) {
    held_scripted_for_test(stored, "", Vec::new(), Vec::new()).await
}

/// [`held_on_for_test`] over an installation whose `config.toml` goes on with `more` from inside
/// the profile's table, whose sessions `rounds` answer, with `tools` beside the built-ins.
async fn held_scripted_for_test(
    stored: bool,
    more: &str,
    rounds: Vec<Vec<meka_provider::mock::MockEvent>>,
    tools: Vec<std::sync::Arc<dyn meka_tools::Tool>>,
) -> (
    tempfile::TempDir,
    Held,
    Box<Snapshot>,
    meka_base::sandbox::SandboxState,
    tokio::sync::mpsc::UnboundedReceiver<UiEvent>,
    UiSender,
) {
    let root = tempfile::tempdir().expect("a temporary directory");
    let config_directory = root.path().join("config");
    std::fs::create_dir_all(&config_directory).expect("the config directory");
    std::fs::write(
        config_directory.join("config.toml"),
        format!(
            "default_profile = \"mock\"\n\n[accounts.mock]\nbackend = \
             \"openai-chat-completions\"\nbase_url = \"http://127.0.0.1:9/\"\n\n\
             [profiles.mock]\naccount = \"mock\"\nmodel = \"mock-model\"\n{more}"
        ),
    )
    .expect("config.toml");
    let directories =
        meka_base::paths::Directories::new(Some(config_directory), Some(root.path().join("data")));
    let config = meka_base::config::ResolvedConfig::resolve(
        meka_base::config::CliOverrides::default(),
        &meka_base::config::Environment::default(),
        &directories,
    );
    let resolve = |overrides| {
        meka_base::config::ResolvedConfig::resolve(
            overrides,
            &meka_base::config::Environment::default(),
            &directories,
        )
    };
    let provider = std::sync::Arc::new(meka_provider::mock::MockProvider::from_rounds(rounds));
    let opened = meka_runtime::process::Runtime::open(meka_runtime::process::RuntimeSetup {
        config,
        clock: meka_base::clock::Clock::system(),
        serves: meka_runtime::process::Serves::Held,
        settings: meka_runtime::process::RuntimeSettings {
            idle_release: None,
            delete_when_idle: false,
            max_concurrent_turns: None,
            inbox_retry_ceiling: Duration::from_secs(3600),
            reattach_grace: Duration::from_secs(5),
            shutdown_grace: Duration::from_secs(5),
            replay_events: 0,
            default_directory: None,
        },
        serving: None,
        item_error_text: None,
        item_reason_text: None,
        one_shot: false,
        mcp_without_servers: false,
        providers: Some(std::sync::Arc::new(move |_| {
            std::sync::Arc::clone(&provider) as std::sync::Arc<dyn meka_provider::Provider>
        })),
        tools,
    })
    .await
    .expect("the runtime opens");
    let mut overrides = meka_base::config::CliOverrides::default();
    if stored {
        let store = opened.runtime.store_for_test();
        let session = store
            .create_session(None, "mock".to_string())
            .await
            .expect("a session");
        store
            .save_event_marking_inbox(
                session,
                &meka_base::conversation::Event::Append(meka_base::conversation::Message::user(
                    "SAID_BEFORE",
                )),
                &[],
                None,
            )
            .await
            .expect("a prompt saved");
        overrides.resume = Some(Some(session.to_string()));
    }
    let asked = super::super::held::Asked::new(&resolve(overrides), root.path().to_path_buf());
    let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
    let post: super::super::held::Post = {
        let sender = sender.clone();
        std::sync::Arc::new(move |posted| channel::send(&sender, UiEvent::Posted(posted)))
    };
    let (held, snapshot) = Held::open(opened.runtime, asked, post)
        .await
        .expect("the session is held");
    (root, held, snapshot, opened.sandbox, receiver, sender)
}

/// The screen over `held`, launched as the screen is on a new session, its log queue `logs`.
fn screen_for_test<'held>(
    held: &'held mut Held,
    snapshot: Box<Snapshot>,
    sandbox_state: meka_base::sandbox::SandboxState,
    ui_receiver: tokio::sync::mpsc::UnboundedReceiver<UiEvent>,
    sender: UiSender,
    logs: meka_host::relay::ScreenLogs,
) -> Screen<'held> {
    Screen::new(
        launch_for_test(snapshot, sandbox_state, ui_receiver, sender, logs),
        held,
    )
}

/// What the screen is launched with on a new session, its log queue `logs`.
fn launch_for_test(
    snapshot: Box<Snapshot>,
    sandbox_state: meka_base::sandbox::SandboxState,
    ui_receiver: tokio::sync::mpsc::UnboundedReceiver<UiEvent>,
    sender: UiSender,
    logs: meka_host::relay::ScreenLogs,
) -> ScreenLaunch {
    {
        ScreenLaunch {
            ui_receiver,
            sender,
            logs,
            transcript: Transcript::new(super::super::model::Settings {
                show_session_id_on_create: false,
                turn_end_summary: Default::default(),
                fold_steps: false,
                expand_streaming_thinking: false,
                prompt_padding: PromptPadding::Half,
            }),
            snapshot,
            opening: None,
            sandbox_state,
            launch_cwd: std::env::temp_dir(),
            status_row: Vec::new(),
            recall: None,
            completer: Completer {
                mcp_server_names: Vec::new(),
                skill_names: std::sync::Arc::new(std::sync::RwLock::new(Vec::new())),
                profile_names: Vec::new(),
                project_names: Vec::new(),
            },
            skill_roots: Vec::new(),
            send_class: InboxClass::Steer,
            mouse: false,
            wheel_rows: 3,
            pick_session: false,
            pick_project: None,
        }
    }
}

/// What a session the screen let go of says late is no news of the one it holds: a read posted
/// under another generation than the one held is dropped, and one under the held generation is
/// taken.
#[tokio::test]
async fn a_read_of_a_session_let_go_of_is_dropped() {
    let (_root, mut held, snapshot, sandbox, receiver, sender) = held_for_test().await;
    let generation = held.generation();
    let logs = meka_host::relay::RELAY.attach_screen(8);
    let mut screen = screen_for_test(&mut held, snapshot, sandbox, receiver, sender, logs);
    let child_started = |child| {
        Read::Event(std::sync::Arc::new(SessionEvent::Child(
            ChildEvent::Started {
                child,
                call: "call".to_string(),
                background: true,
            },
        )))
    };
    screen.take_posted(Posted::Read {
        generation: generation + 1,
        read: child_started(Uuid::new_v4()),
    });
    assert!(screen.children.is_empty(), "a late read is dropped");
    screen.take_posted(Posted::Read {
        generation,
        read: child_started(Uuid::new_v4()),
    });
    assert_eq!(screen.children.len(), 1, "the held session's read is taken");
}

/// The three things the screen waits on, each enough to keep it busy: a `Done` owed, a start of
/// its own until its turn ends, and the turn the session runs. An admission that comes behind its
/// turn's end leaves nothing waiting, and once no `Done` is owed the ended turns are let go.
#[test]
fn the_screen_waits_on_a_done_owed_its_own_start_and_the_turn_in_flight() {
    let (ours, other) = (Uuid::new_v4(), Uuid::new_v4());
    let mut waits = Waits::default();
    assert!(!waits.is_busy());
    waits.asked();
    assert!(waits.is_busy(), "a Done owed");
    waits.admitted(ours);
    waits.done();
    assert!(
        waits.is_busy(),
        "a start of its own, admitted, until its turn ends"
    );
    waits.started(ours);
    waits.ended(ours);
    assert!(!waits.is_busy(), "its turn ended");
    waits.started(other);
    assert!(waits.is_busy(), "a turn the session opened itself");
    waits.ended(other);
    assert!(!waits.is_busy());
    // An admission posted behind its own turn's end.
    waits.asked();
    waits.started(ours);
    waits.ended(ours);
    waits.admitted(ours);
    waits.done();
    assert!(
        !waits.is_busy(),
        "an admission behind its turn's end waits on nothing"
    );
    assert!(waits.ended.is_empty(), "no Done owed, no ended turn kept");
}

/// The words the screen drew for a start that was refused read as a prompt nothing ran once the
/// screen is free again: the refusal is said, and the prompt is settled.
#[tokio::test]
async fn a_prompt_whose_start_is_refused_is_settled_as_one_nothing_ran() {
    let (_root, mut held, snapshot, sandbox, mut receiver, sender) = held_for_test().await;
    let logs = meka_host::relay::RELAY.attach_screen(8);
    let mut screen = screen_for_test(
        &mut held,
        snapshot,
        sandbox,
        receiver_for_test(),
        sender,
        logs,
    );
    // Blank words the holder refuses as it builds the turn.
    screen.start(Typed::Words("   ".to_string()));
    assert!(screen.is_busy());
    while screen.is_busy() {
        match receiver.recv().await {
            Some(UiEvent::Posted(posted)) => screen.take_posted(posted),
            Some(_) => {}
            None => panic!("the holder answered nothing"),
        }
    }
    let prompt = screen
        .launch
        .transcript
        .tail()
        .iter()
        .find_map(|entry| match &entry.item {
            Item::Prompt { ran_under, .. } => Some(*ran_under),
            _ => None,
        });
    assert_eq!(prompt, Some(super::super::model::RanUnder::Unrecorded));
}

/// A level the session refused is not the level the next Shift+Tab steps from: the press after a
/// refusal asks for the same level again, never the one past it, which the person did not ask for.
#[tokio::test]
async fn a_press_after_a_refused_level_asks_for_that_level_again() {
    let (_root, mut held, snapshot, sandbox, mut receiver, sender) = held_on_for_test(true).await;
    held.runtime()
        .store_for_test()
        .run_sql_for_test(
            "CREATE TRIGGER refuse_session_writes BEFORE UPDATE ON sessions \
             BEGIN SELECT RAISE(ABORT, 'refused by the test'); END",
        )
        .await;
    let logs = meka_host::relay::RELAY.attach_screen(8);
    let mut screen = screen_for_test(
        &mut held,
        snapshot,
        sandbox,
        receiver_for_test(),
        sender,
        logs,
    );
    let held_level = screen.record.settings.level;
    screen.cycle_permission();
    let asked = screen.asked_level.expect("a level is asked for");
    assert_ne!(asked, held_level);
    // The refusal reaches the screen: why, said as a reply, comes last.
    loop {
        match receiver.recv().await {
            Some(UiEvent::Posted(Posted::Reply(why))) => {
                assert!(why.contains("refused by the test"), "{why}");
                break;
            }
            Some(event) => screen.handle_ui(event),
            None => panic!("the change was answered nothing"),
        }
    }
    assert_eq!(screen.record.settings.level, held_level, "nothing changed");
    screen.cycle_permission();
    assert_eq!(screen.asked_level, Some(asked));
}

/// The first page of a session the screen opens on is read up to the snapshot's position and not
/// past it: a row written after the snapshot arrives as an event, and the page drawing it too would
/// draw it twice.
#[tokio::test]
async fn the_first_page_is_read_up_to_the_snapshot_and_not_past_it() {
    let (_root, mut held, snapshot, sandbox, mut receiver, sender) = held_on_for_test(true).await;
    let session = held.session().id().expect("a stored session");
    let store = held.runtime().store_for_test();
    let logs = meka_host::relay::RELAY.attach_screen(8);
    let mut screen = screen_for_test(
        &mut held,
        snapshot,
        sandbox,
        receiver_for_test(),
        sender,
        logs,
    );
    // Written once the screen asked for its first page, ahead of the read itself, which this task
    // has not yet let run.
    store
        .save_event_marking_inbox(
            session,
            &meka_base::conversation::Event::Append(meka_base::conversation::Message::user(
                "WRITTEN_AFTER",
            )),
            &[],
            None,
        )
        .await
        .expect("a later prompt saved");
    loop {
        match receiver.recv().await {
            Some(event @ UiEvent::Reloaded { .. }) => {
                screen.handle_ui(event);
                break;
            }
            Some(_) => {}
            None => panic!("the first page never landed"),
        }
    }
    let drawn: Vec<String> = screen
        .launch
        .transcript
        .drawn()
        .filter_map(|entry| match &entry.item {
            Item::Prompt { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(drawn, ["SAID_BEFORE"], "the page stops at the snapshot");
}

/// A receiving end nothing sends to, for a screen whose events a test hands it itself.
fn receiver_for_test() -> tokio::sync::mpsc::UnboundedReceiver<UiEvent> {
    tokio::sync::mpsc::unbounded_channel().1
}

/// A key's stop withdraws the screen's own login form, which nothing else would answer, and leaves
/// a form a background run asked on screen for the person: the stop reaches the turn alone.
#[tokio::test]
async fn a_stop_withdraws_the_login_s_form_and_leaves_a_background_run_s() {
    let (_root, mut held, snapshot, sandbox, mut receiver, sender) = held_for_test().await;
    let session = held.session().id();
    let logs = meka_host::relay::RELAY.attach_screen(8);
    let mut screen = screen_for_test(
        &mut held,
        snapshot,
        sandbox,
        receiver_for_test(),
        sender,
        logs,
    );
    let form = || ElicitationKind::Form {
        schema: serde_json::json!({"properties": {"name": {"type": "string"}}}),
    };
    let run_s = PromptId(Uuid::new_v4());
    screen.prompt_opened(meka_runtime::event::Prompt {
        id: run_s,
        asked_by: session.unwrap_or_else(Uuid::new_v4),
        turn_id: None,
        opened_at: chrono::Utc::now(),
        expires_at: None,
        kind: PromptKind::Elicitation {
            server: "stub".to_string(),
            message: "Your name?".to_string(),
            kind: form(),
        },
    });
    let (responder, mut asker) = tokio::sync::oneshot::channel();
    screen.handle_ui(UiEvent::LoginQuestion {
        prompt: ElicitationPrompt {
            server_name: "stub".to_string(),
            kind: form(),
            message: "To authorize, open this URL in your browser".to_string(),
            deadline: tokio::time::Instant::now() + Duration::from_secs(60),
            subagent_id: None,
        },
        responder,
    });
    assert!(screen.overlay_is_question());
    assert_eq!(
        screen.questions.len(),
        1,
        "the login's form waits behind the first"
    );
    screen.press(false);
    pump_until(&mut screen, &mut receiver, |screen| {
        screen.presses.is_empty()
    })
    .await;
    assert!(
        matches!(
            &screen.overlay,
            Some(Overlay::Elicitation(elicitation)) if elicitation.responder.prompt() == Some(run_s)
        ),
        "the run's form stays on screen"
    );
    assert!(screen.questions.is_empty(), "the login's form is withdrawn");
    assert!(
        matches!(asker.try_recv(), Ok(ElicitationResponse::Decline)),
        "the login is told its form was declined"
    );
}

/// The `/mcp` picker, answered off the screen's task, never takes the place of a question the
/// session opened meanwhile: the approval stays on screen, where nothing but the person answers it.
#[tokio::test]
async fn the_mcp_picker_landing_behind_an_approval_keeps_the_approval() {
    let (_root, mut held, snapshot, sandbox, _receiver, sender) = held_for_test().await;
    let session = held.session().id();
    let logs = meka_host::relay::RELAY.attach_screen(8);
    let mut screen = screen_for_test(
        &mut held,
        snapshot,
        sandbox,
        receiver_for_test(),
        sender,
        logs,
    );
    let prompt = PromptId(Uuid::new_v4());
    screen.prompt_opened(meka_runtime::event::Prompt {
        id: prompt,
        asked_by: session.unwrap_or_else(Uuid::new_v4),
        turn_id: None,
        opened_at: chrono::Utc::now(),
        expires_at: None,
        kind: PromptKind::Approval {
            tool_name: "shell_execute".to_string(),
            input: serde_json::json!({"command": "rm -rf build"}),
            primary_param: None,
            call: None,
        },
    });
    assert!(screen.overlay_is_question());
    // `/mcp`, typed a moment before the approval opened, answers now.
    screen.handle_ui(UiEvent::McpServers(vec![
        super::super::channel::McpServerRow {
            name: "stub".to_string(),
            state: "connected".to_string(),
        },
    ]));
    assert!(
        matches!(
            &screen.overlay,
            Some(Overlay::Panel { kind: PanelKind::Approval(request), .. }) if request.prompt == prompt
        ),
        "the approval is still on screen"
    );
}

/// An image prompt whose start is refused gives back what it took: the images and the words go
/// back to the composer, and the rows drawn for them go, here behind a turn the session opened on
/// what another client left the moment before the start reached it.
#[tokio::test]
async fn an_image_prompt_whose_start_is_refused_gives_its_images_and_words_back() {
    let gate = tokio_util::sync::CancellationToken::new();
    let (_root, mut held, snapshot, sandbox, mut receiver, sender) = held_scripted_for_test(
        true,
        "vision = true\n\n[schedule]\npoll_interval = \"30m\"\n",
        vec![vec![meka_provider::mock::MockEvent::Hold {
            gate: gate.clone(),
        }]],
        Vec::new(),
    )
    .await;
    let logs = meka_host::relay::RELAY.attach_screen(8);
    let mut screen = screen_for_test(
        &mut held,
        snapshot,
        sandbox,
        receiver_for_test(),
        sender,
        logs,
    );
    run_until_settled(&mut screen, &mut receiver, u64::MAX).await;
    let png = png_from_rgba(1, 1, vec![0, 0, 0, 255]).expect("a png");
    let source =
        meka_base::image::prepare_image_source(meka_base::image::classify_bytes(&png), &png)
            .expect("an image");
    screen.composer.attach_reading(1, "dot.png".to_string());
    screen
        .composer
        .attached(1, super::super::input::Attachment {
            source,
            label: "dot.png".to_string(),
            picture: draw::Picture::from_bytes(&png),
        });
    screen.composer.insert("LOOK_AT_THIS");
    // The session opens a turn on what another client left the moment before the screen's start
    // reaches it, which the screen has not read start yet.
    let go_on = screen.held.session().stall_for_test();
    let left = screen
        .held
        .session()
        .enqueue(meka_runtime::handle::NewInboxItem {
            class: InboxClass::Steer,
            source: Some("elsewhere".to_string()),
            body: "WAITING".to_string(),
            key: None,
        });
    screen.submit().await;
    go_on.send(()).expect("the session is stalled");
    left.await.expect("left");
    pump_until(&mut screen, &mut receiver, |screen| !screen.waits.is_owed()).await;
    gate.cancel();
    assert!(screen.composer.has_attachments(), "the image is back");
    assert_eq!(screen.composer.text(), "LOOK_AT_THIS", "and the words");
    assert_eq!(
        drawn_with(&screen, "LOOK_AT_THIS"),
        0,
        "the prompt's row went with them"
    );
}

/// Words held through an invocation's render that a press stops after it has ended start as a
/// turn of their own, and are drawn as the prompt that turn opens on.
#[tokio::test]
async fn words_held_through_a_render_stopped_after_it_ended_are_drawn() {
    let (_root, mut held, snapshot, sandbox, mut receiver, sender) = held_scripted_for_test(
        true,
        "\n[schedule]\npoll_interval = \"30m\"\n",
        vec![meka_provider::mock::text_round("ANSWERED")],
        Vec::new(),
    )
    .await;
    let logs = meka_host::relay::RELAY.attach_screen(8);
    let mut screen = screen_for_test(
        &mut held,
        snapshot,
        sandbox,
        receiver_for_test(),
        sender,
        logs,
    );
    run_until_settled(&mut screen, &mut receiver, u64::MAX).await;
    let input = TurnInput::sent(
        vec![meka_base::conversation::ContentBlock::Text {
            text: "SKILL_BODY".to_string(),
            provider_fields: None,
        }],
        Vec::new(),
    )
    .expect("words");
    screen.invoke("/skill demo".to_string(), async move { Ok(input) });
    screen.send_while_busy("HELD_WORDS".to_string());
    // The render ends and says so; the press lands before the screen takes what it said.
    let mut kept = Vec::new();
    loop {
        let event = receiver.recv().await.expect("the render answers");
        let rendered = matches!(event, UiEvent::Posted(Posted::Rendered(Some(_))));
        kept.push(event);
        if rendered {
            break;
        }
    }
    screen.press(false);
    for event in kept {
        screen.handle_ui(event);
    }
    run_until_settled(&mut screen, &mut receiver, u64::MAX).await;
    assert_eq!(drawn_with(&screen, "ANSWERED"), 1, "the words' turn ran");
    assert_eq!(
        drawn_with(&screen, "HELD_WORDS"),
        1,
        "the prompt the turn opened on is drawn"
    );
}

/// An approval's answer is drawn once the session has taken it: one that lost its race with the
/// prompt's close leaves no row saying it was given, and the hint says the question had closed.
#[tokio::test]
async fn an_answer_to_a_question_already_closed_draws_no_decision() {
    let (_root, mut held, snapshot, sandbox, mut receiver, sender) = held_for_test().await;
    let logs = meka_host::relay::RELAY.attach_screen(8);
    let mut screen = screen_for_test(
        &mut held,
        snapshot,
        sandbox,
        receiver_for_test(),
        sender,
        logs,
    );
    screen.decide(
        ApprovalRequest {
            tool_name: "file_write".to_string(),
            input: serde_json::json!({"path": "notes.txt"}),
            subagent_id: None,
            prompt: PromptId(Uuid::new_v4()),
            turn: None,
        },
        ApprovalDecision::Allow,
    );
    pump_until(&mut screen, &mut receiver, |screen| screen.hint.is_some()).await;
    assert_eq!(
        drawn_with(&screen, "file_write"),
        0,
        "no row says the call was allowed"
    );
}

/// While the screen waits on something of its own and no turn runs, a refusal names what it waits
/// on, never a turn: a command the holder answers, and an image sent with a prompt.
#[tokio::test]
async fn a_refusal_while_the_screen_waits_on_its_own_names_no_turn() {
    let (_root, mut held, snapshot, sandbox, _receiver, sender) = held_for_test().await;
    let logs = meka_host::relay::RELAY.attach_screen(8);
    let mut screen = screen_for_test(
        &mut held,
        snapshot,
        sandbox,
        receiver_for_test(),
        sender,
        logs,
    );
    // Its answer is never handed to the screen here, which waits on it from now on.
    screen.run_command_line("/usage".to_string()).await;
    assert!(screen.waits.is_owed() && screen.waits.flight.is_none());
    screen.run_command_line("/status".to_string()).await;
    let refused = panel_shows(&mut screen);
    assert!(
        refused.contains("`/usage`") && !refused.contains("turn"),
        "{refused}"
    );
    screen.close_overlay();
    let png = png_from_rgba(1, 1, vec![0, 0, 0, 255]).expect("a png");
    let source =
        meka_base::image::prepare_image_source(meka_base::image::classify_bytes(&png), &png)
            .expect("an image");
    screen.composer.attach_reading(1, "dot.png".to_string());
    screen
        .composer
        .attached(1, super::super::input::Attachment {
            source,
            label: "dot.png".to_string(),
            picture: draw::Picture::from_bytes(&png),
        });
    screen.submit().await;
    let refused = panel_shows(&mut screen);
    assert!(
        refused.contains("`/usage`") && !refused.contains("turn"),
        "{refused}"
    );
}

/// The screen takes the terminal before it starts anything: one that cannot take it fails with
/// that, and the turn its opening prompt would have opened is never started.
#[tokio::test]
async fn a_screen_that_cannot_take_the_terminal_starts_no_turn() {
    let gate = tokio_util::sync::CancellationToken::new();
    let (_root, mut held, snapshot, sandbox, _receiver, sender) = held_scripted_for_test(
        false,
        "",
        vec![vec![meka_provider::mock::MockEvent::Hold {
            gate: gate.clone(),
        }]],
        Vec::new(),
    )
    .await;
    let logs = meka_host::relay::RELAY.attach_screen(8);
    let mut launch = launch_for_test(snapshot, sandbox, receiver_for_test(), sender, logs);
    launch.opening = Some(Typed::Words("go".to_string()));
    let (_send, mut interruptions) = Interruptions::for_test();
    let ran = run_screen_on(launch, &mut held, &mut interruptions, |_| {
        Err(std::io::Error::other("no terminal"))
    })
    .await;
    assert!(ran.is_err(), "the failure is the screen's");
    let status = held.session().status().await.expect("the session answers");
    gate.cancel();
    assert_eq!(
        status.state,
        meka_runtime::event::SessionState::Idle,
        "no turn was started"
    );
}

/// Attach a one-pixel image to the composer, read: the picture the composer draws of it.
fn attach_a_dot(screen: &mut Screen<'_>) -> draw::Picture {
    let png = png_from_rgba(1, 1, vec![0, 0, 0, 255]).expect("a png");
    let source =
        meka_base::image::prepare_image_source(meka_base::image::classify_bytes(&png), &png)
            .expect("an image");
    let picture = draw::Picture::from_bytes(&png);
    screen.composer.attach_reading(1, "dot.png".to_string());
    screen
        .composer
        .attached(1, super::super::input::Attachment {
            source,
            label: "dot.png".to_string(),
            picture: picture.clone(),
        });
    picture
}

/// Whether `event` is the session's read of a turn's start.
fn reads_a_turn_start(event: &UiEvent) -> bool {
    matches!(
        event,
        UiEvent::Posted(Posted::Read { read: Read::Event(event), .. })
            if matches!(&**event, SessionEvent::Turn(TurnEvent::Started(_)))
    )
}

/// A screen holding a stored session that reads images, whose turns `rounds` answer, with the
/// skill `demo` installed, its opening read taken.
async fn invoking_for_test(
    rounds: Vec<Vec<meka_provider::mock::MockEvent>>,
) -> (
    tempfile::TempDir,
    Held,
    Box<Snapshot>,
    meka_base::sandbox::SandboxState,
    tokio::sync::mpsc::UnboundedReceiver<UiEvent>,
    UiSender,
) {
    let held = held_scripted_for_test(
        true,
        "vision = true\n\n[schedule]\npoll_interval = \"30m\"\n",
        rounds,
        Vec::new(),
    )
    .await;
    held.1
        .runtime()
        .skills()
        .write(meka_base::skills::SkillWrite::Fields {
            name: "demo".to_string(),
            description: Some("A demo.".to_string()),
            priority: None,
            body: Some("Steps.".to_string()),
            author: None,
        })
        .await
        .expect("the skill is written");
    held
}

/// What an invocation sent with images took from the composer comes back when its start is
/// refused, as a prompt's does, whichever the screen hears first of the refusal and the start of
/// the turn that took the invocation's place: here one the session opened on what another client
/// left the moment before.
#[tokio::test]
async fn an_invocation_whose_start_is_refused_gives_its_images_and_words_back() {
    for start_read_first in [true, false] {
        let gate = tokio_util::sync::CancellationToken::new();
        let (_root, mut held, snapshot, sandbox, mut receiver, sender) =
            invoking_for_test(vec![vec![meka_provider::mock::MockEvent::Hold {
                gate: gate.clone(),
            }]])
            .await;
        let logs = meka_host::relay::RELAY.attach_screen(8);
        let mut screen = screen_for_test(
            &mut held,
            snapshot,
            sandbox,
            receiver_for_test(),
            sender,
            logs,
        );
        run_until_settled(&mut screen, &mut receiver, u64::MAX).await;
        attach_a_dot(&mut screen);
        screen.composer.insert("/skill demo look");
        screen.submit().await;
        let mut rendered = Vec::new();
        while !rendered
            .iter()
            .any(|event| matches!(event, UiEvent::Posted(Posted::Rendered(Some(_)))))
        {
            rendered.push(receiver.recv().await.expect("the render answers"));
        }
        // The session opens a turn on what another client left the moment before the start the
        // render's end asks reaches it.
        let go_on = screen.held.session().stall_for_test();
        let left = screen
            .held
            .session()
            .enqueue(meka_runtime::handle::NewInboxItem {
                class: InboxClass::Steer,
                source: Some("elsewhere".to_string()),
                body: "WAITING".to_string(),
                key: None,
            });
        for event in rendered {
            screen.handle_ui(event);
        }
        go_on.send(()).expect("the session is stalled");
        left.await.expect("left");
        // The start's answer and the session's reads come on two tasks, in either order.
        let (mut reads, mut answers) = (Vec::new(), Vec::new());
        let (mut started, mut refused, mut done) = (false, false, false);
        while !(started && refused && done) {
            let event = receiver.recv().await.expect("the holder answers");
            started |= reads_a_turn_start(&event);
            refused |= matches!(event, UiEvent::Posted(Posted::StartRefused));
            done |= refused && matches!(event, UiEvent::Posted(Posted::Done));
            match &event {
                UiEvent::Posted(Posted::Read { .. }) => reads.push(event),
                _ => answers.push(event),
            }
        }
        let (first, then) = match start_read_first {
            true => (reads, answers),
            false => (answers, reads),
        };
        for event in first.into_iter().chain(then) {
            screen.handle_ui(event);
        }
        gate.cancel();
        assert!(
            screen.composer.has_attachments(),
            "the image is back, the turn's start read first: {start_read_first}"
        );
        assert_eq!(
            screen.composer.text(),
            "/skill demo look",
            "and the line, the turn's start read first: {start_read_first}"
        );
    }
}

/// An invocation sent with images whose render is refused gives back what it took at once, ahead
/// of the turn the words said during the render open.
#[tokio::test]
async fn an_invocation_whose_render_is_refused_gives_its_images_and_words_back() {
    let (_root, mut held, snapshot, sandbox, mut receiver, sender) =
        invoking_for_test(vec![meka_provider::mock::text_round("Answered.")]).await;
    let logs = meka_host::relay::RELAY.attach_screen(8);
    let mut screen = screen_for_test(
        &mut held,
        snapshot,
        sandbox,
        receiver_for_test(),
        sender,
        logs,
    );
    run_until_settled(&mut screen, &mut receiver, u64::MAX).await;
    attach_a_dot(&mut screen);
    screen.composer.insert("/skill missing look");
    screen.submit().await;
    screen.send_while_busy("HELD_WORDS".to_string());
    run_until_settled(&mut screen, &mut receiver, u64::MAX).await;
    assert_eq!(
        drawn_with(&screen, "Answered."),
        1,
        "the held words' turn ran"
    );
    assert!(screen.composer.has_attachments(), "the image is back");
    assert_eq!(
        screen.composer.text(),
        "/skill missing look",
        "and the line"
    );
}

/// An invocation's images are drawn on its turn's opening as the composer drew them, whether the
/// screen hears its start admitted before or after it reads the turn's start, and none comes back.
#[tokio::test]
async fn an_admitted_invocation_s_images_are_drawn_on_its_opening() {
    for admitted_first in [true, false] {
        let (_root, mut held, snapshot, sandbox, mut receiver, sender) =
            invoking_for_test(vec![meka_provider::mock::text_round("Looked.")]).await;
        let logs = meka_host::relay::RELAY.attach_screen(8);
        let mut screen = screen_for_test(
            &mut held,
            snapshot,
            sandbox,
            receiver_for_test(),
            sender,
            logs,
        );
        run_until_settled(&mut screen, &mut receiver, u64::MAX).await;
        let picture = attach_a_dot(&mut screen);
        screen.composer.insert("/skill demo look");
        screen.submit().await;
        let mut rendered = false;
        while !rendered {
            let event = receiver.recv().await.expect("the render answers");
            rendered = matches!(event, UiEvent::Posted(Posted::Rendered(Some(_))));
            screen.handle_ui(event);
        }
        // The start's answer and the session's reads come on two tasks, in either order.
        let (mut reads, mut answers) = (Vec::new(), Vec::new());
        let (mut ended, mut admitted, mut done) = (false, false, false);
        while !(ended && done) {
            let event = receiver.recv().await.expect("the holder answers");
            ended |= matches!(
                &event,
                UiEvent::Posted(Posted::Read { read: Read::Event(event), .. })
                    if matches!(&**event, SessionEvent::Turn(TurnEvent::Ended(_)))
            );
            done |= admitted && matches!(event, UiEvent::Posted(Posted::Done));
            admitted |= matches!(event, UiEvent::Posted(Posted::Admitted(_)));
            match &event {
                UiEvent::Posted(Posted::Read { .. }) => reads.push(event),
                _ => answers.push(event),
            }
        }
        let (first, then) = match admitted_first {
            true => (answers, reads),
            false => (reads, answers),
        };
        for event in first.into_iter().chain(then) {
            screen.handle_ui(event);
        }
        run_until_settled(&mut screen, &mut receiver, u64::MAX).await;
        assert!(
            screen
                .launch
                .transcript
                .drawn()
                .any(|entry| entry.item == Item::Image(picture.clone())),
            "the opening draws the picture, admitted first: {admitted_first}"
        );
        assert!(
            !screen.composer.has_attachments(),
            "nothing comes back, admitted first: {admitted_first}"
        );
    }
}

/// Hand the screen what reaches its channel until `done` holds of it.
async fn pump_until(
    screen: &mut Screen<'_>,
    receiver: &mut tokio::sync::mpsc::UnboundedReceiver<UiEvent>,
    done: impl Fn(&Screen<'_>) -> bool,
) {
    while !done(screen) {
        let event = receiver.recv().await.expect("the screen's channel");
        screen.handle_ui(event);
    }
}

/// A tool that asks for an approval once `go` is told, and keeps the answer it is given.
struct Asker {
    name: &'static str,
    go: tokio::sync::Notify,
    answered: std::sync::Mutex<Option<meka_base::ports::PermissionOutcome>>,
}

impl Asker {
    fn new(name: &'static str) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            name,
            go: tokio::sync::Notify::new(),
            answered: std::sync::Mutex::new(None),
        })
    }
}

#[async_trait::async_trait]
impl meka_tools::Tool for Asker {
    fn definition(&self) -> meka_provider::ToolDefinition {
        meka_provider::ToolDefinition {
            name: self.name.to_string(),
            description: "Ask.".to_string(),
            parameters: serde_json::json!({"type": "object", "properties": {}}),
            ..Default::default()
        }
    }

    fn required_permission(&self) -> meka_base::permission::Permission {
        meka_base::permission::Permission::Read
    }

    async fn execute(
        &self,
        _input: serde_json::Value,
        context: meka_tools::ToolContext,
    ) -> meka_base::error::Result<meka_tools::ToolOutput> {
        self.go.notified().await;
        let outcome = context
            .asks
            .approve(meka_base::ports::PermissionRequest {
                tool_name: format!("{}_call", self.name),
                primary_param: None,
                input: serde_json::json!({"command": "make release"}),
                cancellation: context.cancellation.clone(),
                tool_call: None,
            })
            .await;
        *self.answered.lock().expect("the answer") = Some(outcome);
        Err(meka_base::error::MekaError::Interrupted)
    }
}

/// The first press of a turn stops the turn and leaves the background work running, as the
/// ladder's first rung says: an approval a background run asked, waiting behind the turn's own and
/// never shown, is not answered for the person by the press aimed at the turn, and is put to them
/// once the turn's is gone.
#[tokio::test]
async fn a_press_aimed_at_the_turn_leaves_a_background_run_s_approval_unanswered() {
    let gate = tokio_util::sync::CancellationToken::new();
    let background = Asker::new("background_asker");
    let inline = Asker::new("turn_asker");
    let rounds = vec![
        meka_agent::testing::tool_round(vec![meka_agent::testing::call(
            "c1",
            "background_asker",
            serde_json::json!({"background": true}),
        )]),
        meka_provider::mock::text_round("Started."),
        meka_agent::testing::tool_round(vec![meka_agent::testing::call(
            "c2",
            "turn_asker",
            serde_json::json!({}),
        )]),
        vec![meka_provider::mock::MockEvent::Hold { gate: gate.clone() }],
    ];
    let tools: Vec<std::sync::Arc<dyn meka_tools::Tool>> = vec![
        std::sync::Arc::new(meka_tools::DetachableForTest(
            std::sync::Arc::clone(&background) as std::sync::Arc<dyn meka_tools::Tool>,
        )),
        std::sync::Arc::clone(&inline) as std::sync::Arc<dyn meka_tools::Tool>,
    ];
    let (_root, mut held, snapshot, sandbox, mut receiver, sender) = held_scripted_for_test(
        false,
        "\n[permissions]\ndefault = \"read\"\nenabled = [\"read\"]\n\n[background]\nenabled = \
         true\n\n[schedule]\npoll_interval = \"30m\"\n",
        rounds,
        tools,
    )
    .await;
    let logs = meka_host::relay::RELAY.attach_screen(8);
    let mut screen = screen_for_test(
        &mut held,
        snapshot,
        sandbox,
        receiver_for_test(),
        sender,
        logs,
    );
    run_until_settled(&mut screen, &mut receiver, u64::MAX).await;
    // A turn that sends the background asker off, and ends with its run still to ask.
    screen.start(Typed::Words("first".to_string()));
    pump_until(&mut screen, &mut receiver, |screen| !screen.is_busy()).await;
    // The next turn asks; its approval is on screen.
    screen.start(Typed::Words("second".to_string()));
    inline.go.notify_one();
    pump_until(&mut screen, &mut receiver, |screen| {
        screen.overlay_is_question()
    })
    .await;
    // The run asks now: its approval waits behind the turn's.
    background.go.notify_one();
    pump_until(&mut screen, &mut receiver, |screen| {
        screen.questions.len() == 1
    })
    .await;
    screen.press(false);
    pump_until(&mut screen, &mut receiver, |screen| {
        screen.presses.is_empty() && !screen.is_busy()
    })
    .await;
    gate.cancel();
    screen.open_pending_question();
    assert!(
        matches!(
            &screen.overlay,
            Some(Overlay::Panel { kind: PanelKind::Approval(request), .. })
                if request.tool_name == "background_asker_call"
        ),
        "the run's approval is put to the person"
    );
    screen
        .held
        .session()
        .status()
        .await
        .expect("the session answers");
    assert_eq!(
        screen.held.session().live().prompts_open,
        1,
        "the run's approval was answered: {:?}",
        background.answered.lock().expect("the answer")
    );
}

/// The words of every row the screen draws that `text` is in, of whatever kind.
fn drawn_with(screen: &Screen<'_>, text: &str) -> usize {
    screen
        .launch
        .transcript
        .drawn()
        .filter(|entry| format!("{:?}", entry.item).contains(text))
        .count()
}

/// Hand the screen what reaches its channel until it waits on nothing and reads nothing whole,
/// keeping back what lands for the whole read of `generation`, which is handed back.
async fn run_until_settled(
    screen: &mut Screen<'_>,
    receiver: &mut tokio::sync::mpsc::UnboundedReceiver<UiEvent>,
    generation: u64,
) -> Option<UiEvent> {
    let mut kept = None;
    while screen.is_busy() || screen.reading.is_some() {
        match receiver.recv().await {
            Some(
                event @ UiEvent::Reloaded {
                    generation: read, ..
                },
            ) if read == generation => {
                kept = Some(event);
            }
            Some(event) => screen.handle_ui(event),
            None => panic!("the screen's channel closed"),
        }
    }
    kept
}

/// A switch that ends while the opening read is still on its way leaves behind what the session
/// left said meanwhile: none of it is drawn on the session moved to.
#[tokio::test]
async fn a_switch_ended_during_the_opening_read_draws_nothing_of_the_session_left() {
    let (_root, mut held, snapshot, sandbox, mut receiver, sender) = held_on_for_test(true).await;
    let store = held.runtime().store_for_test();
    let other = store
        .create_session(None, "mock".to_string())
        .await
        .expect("a session");
    store
        .save_event_marking_inbox(
            other,
            &meka_base::conversation::Event::Append(meka_base::conversation::Message::user(
                "SAID_ELSEWHERE",
            )),
            &[],
            None,
        )
        .await
        .expect("a prompt saved");
    let generation = held.generation();
    let logs = meka_host::relay::RELAY.attach_screen(8);
    let mut screen = screen_for_test(
        &mut held,
        snapshot,
        sandbox,
        receiver_for_test(),
        sender,
        logs,
    );
    let opening = screen.history_generation;
    screen.take_posted(Posted::Read {
        generation,
        read: Read::Note("SAID_BY_THE_SESSION_LEFT".to_string()),
    });
    screen.switch(SwitchTo::Resume(other.to_string()));
    let opened = run_until_settled(&mut screen, &mut receiver, opening).await;
    if let Some(opened) = opened {
        screen.handle_ui(opened);
    }
    assert_eq!(drawn_with(&screen, "SAID_ELSEWHERE"), 1, "the move landed");
    assert_eq!(drawn_with(&screen, "SAID_BY_THE_SESSION_LEFT"), 0);
}

/// A rewind and a turn's rows, all told while the opening read is on its way, wait behind the
/// read the rewind asks for in its turn: the turn's rows are drawn once both reads have landed,
/// and once.
#[tokio::test]
async fn a_rewind_and_a_turn_behind_the_opening_read_leave_the_turn_drawn_once() {
    let (_root, mut held, snapshot, sandbox, mut receiver, sender) = held_on_for_test(true).await;
    let end = history_end(&snapshot).unwrap_or_default();
    let generation = held.generation();
    let logs = meka_host::relay::RELAY.attach_screen(8);
    let mut screen = screen_for_test(
        &mut held,
        snapshot,
        sandbox,
        receiver_for_test(),
        sender,
        logs,
    );
    let told = |event| Posted::Read {
        generation,
        read: Read::Event(std::sync::Arc::new(event)),
    };
    screen.take_posted(told(SessionEvent::HistoryChanged {
        position: RowPosition(end),
        because: HistoryChange::Rewound,
    }));
    let turn = Uuid::new_v4();
    screen.take_posted(told(SessionEvent::Recorded(Recorded {
        position: RowPosition(end + 1),
        turn_id: Some(turn),
        written_in: Some(turn),
        at: chrono::Utc::now(),
        row: Row::Message {
            body: std::sync::Arc::new(meka_base::conversation::Message::assistant_text(
                "SAID_BY_THE_TURN",
            )),
            reply: None,
        },
        preview: None,
    })));
    assert!(
        run_until_settled(&mut screen, &mut receiver, u64::MAX)
            .await
            .is_none()
    );
    assert_eq!(drawn_with(&screen, "SAID_BY_THE_TURN"), 1);
}

/// The status row counts the work the session it attached to was doing once the opening read has
/// landed, with nothing told after it.
#[tokio::test]
async fn the_work_at_attach_is_counted_once_the_opening_read_lands() {
    let (_root, mut held, mut snapshot, sandbox, mut receiver, sender) =
        held_on_for_test(true).await;
    snapshot.children_at_work = vec![Uuid::new_v4()];
    let logs = meka_host::relay::RELAY.attach_screen(8);
    let mut screen = screen_for_test(
        &mut held,
        snapshot,
        sandbox,
        receiver_for_test(),
        sender,
        logs,
    );
    assert!(
        run_until_settled(&mut screen, &mut receiver, u64::MAX)
            .await
            .is_none()
    );
    assert_eq!(screen.work.subagents, 1);
}

/// An item a whole read drew waiting is drawn once when the words' `Queued` comes behind it, as
/// Enter during a read under way and the words held through a switch both have it come.
#[tokio::test]
async fn a_followup_a_whole_read_drew_is_drawn_once_when_its_queued_comes_behind() {
    let (_root, mut held, snapshot, sandbox, _receiver, sender) = held_on_for_test(true).await;
    let session = held.session().id().expect("a stored session");
    let end = history_end(&snapshot);
    let logs = meka_host::relay::RELAY.attach_screen(8);
    let mut screen = screen_for_test(
        &mut held,
        snapshot,
        sandbox,
        receiver_for_test(),
        sender,
        logs,
    );
    let item = meka_base::inbox::InboxItem {
        id: Uuid::new_v4(),
        session_id: session,
        class: InboxClass::Followup,
        origin: meka_base::inbox::InboxOrigin::Sent {
            source: Some("terminal".to_string()),
        },
        body: "WAITING_WORDS".to_string(),
        created_at: chrono::Utc::now(),
        attempts: 0,
        not_before: None,
        last_error: None,
        appended_at: None,
        delivered_at: None,
        withdrawn_at: None,
        failure: None,
    };
    let generation = screen.history_generation;
    screen.handle_ui(UiEvent::Reloaded {
        log_end: end,
        page: empty_page(),
        turns: Vec::new(),
        tasks: Vec::new(),
        pictures: std::collections::HashMap::new(),
        waiting: vec![item.clone()],
        generation,
    });
    assert_eq!(drawn_with(&screen, "WAITING_WORDS"), 1, "drawn waiting");
    screen.take_posted(Posted::Queued(Box::new(item)));
    assert_eq!(drawn_with(&screen, "WAITING_WORDS"), 1);
}

/// What a login says as it ends with its form still up is what the screen shows once the next
/// tick has passed: the form closes for the sentence, and is not said to be withdrawn.
#[tokio::test]
async fn a_login_that_lapses_with_its_form_up_leaves_its_sentence_on_screen() {
    let (_root, mut held, snapshot, sandbox, _receiver, sender) = held_for_test().await;
    let logs = meka_host::relay::RELAY.attach_screen(8);
    let mut screen = screen_for_test(
        &mut held,
        snapshot,
        sandbox,
        receiver_for_test(),
        sender,
        logs,
    );
    let (responder, asker) = tokio::sync::oneshot::channel();
    screen.handle_ui(UiEvent::LoginQuestion {
        prompt: ElicitationPrompt {
            server_name: "stub".to_string(),
            kind: ElicitationKind::Form {
                schema: serde_json::json!({"properties": {"callback_url": {"type": "string"}}}),
            },
            message: "To authorize, open this URL in your browser".to_string(),
            deadline: tokio::time::Instant::now() + Duration::from_secs(60),
            subagent_id: None,
        },
        responder,
    });
    assert!(screen.overlay_is_question());
    // The login lapsed: its flow, and the form's answer with it, are gone.
    drop(asker);
    for posted in super::super::commands::login_ended("stub", meka_runtime::login::LoginEnd::Lapsed)
    {
        screen.take_posted(posted);
    }
    screen.withdraw_stopped_questions();
    assert!(
        screen
            .hint
            .as_ref()
            .is_none_or(|(hint, _)| hint != QUESTION_WITHDRAWN_HINT),
        "{:?}",
        screen.hint
    );
    let Some(Overlay::Panel {
        panel,
        kind: PanelKind::Info,
    }) = screen.overlay.as_mut()
    else {
        panic!("the sentence is a panel");
    };
    let mut terminal =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 8)).expect("a terminal");
    terminal
        .draw(|frame| panel.draw(frame, frame.area()))
        .expect("drawn");
    let shown: String = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(ratatui::buffer::Cell::symbol)
        .collect();
    assert!(
        shown.contains("Login to 'stub' was not completed in time"),
        "{shown}"
    );
}

/// A command the holder answers keeps the screen busy until its `Done` is taken, and leaves it
/// free after: a `/compact` or a `/rewind` typed meanwhile would meet the busy refusal.
#[tokio::test]
async fn a_command_the_holder_answers_keeps_the_screen_busy_until_its_done() {
    let (_root, mut held, snapshot, sandbox, mut receiver, sender) = held_for_test().await;
    let logs = meka_host::relay::RELAY.attach_screen(8);
    let mut screen = screen_for_test(
        &mut held,
        snapshot,
        sandbox,
        receiver_for_test(),
        sender,
        logs,
    );
    screen.ask_command(SlashCommand::Status, "/status".to_string());
    loop {
        assert!(screen.is_busy(), "busy until the Done is taken");
        let event = receiver.recv().await.expect("the holder answers");
        let done = matches!(event, UiEvent::Posted(Posted::Done));
        screen.handle_ui(event);
        if done {
            break;
        }
    }
    assert!(!screen.is_busy());
}

/// While a turn runs, a command the holder answers is asked of the session, which refuses what
/// waits for it to be idle, and a change of session or an invocation is refused as it is typed;
/// while the holder owes the screen an answer, every one of them is.
#[tokio::test]
async fn a_turn_in_flight_refuses_a_switch_and_an_invocation_as_typed_and_nothing_else() {
    let (_root, mut held, snapshot, sandbox, _receiver, sender) = held_for_test().await;
    let logs = meka_host::relay::RELAY.attach_screen(8);
    let mut screen = screen_for_test(
        &mut held,
        snapshot,
        sandbox,
        receiver_for_test(),
        sender,
        logs,
    );
    let command = |line: &str| {
        let command = parse_slash_command(line).expect("a command");
        assert_eq!(command.answered_by(), Answerer::Host, "{line}");
        command
    };
    let asked = [
        "/status",
        "/usage",
        "/mcp",
        "/rewind",
        "/compact",
        "/export",
        "/remove other",
        "/cd /",
        "/profile other",
    ];
    let held_back = ["/resume other", "/fork", "/skill demo", "/mcp stub:greet"];
    for line in asked.iter().chain(&held_back) {
        assert!(!screen.is_refused_now(&command(line)), "idle: {line}");
    }
    screen.waits.started(Uuid::new_v4());
    for line in asked {
        assert!(!screen.is_refused_now(&command(line)), "mid-turn: {line}");
    }
    for line in held_back {
        assert!(screen.is_refused_now(&command(line)), "mid-turn: {line}");
    }
    screen.waits.asked();
    for line in asked.iter().chain(&held_back) {
        assert!(screen.is_refused_now(&command(line)), "owed a Done: {line}");
    }
}

/// `/task cancel` of a task that has finished says it had already finished, and not that it is
/// canceling it.
#[tokio::test]
async fn a_cancel_of_a_finished_task_says_it_had_already_finished() {
    let (_root, mut held, snapshot, sandbox, _receiver, sender) = held_on_for_test(true).await;
    let session = held.session().id().expect("a stored session");
    let tasks = held.runtime().store_for_test().background_store();
    let task = meka_base::task::BackgroundTask {
        id: Uuid::new_v4().to_string(),
        session_id: session,
        tool: "shell_execute".to_string(),
        label: "cargo test".to_string(),
        status: meka_base::task::TaskStatus::Running,
        outcome: None,
        scratchpad_entry: None,
        started_at: chrono::Utc::now(),
        finished_at: None,
        announced_at: None,
        delivered_at: None,
        subagent_id: None,
    };
    tasks
        .start_background_task(&task)
        .await
        .expect("a task started");
    tasks
        .finish_background_task(
            &task.id,
            meka_base::task::TaskStatus::Completed,
            Some("ok".to_string()),
            None,
        )
        .await
        .expect("the task finished");
    let logs = meka_host::relay::RELAY.attach_screen(8);
    let mut screen = screen_for_test(
        &mut held,
        snapshot,
        sandbox,
        receiver_for_test(),
        sender,
        logs,
    );
    screen.cancel_tasks(session, Some(task.id.clone())).await;
    assert_eq!(drawn_with(&screen, "had already finished"), 1);
    assert_eq!(drawn_with(&screen, "Canceling"), 0);
}

/// What the panel open on `screen` draws, its rows run together.
fn panel_shows(screen: &mut Screen<'_>) -> String {
    let Some(Overlay::Panel { panel, .. }) = screen.overlay.as_mut() else {
        panic!("a panel is open");
    };
    let mut terminal =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 8)).expect("a terminal");
    terminal
        .draw(|frame| panel.draw(frame, frame.area()))
        .expect("drawn");
    terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(ratatui::buffer::Cell::symbol)
        .collect()
}

/// The choice the cursor of the `/pin` picker open on `screen` is on; none with no such picker.
fn pin_picked(screen: &Screen<'_>) -> Option<usize> {
    match &screen.overlay {
        Some(Overlay::Panel {
            panel,
            kind: PanelKind::Pin,
        }) => panel.picked(),
        _ => None,
    }
}

/// `/pin` with a word sets the pin of the session held and says so, and a bare `/pin` is a picker
/// whose cursor is on the pin as it stands; any other word is refused in `/approvals`'s sentence.
#[tokio::test]
async fn a_pin_is_set_and_said_and_its_picker_opens_on_the_pin() {
    let (_root, mut held, snapshot, sandbox, mut receiver, sender) = held_on_for_test(true).await;
    let logs = meka_host::relay::RELAY.attach_screen(8);
    let mut screen = screen_for_test(
        &mut held,
        snapshot,
        sandbox,
        receiver_for_test(),
        sender,
        logs,
    );
    screen
        .answer_locally(SlashCommand::Pin(Some("maybe".to_string())))
        .await;
    let shown = panel_shows(&mut screen);
    assert!(
        shown.contains("'maybe' is not a setting: `/pin` takes on or off"),
        "{shown}"
    );
    screen.close_overlay();
    screen.answer_locally(SlashCommand::Pin(None)).await;
    assert_eq!(pin_picked(&screen), Some(1), "off, as the pin stands");
    screen.close_overlay();
    screen
        .answer_locally(SlashCommand::Pin(Some("on".to_string())))
        .await;
    loop {
        let event = receiver.recv().await.expect("the pin is answered");
        let answered = matches!(event, UiEvent::Posted(Posted::Item(_) | Posted::Reply(_)));
        screen.handle_ui(event);
        if answered {
            break;
        }
    }
    assert_eq!(drawn_with(&screen, "Pin set to: on"), 1);
    screen.answer_locally(SlashCommand::Pin(None)).await;
    assert_eq!(pin_picked(&screen), Some(0), "on, as the pin now stands");
}

/// A pin asked of a session with no row yet is refused as a title is.
#[tokio::test]
async fn a_pin_before_the_session_has_a_row_is_refused_as_a_title_is() {
    let (_root, mut held, snapshot, sandbox, _receiver, sender) = held_for_test().await;
    let logs = meka_host::relay::RELAY.attach_screen(8);
    let mut screen = screen_for_test(
        &mut held,
        snapshot,
        sandbox,
        receiver_for_test(),
        sender,
        logs,
    );
    screen
        .answer_locally(SlashCommand::Pin(Some("on".to_string())))
        .await;
    let shown = panel_shows(&mut screen);
    assert!(shown.contains("No active session yet"), "{shown}");
}

/// What the holder answers `/import` with, `file` read from `directory`: the words of each reply
/// and each note.
async fn import_answered(
    held: &Held,
    sender: &UiSender,
    directory: &Path,
    file: Option<&str>,
) -> Vec<String> {
    holder_says(
        held,
        sender,
        directory,
        SlashCommand::Import(file.map(str::to_string)),
    )
    .await
}

/// What the holder answers `command` with on the session `held`, whose directory is `directory`:
/// the words of each reply and each note.
async fn holder_says(
    held: &Held,
    sender: &UiSender,
    directory: &Path,
    command: SlashCommand,
) -> Vec<String> {
    super::super::commands::answer(command, super::super::commands::Asking {
        runtime: held.runtime().clone(),
        session: held.session().clone(),
        sender: sender.clone(),
        launch_cwd: directory.to_path_buf(),
        directory: directory.to_path_buf(),
    })
    .await
    .into_iter()
    .map(|posted| match posted {
        Posted::Reply(text) => text,
        Posted::Item(item) => match *item {
            Item::Notice { text, .. } => text,
            other => panic!("a command notes what it did: {other:?}"),
        },
        _ => panic!("a command replies or notes"),
    })
    .collect()
}

/// `/remove <session>` removes another stored session, named by a prefix, says so with its whole
/// id, and leaves the screen on its session. The session on screen is refused, by its whole id and
/// by a prefix, and stays stored; an unknown prefix is refused as `/resume` refuses it, and a bare
/// `/remove` says what it takes.
#[tokio::test]
async fn a_remove_takes_another_session_and_refuses_the_one_on_screen() {
    let (root, held, _snapshot, _sandbox, _receiver, sender) = held_on_for_test(true).await;
    let session = held.session().id().expect("a stored session");
    let other = held
        .runtime()
        .store_for_test()
        .create_session(None, "mock".to_string())
        .await
        .expect("another session");
    let says = async |words: Option<String>| {
        holder_says(&held, &sender, root.path(), SlashCommand::Remove(words)).await
    };
    let prefix = |id: Uuid| id.to_string()[..8].to_string();

    assert_eq!(says(None).await, ["/remove takes a session"]);
    let unknown = held
        .runtime()
        .resolve("zzzz")
        .await
        .expect_err("no session matches");
    assert_eq!(says(Some("zzzz".to_string())).await, [
        super::super::held::refusal(&unknown, "/resume").expect("a refusal said")
    ]);
    for own in [session.to_string(), prefix(session)] {
        assert_eq!(
            says(Some(own.clone())).await,
            ["Cannot remove the active session"],
            "{own}"
        );
    }
    held.runtime()
        .catalog()
        .show(session)
        .await
        .expect("the session on screen is stored still");

    assert_eq!(says(Some(prefix(other))).await, [format!(
        "Removed session {other}"
    )]);
    assert!(
        matches!(
            held.runtime().catalog().show(other).await,
            Err(meka_base::error::MekaError::SessionNotFound(id)) if id == other
        ),
        "the other session's row is gone"
    );
    assert_eq!(held.session().id(), Some(session), "the screen stays");
}

/// `/import <file>` reads the archive from the session's directory and imports it, saying how
/// many sessions it wrote and how to resume the root from the screen, and stays on its session; a
/// tilde spells home and an absolute path is read as given. A bare `/import` says what it takes; a
/// file that cannot be read, one that is not an archive and one the catalog refuses are refused in
/// the words `meka session import` says them in.
#[tokio::test]
async fn an_import_says_what_it_wrote_and_a_bad_file_is_refused_in_the_shell_s_words() {
    let (root, held, _snapshot, _sandbox, _receiver, sender) = held_on_for_test(true).await;
    let session = held.session().id().expect("a stored session");
    let archive = held
        .runtime()
        .catalog()
        .export(session)
        .await
        .expect("an archive");
    let mut archive = serde_json::to_value(&archive).expect("an archive as JSON");
    std::fs::write(root.path().join("archive.json"), archive.to_string()).expect("written");
    std::fs::write(root.path().join("notes.txt"), "not an archive").expect("written");
    archive["sessions"][0]["profile"] = "gone".into();
    std::fs::write(root.path().join("elsewhere.json"), archive.to_string()).expect("written");
    // Named for this run alone, so nothing under the home directory is there to be read.
    let unique = format!("{}.json", Uuid::new_v4());
    let at_home = meka_base::paths::expand_user_path("~")
        .expect("a home directory")
        .join(&unique);
    let tilde = format!("~/{unique}");
    let other = tempfile::tempdir().expect("a directory beside the session's");
    let absolute = other.path().join("missing.json");
    let answered = async |file| import_answered(&held, &sender, root.path(), file).await;

    assert_eq!(answered(None).await, ["/import takes a file"]);
    let missing = root.path().join("missing.json");
    let unread = std::fs::read_to_string(&missing).expect_err("no such file");
    assert_eq!(answered(Some("missing.json")).await, [format!(
        "failed to read '{}': {unread}",
        missing.display()
    )]);
    let unread = std::fs::read_to_string(&at_home).expect_err("no such file");
    assert_eq!(
        answered(Some(&tilde)).await,
        [format!("failed to read '{}': {unread}", at_home.display())],
        "a tilde spells home, not a directory in the session's"
    );
    let unread = std::fs::read_to_string(&absolute).expect_err("no such file");
    assert_eq!(
        answered(absolute.to_str()).await,
        [format!("failed to read '{}': {unread}", absolute.display())],
        "an absolute path is read as given"
    );
    let unparsed = meka_runtime::catalog::parse_session_export(b"not an archive")
        .err()
        .expect("not an archive");
    assert_eq!(answered(Some("notes.txt")).await, [unparsed.to_string()]);
    let refused = answered(Some("elsewhere.json")).await;
    assert!(
        refused.len() == 1
            && refused[0].contains("'gone'")
            && refused[0].ends_with("so import it with `meka --profile <name> session import`"),
        "{refused:?}"
    );

    let said = answered(Some("archive.json")).await;
    let root_id = said
        .first()
        .and_then(|said| said.strip_prefix("Imported 1 session(s); resume the root with `/resume "))
        .and_then(|rest| rest.strip_suffix('`'))
        .and_then(|id| Uuid::parse_str(id).ok());
    let Some(root_id) = root_id else {
        panic!("the import says what it wrote: {said:?}");
    };
    held.runtime()
        .catalog()
        .show(root_id)
        .await
        .expect("the imported root is stored");
    assert_eq!(held.session().id(), Some(session), "the screen stays");
}

/// `/task show` and `/task cancel` reach the tasks of the session on the screen alone: another
/// session's task, named by its prefix, is one the screen does not have, and it goes on running.
#[tokio::test]
async fn another_session_s_task_is_none_of_the_screen_s_to_show_or_cancel() {
    let (_root, mut held, snapshot, sandbox, _receiver, sender) = held_on_for_test(true).await;
    let store = held.runtime().store_for_test();
    let other = store
        .create_session(None, "mock".to_string())
        .await
        .expect("another session");
    let task = meka_base::task::BackgroundTask {
        id: Uuid::new_v4().to_string(),
        session_id: other,
        tool: "shell_execute".to_string(),
        label: "sleep 600".to_string(),
        status: meka_base::task::TaskStatus::Running,
        outcome: None,
        scratchpad_entry: None,
        started_at: chrono::Utc::now(),
        finished_at: None,
        announced_at: None,
        delivered_at: None,
        subagent_id: None,
    };
    store
        .background_store()
        .start_background_task(&task)
        .await
        .expect("a task started");
    let logs = meka_host::relay::RELAY.attach_screen(8);
    let mut screen = screen_for_test(
        &mut held,
        snapshot,
        sandbox,
        receiver_for_test(),
        sender,
        logs,
    );
    let prefix = task.id[..8].to_string();
    let refusal = format!("No background task matching '{prefix}'");

    screen
        .answer_locally(SlashCommand::TaskShow { id: prefix.clone() })
        .await;
    let shown = panel_shows(&mut screen);
    assert!(shown.contains(&refusal), "`/task show`: {shown}");
    screen.close_overlay();
    screen
        .answer_locally(SlashCommand::TaskCancel {
            id: Some(prefix.clone()),
        })
        .await;
    let shown = panel_shows(&mut screen);
    assert!(shown.contains(&refusal), "`/task cancel`: {shown}");
    assert_eq!(drawn_with(&screen, "Canceling"), 0);
    let row = store
        .background_store()
        .background_task_by_id(&task.id)
        .await
        .expect("read the task")
        .expect("the task is there");
    assert_eq!(row.status, meka_base::task::TaskStatus::Running);
}

/// An image is refused as it is attached only when the session's profile reads none, in the
/// refusal every host shares; a profile the configuration lost refuses nothing here, since the
/// turn's admission refuses it for the profile, which no vision setting mends.
#[tokio::test]
async fn an_image_is_refused_as_it_is_attached_only_when_the_profile_reads_none() {
    let (root, mut held, snapshot, sandbox, _receiver, sender) = held_for_test().await;
    let logs = meka_host::relay::RELAY.attach_screen(8);
    let mut screen = screen_for_test(
        &mut held,
        snapshot,
        sandbox,
        receiver_for_test(),
        sender,
        logs,
    );
    let shot = root.path().join("shot.png");
    screen.record.profile.reads_images = Some(false);
    screen.attach_image(ImageOrigin::File(shot.clone()), "shot.png".to_string());
    let shown = panel_shows(&mut screen);
    assert!(
        shown.contains("Profile 'mock' does not read images"),
        "{shown}"
    );
    assert!(!screen.composer.is_reading(), "nothing attached");

    screen.close_overlay();
    screen.record.profile.reads_images = None;
    screen.attach_image(ImageOrigin::File(shot), "shot.png".to_string());
    assert!(screen.composer.is_reading(), "attached, its read under way");
}
