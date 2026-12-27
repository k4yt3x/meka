use meka_runtime::{
    event::{HistoryChange, RowPosition},
    history::HistoryPage,
};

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

/// Within the grace a question takes no answer, Esc no more than Enter, but a form's field
/// takes its text: a key swallowed there is gone, while the Enter that would send it is the one
/// that waits. A panel's letters are picks, and wait like the Enter. A redraw passes, and so
/// does Ctrl+C where it is a stop; one that stops nothing waits too.
/// With no question on screen, or past the grace, nothing is held.
#[test]
fn the_grace_holds_a_question_s_answer_and_not_a_form_s_text() {
    let just_opened = Some(Instant::now());
    let held = |focus, action| held_by_question_grace(true, just_opened, focus, action, false);
    assert!(held(Focus::Question, Action::Submit));
    assert!(!held(Focus::Question, Action::Edit));
    assert!(held(Focus::Panel, Action::Edit));
    assert!(held(Focus::Panel, Action::Submit));
    assert!(held(Focus::Question, Action::Escape));
    assert!(held(Focus::Panel, Action::Escape));
    assert!(held(Focus::Panel, Action::Interrupt));
    assert!(held(Focus::Question, Action::Interrupt));
    assert!(!held(Focus::Panel, Action::Redraw));
    let a_stop = |focus, action| held_by_question_grace(true, just_opened, focus, action, true);
    assert!(!a_stop(Focus::Panel, Action::Interrupt));
    assert!(!a_stop(Focus::Question, Action::Interrupt));
    assert!(
        a_stop(Focus::Panel, Action::Escape),
        "Esc pressed as a stop answers a question, so it waits"
    );
    assert!(a_stop(Focus::Panel, Action::Submit));
    assert!(!held_by_question_grace(
        false,
        just_opened,
        Focus::Question,
        Action::Submit,
        false
    ));

    let long_ago = Some(Instant::now() - QUESTION_GRACE * 2);
    assert!(!held_by_question_grace(
        true,
        long_ago,
        Focus::Question,
        Action::Submit,
        false
    ));
    assert!(!held_by_question_grace(
        true,
        long_ago,
        Focus::Panel,
        Action::Escape,
        false
    ));
    assert!(!held_by_question_grace(
        true,
        None,
        Focus::Panel,
        Action::Submit,
        false
    ));
}

/// Ctrl+C is a stop, for a question's grace, where the question appeared over something it
/// stops what runs from: the composer, a panel, the sessions screen's list, the view of a
/// sub-agent. Over the completion list, the recall search and the sessions screen's fields and
/// question it only leaves, whatever runs; and with nothing running it is a stop nowhere.
#[test]
fn ctrl_c_is_a_stop_only_where_it_was_pressed_as_one() {
    let ctrl_c = KeyEvent::new(KeyCode::Char('c'), crossterm::event::KeyModifiers::CONTROL);
    let composer = |busy| ComposerState {
        empty: true,
        at_first_row: true,
        at_last_row: true,
        walking: false,
        cursor: false,
        busy,
    };
    for over in [
        Focus::Composer,
        Focus::Panel,
        Focus::Sessions,
        Focus::Subagent,
    ] {
        assert!(is_a_stop(&ctrl_c, over, composer(true)), "{over:?}");
        assert!(
            !is_a_stop(&ctrl_c, over, composer(false)),
            "{over:?}, with nothing running"
        );
    }
    for over in [
        Focus::Completion,
        Focus::Search,
        Focus::SessionsFilter,
        Focus::SessionsTitle,
        Focus::SessionsQuestion,
    ] {
        assert!(!is_a_stop(&ctrl_c, over, composer(true)), "{over:?}");
    }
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
    let provider = std::sync::Arc::new(meka_provider::mock::MockProvider::from_rounds(rounds));
    held_answered_for_test(stored, more, provider, tools).await
}

/// [`held_scripted_for_test`], its sessions answered by `provider`.
async fn held_answered_for_test(
    stored: bool,
    more: &str,
    provider: std::sync::Arc<dyn meka_provider::Provider>,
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
            std::sync::Arc::clone(&provider)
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
        transcript_for_test(),
        held,
    )
}

/// [`screen_for_test`], once the read the screen opens on has landed and it waits on nothing.
async fn settled_screen_for_test<'held>(
    held: &'held mut Held,
    snapshot: Box<Snapshot>,
    sandbox: meka_base::sandbox::SandboxState,
    receiver: &mut tokio::sync::mpsc::UnboundedReceiver<UiEvent>,
    sender: UiSender,
) -> Screen<'held> {
    let logs = meka_host::relay::RELAY.attach_screen(8);
    let mut screen = screen_for_test(held, snapshot, sandbox, receiver_for_test(), sender, logs);
    run_until_settled(&mut screen, receiver, u64::MAX).await;
    screen
}

/// The transcript a screen under test opens on: nothing drawn yet.
fn transcript_for_test() -> Transcript {
    Transcript::new(super::super::model::Settings {
        show_session_id_on_create: false,
        turn_end_summary: Default::default(),
        fold_steps: false,
        expand_streaming_thinking: false,
        prompt_padding: PromptPadding::Half,
    })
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
            snapshot,
            opening: None,
            sandbox_state,
            launch_cwd: std::env::temp_dir(),
            revision: None,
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
        .pane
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
        .pane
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
    let mut screen =
        settled_screen_for_test(&mut held, snapshot, sandbox, &mut receiver, sender).await;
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
    let mut screen =
        settled_screen_for_test(&mut held, snapshot, sandbox, &mut receiver, sender).await;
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
    let ran = run_screen_on(
        launch,
        transcript_for_test(),
        &mut held,
        &mut interruptions,
        |_| Err(std::io::Error::other("no terminal")),
    )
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
        let mut screen =
            settled_screen_for_test(&mut held, snapshot, sandbox, &mut receiver, sender).await;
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
    let mut screen =
        settled_screen_for_test(&mut held, snapshot, sandbox, &mut receiver, sender).await;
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
        let mut screen =
            settled_screen_for_test(&mut held, snapshot, sandbox, &mut receiver, sender).await;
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
                .pane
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

/// Hand the screen what reaches its channel until `done` holds of it, each event first given to
/// `take`, which hands back what the screen is to take of it. Given up on after half a minute:
/// what is waited for and never told would otherwise hold the test for good.
async fn pump_each(
    screen: &mut Screen<'_>,
    receiver: &mut tokio::sync::mpsc::UnboundedReceiver<UiEvent>,
    mut take: impl FnMut(UiEvent) -> Option<UiEvent>,
    done: impl Fn(&Screen<'_>) -> bool,
) {
    tokio::time::timeout(Duration::from_secs(30), async {
        while !done(screen) {
            let event = receiver.recv().await.expect("the screen's channel");
            if let Some(event) = take(event) {
                screen.handle_ui(event);
            }
        }
    })
    .await
    .expect("the screen was told in time");
}

/// [`pump_each`], the screen taking every event.
async fn pump_until(
    screen: &mut Screen<'_>,
    receiver: &mut tokio::sync::mpsc::UnboundedReceiver<UiEvent>,
    done: impl Fn(&Screen<'_>) -> bool,
) {
    pump_each(screen, receiver, Some, done).await;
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
    let mut screen =
        settled_screen_for_test(&mut held, snapshot, sandbox, &mut receiver, sender).await;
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
        .pane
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
    while screen.is_busy() || screen.pane.is_reading() {
        match receiver.recv().await {
            Some(UiEvent::Reloaded { pane, landed }) if landed.generation == generation => {
                kept = Some(UiEvent::Reloaded { pane, landed });
            }
            Some(event) => screen.handle_ui(event),
            None => panic!("the screen's channel closed"),
        }
    }
    kept
}

/// A session with nothing recorded opens on the banner, which names the revision the binary was
/// built from; one with a conversation to show opens on none.
#[tokio::test]
async fn only_a_session_with_nothing_recorded_opens_on_the_banner() {
    let (_root, _held, new, ..) = held_on_for_test(false).await;
    assert!(
        matches!(
            banner(&new, Some("a1b2c3d")),
            Some(Item::Banner { revision: Some(revision), .. }) if revision == "a1b2c3d"
        ),
        "a new session"
    );
    let (_root, _held, stored, ..) = held_on_for_test(true).await;
    assert!(banner(&stored, None).is_none(), "one with a prompt in it");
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
    let opening = screen.pane.history_generation();
    screen.take_posted(Posted::Read {
        generation,
        read: Read::Note("SAID_BY_THE_SESSION_LEFT".to_string()),
    });
    screen.switch(SwitchTo::Resume(other));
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
    let generation = screen.pane.history_generation();
    screen.handle_ui(UiEvent::Reloaded {
        pane: PaneKey::Session,
        landed: Box::new(pane::Landed {
            generation,
            log_end: end,
            page: HistoryPage {
                entries: Vec::new(),
                more: false,
                position: RowPosition(0),
            },
            turns: Vec::new(),
            tasks: Vec::new(),
            pictures: Some(std::collections::HashMap::new()),
            inbox: vec![item.clone()],
        }),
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
/// while the holder owes the screen an answer, every one of them is. A command the screen
/// answers is refused in neither.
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
    let answered_by = |line: &str, answerer| {
        let command = parse_slash_command(line).expect("a command");
        assert_eq!(command.answered_by(), answerer, "{line}");
        command
    };
    let command = |line: &str| answered_by(line, Answerer::Host);
    let answered_here = ["/help", "/log", "/session", "/approvals on", "/task"];
    let is_refused_here = |screen: &Screen<'_>, line: &str| {
        let command = answered_by(line, Answerer::Screen);
        screen.refusal_now(&command, line).is_some()
    };
    let asked = [
        "/status",
        "/usage",
        "/mcp",
        "/rewind",
        "/compact",
        "/export",
        "/cd /",
        "/profile other",
    ];
    let held_back = ["/fork", "/skill demo", "/mcp stub:greet"];
    let is_refused =
        |screen: &Screen<'_>, line: &str| screen.refusal_now(&command(line), line).is_some();
    for line in asked.iter().chain(&held_back) {
        assert!(!is_refused(&screen, line), "idle: {line}");
    }
    screen.waits.started(Uuid::new_v4());
    for line in asked {
        assert!(!is_refused(&screen, line), "mid-turn: {line}");
    }
    for line in held_back {
        assert!(is_refused(&screen, line), "mid-turn: {line}");
    }
    for line in answered_here {
        assert!(!is_refused_here(&screen, line), "mid-turn: {line}");
    }
    screen.waits.asked();
    for line in asked.iter().chain(&held_back) {
        assert!(is_refused(&screen, line), "owed a Done: {line}");
    }
    for line in answered_here {
        assert!(!is_refused_here(&screen, line), "owed a Done: {line}");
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

/// The choice the cursor of the `/approvals` picker open on `screen` is on; none with no such
/// picker.
fn approvals_picked(screen: &Screen<'_>) -> Option<usize> {
    match &screen.overlay {
        Some(Overlay::Panel {
            panel,
            kind: PanelKind::Approvals,
        }) => panel.picked(),
        _ => None,
    }
}

/// A bare `/approvals` is a picker whose cursor is on the switch as it stands, and a word that
/// is neither on nor off is refused.
#[tokio::test]
async fn the_approvals_picker_opens_on_the_switch_as_it_stands() {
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
        .answer_locally(SlashCommand::Approvals(Some("maybe".to_string())))
        .await;
    let shown = panel_shows(&mut screen);
    assert!(
        shown.contains("'maybe' is not a setting: `/approvals` takes on or off"),
        "{shown}"
    );
    screen.close_overlay();
    screen.answer_locally(SlashCommand::Approvals(None)).await;
    assert_eq!(
        approvals_picked(&screen),
        Some(1),
        "off, as the switch stands"
    );
    screen.close_overlay();
    screen
        .answer_locally(SlashCommand::Approvals(Some("on".to_string())))
        .await;
    loop {
        let event = receiver.recv().await.expect("the switch is answered");
        let answered = matches!(event, UiEvent::Posted(Posted::Item(_) | Posted::Reply(_)));
        screen.handle_ui(event);
        if answered {
            break;
        }
    }
    assert_eq!(drawn_with(&screen, "Approvals set to: on"), 1);
    screen.answer_locally(SlashCommand::Approvals(None)).await;
    assert_eq!(
        approvals_picked(&screen),
        Some(0),
        "on, as the switch now stands"
    );
}

/// What the holder answers `/import` with, `file` read from `directory`: the words of each reply
/// and each note.
async fn import_answered(
    held: &Held,
    sender: &UiSender,
    directory: &Path,
    file: Option<&str>,
) -> Vec<String> {
    let command = SlashCommand::Import(file.map(str::to_string));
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
        .and_then(|said| said.strip_prefix("Imported 1 session(s); resume the root, "))
        .and_then(|rest| rest.strip_suffix(", from `/session`"))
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

/// A stored session titled `title`, for the sessions screen to list, changed by `sql` where the
/// test needs more of it than a title; `{id}` in `sql` stands for its id.
async fn listed_session(store: &meka_store::Store, title: &str, sql: &str) -> Uuid {
    let id = store
        .create_session(None, "mock".to_string())
        .await
        .expect("a session");
    store
        .update_session(id, meka_store::SessionPatch {
            title: Some(Some(title.to_string())),
            ..meka_store::SessionPatch::default()
        })
        .await
        .expect("titled");
    if !sql.is_empty() {
        store
            .run_sql_for_test(&sql.replace("{id}", &id.to_string()))
            .await;
    }
    id
}

/// The rows the whole screen draws on a terminal 100 columns by 20 rows, each without the blanks
/// it ends in.
fn screen_rows(screen: &mut Screen<'_>) -> Vec<String> {
    let mut terminal =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 20)).expect("a terminal");
    terminal
        .draw(|frame| screen.draw(frame))
        .expect("the screen is drawn");
    crate::tests::rows_of(&terminal)
}

/// Hand `screen` what reaches its channel up to the first event `is_awaited` says is the one
/// waited for, that one included. An event that never comes fails the test rather than holding
/// it: the bound is far past what any answer takes.
async fn pump_through(
    screen: &mut Screen<'_>,
    receiver: &mut tokio::sync::mpsc::UnboundedReceiver<UiEvent>,
    is_awaited: fn(&UiEvent) -> bool,
) {
    loop {
        let event = tokio::time::timeout(Duration::from_secs(60), receiver.recv())
            .await
            .expect("the screen is answered")
            .expect("the screen's channel");
        let awaited = is_awaited(&event);
        screen.handle_ui(event);
        if awaited {
            return;
        }
    }
}

/// Open the sessions screen on `screen` and put its cursor on the first session listed: it opens
/// on the session the screen is on, which every session listed after it here is newer than.
async fn open_sessions_on_the_first(screen: &mut Screen<'_>) {
    screen.open_sessions().await;
    screen.act_on_sessions(SessionsAction::First);
}

/// The first row of the sessions screen open on `screen` once its cursor is on the first session
/// listed: the heading of the first group, which counts the sessions the group holds.
fn first_heading(screen: &mut Screen<'_>) -> String {
    screen.act_on_sessions(SessionsAction::First);
    screen_rows(screen).swap_remove(0)
}

/// Type `text` into the field of the sessions screen open on `screen`.
fn type_into_sessions(screen: &mut Screen<'_>, text: &str) {
    let Some(Overlay::Sessions(sessions)) = screen.overlay.as_mut() else {
        panic!("the sessions screen is open");
    };
    for character in text.chars() {
        sessions.type_key(KeyEvent::new(
            KeyCode::Char(character),
            crossterm::event::KeyModifiers::NONE,
        ));
    }
}

/// The sessions screen lists the stored sessions in the order the catalog lists them, which the
/// rows the screen sorts for itself must agree with: the pinned by their pin, newest on top,
/// whatever they were last changed; the rest by when they were last changed; a tie by the
/// greater id.
#[tokio::test]
async fn the_sessions_screen_lists_the_sessions_in_the_catalog_s_order() {
    let (_root, mut held, snapshot, sandbox, _receiver, sender) = held_on_for_test(true).await;
    let store = held.runtime().store_for_test();
    let changed = |at: &str| format!("UPDATE sessions SET updated_at = '{at}' WHERE id = '{{id}}'");
    let pinned = |at: &str, changed: &str| {
        format!(
            "UPDATE sessions SET pinned_at = '{at}', updated_at = '{changed}' WHERE id = '{{id}}'"
        )
    };
    let day = "2026-12-01T00:00:00.000000000+00:00";
    for (title, sql) in [
        ("tied one", changed(day)),
        ("tied two", changed(day)),
        ("tied three", changed(day)),
        ("oldest", changed("2026-11-01T00:00:00.000000000+00:00")),
        ("newest", changed("2026-12-20T00:00:00.000000000+00:00")),
        (
            "pinned early, changed late",
            pinned(
                "2026-12-02T00:00:00.000000000+00:00",
                "2026-12-24T00:00:00.000000000+00:00",
            ),
        ),
        (
            "pinned late, changed early",
            pinned(
                "2026-12-03T00:00:00.000000000+00:00",
                "2026-10-01T00:00:00.000000000+00:00",
            ),
        ),
    ] {
        listed_session(&store, title, &sql).await;
    }
    let catalog_s: Vec<String> = held
        .runtime()
        .catalog()
        .list(Default::default(), Default::default())
        .await
        .expect("the listing")
        .sessions
        .into_iter()
        .filter_map(|listed| listed.record.row)
        .map(|row| row.title)
        .collect();
    assert_eq!(catalog_s.len(), 8, "{catalog_s:?}");
    assert_eq!(catalog_s[0], "pinned late, changed early", "{catalog_s:?}");

    let logs = meka_host::relay::RELAY.attach_screen(8);
    let mut screen = screen_for_test(
        &mut held,
        snapshot,
        sandbox,
        receiver_for_test(),
        sender,
        logs,
    );
    screen.open_sessions().await;
    let shown = screen_rows(&mut screen);
    assert_eq!(shown[0], " Pinned  2", "{shown:#?}");
    assert_eq!(shown[3], " No project  6", "{shown:#?}");
    // A session's row is its mark and its title, three columns in, then its facts two columns on.
    let titles: Vec<String> = shown
        .iter()
        .take(10)
        .filter(|row| !row.starts_with(" Pinned") && !row.starts_with(" No project"))
        .map(|row| row.chars().skip(3).collect::<String>())
        .filter_map(|row| row.split("  ").next().map(str::to_string))
        .collect();
    assert_eq!(titles, catalog_s, "{shown:#?}");
    assert!(
        shown[4].starts_with(" ● SAID_BEFORE"),
        "the session the screen is on is listed and marked: {shown:#?}"
    );
}

/// The sessions screen renames, pins and removes a session through the catalog, and lists it as
/// the catalog has it after each: the title on its row, the session among the pinned, and no row
/// once it is gone, when the store holds it no more either.
#[tokio::test]
async fn the_sessions_screen_renames_pins_and_removes_through_the_catalog() {
    let (_root, mut held, snapshot, sandbox, mut receiver, sender) = held_on_for_test(true).await;
    let store = held.runtime().store_for_test();
    let other = listed_session(&store, "the other", "").await;
    let logs = meka_host::relay::RELAY.attach_screen(8);
    let mut screen = screen_for_test(
        &mut held,
        snapshot,
        sandbox,
        receiver_for_test(),
        sender,
        logs,
    );
    screen.open_sessions().await;
    assert_eq!(screen.focus(), Focus::Sessions);
    let on_screen = screen.held.session().id().expect("a stored session");
    let shown = screen_rows(&mut screen);
    assert!(
        shown[18].starts_with(&format!(" {on_screen} · ")),
        "the cursor opens on the session the screen is on: {shown:#?}"
    );
    screen.act_on_sessions(SessionsAction::First);
    let shown = screen_rows(&mut screen);
    assert!(shown[18].starts_with(&format!(" {other} · ")), "{shown:#?}");

    screen.act_on_sessions(SessionsAction::Rename);
    assert_eq!(screen.focus(), Focus::SessionsTitle);
    type_into_sessions(&mut screen, " renamed");
    screen.act_on_sessions(SessionsAction::SaveTitle);
    pump_through(&mut screen, &mut receiver, |event| {
        matches!(event, UiEvent::SessionChanged(_))
    })
    .await;
    let shown = screen_rows(&mut screen);
    assert!(shown[1].starts_with("   the other renamed  "), "{shown:#?}");
    let titled = |store: meka_store::Store| async move {
        store
            .session_info(other)
            .await
            .expect("the row is read")
            .map(|row| (row.title, row.pinned_at.is_some()))
    };
    assert_eq!(
        titled(store.clone()).await,
        Some(("the other renamed".to_string(), false))
    );

    screen.act_on_sessions(SessionsAction::Pin);
    pump_through(&mut screen, &mut receiver, |event| {
        matches!(event, UiEvent::SessionChanged(_))
    })
    .await;
    let shown = screen_rows(&mut screen);
    assert_eq!(shown[0], " Pinned  1", "{shown:#?}");
    assert!(shown[1].starts_with("   the other renamed  "), "{shown:#?}");
    assert_eq!(
        titled(store.clone()).await,
        Some(("the other renamed".to_string(), true))
    );

    // The cursor went on to the session the screen is on.
    screen.act_on_sessions(SessionsAction::First);
    screen.act_on_sessions(SessionsAction::Remove);
    assert_eq!(screen.focus(), Focus::SessionsQuestion);
    screen.act_on_sessions(SessionsAction::Confirm);
    pump_through(&mut screen, &mut receiver, |event| {
        matches!(event, UiEvent::SessionsRemoved { .. })
    })
    .await;
    let shown = screen_rows(&mut screen);
    assert_eq!(shown[0], " No project  1", "{shown:#?}");
    assert!(shown[1].starts_with(" ● SAID_BEFORE"), "{shown:#?}");
    assert_eq!(titled(store).await, None, "the store holds it no more");
}

/// The sessions screen reads the listing a page at a time, each asked as the one before lands,
/// so a store with more sessions than a page holds is listed whole; a page that lands for a
/// sessions screen since closed is dropped, and never lists its sessions on the one open now.
#[tokio::test]
async fn the_sessions_screen_reads_every_page_and_drops_one_read_for_one_since_closed() {
    let (_root, mut held, snapshot, sandbox, mut receiver, sender) = held_on_for_test(true).await;
    let store = held.runtime().store_for_test();
    for _ in 0..SESSIONS_PAGE_ROWS {
        store
            .create_session(None, "mock".to_string())
            .await
            .expect("a session");
    }
    let gone = listed_session(&store, "read before it went", "").await;
    let stale = held
        .runtime()
        .catalog()
        .list(Default::default(), Default::default())
        .await
        .expect("the listing");
    let stale = || meka_runtime::catalog::SessionPage {
        sessions: stale
            .sessions
            .iter()
            .filter(|listed| listed.record.id() == Some(gone))
            .cloned()
            .collect(),
        next: None,
    };
    held.runtime()
        .catalog()
        .delete(gone)
        .await
        .expect("the session is removed");

    let logs = meka_host::relay::RELAY.attach_screen(8);
    let mut screen = screen_for_test(
        &mut held,
        snapshot,
        sandbox,
        receiver_for_test(),
        sender,
        logs,
    );
    screen.open_sessions().await;
    let shown = screen_rows(&mut screen);
    assert_eq!(
        shown[0],
        format!(" No project  {SESSIONS_PAGE_ROWS}"),
        "the first page alone: {shown:#?}"
    );
    pump_through(&mut screen, &mut receiver, |event| {
        matches!(event, UiEvent::SessionsPage { .. })
    })
    .await;
    let on_screen = screen.held.session().id().expect("a stored session");
    let shown = screen_rows(&mut screen);
    assert!(
        shown[18].starts_with(&format!(" {on_screen} · ")),
        "the cursor goes to the session the screen is on once a page lists it: {shown:#?}"
    );
    let whole = format!(" No project  {}", SESSIONS_PAGE_ROWS + 1);
    assert_eq!(first_heading(&mut screen), whole);

    let closed = screen.sessions_generation;
    screen.close_overlay();
    screen.open_sessions().await;
    pump_through(&mut screen, &mut receiver, |event| {
        matches!(event, UiEvent::SessionsPage { .. })
    })
    .await;
    screen.handle_ui(UiEvent::SessionsPage {
        generation: closed,
        page: Ok(stale()),
    });
    assert_eq!(
        first_heading(&mut screen),
        whole,
        "a page for the sessions screen closed is dropped"
    );
    screen.handle_ui(UiEvent::SessionsPage {
        generation: screen.sessions_generation,
        page: Ok(stale()),
    });
    assert_eq!(
        first_heading(&mut screen),
        format!(" No project  {}", SESSIONS_PAGE_ROWS + 2),
        "one for the sessions screen open is taken"
    );
    screen.handle_ui(UiEvent::SessionsPage {
        generation: screen.sessions_generation,
        page: Err(meka_base::error::MekaError::Usage(
            "the store went away".to_string(),
        )),
    });
    let shown = screen_rows(&mut screen);
    assert_eq!(
        shown[18], " Failed to list sessions: the store went away",
        "a page that fails to read is said, the pages read staying listed: {shown:#?}"
    );
}

/// A store with no session to list opens no sessions screen, and one whose listing fails says
/// why: either way the answer is a panel over the screen as it was.
#[tokio::test]
async fn a_listing_with_nothing_to_show_is_said_in_a_panel() {
    let (_root, mut held, snapshot, sandbox, _receiver, sender) = held_for_test().await;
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
    screen.open_sessions().await;
    let shown = panel_shows(&mut screen);
    assert!(shown.trim_start().starts_with("No sessions  "), "{shown}");
    screen.close_overlay();
    store
        .run_sql_for_test("ALTER TABLE sessions RENAME COLUMN pinned_at TO pinned_once")
        .await;
    screen.open_sessions().await;
    let shown = panel_shows(&mut screen);
    assert!(shown.contains("Failed to list sessions: "), "{shown}");
}

/// Why a removal was refused is said on the sessions screen, the session staying listed and
/// taking keys again, and in a panel when the sessions screen has closed before the answer.
/// Several refused are counted, with what refused the first.
#[tokio::test]
async fn a_removal_refused_is_said_where_the_person_is_looking() {
    let (_root, mut held, snapshot, sandbox, mut receiver, sender) = held_on_for_test(true).await;
    let store = held.runtime().store_for_test();
    listed_session(&store, "kept by the store", "").await;
    listed_session(&store, "kept as well", "").await;
    for (title, reason) in [
        ("kept as well", "refused by the test"),
        ("kept by the store", "refused for another reason"),
    ] {
        store
            .run_sql_for_test(&format!(
                "CREATE TRIGGER \"refuse {title}\" BEFORE DELETE ON sessions \
                 WHEN OLD.title = '{title}' BEGIN SELECT RAISE(ABORT, '{reason}'); END"
            ))
            .await;
    }
    let logs = meka_host::relay::RELAY.attach_screen(8);
    let mut screen = screen_for_test(
        &mut held,
        snapshot,
        sandbox,
        receiver_for_test(),
        sender,
        logs,
    );
    let removed: fn(&UiEvent) -> bool = |event| matches!(event, UiEvent::SessionsRemoved { .. });
    open_sessions_on_the_first(&mut screen).await;
    screen.act_on_sessions(SessionsAction::Remove);
    screen.act_on_sessions(SessionsAction::Confirm);
    assert_eq!(screen.removing.len(), 1, "the removal is under way");
    pump_through(&mut screen, &mut receiver, removed).await;
    assert!(screen.removing.is_empty(), "and answered");
    let shown = screen_rows(&mut screen);
    assert!(shown[1].starts_with("   kept as well"), "{shown:#?}");
    assert!(
        shown[18].starts_with(" Database error: ") && shown[18].contains("refused by the test"),
        "{shown:#?}"
    );

    for action in [
        SessionsAction::Mark,
        SessionsAction::Mark,
        SessionsAction::Remove,
        SessionsAction::Confirm,
    ] {
        screen.act_on_sessions(action);
    }
    pump_through(&mut screen, &mut receiver, removed).await;
    let shown = screen_rows(&mut screen);
    assert!(
        shown[18].starts_with(" 2 sessions not removed: database error: ")
            && shown[18].contains("refused by the test"),
        "what refused the first of them: {shown:#?}"
    );
    assert!(shown[2].starts_with("   kept by the store"), "{shown:#?}");

    screen.act_on_sessions(SessionsAction::First);
    screen.act_on_sessions(SessionsAction::Remove);
    screen.act_on_sessions(SessionsAction::Confirm);
    screen.close_overlay();
    pump_through(&mut screen, &mut receiver, removed).await;
    let shown = panel_shows(&mut screen);
    assert!(shown.contains("refused by the test"), "{shown}");
}

/// A removal outlasts the sessions screen that asked for it, so what is being removed is the
/// screen's to know: until the catalog has answered, a sessions screen opened meanwhile gives
/// those sessions no key, Enter among them, since a resume would land on a session about to go.
#[tokio::test]
async fn a_session_being_removed_takes_no_key_on_a_sessions_screen_opened_meanwhile() {
    let (_root, mut held, snapshot, sandbox, _receiver, sender) = held_on_for_test(true).await;
    let store = held.runtime().store_for_test();
    let going = listed_session(&store, "on its way out", "").await;
    let logs = meka_host::relay::RELAY.attach_screen(8);
    let mut screen = screen_for_test(
        &mut held,
        snapshot,
        sandbox,
        receiver_for_test(),
        sender,
        logs,
    );
    screen.removing.insert(going);
    open_sessions_on_the_first(&mut screen).await;
    for action in [
        SessionsAction::Rename,
        SessionsAction::Mark,
        SessionsAction::Remove,
    ] {
        screen.act_on_sessions(action);
        assert_eq!(screen.focus(), Focus::Sessions, "{action:?}");
    }
    screen.act_on_sessions(SessionsAction::Accept);
    assert!(screen.switching.is_none(), "nor is it resumed");
    let shown = screen_rows(&mut screen);
    assert!(shown[1].starts_with("   on its way out"), "{shown:#?}");
    assert!(
        shown[19].starts_with(" 1 being removed  Enter to resume · "),
        "{shown:#?}"
    );
}

/// A session removed behind the sessions screen's back, by another process, is gone all the
/// same: removing it takes it off the list and says nothing.
#[tokio::test]
async fn a_session_already_gone_leaves_the_list_without_a_word() {
    let (_root, mut held, snapshot, sandbox, mut receiver, sender) = held_on_for_test(true).await;
    let store = held.runtime().store_for_test();
    let gone = listed_session(&store, "gone meanwhile", "").await;
    let logs = meka_host::relay::RELAY.attach_screen(8);
    let mut screen = screen_for_test(
        &mut held,
        snapshot,
        sandbox,
        receiver_for_test(),
        sender,
        logs,
    );
    open_sessions_on_the_first(&mut screen).await;
    screen
        .held
        .runtime()
        .catalog()
        .delete(gone)
        .await
        .expect("removed elsewhere");
    screen.act_on_sessions(SessionsAction::Remove);
    screen.act_on_sessions(SessionsAction::Confirm);
    pump_through(&mut screen, &mut receiver, |event| {
        matches!(event, UiEvent::SessionsRemoved { .. })
    })
    .await;
    let shown = screen_rows(&mut screen);
    assert_eq!(shown[0], " No project  1", "{shown:#?}");
    assert!(
        shown[18].starts_with(&format!(" {} · ", screen.held.session().id().expect("id"))),
        "the row above the keys says the picked session's facts, and no refusal: {shown:#?}"
    );
}

/// What reaches the screen while the sessions screen is open reaches the sessions screen: a
/// paste lands in its field, a click and the wheel move its cursor, and a picker that lands late
/// is said on its row, as an answer is, and does not take its place.
#[tokio::test]
async fn the_sessions_screen_takes_the_paste_the_pointer_and_what_lands_late() {
    let (_root, mut held, snapshot, sandbox, _receiver, sender) = held_on_for_test(true).await;
    let store = held.runtime().store_for_test();
    let older = listed_session(&store, "older", "").await;
    let newer = listed_session(&store, "newer", "").await;
    let logs = meka_host::relay::RELAY.attach_screen(8);
    let mut screen = screen_for_test(
        &mut held,
        snapshot,
        sandbox,
        receiver_for_test(),
        sender,
        logs,
    );
    screen.open_sessions().await;
    // A click is mapped through the list as it was last drawn.
    screen_rows(&mut screen);
    screen.handle_mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 6,
        row: 2,
        modifiers: crossterm::event::KeyModifiers::NONE,
    });
    let shown = screen_rows(&mut screen);
    assert!(shown[2].starts_with("   older"), "{shown:#?}");
    assert!(
        shown[18].starts_with(&format!(" {older} · ")),
        "the cursor is on the row clicked: {shown:#?}"
    );
    // Three rows a notch, as far as the list goes.
    let on_screen = screen.held.session().id().expect("a stored session");
    for (kind, lands_on) in [
        (MouseEventKind::ScrollUp, newer),
        (MouseEventKind::ScrollDown, on_screen),
        (MouseEventKind::ScrollUp, newer),
    ] {
        screen.handle_mouse(MouseEvent {
            kind,
            column: 6,
            row: 2,
            modifiers: crossterm::event::KeyModifiers::NONE,
        });
        let shown = screen_rows(&mut screen);
        assert!(
            shown[18].starts_with(&format!(" {lands_on} · ")),
            "the wheel moves the cursor its way: {kind:?} {shown:#?}"
        );
    }
    screen.handle_ui(UiEvent::McpServers(vec![channel::McpServerRow {
        name: "exa".to_string(),
        state: "connected".to_string(),
    }]));
    let shown = screen_rows(&mut screen);
    assert_eq!(shown[18], " MCP servers: exa (connected)", "{shown:#?}");
    assert!(shown[1].starts_with("   newer"), "{shown:#?}");

    screen.act_on_sessions(SessionsAction::Filter);
    screen.paste("new\ner".to_string());
    let shown = screen_rows(&mut screen);
    assert_eq!(
        shown[19],
        " /new er  Enter to resume · Esc to stop filtering"
    );
}

/// Enter on the sessions screen asks for the resume, and the sessions screen stays until the
/// screen has moved: a resume refused, as one is while a turn runs, is said on it, with its marks
/// and its place kept.
#[tokio::test]
async fn a_resume_refused_is_said_on_the_sessions_screen_which_stays() {
    let (_root, mut held, snapshot, sandbox, _receiver, sender) = held_on_for_test(true).await;
    let store = held.runtime().store_for_test();
    listed_session(&store, "the other", "").await;
    let logs = meka_host::relay::RELAY.attach_screen(8);
    let mut screen = screen_for_test(
        &mut held,
        snapshot,
        sandbox,
        receiver_for_test(),
        sender,
        logs,
    );
    open_sessions_on_the_first(&mut screen).await;
    screen.waits.started(Uuid::new_v4());
    screen.act_on_sessions(SessionsAction::Accept);
    assert!(screen.switching.is_none(), "no switch is asked");
    let shown = screen_rows(&mut screen);
    assert!(shown[1].starts_with("   the other"), "{shown:#?}");
    assert_eq!(
        shown[18], " Cannot resume a session while a turn is running",
        "{shown:#?}"
    );
}

/// The session the screen is on is removed once the screen is off it: `y` moves the screen to a
/// new session, as a run that names none opens on, and the sessions screen stays open, no session
/// of its list the one the screen is on. The session left then leaves the list and the store, as
/// the one marked with it does, and the transcript is the new session's: the banner alone.
#[tokio::test]
async fn removing_the_session_the_screen_is_on_moves_the_screen_to_a_new_one_first() {
    let (_root, mut held, snapshot, sandbox, mut receiver, sender) = held_on_for_test(true).await;
    let store = held.runtime().store_for_test();
    let other = listed_session(&store, "the other", "").await;
    let kept = listed_session(&store, "kept", "").await;
    let logs = meka_host::relay::RELAY.attach_screen(8);
    let mut screen = screen_for_test(
        &mut held,
        snapshot,
        sandbox,
        receiver_for_test(),
        sender,
        logs,
    );
    let removed: fn(&UiEvent) -> bool = |event| matches!(event, UiEvent::SessionsRemoved { .. });
    // The sessions screen opens on the session the screen is on, the last listed: marked, then
    // the one above it.
    screen.open_sessions().await;
    let on_screen = screen.held.session().id().expect("a stored session");
    for action in [
        SessionsAction::Mark,
        SessionsAction::Previous,
        SessionsAction::Mark,
        SessionsAction::Remove,
    ] {
        screen.act_on_sessions(action);
    }
    assert_eq!(screen.focus(), Focus::SessionsQuestion);
    screen.act_on_sessions(SessionsAction::Confirm);
    assert_eq!(screen.switching, Some(SwitchTo::Remove));
    assert!(
        !screen.removing.contains(&on_screen),
        "its removal is not asked while the screen is on it"
    );
    // The other's removal, and the removal of the session left, asked once the screen has moved.
    pump_through(&mut screen, &mut receiver, removed).await;
    pump_through(&mut screen, &mut receiver, removed).await;
    assert_eq!(screen.held.session().id(), None, "a session with no row");
    assert!(screen.switching.is_none() && screen.removing.is_empty());
    let shown = screen_rows(&mut screen);
    assert_eq!(shown[0], " No project  1", "{shown:#?}");
    assert!(
        shown[1].starts_with("   kept  "),
        "the sessions screen stays, on no session of its list: {shown:#?}"
    );
    for (id, stays) in [(on_screen, false), (other, false), (kept, true)] {
        let stored = store.session_info(id).await.expect("the row is read");
        assert_eq!(stored.is_some(), stays, "{id}");
    }
    screen.close_overlay();
    let shown = screen_rows(&mut screen);
    assert!(
        !shown.iter().any(|row| row.contains("SAID_BEFORE")),
        "{shown:#?}"
    );
    assert!(
        shown[1].starts_with("  Meka v"),
        "a session with nothing in it opens on the banner, as at launch: {shown:#?}"
    );
}

/// The removal of the session the screen is on is refused while a turn runs, as a resume is, and
/// said on the sessions screen: the session stays, the screen on it, and the one marked with it
/// goes all the same.
#[tokio::test]
async fn the_session_the_screen_is_on_is_not_removed_while_a_turn_runs() {
    let (_root, mut held, snapshot, sandbox, mut receiver, sender) = held_on_for_test(true).await;
    let store = held.runtime().store_for_test();
    let other = listed_session(&store, "the other", "").await;
    let logs = meka_host::relay::RELAY.attach_screen(8);
    let mut screen = screen_for_test(
        &mut held,
        snapshot,
        sandbox,
        receiver_for_test(),
        sender,
        logs,
    );
    screen.open_sessions().await;
    let on_screen = screen.held.session().id();
    screen.waits.started(Uuid::new_v4());
    for action in [
        SessionsAction::Mark,
        SessionsAction::Previous,
        SessionsAction::Mark,
        SessionsAction::Remove,
        SessionsAction::Confirm,
    ] {
        screen.act_on_sessions(action);
    }
    assert!(screen.switching.is_none(), "no switch is asked");
    pump_through(&mut screen, &mut receiver, |event| {
        matches!(event, UiEvent::SessionsRemoved { .. })
    })
    .await;
    let shown = screen_rows(&mut screen);
    assert_eq!(shown[0], " No project  1", "{shown:#?}");
    assert!(shown[1].starts_with(" ● SAID_BEFORE"), "{shown:#?}");
    assert_eq!(
        shown[18], " Cannot remove the active session while a turn is running",
        "{shown:#?}"
    );
    assert_eq!(screen.held.session().id(), on_screen);
    let stored = store.session_info(other).await.expect("the row is read");
    assert!(stored.is_none(), "the other is removed");
}

/// A session the screen has left to be removed, which the store then keeps, is listed as any
/// other is: the screen is on the new session, no row is marked as the one it is on, and why the
/// session stayed is said.
#[tokio::test]
async fn a_session_left_that_the_store_keeps_is_listed_as_any_other() {
    let (_root, mut held, snapshot, sandbox, mut receiver, sender) = held_on_for_test(true).await;
    let store = held.runtime().store_for_test();
    store
        .run_sql_for_test(
            "CREATE TRIGGER refuse_removals BEFORE DELETE ON sessions \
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
    screen.open_sessions().await;
    let shown = screen_rows(&mut screen);
    assert!(shown[1].starts_with(" ● SAID_BEFORE"), "{shown:#?}");
    screen.act_on_sessions(SessionsAction::Remove);
    screen.act_on_sessions(SessionsAction::Confirm);
    pump_through(&mut screen, &mut receiver, |event| {
        matches!(event, UiEvent::SessionsRemoved { .. })
    })
    .await;
    assert_eq!(screen.held.session().id(), None, "the screen has moved");
    let shown = screen_rows(&mut screen);
    assert!(shown[1].starts_with("   SAID_BEFORE"), "{shown:#?}");
    assert!(
        shown[18].starts_with(" Database error: ") && shown[18].contains("refused by the test"),
        "{shown:#?}"
    );
}

/// A session another process removed since the sessions screen listed it leaves the list when a
/// pin, a rename or a resume finds it gone, and the sessions screen says so without its id while
/// the cursor is on it. Once the cursor has moved on, nothing says which session that was, so
/// the runtime's own sentence names it. The sessions screen stays, and the screen on its session.
#[tokio::test]
async fn a_session_no_longer_stored_leaves_the_list_and_is_said_so() {
    let (_root, mut held, snapshot, sandbox, mut receiver, sender) = held_on_for_test(true).await;
    let store = held.runtime().store_for_test();
    let mut listed = Vec::new();
    for title in ["resumed", "renamed", "pinned", "pinned and left"] {
        listed.push(listed_session(&store, title, "").await);
    }
    let left = listed[3];
    let logs = meka_host::relay::RELAY.attach_screen(8);
    let mut screen = screen_for_test(
        &mut held,
        snapshot,
        sandbox,
        receiver_for_test(),
        sender,
        logs,
    );
    open_sessions_on_the_first(&mut screen).await;
    let on_screen = screen.held.session().id();
    for id in listed {
        screen
            .held
            .runtime()
            .catalog()
            .delete(id)
            .await
            .expect("removed elsewhere");
    }
    let gone: fn(&UiEvent) -> bool = |event| matches!(event, UiEvent::Posted(Posted::Gone(_)));

    // Pinned, and the cursor moved on before the answer.
    screen.act_on_sessions(SessionsAction::Pin);
    screen.act_on_sessions(SessionsAction::Next);
    pump_through(&mut screen, &mut receiver, gone).await;
    let shown = screen_rows(&mut screen);
    assert_eq!(shown[0], " No project  4", "{shown:#?}");
    assert_eq!(
        shown[18],
        format!(" Session '{left}' not found"),
        "{shown:#?}"
    );

    screen.act_on_sessions(SessionsAction::First);
    for (stay, actions) in [
        (3, &[SessionsAction::Pin][..]),
        (2, &[SessionsAction::Rename, SessionsAction::SaveTitle]),
        (1, &[SessionsAction::Accept]),
    ] {
        for action in actions {
            screen.act_on_sessions(*action);
            if *action == SessionsAction::Rename {
                type_into_sessions(&mut screen, " again");
            }
        }
        pump_through(&mut screen, &mut receiver, gone).await;
        let shown = screen_rows(&mut screen);
        assert_eq!(
            shown[0],
            format!(" No project  {stay}"),
            "{actions:?}: {shown:#?}"
        );
        assert_eq!(shown[18], " No longer stored", "{actions:?}: {shown:#?}");
    }
    // The resume's switch then ends on the session held, and what was said stands.
    pump_through(&mut screen, &mut receiver, |event| {
        matches!(event, UiEvent::Posted(Posted::SwitchEnded(None)))
    })
    .await;
    let shown = screen_rows(&mut screen);
    assert_eq!(shown[18], " No longer stored", "{shown:#?}");
    assert!(matches!(screen.overlay, Some(Overlay::Sessions(_))));
    assert!(screen.switching.is_none());
    assert_eq!(screen.held.session().id(), on_screen);
}

/// What refuses a resume or a removal of a session another process holds is said without the id
/// the session's row shows, alone while the cursor is on the one session asked about. Where the
/// cursor has moved on, or several were asked about, the sessions that stay are counted ahead of
/// it, one among them. The sessions held stay listed.
#[tokio::test]
async fn a_session_another_process_holds_is_refused_without_its_id() {
    let (_root, mut held, snapshot, sandbox, mut receiver, sender) = held_on_for_test(true).await;
    let store = held.runtime().store_for_test();
    listed_session(&store, "free", "").await;
    let one = listed_session(&store, "held elsewhere", "").await;
    let two = listed_session(&store, "held as well", "").await;
    // Held as another process holds them.
    let _locks = [
        store.lock_session(one).expect("locked"),
        store.lock_session(two).expect("locked"),
    ];
    let logs = meka_host::relay::RELAY.attach_screen(8);
    let mut screen = screen_for_test(
        &mut held,
        snapshot,
        sandbox,
        receiver_for_test(),
        sender,
        logs,
    );
    let removed: fn(&UiEvent) -> bool = |event| matches!(event, UiEvent::SessionsRemoved { .. });
    open_sessions_on_the_first(&mut screen).await;
    screen.act_on_sessions(SessionsAction::Accept);
    pump_through(&mut screen, &mut receiver, |event| {
        matches!(event, UiEvent::Posted(Posted::SwitchEnded(_)))
    })
    .await;
    let shown = screen_rows(&mut screen);
    assert_eq!(shown[18], " Open in another Meka process", "{shown:#?}");

    screen.act_on_sessions(SessionsAction::Remove);
    screen.act_on_sessions(SessionsAction::Confirm);
    pump_through(&mut screen, &mut receiver, removed).await;
    let shown = screen_rows(&mut screen);
    assert_eq!(shown[18], " Open in another Meka process", "{shown:#?}");

    // The cursor moves on before the answer.
    for action in [
        SessionsAction::Remove,
        SessionsAction::Confirm,
        SessionsAction::Next,
    ] {
        screen.act_on_sessions(action);
    }
    pump_through(&mut screen, &mut receiver, removed).await;
    let shown = screen_rows(&mut screen);
    assert_eq!(
        shown[18], " 1 session not removed: open in another Meka process",
        "{shown:#?}"
    );

    // Both held.
    for action in [
        SessionsAction::First,
        SessionsAction::Mark,
        SessionsAction::Mark,
        SessionsAction::Remove,
        SessionsAction::Confirm,
    ] {
        screen.act_on_sessions(action);
    }
    pump_through(&mut screen, &mut receiver, removed).await;
    let shown = screen_rows(&mut screen);
    assert_eq!(
        shown[18], " 2 sessions not removed: open in another Meka process",
        "{shown:#?}"
    );
    assert_eq!(shown[0], " No project  4", "{shown:#?}");

    // One held and the free one, which goes.
    for action in [
        SessionsAction::First,
        SessionsAction::Mark,
        SessionsAction::Next,
        SessionsAction::Mark,
        SessionsAction::Remove,
        SessionsAction::Confirm,
    ] {
        screen.act_on_sessions(action);
    }
    pump_through(&mut screen, &mut receiver, removed).await;
    let shown = screen_rows(&mut screen);
    assert_eq!(
        shown[18], " 1 session not removed: open in another Meka process",
        "{shown:#?}"
    );
    assert_eq!(shown[0], " No project  3", "{shown:#?}");
    assert!(!shown.iter().any(|row| row.contains("free")), "{shown:#?}");
}

/// A question that opens over the sessions screen is laid out by the width the sessions screen
/// was last drawn at, so a terminal resized behind it draws an approval's arguments as one that
/// was not: wrapped under their own rows, not cut where a wider terminal ended.
#[tokio::test]
async fn a_question_over_the_sessions_screen_is_laid_out_at_the_width_it_is_drawn_at() {
    let (_root, mut held, snapshot, sandbox, _receiver, sender) = held_on_for_test(true).await;
    let session = held.session().id().expect("a stored session");
    let logs = meka_host::relay::RELAY.attach_screen(8);
    let mut screen = screen_for_test(
        &mut held,
        snapshot,
        sandbox,
        receiver_for_test(),
        sender,
        logs,
    );
    let rows_at = |screen: &mut Screen<'_>, columns: u16| -> Vec<String> {
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(columns, 40))
            .expect("a terminal");
        terminal
            .draw(|frame| screen.draw(frame))
            .expect("the screen is drawn");
        crate::tests::rows_of(&terminal)
    };
    rows_at(&mut screen, 140);
    screen.open_sessions().await;
    rows_at(&mut screen, 140);
    rows_at(&mut screen, 60);
    let input = serde_json::json!({
        "path": "notes/kept/far/down/a/tree/of/them.txt",
        "content": "a line of words long enough to fold more than once on a narrow terminal, \
                    and not at all on a wide one",
    });
    let prompt = meka_runtime::event::Prompt {
        id: PromptId(Uuid::new_v4()),
        asked_by: session,
        turn_id: None,
        opened_at: chrono::Utc::now(),
        expires_at: None,
        kind: PromptKind::Approval {
            tool_name: "file_write".to_string(),
            input: input.clone(),
            primary_param: None,
            call: None,
        },
    };
    let Question::Approval(request) = question_of(prompt, Some(session)) else {
        panic!("the screen is asked an approval");
    };
    screen.open_approval(request);
    let shown = rows_at(&mut screen, 60);
    let laid_out = draw::approval_rows("file_write", &input, 60 - draw::RIGHT_MARGIN);
    assert!(laid_out.len() > 3, "the premise: the arguments fold");
    for row in laid_out {
        let row: String = row.spans.iter().map(|span| span.content.as_ref()).collect();
        assert!(
            shown.iter().any(|drawn| *drawn == row.trim_end()),
            "{row:?} is drawn as laid out for sixty columns: {shown:#?}"
        );
    }
}

/// While a switch is under way the sessions screen does not open, since it would take no key
/// until the screen had moved: `/session` is refused as a command the switch would cross is.
#[tokio::test]
async fn the_sessions_screen_does_not_open_while_the_screen_moves() {
    let (_root, mut held, snapshot, sandbox, _receiver, sender) = held_on_for_test(true).await;
    let store = held.runtime().store_for_test();
    listed_session(&store, "the other", "").await;
    let logs = meka_host::relay::RELAY.attach_screen(8);
    let mut screen = screen_for_test(
        &mut held,
        snapshot,
        sandbox,
        receiver_for_test(),
        sender,
        logs,
    );
    // As a `/fork` asked a moment ago leaves the screen.
    screen.switching = Some(SwitchTo::Fork);
    screen.waiting_on = Some(Request::Command("/fork").named());
    screen.waits.asked();
    screen.run_command_line("/session".to_string()).await;
    assert!(
        !matches!(screen.overlay, Some(Overlay::Sessions(_))),
        "no sessions screen opens"
    );
    let shown = panel_shows(&mut screen);
    assert!(
        shown.contains("`/session` cannot run while `/fork` is under way"),
        "{shown}"
    );
}

/// While the screen moves to the session Enter asked for, the sessions screen takes no key: a
/// removal asked then would be of the session the screen is about to be on. Nor does it take the
/// pointer, since what the move says back is said of the session under the cursor.
#[tokio::test]
async fn the_sessions_screen_takes_neither_a_key_nor_the_pointer_while_the_screen_moves() {
    let (_root, mut held, snapshot, sandbox, _receiver, sender) = held_on_for_test(true).await;
    let store = held.runtime().store_for_test();
    let other = listed_session(&store, "the other", "").await;
    let logs = meka_host::relay::RELAY.attach_screen(8);
    let mut screen = screen_for_test(
        &mut held,
        snapshot,
        sandbox,
        receiver_for_test(),
        sender,
        logs,
    );
    open_sessions_on_the_first(&mut screen).await;
    let wheel_down = MouseEvent {
        kind: MouseEventKind::ScrollDown,
        column: 6,
        row: 2,
        modifiers: crossterm::event::KeyModifiers::NONE,
    };
    screen.switching = Some(SwitchTo::Fork);
    screen.act_on_sessions(SessionsAction::Remove);
    assert_eq!(screen.focus(), Focus::Sessions, "nothing is asked");
    screen.handle_mouse(wheel_down);
    let shown = screen_rows(&mut screen);
    assert!(
        shown[18].starts_with(&format!(" {other} · ")),
        "the cursor stays where it was: {shown:#?}"
    );
    screen.switching = None;
    screen.handle_mouse(wheel_down);
    let shown = screen_rows(&mut screen);
    assert!(
        !shown[18].starts_with(&format!(" {other} · ")),
        "{shown:#?}"
    );
    screen.act_on_sessions(SessionsAction::Remove);
    assert_eq!(screen.focus(), Focus::SessionsQuestion);
}

/// Leaving waits for a removal under way, which the process going would cut short where it
/// stands: the first ask says so where the person is looking, and the screen leaves once the
/// removal is answered.
#[tokio::test]
async fn leaving_waits_for_a_removal_under_way() {
    let (_root, mut held, snapshot, sandbox, mut receiver, sender) = held_on_for_test(true).await;
    let store = held.runtime().store_for_test();
    listed_session(&store, "on its way out", "").await;
    let logs = meka_host::relay::RELAY.attach_screen(8);
    let mut screen = screen_for_test(
        &mut held,
        snapshot,
        sandbox,
        receiver_for_test(),
        sender,
        logs,
    );
    open_sessions_on_the_first(&mut screen).await;
    screen.act_on_sessions(SessionsAction::Remove);
    screen.act_on_sessions(SessionsAction::Confirm);
    screen.leave();
    assert!(!screen.leaving, "the removal is waited for");
    let shown = screen_rows(&mut screen);
    assert_eq!(
        shown[18], " Removing 1 session before leaving; ask again to leave now",
        "{shown:#?}"
    );
    pump_through(&mut screen, &mut receiver, |event| {
        matches!(event, UiEvent::SessionsRemoved { .. })
    })
    .await;
    assert!(screen.leaving, "and the screen leaves once it is answered");
}

/// A removal refused calls the wait off: the screen stays to say which sessions stayed, and the
/// next ask leaves. While a removal is waited for, a second ask leaves at once; the third Ctrl+C
/// and a hangup never wait.
#[tokio::test]
async fn a_removal_refused_keeps_the_screen_and_a_second_ask_leaves_at_once() {
    let (_root, mut held, snapshot, sandbox, mut receiver, sender) = held_on_for_test(true).await;
    let store = held.runtime().store_for_test();
    let kept = listed_session(&store, "kept by the store", "").await;
    store
        .run_sql_for_test(
            "CREATE TRIGGER refuse_session_deletes BEFORE DELETE ON sessions \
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
    open_sessions_on_the_first(&mut screen).await;
    screen.act_on_sessions(SessionsAction::Remove);
    screen.act_on_sessions(SessionsAction::Confirm);
    screen.close_overlay();
    screen.leave();
    assert!(!screen.leaving);
    assert_eq!(
        screen.hint.as_ref().map(|(hint, _)| hint.as_str()),
        Some("Removing 1 session before leaving; ask again to leave now"),
        "said above the composer, the sessions screen closed"
    );
    pump_through(&mut screen, &mut receiver, |event| {
        matches!(event, UiEvent::SessionsRemoved { .. })
    })
    .await;
    assert!(!screen.leaving, "the session stays, and the screen with it");
    assert!(
        screen.hint.is_none(),
        "what was said of the wait goes with it: {:?}",
        screen.hint
    );
    let shown = panel_shows(&mut screen);
    assert!(shown.contains("refused by the test"), "{shown}");
    screen.close_overlay();

    // Waited for again: the second ask does not wait.
    screen.removing.insert(kept);
    screen.leave();
    assert!(!screen.leaving, "the refusal ended the first wait");
    screen.leave();
    assert!(screen.leaving, "a second ask leaves at once");

    // The last rung of the Ctrl+C ladder, whose way out the holder has bounded already, and a
    // hangup wait for nothing.
    for leave in [
        (|screen| screen.climb_to(Escalation::Leave, None, false)) as fn(&mut Screen<'_>),
        |screen| screen.hang_up(),
    ] {
        screen.leaving = false;
        screen.waiting_to_leave = None;
        leave(&mut screen);
        assert!(screen.leaving);
        assert!(screen.waiting_to_leave.is_none());
    }
}

/// Removals asked one after the other are answered one at a time: the sessions of the one still
/// under way stay the screen's to give no key when another is answered, and to wait for before
/// it leaves.
#[tokio::test]
async fn a_removal_answered_leaves_the_others_under_way() {
    let (_root, mut held, snapshot, sandbox, mut receiver, sender) = held_on_for_test(true).await;
    let store = held.runtime().store_for_test();
    let going = listed_session(&store, "asked first, still going", "").await;
    listed_session(&store, "asked second", "").await;
    let logs = meka_host::relay::RELAY.attach_screen(8);
    let mut screen = screen_for_test(
        &mut held,
        snapshot,
        sandbox,
        receiver_for_test(),
        sender,
        logs,
    );
    screen.removing.insert(going);
    open_sessions_on_the_first(&mut screen).await;
    screen.act_on_sessions(SessionsAction::Remove);
    screen.act_on_sessions(SessionsAction::Confirm);
    assert_eq!(screen.removing.len(), 2);
    screen.leave();
    pump_through(&mut screen, &mut receiver, |event| {
        matches!(event, UiEvent::SessionsRemoved { .. })
    })
    .await;
    assert_eq!(
        screen.removing,
        std::collections::HashSet::from([going]),
        "the one answered alone is under way no more"
    );
    assert!(
        !screen.leaving,
        "and a way out asked for meanwhile waits for the other"
    );
}

/// Why a session the sessions screen lists was not renamed or pinned is said on it, by what
/// failed.
#[tokio::test]
async fn a_change_refused_is_said_on_the_sessions_screen() {
    let (_root, mut held, snapshot, sandbox, mut receiver, sender) = held_on_for_test(true).await;
    let store = held.runtime().store_for_test();
    listed_session(&store, "the other", "").await;
    store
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
    let said: fn(&UiEvent) -> bool = |event| matches!(event, UiEvent::Posted(Posted::Reply(_)));
    open_sessions_on_the_first(&mut screen).await;
    screen.act_on_sessions(SessionsAction::Rename);
    type_into_sessions(&mut screen, " renamed");
    screen.act_on_sessions(SessionsAction::SaveTitle);
    pump_through(&mut screen, &mut receiver, said).await;
    let shown = screen_rows(&mut screen);
    assert!(
        shown[18].starts_with(" Cannot set the title: ") && shown[18].contains("refused by"),
        "{shown:#?}"
    );
    assert!(shown[1].starts_with("   the other  "), "{shown:#?}");

    screen.act_on_sessions(SessionsAction::Pin);
    pump_through(&mut screen, &mut receiver, said).await;
    let shown = screen_rows(&mut screen);
    assert!(
        shown[18].starts_with(" Database error: ") && shown[18].contains("refused by"),
        "{shown:#?}"
    );
    assert_eq!(shown[0], " No project  2", "nothing is pinned: {shown:#?}");
}

/// A form's answer is typed as any field of one line is: Ctrl+W takes a word back and Ctrl+U
/// everything, and a paste lands as one line with every mark it came with, since the server reads
/// the answer and not a row's measure of it.
#[tokio::test]
async fn a_form_s_answer_is_typed_and_pasted_as_any_one_line_field_is() {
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
    let (responder, _asker) = tokio::sync::oneshot::channel();
    screen.handle_ui(UiEvent::LoginQuestion {
        prompt: ElicitationPrompt {
            server_name: "stub".to_string(),
            kind: ElicitationKind::Form {
                schema: serde_json::json!({"properties": {"name": {"type": "string"}}}),
            },
            message: "Your name?".to_string(),
            deadline: tokio::time::Instant::now() + Duration::from_secs(60),
            subagent_id: None,
        },
        responder,
    });
    let answer = |screen: &Screen<'_>| match &screen.overlay {
        Some(Overlay::Elicitation(elicitation)) => elicitation.answer.clone(),
        _ => panic!("the form is open"),
    };
    let none = crossterm::event::KeyModifiers::NONE;
    let control = crossterm::event::KeyModifiers::CONTROL;
    for character in "two words".chars() {
        screen.edit_question(KeyEvent::new(KeyCode::Char(character), none));
    }
    screen.edit_question(KeyEvent::new(KeyCode::Char('w'), control));
    assert_eq!(answer(&screen), "two ");
    screen.edit_question(KeyEvent::new(KeyCode::Char('u'), control));
    assert_eq!(answer(&screen), "");
    screen.paste("हिन्दी\r\nपाठ ✔\u{fe0f}".to_string());
    assert_eq!(answer(&screen), "हिन्दी पाठ ✔\u{fe0f}");
}

/// A removal that fails before any session is tried keeps them all, for the one reason, and
/// calls a wait to leave off. Said above a question, as an answer is while one is open, the
/// reason outlasts what was said of the wait, which goes.
#[tokio::test]
async fn a_removal_that_fails_whole_is_said_and_calls_the_wait_off() {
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
    let kept = vec![Uuid::new_v4(), Uuid::new_v4()];
    screen.removing.extend(&kept);
    screen.leave();
    let (responder, _asker) = tokio::sync::oneshot::channel();
    screen.handle_ui(UiEvent::LoginQuestion {
        prompt: ElicitationPrompt {
            server_name: "stub".to_string(),
            kind: ElicitationKind::Form {
                schema: serde_json::json!({"properties": {"name": {"type": "string"}}}),
            },
            message: "Your name?".to_string(),
            deadline: tokio::time::Instant::now() + Duration::from_secs(60),
            subagent_id: None,
        },
        responder,
    });
    screen.handle_ui(UiEvent::SessionsRemoved {
        ids: kept,
        removed: Err(meka_base::error::MekaError::Usage(
            "the store went away".to_string(),
        )),
    });
    assert!(screen.removing.is_empty());
    assert!(
        !screen.leaving,
        "the sessions stay, and the screen with them"
    );
    assert_eq!(
        screen.hint.as_ref().map(|(hint, _)| hint.as_str()),
        Some("2 sessions not removed: the store went away")
    );

    // What stands above the composer for another reason is not the wait's to take, whether a
    // wait is called off or none was.
    for waits in [false, true] {
        screen.close_overlay();
        let kept = vec![Uuid::new_v4()];
        screen.removing.extend(&kept);
        if waits {
            screen.leave();
        }
        screen.show_hint("Copied 3 rows");
        screen.handle_ui(UiEvent::SessionsRemoved {
            ids: kept,
            removed: Err(meka_base::error::MekaError::Usage(
                "the store went away".to_string(),
            )),
        });
        assert_eq!(
            screen.hint.as_ref().map(|(hint, _)| hint.as_str()),
            Some("Copied 3 rows"),
            "a wait called off: {waits}"
        );
    }
}

/// [`pump_until`], but for the history read whole for the view of a sub-agent, which is kept
/// back in `kept_back` and not handed to the screen.
async fn pump_without_the_history(
    screen: &mut Screen<'_>,
    receiver: &mut tokio::sync::mpsc::UnboundedReceiver<UiEvent>,
    kept_back: &mut Vec<UiEvent>,
    done: impl Fn(&Screen<'_>) -> bool,
) {
    let keep_back = |event| match event {
        event @ UiEvent::Reloaded {
            pane: PaneKey::Subagent(_),
            ..
        } => {
            kept_back.push(event);
            None
        }
        event => Some(event),
    };
    pump_each(screen, receiver, keep_back, done).await;
}

/// A reply of `words` the provider holds back until the gate handed back with it is opened.
fn gated_reply(
    words: &str,
) -> (
    tokio_util::sync::CancellationToken,
    Vec<meka_provider::mock::MockEvent>,
) {
    let gate = tokio_util::sync::CancellationToken::new();
    let mut reply = vec![meka_provider::mock::MockEvent::Hold { gate: gate.clone() }];
    reply.extend(meka_provider::mock::text_round(words));
    (gate, reply)
}

/// The view of a sub-agent open on `screen`.
fn view_on<'screen>(screen: &'screen Screen<'_>) -> &'screen subagent::View {
    match &screen.overlay {
        Some(Overlay::Subagent(view)) => view,
        _ => panic!("the view of a sub-agent is open"),
    }
}

/// How many of the rows the view of a sub-agent draws hold `text`.
fn drawn_in_view(screen: &Screen<'_>, text: &str) -> usize {
    view_on(screen)
        .pane
        .transcript
        .drawn()
        .filter(|entry| format!("{:?}", entry.item).contains(text))
        .count()
}

/// What the last row of the view of a sub-agent says.
fn view_says(screen: &Screen<'_>) -> String {
    view_on(screen)
        .last_row(100)
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect()
}

/// The rounds of a session that spawns one sub-agent, given `CHILD_TASK`, whose reply
/// `child_reply` is, and then says `PARENT_SAID`.
fn spawning_rounds(
    child_reply: Vec<meka_provider::mock::MockEvent>,
) -> Vec<Vec<meka_provider::mock::MockEvent>> {
    vec![
        meka_agent::testing::tool_round(vec![meka_agent::testing::call(
            "s1",
            "agent_spawn",
            serde_json::json!({"prompt": "CHILD_TASK"}),
        )]),
        child_reply,
        meka_provider::mock::text_round("PARENT_SAID"),
    ]
}

/// The view of a sub-agent at work shows what it has said and draws what it says next as it says
/// it, each once, and says when it has finished; the session's own transcript goes on behind it.
#[tokio::test]
async fn the_view_of_a_sub_agent_at_work_draws_what_it_says_as_it_says_it() {
    let (gate, child_reply) = gated_reply("CHILD_SAID");
    let (_root, mut held, snapshot, sandbox, mut receiver, sender) =
        held_scripted_for_test(false, "", spawning_rounds(child_reply), Vec::new()).await;
    let mut screen =
        settled_screen_for_test(&mut held, snapshot, sandbox, &mut receiver, sender).await;
    screen.start(Typed::Words("delegate".to_string()));
    pump_until(&mut screen, &mut receiver, |screen| {
        !screen.children.is_empty()
    })
    .await;
    let child = *screen.children.iter().next().expect("a sub-agent at work");
    screen
        .run_command_line(format!("/subagent show {child}"))
        .await;
    pump_until(&mut screen, &mut receiver, |screen| {
        drawn_in_view(screen, "CHILD_TASK") == 1
    })
    .await;
    assert!(view_says(&screen).contains(" · running"), "it runs");
    assert_eq!(drawn_in_view(&screen, "CHILD_SAID"), 0);
    gate.cancel();
    pump_until(&mut screen, &mut receiver, |screen| {
        view_says(screen).contains(" · finished")
    })
    .await;
    assert_eq!(drawn_in_view(&screen, "CHILD_SAID"), 1, "as it was said");
    assert_eq!(drawn_in_view(&screen, "CHILD_TASK"), 1);
    pump_until(&mut screen, &mut receiver, |screen| !screen.is_busy()).await;
    assert_eq!(
        drawn_with(&screen, "PARENT_SAID"),
        1,
        "the session's transcript went on behind the view"
    );
    assert_eq!(drawn_with(&screen, "CHILD_TASK"), 1, "its spawn call alone");
}

/// A view opened while a call of its sub-agent runs shows the call running, and what it returns
/// once it does: the reply that made the call was recorded before the view came, and the call
/// is answered all the same, once. The call here spawns a sub-agent of its own, which holds its
/// reply.
#[tokio::test]
async fn a_view_opened_while_a_call_runs_shows_what_the_call_returns() {
    let (gate, nested_reply) = gated_reply("NESTED_SAID");
    let spawns = |call: &str, task: &str| {
        meka_agent::testing::tool_round(vec![meka_agent::testing::call(
            call,
            "agent_spawn",
            serde_json::json!({"prompt": task}),
        )])
    };
    let provider = std::sync::Arc::new(meka_provider::mock::MockProvider::from_rounds(vec![
        spawns("s1", "CHILD_TASK"),
        spawns("s2", "NESTED_TASK"),
        nested_reply,
        meka_provider::mock::text_round("CHILD_SAID"),
        meka_provider::mock::text_round("PARENT_SAID"),
    ]));
    let (_root, mut held, snapshot, sandbox, mut receiver, sender) = held_answered_for_test(
        false,
        "",
        std::sync::Arc::clone(&provider) as std::sync::Arc<dyn meka_provider::Provider>,
        Vec::new(),
    )
    .await;
    let mut screen =
        settled_screen_for_test(&mut held, snapshot, sandbox, &mut receiver, sender).await;
    screen.start(Typed::Words("delegate".to_string()));
    tokio::time::timeout(Duration::from_secs(30), provider.streams_reach(3))
        .await
        .expect("the sub-agent's own sub-agent is asked for its reply");
    let session = screen.held.session().id().expect("a stored session");
    let listed = subagent::listed(screen.held.runtime(), session)
        .await
        .expect("listed");
    let child = listed
        .iter()
        .find(|subagent| subagent.depth == 0)
        .expect("the session's sub-agent")
        .id;
    screen
        .run_command_line(format!("/subagent show {child}"))
        .await;
    // The call as the view draws it, each time it does: whether it runs, and what it returned.
    let spawn_calls = |screen: &Screen<'_>| -> Vec<(crate::model::ToolState, Option<String>)> {
        view_on(screen)
            .pane
            .transcript
            .drawn()
            .filter_map(|entry| match &entry.item {
                Item::ToolCall {
                    name,
                    state,
                    result,
                    ..
                } if name == "agent_spawn" => Some((*state, result.clone())),
                _ => None,
            })
            .collect()
    };
    pump_until(&mut screen, &mut receiver, |screen| {
        drawn_in_view(screen, "CHILD_TASK") == 1 && !view_on(screen).pane.is_reading()
    })
    .await;
    assert_eq!(spawn_calls(&screen), [(
        crate::model::ToolState::Running,
        None
    )]);
    gate.cancel();
    pump_until(&mut screen, &mut receiver, |screen| {
        view_says(screen).contains(" · finished")
    })
    .await;
    let drawn = spawn_calls(&screen);
    let [(crate::model::ToolState::Done { is_error: false }, Some(returned))] = drawn.as_slice()
    else {
        panic!("the call, answered once: {drawn:?}");
    };
    assert!(returned.contains("NESTED_SAID"), "{returned}");
    assert_eq!(drawn_in_view(&screen, "CHILD_SAID"), 1);
    assert_eq!(drawn_in_view(&screen, "CHILD_TASK"), 1);
    pump_until(&mut screen, &mut receiver, |screen| !screen.is_busy()).await;
}

/// A provider that answers from `first` until a test hands it `then`: for rounds a test can
/// script only once it has seen what the first made, as a call that names a sub-agent by its id.
struct ScriptedInTwo {
    first: meka_provider::mock::MockProvider,
    then: std::sync::OnceLock<meka_provider::mock::MockProvider>,
}

impl ScriptedInTwo {
    fn now(&self) -> &meka_provider::mock::MockProvider {
        self.then.get().unwrap_or(&self.first)
    }
}

#[async_trait::async_trait]
impl meka_provider::Provider for ScriptedInTwo {
    async fn complete(
        &self,
        request: meka_provider::CompletionRequest<'_>,
        cancellation: tokio_util::sync::CancellationToken,
    ) -> meka_base::error::Result<meka_provider::Completion> {
        self.now().complete(request, cancellation).await
    }

    async fn stream(
        &self,
        request: meka_provider::CompletionRequest<'_>,
        event_sender: tokio::sync::mpsc::Sender<meka_provider::StreamEvent>,
        cancellation: tokio_util::sync::CancellationToken,
    ) -> meka_base::error::Result<()> {
        self.now().stream(request, event_sender, cancellation).await
    }
}

/// The view of a sub-agent that has finished follows it when its parent sends it more work, where
/// its reader left it: what it said before stays as the view holds it, scrolled where it was and
/// nothing of it read again, and what it says now is drawn as it says it.
#[tokio::test]
async fn the_view_of_a_finished_sub_agent_follows_it_when_it_is_sent_more_work() {
    // A first run taller than the screen, so the view can be scrolled away from its end.
    let first_run = format!("FIRST_RUN\n\n{}", "MORE_OF_IT\n\n".repeat(40));
    let provider = std::sync::Arc::new(ScriptedInTwo {
        first: meka_provider::mock::MockProvider::from_rounds(spawning_rounds(
            meka_provider::mock::text_round(&first_run),
        )),
        then: std::sync::OnceLock::new(),
    });
    let (_root, mut held, snapshot, sandbox, mut receiver, sender) = held_answered_for_test(
        false,
        "",
        std::sync::Arc::clone(&provider) as std::sync::Arc<dyn meka_provider::Provider>,
        Vec::new(),
    )
    .await;
    let mut screen =
        settled_screen_for_test(&mut held, snapshot, sandbox, &mut receiver, sender).await;
    screen.start(Typed::Words("delegate".to_string()));
    pump_until(&mut screen, &mut receiver, |screen| {
        drawn_with(screen, "PARENT_SAID") == 1 && !screen.is_busy()
    })
    .await;
    let session = screen.held.session().id().expect("a stored session");
    let listed = subagent::listed(screen.held.runtime(), session)
        .await
        .expect("listed");
    let [child] = listed.as_slice() else {
        panic!("one sub-agent: {listed:?}");
    };
    assert!(!child.running, "it has finished");
    screen
        .run_command_line(format!("/subagent show {}", child.id))
        .await;
    pump_until(&mut screen, &mut receiver, |screen| {
        drawn_in_view(screen, "FIRST_RUN") == 1 && !view_on(screen).pane.is_reading()
    })
    .await;
    assert!(view_says(&screen).contains(" · finished"));
    // Its reader scrolls up to what it said first.
    screen_rows(&mut screen);
    screen.shown_mut().viewport.scroll_to_top();
    screen_rows(&mut screen);
    assert!(!screen.shown().viewport.is_following(), "scrolled up");
    let read_for = view_on(&screen).pane.history_generation();
    let held: Vec<u64> = screen
        .shown()
        .transcript
        .drawn()
        .map(|entry| entry.id)
        .collect();
    // Its parent sends it more work, which it holds its answer to, once the view's watch waits
    // for its next run.
    let (runtime, waited_for) = (screen.held.runtime().clone(), child.id);
    tokio::time::timeout(Duration::from_secs(30), async {
        while runtime.waiting_for_test(waited_for) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the watch waits for the next run");
    let (gate, second_run) = gated_reply("SECOND_RUN");
    let more = meka_provider::mock::MockProvider::from_rounds(vec![
        meka_agent::testing::tool_round(vec![meka_agent::testing::call(
            "f1",
            "agent_followup",
            serde_json::json!({"id": child.id.to_string(), "prompt": "MORE_WORK"}),
        )]),
        second_run,
        meka_provider::mock::text_round("PARENT_DONE"),
    ]);
    assert!(provider.then.set(more).is_ok());
    screen.start(Typed::Words("send it more".to_string()));
    pump_until(&mut screen, &mut receiver, |screen| {
        view_says(screen).contains(" · running") && drawn_in_view(screen, "MORE_WORK") == 1
    })
    .await;
    assert_eq!(drawn_in_view(&screen, "FIRST_RUN"), 1);
    assert_eq!(drawn_in_view(&screen, "CHILD_TASK"), 1);
    assert_eq!(drawn_in_view(&screen, "SECOND_RUN"), 0);
    assert_eq!(
        view_on(&screen).pane.history_generation(),
        read_for,
        "nothing was read again"
    );
    let drawn: Vec<u64> = screen
        .shown()
        .transcript
        .drawn()
        .map(|entry| entry.id)
        .collect();
    assert!(
        drawn.starts_with(&held),
        "what the view held stays as it was: {held:?} then {drawn:?}"
    );
    screen_rows(&mut screen);
    assert!(
        !screen.shown().viewport.is_following(),
        "and the view stays where its reader left it"
    );
    gate.cancel();
    pump_until(&mut screen, &mut receiver, |screen| {
        drawn_in_view(screen, "SECOND_RUN") == 1 && view_says(screen).contains(" · finished")
    })
    .await;
    assert_eq!(drawn_in_view(&screen, "FIRST_RUN"), 1);
    assert_eq!(drawn_in_view(&screen, "MORE_WORK"), 1);
    pump_until(&mut screen, &mut receiver, |screen| !screen.is_busy()).await;
}

/// What a view was told of a run that has ended is not drawn over the next run: the run's words
/// are held behind the read of its history, which is still on its way when the sub-agent is sent
/// more work, and the history read for the new run holds them already.
#[tokio::test]
async fn what_a_view_was_told_of_a_run_that_ended_is_not_drawn_over_the_next_run() {
    let (first_gate, first_run) = gated_reply("FIRST_RUN");
    let provider = std::sync::Arc::new(ScriptedInTwo {
        first: meka_provider::mock::MockProvider::from_rounds(spawning_rounds(first_run)),
        then: std::sync::OnceLock::new(),
    });
    let (_root, mut held, snapshot, sandbox, mut receiver, sender) = held_answered_for_test(
        false,
        "",
        std::sync::Arc::clone(&provider) as std::sync::Arc<dyn meka_provider::Provider>,
        Vec::new(),
    )
    .await;
    let mut screen =
        settled_screen_for_test(&mut held, snapshot, sandbox, &mut receiver, sender).await;
    let (child, mut kept_back) =
        view_with_its_first_read_kept_back(&mut screen, &mut receiver, &provider.first).await;
    first_gate.cancel();
    pump_without_the_history(&mut screen, &mut receiver, &mut kept_back, |screen| {
        view_says(screen).contains(" · finished") && !screen.is_busy()
    })
    .await;
    assert_eq!(
        drawn_in_view(&screen, "FIRST_RUN"),
        0,
        "held behind the read"
    );
    let more = meka_provider::mock::MockProvider::from_rounds(vec![
        meka_agent::testing::tool_round(vec![meka_agent::testing::call(
            "f1",
            "agent_followup",
            serde_json::json!({"id": child.to_string(), "prompt": "MORE_WORK"}),
        )]),
        meka_provider::mock::text_round("SECOND_RUN"),
        meka_provider::mock::text_round("PARENT_DONE"),
    ]);
    assert!(provider.then.set(more).is_ok());
    screen.start(Typed::Words("send it more".to_string()));
    pump_without_the_history(&mut screen, &mut receiver, &mut kept_back, |screen| {
        view_says(screen).contains(" · running")
    })
    .await;
    // The reads land now, the one for the run that ended first.
    for event in kept_back.drain(..) {
        screen.handle_ui(event);
    }
    pump_until(&mut screen, &mut receiver, |screen| {
        drawn_in_view(screen, "SECOND_RUN") == 1
            && view_says(screen).contains(" · finished")
            && !screen.is_busy()
    })
    .await;
    assert_eq!(drawn_in_view(&screen, "FIRST_RUN"), 1, "from its history");
    assert_eq!(drawn_in_view(&screen, "CHILD_TASK"), 1);
    assert_eq!(drawn_in_view(&screen, "MORE_WORK"), 1);
}

/// A turn that ends while the history read for the view is on its way is closed once: the
/// snapshot the view attached with holds the turn in flight, the record read behind it says it
/// has ended, and the stream goes on to say so.
#[tokio::test]
async fn a_turn_that_ends_behind_the_read_of_its_history_is_closed_once() {
    let (gate, child_reply) = gated_reply("CHILD_SAID");
    let provider = std::sync::Arc::new(meka_provider::mock::MockProvider::from_rounds(
        spawning_rounds(child_reply),
    ));
    let (_root, mut held, snapshot, sandbox, mut receiver, sender) = held_answered_for_test(
        false,
        "",
        std::sync::Arc::clone(&provider) as std::sync::Arc<dyn meka_provider::Provider>,
        Vec::new(),
    )
    .await;
    let logs = meka_host::relay::RELAY.attach_screen(8);
    // A transcript that closes each turn with a row, as the default configuration's does.
    let mut screen = Screen::new(
        launch_for_test(snapshot, sandbox, receiver_for_test(), sender, logs),
        Transcript::new(super::super::model::Settings {
            turn_end_summary: meka_base::config::TurnEndFact::DEFAULT_SUMMARY.to_vec(),
            ..transcript_for_test().settings().clone()
        }),
        &mut held,
    );
    run_until_settled(&mut screen, &mut receiver, u64::MAX).await;
    screen.start(Typed::Words("delegate".to_string()));
    // The sub-agent has asked for its reply, so its turn is in flight with its task on record.
    provider.streams_reach(2).await;
    pump_until(&mut screen, &mut receiver, |screen| {
        !screen.children.is_empty()
    })
    .await;
    let child = *screen.children.iter().next().expect("a sub-agent at work");
    screen
        .run_command_line(format!("/subagent show {child}"))
        .await;
    // What the watch tells is handed to the screen, and kept to be told again.
    let mut attached = None;
    let mut told_since = Vec::new();
    let keeping = |event: UiEvent| {
        match &event {
            UiEvent::Subagent {
                told: subagent::Told::Attached(snapshot),
                ..
            } => attached = Some(snapshot.clone()),
            UiEvent::Subagent {
                told: subagent::Told::Event(event),
                ..
            } => told_since.push(std::sync::Arc::clone(event)),
            _ => {}
        }
        if attached.is_some() && told_since.is_empty() {
            // The view has attached, and the sub-agent goes on to end.
            gate.cancel();
        }
        Some(event)
    };
    pump_each(&mut screen, &mut receiver, keeping, |screen| {
        view_says(screen).contains(" · finished") && !screen.is_busy()
    })
    .await;
    let ends = |screen: &Screen<'_>| drawn_in_view(screen, "TurnEnd(");
    assert_eq!(ends(&screen), 1, "as it ran");
    // The same attach, read now that the turn has ended, then what the stream told behind it.
    let view = view_on(&screen).number();
    let attached = attached.expect("the view attached");
    assert!(
        attached.turn.is_some(),
        "the snapshot holds the turn in flight"
    );
    screen.handle_ui(UiEvent::Subagent {
        view,
        told: subagent::Told::Attached(attached.clone()),
    });
    pump_until(&mut screen, &mut receiver, |screen| {
        !view_on(screen).pane.is_reading()
    })
    .await;
    for event in &told_since {
        screen.handle_ui(UiEvent::Subagent {
            view,
            told: subagent::Told::Event(std::sync::Arc::clone(event)),
        });
    }
    assert_eq!(ends(&screen), 1, "closed once");
    assert_eq!(drawn_in_view(&screen, "CHILD_SAID"), 1);
    assert_eq!(drawn_in_view(&screen, "CHILD_TASK"), 1);
    // And once when its history is read again behind it: rows the stream left unsaid are told
    // just ahead of the turn's end, which then waits behind the read they ask for.
    screen.handle_ui(UiEvent::Subagent {
        view,
        told: subagent::Told::Attached(attached.clone()),
    });
    pump_until(&mut screen, &mut receiver, |screen| {
        !view_on(screen).pane.is_reading()
    })
    .await;
    for event in &told_since {
        if matches!(&**event, SessionEvent::Turn(TurnEvent::Ended(_))) {
            screen.handle_ui(UiEvent::Subagent {
                view,
                told: subagent::Told::Event(std::sync::Arc::new(SessionEvent::HistoryChanged {
                    position: attached.position,
                    because: HistoryChange::Unread,
                })),
            });
            assert!(view_on(&screen).pane.is_reading(), "read again");
        }
        screen.handle_ui(UiEvent::Subagent {
            view,
            told: subagent::Told::Event(std::sync::Arc::clone(event)),
        });
    }
    pump_until(&mut screen, &mut receiver, |screen| {
        !view_on(screen).pane.is_reading()
    })
    .await;
    assert_eq!(ends(&screen), 1, "closed once behind a read again");
    assert_eq!(drawn_in_view(&screen, "CHILD_SAID"), 1);
}

/// A key pressed as a question opens is judged by what the question took the place of. Over the
/// bare composer with nothing running, Esc and Ctrl+C wait as Enter does. While a `!command`
/// runs and no turn does, Ctrl+C over the composer passes, and kills the command and leaves the
/// question, above which the working row says a wait and offers no key; Esc waits. While a turn
/// runs, Ctrl+C over the composer stops it, and passes; over the completion list it would only
/// have closed the list, so it waits.
#[tokio::test]
async fn a_key_pressed_as_a_question_opens_is_held_unless_it_stops_what_it_was_aimed_at() {
    let (gate, reply) = gated_reply("SAID");
    let (_root, mut held, snapshot, sandbox, mut receiver, sender) =
        held_scripted_for_test(true, "", vec![reply], Vec::new()).await;
    let mut screen =
        settled_screen_for_test(&mut held, snapshot, sandbox, &mut receiver, sender).await;
    let asked = || {
        Question::Approval(ApprovalRequest {
            tool_name: "file_write".to_string(),
            input: serde_json::json!({"path": "notes.txt"}),
            subagent_id: None,
            prompt: PromptId(Uuid::new_v4()),
            turn: None,
        })
    };
    let none = crossterm::event::KeyModifiers::NONE;
    let esc = KeyEvent::new(KeyCode::Esc, none);
    let enter = KeyEvent::new(KeyCode::Enter, none);
    let ctrl_c = KeyEvent::new(KeyCode::Char('c'), crossterm::event::KeyModifiers::CONTROL);
    let holds = |screen: &Screen<'_>, key: KeyEvent| {
        let focus = screen.focus();
        let action = action_for(&key, focus, screen.composer_state());
        screen.question_holds(&key, focus, action)
    };
    screen.ask(asked());
    for key in [esc, ctrl_c, enter] {
        assert!(holds(&screen, key), "nothing runs: {key:?}");
    }
    screen.close_overlay();

    screen.shell = Some(ShellRun {
        id: 0,
        started: Instant::now(),
        stop: tokio_util::sync::CancellationToken::new(),
        pid: None,
        ended: false,
    });
    screen.ask(asked());
    assert!(holds(&screen, esc), "Esc would deny, not stop the command");
    assert!(!holds(&screen, ctrl_c), "Ctrl+C stops the command");
    assert_eq!(
        screen.working_row().map(|(activity, _)| activity),
        Some(view::Activity::Waiting),
        "Esc is not offered as the stop over a question it would answer"
    );
    screen.interrupt();
    assert!(screen.shell.is_none(), "the command is killed");
    assert!(screen.overlay_is_question(), "and the question stays");
    screen.close_overlay();

    screen.start(Typed::Words("go".to_string()));
    pump_until(&mut screen, &mut receiver, |screen| {
        screen.pane.transcript.turn_running()
    })
    .await;
    screen.ask(asked());
    assert!(!holds(&screen, ctrl_c), "Ctrl+C stops the turn");
    assert!(holds(&screen, esc));
    screen.close_overlay();
    screen
        .composer
        .edit(KeyEvent::new(KeyCode::Char('/'), none));
    screen.suggest();
    assert_eq!(screen.focus(), Focus::Completion);
    screen.ask(asked());
    assert!(
        holds(&screen, ctrl_c),
        "over the completion list, Ctrl+C was to close the list and leave the turn"
    );
    screen.close_overlay();
    gate.cancel();
    pump_until(&mut screen, &mut receiver, |screen| !screen.is_busy()).await;
}

/// What a sub-agent's inbox holds is told to its view once, whenever it changes: words steered in
/// while it runs by the run's own stream, and not again from the process's once the run has
/// ended; words left for it after that as they are left. One run is attached to once. The watch
/// hears its own sub-agent alone: words left for another are not drawn, and another's removal
/// leaves the view open.
#[tokio::test]
async fn the_watch_tells_each_change_of_a_sub_agent_s_inbox_once() {
    let (gate, child_reply) = gated_reply("CHILD_SAID");
    let provider = std::sync::Arc::new(ScriptedInTwo {
        first: meka_provider::mock::MockProvider::from_rounds(vec![
            meka_agent::testing::tool_round(vec![meka_agent::testing::call(
                "s1",
                "agent_spawn",
                serde_json::json!({"prompt": "CHILD_TASK", "background": true}),
            )]),
            meka_provider::mock::text_round("PARENT_SAID"),
            child_reply,
        ]),
        then: std::sync::OnceLock::new(),
    });
    let (_root, mut held, snapshot, sandbox, mut receiver, sender) = held_answered_for_test(
        false,
        "\n[background]\nenabled = true\n",
        std::sync::Arc::clone(&provider) as std::sync::Arc<dyn meka_provider::Provider>,
        Vec::new(),
    )
    .await;
    // The sub-agent's call waits before it sends its turn, so the session's own next round is
    // asked for ahead of the sub-agent's first.
    let turn = std::sync::Arc::new(meka_runtime::tree::Held::default());
    held.runtime()
        .hold_children_for_test(meka_runtime::tree::ChildHolds {
            turn: Some(std::sync::Arc::clone(&turn)),
            ..Default::default()
        });
    let mut screen =
        settled_screen_for_test(&mut held, snapshot, sandbox, &mut receiver, sender).await;
    screen.start(Typed::Words("delegate".to_string()));
    pump_until(&mut screen, &mut receiver, |screen| {
        drawn_with(screen, "PARENT_SAID") == 1 && !screen.is_busy()
    })
    .await;
    turn.open.notify_one();
    tokio::time::timeout(Duration::from_secs(30), provider.first.streams_reach(3))
        .await
        .expect("the sub-agent is asked for its reply");
    let child = *screen.children.iter().next().expect("a sub-agent at work");
    // Two more of the session's sub-agents, neither the one on view: one to leave words for,
    // one to remove.
    let session = screen.held.session().id().expect("a stored session");
    let store = screen.held.runtime().store_for_test();
    let beside = crate::tests::stored_subagent(&store, session, "BESIDE_TASK").await;
    let removed = crate::tests::stored_subagent(&store, session, "REMOVED_TASK").await;
    let steer = |call: &str, to: Uuid, message: &str| {
        meka_agent::testing::tool_round(vec![meka_agent::testing::call(
            call,
            "agent_steer",
            serde_json::json!({"id": to.to_string(), "message": message}),
        )])
    };
    let more = meka_provider::mock::MockProvider::from_rounds(vec![
        steer("s2", child, "STEERED_WORDS"),
        meka_provider::mock::text_round("PARENT_STEERED"),
        // The sub-agent's, once it has read what was steered in.
        meka_provider::mock::text_round("CHILD_READ_IT"),
        // The session's, told that its sub-agent has finished.
        meka_provider::mock::text_round("PARENT_HEARD"),
        steer("s3", beside, "WORDS_FOR_ANOTHER"),
        steer("s4", child, "LATER_WORDS"),
        meka_provider::mock::text_round("PARENT_LEFT_MORE"),
    ]);
    assert!(provider.then.set(more).is_ok());
    screen
        .run_command_line(format!("/subagent show {child}"))
        .await;
    // What the watch tells of the words steered in, and how often it attaches.
    let mut told_of_the_steered = Vec::new();
    let mut attached = 0;
    let mut counting = |event: UiEvent| {
        match &event {
            UiEvent::Subagent {
                told: subagent::Told::Attached(_),
                ..
            } => attached += 1,
            UiEvent::Subagent {
                told: subagent::Told::Event(told),
                ..
            } => {
                if let SessionEvent::Inbox(change) = &**told
                    && change.item.body.contains("STEERED_WORDS")
                {
                    told_of_the_steered.push(change.item.state());
                }
            }
            _ => {}
        }
        Some(event)
    };
    let mut follow = async |screen: &mut Screen<'_>, done: &dyn Fn(&Screen<'_>) -> bool| {
        pump_each(screen, &mut receiver, &mut counting, done).await;
    };
    follow(&mut screen, &|screen| {
        drawn_in_view(screen, "CHILD_TASK") == 1
    })
    .await;
    screen.start(Typed::Words("steer it".to_string()));
    follow(&mut screen, &|screen| {
        drawn_with(screen, "PARENT_STEERED") == 1 && !screen.is_busy()
    })
    .await;
    gate.cancel();
    follow(&mut screen, &|screen| {
        view_says(screen).contains(" · finished")
            && drawn_with(screen, "PARENT_HEARD") == 1
            && !screen.is_busy()
    })
    .await;
    // What becomes of another session is none of the view's: one removed does not take the
    // view with it, and words left for another are not drawn in it.
    screen
        .held
        .runtime()
        .catalog()
        .delete(removed)
        .await
        .expect("another sub-agent is removed");
    // Words left now are told behind everything the watch held of the run.
    screen.start(Typed::Words("leave it a word".to_string()));
    follow(&mut screen, &|screen| {
        drawn_in_view(screen, "LATER_WORDS") == 1 && !screen.is_busy()
    })
    .await;
    assert_eq!(drawn_in_view(&screen, "WORDS_FOR_ANOTHER"), 0);
    assert_eq!(
        told_of_the_steered,
        [
            meka_base::inbox::InboxState::Pending,
            meka_base::inbox::InboxState::Appended,
            meka_base::inbox::InboxState::Delivered
        ],
        "as they arrived, as they were read and as the turn that read them ended, each once"
    );
    assert_eq!(attached, 1, "one run, attached to once");
    assert_eq!(drawn_in_view(&screen, "STEERED_WORDS"), 1);
    assert_eq!(drawn_in_view(&screen, "CHILD_READ_IT"), 1);
}

/// Have `screen`'s session delegate, and open the view of its sub-agent once that sub-agent has
/// asked `provider` for its reply, so that its task is on record and the view's first read has a
/// page to bring. That read is kept back: handed back with the sub-agent, as
/// [`pump_without_the_history`] keeps it.
async fn view_with_its_first_read_kept_back(
    screen: &mut Screen<'_>,
    receiver: &mut tokio::sync::mpsc::UnboundedReceiver<UiEvent>,
    provider: &meka_provider::mock::MockProvider,
) -> (Uuid, Vec<UiEvent>) {
    screen.start(Typed::Words("delegate".to_string()));
    tokio::time::timeout(Duration::from_secs(30), provider.streams_reach(2))
        .await
        .expect("the sub-agent is asked for its reply");
    pump_until(screen, receiver, |screen| !screen.children.is_empty()).await;
    let child = *screen.children.iter().next().expect("a sub-agent at work");
    screen
        .run_command_line(format!("/subagent show {child}"))
        .await;
    let mut kept_back = Vec::new();
    pump_without_the_history(screen, receiver, &mut kept_back, |screen| {
        view_on(screen).pane.is_reading()
    })
    .await;
    (child, kept_back)
}

/// Bring `screen`, on a session scripted to delegate ([`spawning_rounds`]) with its sub-agent's
/// reply behind `gate`, to the view of that sub-agent as its session is held where it begins to
/// close: the gate opened, its turn has ended, its stream is still open, and nothing more is told
/// on it. The sub-agent, and the hold, which lets its session go once told to.
async fn view_a_sub_agent_held_closing(
    screen: &mut Screen<'_>,
    receiver: &mut tokio::sync::mpsc::UnboundedReceiver<UiEvent>,
    gate: &tokio_util::sync::CancellationToken,
) -> (Uuid, std::sync::Arc<meka_runtime::tree::Held>) {
    let closing = std::sync::Arc::new(meka_runtime::tree::Held::default());
    screen
        .held
        .runtime()
        .hold_children_for_test(meka_runtime::tree::ChildHolds {
            closing: Some(std::sync::Arc::clone(&closing)),
            ..Default::default()
        });
    screen.start(Typed::Words("delegate".to_string()));
    pump_until(screen, receiver, |screen| !screen.children.is_empty()).await;
    let child = *screen.children.iter().next().expect("a sub-agent at work");
    screen
        .run_command_line(format!("/subagent show {child}"))
        .await;
    pump_until(screen, receiver, |screen| {
        drawn_in_view(screen, "CHILD_TASK") == 1 && !view_on(screen).pane.is_reading()
    })
    .await;
    gate.cancel();
    tokio::time::timeout(Duration::from_secs(30), closing.reached.notified())
        .await
        .expect("the sub-agent's session begins to close");
    (child, closing)
}

/// Words left for a sub-agent that no stream told its view, written as its run ended, are drawn
/// waiting once the run has: the watch says what waits each time it finds the sub-agent not
/// running. A run that ended with everything handed over reads nothing of its history again.
#[tokio::test]
async fn a_view_draws_the_words_left_as_its_sub_agent_s_run_ended() {
    let (gate, child_reply) = gated_reply("CHILD_SAID");
    let (_root, mut held, snapshot, sandbox, mut receiver, sender) =
        held_scripted_for_test(false, "", spawning_rounds(child_reply), Vec::new()).await;
    let mut screen =
        settled_screen_for_test(&mut held, snapshot, sandbox, &mut receiver, sender).await;
    let (child, closing) = view_a_sub_agent_held_closing(&mut screen, &mut receiver, &gate).await;
    let left =
        meka_store::inbox::NewInboxItem::from_parts(child, InboxClass::Steer, None, "LEFT_UNHEARD")
            .expect("an item");
    screen
        .held
        .runtime()
        .store_for_test()
        .inbox_store()
        .enqueue(left)
        .await
        .expect("left in its inbox");
    let read = view_on(&screen).pane.history_generation();
    closing.open.notify_one();
    pump_until(&mut screen, &mut receiver, |screen| {
        drawn_in_view(screen, "LEFT_UNHEARD") == 1 && view_says(screen).contains(" · finished")
    })
    .await;
    pump_until(&mut screen, &mut receiver, |screen| !screen.is_busy()).await;
    assert_eq!(drawn_in_view(&screen, "LEFT_UNHEARD"), 1, "drawn once");
    assert_eq!(
        view_on(&screen).pane.history_generation(),
        read,
        "its history is not read again"
    );
    assert_eq!(drawn_in_view(&screen, "CHILD_SAID"), 1);
}

/// A run that ends on a row history leaves out, a failure while the sub-agent reasoned, whose
/// cut reply a repair follows, has handed its view everything: the view reads nothing again, so
/// what it drew stays, the failure's own reason among it, which no record keeps. A view opened
/// on that sub-agent afterwards holds its log to the end too, and reads nothing again when the
/// sub-agent is found not running once more.
#[tokio::test]
async fn a_run_that_ends_on_a_row_history_leaves_out_is_not_read_again() {
    let gate = tokio_util::sync::CancellationToken::new();
    let child_reply = vec![
        meka_provider::mock::MockEvent::Hold { gate: gate.clone() },
        meka_provider::mock::MockEvent::ThinkingDelta {
            text: "CHILD_THOUGHT".to_string(),
        },
        meka_provider::mock::MockEvent::Fail {
            message: "REASON_IT_FAILED".to_string(),
        },
    ];
    let (_root, mut held, snapshot, sandbox, mut receiver, sender) =
        held_scripted_for_test(false, "", spawning_rounds(child_reply), Vec::new()).await;
    let mut screen =
        settled_screen_for_test(&mut held, snapshot, sandbox, &mut receiver, sender).await;
    let (child, closing) = view_a_sub_agent_held_closing(&mut screen, &mut receiver, &gate).await;
    let read = view_on(&screen).pane.history_generation();
    closing.open.notify_one();
    pump_until(&mut screen, &mut receiver, |screen| {
        view_says(screen).contains(" · finished") && !screen.is_busy()
    })
    .await;
    assert_eq!(
        view_on(&screen).pane.history_generation(),
        read,
        "its history is not read again"
    );
    assert_eq!(drawn_in_view(&screen, "REASON_IT_FAILED"), 1);

    screen.close_overlay();
    screen
        .run_command_line(format!("/subagent show {child}"))
        .await;
    pump_until(&mut screen, &mut receiver, |screen| {
        drawn_in_view(screen, "CHILD_TASK") == 1 && !view_on(screen).pane.is_reading()
    })
    .await;
    let read = view_on(&screen).pane.history_generation();
    let log_end = screen
        .held
        .runtime()
        .store_for_test()
        .last_log_row(child)
        .await
        .expect("the log's end");
    let view = view_on(&screen).number();
    screen.handle_ui(UiEvent::Subagent {
        view,
        told: subagent::Told::Idle { log_end },
    });
    assert_eq!(
        view_on(&screen).pane.history_generation(),
        read,
        "found not running again, it reads nothing again"
    );
}

/// A run that fails while the history read for its view is still on its way keeps what it told:
/// the view takes it once that read lands, the failure's reason with it, and reads nothing in
/// its place, since no record holds a run's own words.
#[tokio::test]
async fn a_run_that_ends_behind_the_first_read_of_its_view_keeps_what_it_told() {
    let gate = tokio_util::sync::CancellationToken::new();
    let child_reply = vec![
        meka_provider::mock::MockEvent::Hold { gate: gate.clone() },
        meka_provider::mock::MockEvent::Fail {
            message: "REASON_IT_FAILED".to_string(),
        },
    ];
    let provider = std::sync::Arc::new(meka_provider::mock::MockProvider::from_rounds(
        spawning_rounds(child_reply),
    ));
    let (_root, mut held, snapshot, sandbox, mut receiver, sender) = held_answered_for_test(
        false,
        "",
        std::sync::Arc::clone(&provider) as std::sync::Arc<dyn meka_provider::Provider>,
        Vec::new(),
    )
    .await;
    let mut screen =
        settled_screen_for_test(&mut held, snapshot, sandbox, &mut receiver, sender).await;
    let (_, mut kept_back) =
        view_with_its_first_read_kept_back(&mut screen, &mut receiver, &provider).await;
    gate.cancel();
    pump_without_the_history(&mut screen, &mut receiver, &mut kept_back, |screen| {
        view_says(screen).contains(" · finished") && !screen.is_busy()
    })
    .await;
    assert_eq!(kept_back.len(), 1, "one read, and none in its place");
    for event in kept_back.drain(..) {
        screen.handle_ui(event);
    }
    assert!(!view_on(&screen).pane.is_reading());
    assert_eq!(drawn_in_view(&screen, "REASON_IT_FAILED"), 1);
    assert_eq!(drawn_in_view(&screen, "CHILD_TASK"), 1);
}

/// A view found behind its sub-agent's log while a read of its history is still on its way is
/// held against the log once that read has landed, and reads what is recorded again then: the
/// row no stream handed it is drawn, and what the run said is drawn once.
#[tokio::test]
async fn a_view_behind_its_log_reads_again_once_the_read_on_its_way_lands() {
    let (gate, child_reply) = gated_reply("CHILD_SAID");
    let provider = std::sync::Arc::new(meka_provider::mock::MockProvider::from_rounds(
        spawning_rounds(child_reply),
    ));
    let (_root, mut held, snapshot, sandbox, mut receiver, sender) = held_answered_for_test(
        false,
        "",
        std::sync::Arc::clone(&provider) as std::sync::Arc<dyn meka_provider::Provider>,
        Vec::new(),
    )
    .await;
    let closing = std::sync::Arc::new(meka_runtime::tree::Held::default());
    held.runtime()
        .hold_children_for_test(meka_runtime::tree::ChildHolds {
            closing: Some(std::sync::Arc::clone(&closing)),
            ..Default::default()
        });
    let mut screen =
        settled_screen_for_test(&mut held, snapshot, sandbox, &mut receiver, sender).await;
    let (child, mut kept_back) =
        view_with_its_first_read_kept_back(&mut screen, &mut receiver, &provider).await;
    gate.cancel();
    tokio::time::timeout(Duration::from_secs(30), closing.reached.notified())
        .await
        .expect("the sub-agent's session begins to close");
    // A row in its log that no stream tells of.
    screen
        .held
        .runtime()
        .store_for_test()
        .save_event_marking_inbox(
            child,
            &meka_base::conversation::Event::Append(meka_base::conversation::Message::user(
                "UNSEEN_ROW",
            )),
            &[],
            None,
        )
        .await
        .expect("a row is written");
    closing.open.notify_one();
    pump_without_the_history(&mut screen, &mut receiver, &mut kept_back, |screen| {
        view_says(screen).contains(" · finished") && !screen.is_busy()
    })
    .await;
    assert_eq!(
        kept_back.len(),
        1,
        "nothing is read while a read is on its way"
    );
    for event in kept_back.drain(..) {
        screen.handle_ui(event);
    }
    pump_until(&mut screen, &mut receiver, |screen| {
        drawn_in_view(screen, "UNSEEN_ROW") == 1 && !view_on(screen).pane.is_reading()
    })
    .await;
    for drawn_once in ["UNSEEN_ROW", "CHILD_SAID", "CHILD_TASK"] {
        assert_eq!(drawn_in_view(&screen, drawn_once), 1, "{drawn_once}");
    }
}

/// What the watch tells of a sub-agent that was removed takes its view with it, and so does the
/// removal itself, told while the sub-agent does not run. What was selected in the view goes
/// with the view: nothing of it is lit on the session's transcript.
#[tokio::test]
async fn a_sub_agent_that_is_removed_takes_its_view_with_it() {
    let (_root, mut held, snapshot, sandbox, mut receiver, sender) = held_on_for_test(true).await;
    let session = held.session().id().expect("a stored session");
    let store = held.runtime().store_for_test();
    let child = crate::tests::stored_subagent(&store, session, "CHILD_TASK").await;
    let mut screen =
        settled_screen_for_test(&mut held, snapshot, sandbox, &mut receiver, sender).await;
    screen
        .run_command_line(format!("/subagent show {child}"))
        .await;
    pump_until(&mut screen, &mut receiver, |screen| {
        drawn_in_view(screen, "CHILD_TASK") == 1
    })
    .await;
    screen_rows(&mut screen);
    let mouse = |kind, column| MouseEvent {
        kind,
        column,
        row: 1,
        modifiers: crossterm::event::KeyModifiers::NONE,
    };
    screen.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 2));
    screen.handle_mouse(mouse(MouseEventKind::Drag(MouseButton::Left), 12));
    assert!(
        view_on(&screen)
            .pane
            .selection
            .is_some_and(|selection| selection.dragged),
        "words of the view are selected"
    );
    screen
        .held
        .runtime()
        .catalog()
        .delete(child)
        .await
        .expect("the sub-agent is removed");
    pump_until(&mut screen, &mut receiver, |screen| {
        !matches!(screen.overlay, Some(Overlay::Subagent(_)))
    })
    .await;
    assert!(panel_shows(&mut screen).contains("The sub-agent is no longer stored"));
    assert!(screen.shown().selection.is_none(), "and nothing stays lit");
}

/// `/subagent` lists the sub-agents of the session held, its own under each, by id, state and
/// task; the pick opens the view of one, which shows what is recorded of a sub-agent that has
/// finished; `q` closes it and Esc goes back to the list, the cursor on the one left.
#[tokio::test]
async fn the_sub_agents_of_the_session_are_picked_from_a_list_and_read_in_a_view() {
    let (_root, mut held, snapshot, sandbox, mut receiver, sender) = held_on_for_test(true).await;
    let session = held.session().id().expect("a stored session");
    let store = held.runtime().store_for_test();
    let older = crate::tests::stored_subagent(&store, session, "OLDER_TASK").await;
    let nested = crate::tests::stored_subagent(&store, older, "NESTED_TASK").await;
    let newer = crate::tests::stored_subagent(&store, session, "NEWER_TASK").await;
    let mut screen =
        settled_screen_for_test(&mut held, snapshot, sandbox, &mut receiver, sender).await;
    screen.run_command_line("/subagent".to_string()).await;
    let short = |id: Uuid| id.to_string()[..meka_base::text::ID_PREFIX].to_string();
    let rows = screen_rows(&mut screen);
    let listed: Vec<&String> = rows.iter().filter(|row| row.contains("finished")).collect();
    assert_eq!(listed, [
        &format!("  {}    finished  NEWER_TASK", short(newer)),
        &format!("  {}    finished  OLDER_TASK", short(older)),
        &format!("    {}  finished  NESTED_TASK", short(nested)),
    ]);
    // The second row's pick: the older one.
    let Some(Overlay::Panel { panel, .. }) = screen.overlay.as_mut() else {
        panic!("the list is open");
    };
    panel.pick_next();
    screen.pick_panel().await;
    pump_until(&mut screen, &mut receiver, |screen| {
        drawn_in_view(screen, "OLDER_TASK") == 1
    })
    .await;
    assert_eq!(view_on(&screen).id(), older);
    let rows = screen_rows(&mut screen);
    assert_eq!(
        rows.last().map(String::as_str),
        Some(
            format!(
                "  {} · finished · OLDER_TASK  PgUp/PgDn to scroll · Esc to go back · q to close",
                short(older)
            )
            .as_str()
        )
    );
    assert!(
        rows.iter()
            .any(|row| row.contains("OLDER_TASK") && row.starts_with('▎')),
        "its task is drawn as the prompt it was: {rows:#?}"
    );
    assert_eq!(drawn_with(&screen, "OLDER_TASK"), 0, "not on the session's");
    // What a command asked earlier answers now is said above the last row, and the view stays.
    screen.reply("SAID_BEHIND_THE_VIEW.");
    assert_eq!(view_on(&screen).id(), older);
    assert!(
        screen_rows(&mut screen)
            .iter()
            .any(|row| row.contains("SAID_BEHIND_THE_VIEW")),
        "drawn above the view's last row"
    );
    // Esc: back to the list, the cursor on the one the view was of.
    let escape = KeyEvent::new(KeyCode::Esc, crossterm::event::KeyModifiers::NONE);
    assert_eq!(
        action_for(&escape, screen.focus(), screen.composer_state()),
        Action::Subagent(SubagentAction::Back)
    );
    screen.back_to_subagents().await;
    screen.pick_panel().await;
    assert_eq!(view_on(&screen).id(), older, "the cursor was on it");
    // `q`: the view goes, and the session's transcript is back.
    screen.close_overlay();
    assert!(screen.overlay.is_none());
    assert!(
        screen_rows(&mut screen)
            .iter()
            .any(|row| row.contains("SAID_BEFORE")),
        "the session's own conversation"
    );
}

/// Bring `screen` to the view of `child` over two conversations that each run past the screen
/// in thinking blocks, so each has somewhere to scroll to, either way, and blocks to open: what
/// acts on the wrong one of them shows. The session's own is let go of for its blocks, so no
/// prompt of it sticks at its top, and stands ten rows above its end; the rows it draws there
/// are handed back, for what it draws once the view is closed to be held against.
async fn view_over_long_conversations(
    screen: &mut Screen<'_>,
    receiver: &mut tokio::sync::mpsc::UnboundedReceiver<UiEvent>,
    child: Uuid,
) -> Vec<String> {
    let fill = |pane: &mut Pane| {
        for block in 0..40 {
            pane.transcript.push(Item::Thinking {
                text: format!("THOUGHT_{block}\n\n").repeat(9),
                estimate: None,
                ended: true,
            });
        }
    };
    screen.pane.transcript.forget_session();
    fill(&mut screen.pane);
    screen_rows(screen);
    screen.pane.viewport.scroll_by(-10);
    let behind = screen_rows(screen);
    screen
        .run_command_line(format!("/subagent show {child}"))
        .await;
    pump_until(screen, receiver, |screen| {
        drawn_in_view(screen, "CHILD_TASK") == 1
    })
    .await;
    fill(screen.shown_mut());
    screen_rows(screen);
    behind
}

/// Where `pane` stands: whether it follows its end, whether it is near its top, where its cursor
/// is, what its two toggles last set, and which of its items show open.
fn standing(pane: &Pane) -> (bool, bool, Option<usize>, bool, bool, Vec<bool>) {
    (
        pane.viewport.is_following(),
        pane.viewport.is_near_top(),
        pane.viewport.cursor().map(|stop| stop.index),
        pane.transcript.thinking_shown(),
        pane.transcript.tools_expanded(),
        pane.transcript
            .drawn()
            .map(|entry| entry.expanded)
            .collect(),
    )
}

/// The keys of the view of a sub-agent act on the conversation on view, each of them, and the
/// session's own, behind it, stays as it was; any key lets go of what was selected in the view,
/// and what is pasted goes nowhere.
#[tokio::test]
async fn the_keys_act_on_the_conversation_on_view() {
    let (_root, mut held, snapshot, sandbox, mut receiver, sender) = held_on_for_test(true).await;
    let session = held.session().id().expect("a stored session");
    let store = held.runtime().store_for_test();
    let child = crate::tests::stored_subagent(&store, session, "CHILD_TASK").await;
    let mut screen =
        settled_screen_for_test(&mut held, snapshot, sandbox, &mut receiver, sender).await;
    let drawn_behind = view_over_long_conversations(&mut screen, &mut receiver, child).await;
    let mut terminal =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 20)).expect("a terminal");
    let behind = standing(&screen.pane);
    let (none, control, alt) = (
        crossterm::event::KeyModifiers::NONE,
        crossterm::event::KeyModifiers::CONTROL,
        crossterm::event::KeyModifiers::ALT,
    );
    for (code, modifiers) in [
        (KeyCode::PageUp, none),
        (KeyCode::Home, control),
        (KeyCode::PageDown, none),
        (KeyCode::End, control),
        (KeyCode::Up, alt),
        (KeyCode::Up, alt),
        (KeyCode::Down, alt),
        (KeyCode::Enter, none),
        (KeyCode::Char('t'), control),
        (KeyCode::Char('o'), control),
    ] {
        let before = (standing(screen.shown()), screen_rows(&mut screen));
        screen
            .handle_key(KeyEvent::new(code, modifiers), &mut terminal)
            .await;
        let after = (standing(screen.shown()), screen_rows(&mut screen));
        assert_ne!(before, after, "{modifiers:?} {code:?} acts on the view");
        assert_eq!(
            standing(&screen.pane),
            behind,
            "{modifiers:?} {code:?} leaves the session's alone"
        );
    }
    screen.shown_mut().selection = Some(Selection {
        anchor: (0, 0),
        head: (4, 4),
        dragged: true,
    });
    screen
        .handle_key(KeyEvent::new(KeyCode::Char('x'), none), &mut terminal)
        .await;
    assert!(
        screen.shown().selection.is_none(),
        "a key lets the view's selection go"
    );
    screen.paste("PASTED".to_string());
    assert!(screen.composer.is_empty(), "a paste has nowhere to go");
    screen.close_overlay();
    assert_eq!(screen_rows(&mut screen), drawn_behind);
}

/// The pointer acts on the conversation on view: it lights the block it is over until it is
/// gone, the wheel scrolls the sub-agent's conversation, the bar of the prompt stuck at its top
/// brings that prompt back, the pill returns to its end, a click opens a block of it, and a drag
/// lights its words, which copy as its rows do. The session's own conversation, behind it, stays as
/// it was.
#[tokio::test]
async fn the_pointer_acts_on_the_conversation_on_view() {
    let (_root, mut held, snapshot, sandbox, mut receiver, sender) = held_on_for_test(true).await;
    let session = held.session().id().expect("a stored session");
    let store = held.runtime().store_for_test();
    let child = crate::tests::stored_subagent(&store, session, "CHILD_TASK").await;
    let mut screen =
        settled_screen_for_test(&mut held, snapshot, sandbox, &mut receiver, sender).await;
    let drawn_behind = view_over_long_conversations(&mut screen, &mut receiver, child).await;
    let at = |kind, column: usize, row: usize| MouseEvent {
        kind,
        column: u16::try_from(column).expect("a column"),
        row: u16::try_from(row).expect("a row"),
        modifiers: crossterm::event::KeyModifiers::NONE,
    };
    let press = MouseEventKind::Down(MouseButton::Left);
    let frame = |screen: &mut Screen<'_>| {
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 20))
            .expect("a terminal");
        terminal
            .draw(|frame| screen.draw(frame))
            .expect("the screen is drawn");
        terminal.backend().buffer().clone()
    };

    // The last block on screen, by its row.
    let last_block = |screen: &mut Screen<'_>| {
        let shown = screen_rows(screen);
        shown
            .iter()
            .rposition(|row| row.starts_with("• Thinking"))
            .unwrap_or_else(|| panic!("a block is drawn: {shown:#?}"))
    };

    let block = last_block(&mut screen);
    let unlit = frame(&mut screen);
    assert!(
        screen.pill.is_none(),
        "the view is at its end, wherever the session's own stands"
    );
    screen.handle_mouse(at(MouseEventKind::Moved, 10, block));
    assert_ne!(
        frame(&mut screen),
        unlit,
        "the block under the pointer lights"
    );
    screen.forget_pointer();
    assert_eq!(frame(&mut screen), unlit, "and goes dark with the pointer");

    screen.handle_mouse(at(MouseEventKind::ScrollUp, 10, block));
    assert!(
        !screen.shown().viewport.is_following(),
        "the wheel scrolls it"
    );
    screen_rows(&mut screen);
    screen.handle_mouse(at(MouseEventKind::ScrollDown, 10, block));
    assert!(screen.shown().viewport.is_following(), "and back down");

    // The bar of the prompt stuck at the top: a press brings the prompt back under it.
    let shown = screen_rows(&mut screen);
    assert!(
        shown[0].contains("CHILD_TASK"),
        "its prompt is stuck: {shown:#?}"
    );
    screen.handle_mouse(at(press, 10, 0));
    assert!(
        !screen.shown().viewport.is_following(),
        "the bar scrolls to it"
    );
    assert!(screen.shown().selection.is_none(), "and selects nothing");
    let shown = screen_rows(&mut screen);
    let pill = shown
        .iter()
        .position(|row| row.contains("back to bottom"))
        .unwrap_or_else(|| panic!("the pill is out: {shown:#?}"));
    let column = shown[pill]
        .find("back to bottom")
        .expect("the pill's words");
    screen.handle_mouse(at(press, shown[pill][..column].chars().count(), pill));
    assert!(screen.shown().viewport.is_following(), "back at its end");

    // A code row copies as its code alone, without the row of padding above it.
    screen.shown_mut().transcript.push(Item::Text {
        text: "```\nCODE_WORDS\n```".to_string(),
        streaming: false,
    });
    let shown = screen_rows(&mut screen);
    let code = shown
        .iter()
        .position(|row| row.contains("CODE_WORDS"))
        .unwrap_or_else(|| panic!("the code is drawn: {shown:#?}"));
    screen.handle_mouse(at(press, 0, code - 1));
    screen.handle_mouse(at(MouseEventKind::Drag(MouseButton::Left), 99, code));
    let lit = frame(&mut screen);
    assert!(
        lit[(4, u16::try_from(code).expect("a row"))]
            .modifier
            .contains(ratatui::style::Modifier::REVERSED),
        "the selection is lit"
    );
    screen.remember_drawn(&lit);
    let selection = screen.shown().selection.expect("a selection");
    assert_eq!(screen.selected_text(selection), "CODE_WORDS");

    let block = last_block(&mut screen);
    let opened = |pane: &Pane| {
        pane.transcript
            .drawn()
            .filter(|entry| entry.expanded)
            .count()
    };
    let before = opened(screen.shown());
    screen.handle_mouse(at(press, 4, block));
    screen.handle_mouse(at(MouseEventKind::Up(MouseButton::Left), 4, block));
    assert_eq!(
        opened(screen.shown()),
        before + 1,
        "a click opens the block"
    );

    assert!(screen.pane.selection.is_none());
    screen.close_overlay();
    assert_eq!(
        screen_rows(&mut screen),
        drawn_behind,
        "the session's own is as it was"
    );
}

/// What `/subagent` says when there is nothing to pick or the words name none: a session with no
/// row yet, a session that spawned none, a prefix no sub-agent of the session begins with, even
/// one another session's begins with, and a move under way.
#[tokio::test]
async fn subagent_says_why_there_is_nothing_to_watch() {
    let (_root, mut held, snapshot, sandbox, mut receiver, sender) = held_for_test().await;
    let mut screen =
        settled_screen_for_test(&mut held, snapshot, sandbox, &mut receiver, sender).await;
    screen.run_command_line("/subagent".to_string()).await;
    assert!(panel_shows(&mut screen).contains("No active session yet"));
    drop(screen);

    let (_root, mut held, snapshot, sandbox, mut receiver, sender) = held_on_for_test(true).await;
    let store = held.runtime().store_for_test();
    let other = store
        .create_session(None, "mock".to_string())
        .await
        .expect("another session");
    let elsewhere = crate::tests::stored_subagent(&store, other, "ANOTHER_SESSION_S").await;
    let mut screen =
        settled_screen_for_test(&mut held, snapshot, sandbox, &mut receiver, sender).await;
    screen.run_command_line("/subagent".to_string()).await;
    assert!(panel_shows(&mut screen).contains("No sub-agents"));
    for prefix in [elsewhere.to_string(), "zz".to_string()] {
        screen
            .run_command_line(format!("/subagent show {prefix}"))
            .await;
        assert!(
            !matches!(screen.overlay, Some(Overlay::Subagent(_))),
            "no view opens for '{prefix}'"
        );
    }
    screen
        .run_command_line(format!("/subagent show {elsewhere}"))
        .await;
    let shown = panel_shows(&mut screen);
    assert!(
        shown.contains(&format!("No sub-agent matching '{elsewhere}'")),
        "{shown}"
    );
    // As a `/fork` asked a moment ago leaves the screen.
    screen.switching = Some(SwitchTo::Fork);
    screen.waiting_on = Some(Request::Command("/fork").named());
    screen.waits.asked();
    screen.run_command_line("/subagent".to_string()).await;
    let shown = panel_shows(&mut screen);
    assert!(
        shown.contains("`/subagent` cannot run while `/fork` is under way"),
        "{shown}"
    );
}

/// What was read for a view since closed is dropped: a page read for the first view does not
/// land in the second, though both panes ask under the same number, and what its watch tells
/// does not close the second. What the session's own pane reads still lands there, behind the
/// view. A watch that failed takes the view it watches for with it, and why is said.
#[tokio::test]
async fn what_is_read_for_a_view_since_closed_is_dropped() {
    let (_root, mut held, snapshot, sandbox, mut receiver, sender) = held_on_for_test(true).await;
    let session = held.session().id().expect("a stored session");
    let store = held.runtime().store_for_test();
    let child = crate::tests::stored_subagent(&store, session, "CHILD_TASK").await;
    let mut screen =
        settled_screen_for_test(&mut held, snapshot, sandbox, &mut receiver, sender).await;
    let page = |words: &str| HistoryPage {
        entries: vec![Recorded {
            position: RowPosition(1),
            turn_id: None,
            written_in: None,
            at: chrono::Utc::now(),
            row: Row::Message {
                body: std::sync::Arc::new(meka_base::conversation::Message::user(words)),
                reply: None,
            },
            preview: None,
        }],
        more: false,
        position: RowPosition(1),
    };
    let landing = |pane, words: &str, generation| UiEvent::HistoryPage {
        pane,
        above: true,
        page: page(words),
        tasks: Vec::new(),
        pictures: std::collections::HashMap::new(),
        generation,
    };
    for _ in 0..2 {
        screen.close_overlay();
        screen
            .run_command_line(format!("/subagent show {child}"))
            .await;
        pump_until(&mut screen, &mut receiver, |screen| {
            drawn_in_view(screen, "CHILD_TASK") == 1
        })
        .await;
    }
    let (first, second) = (1, view_on(&screen).number());
    assert_eq!(second, 2, "the second view opened");
    let generation = view_on(&screen).pane.history_generation();
    screen.handle_ui(landing(
        PaneKey::Subagent(first),
        "READ_FOR_THE_FIRST",
        generation,
    ));
    assert_eq!(drawn_in_view(&screen, "READ_FOR_THE_FIRST"), 0);
    // Nor does a page read for a window the second view has let go of since.
    screen.handle_ui(landing(
        PaneKey::Subagent(second),
        "READ_FOR_A_WINDOW_LET_GO",
        generation - 1,
    ));
    assert_eq!(drawn_in_view(&screen, "READ_FOR_A_WINDOW_LET_GO"), 0);
    screen.handle_ui(UiEvent::Subagent {
        view: first,
        told: subagent::Told::Ended(subagent::Ended::Gone),
    });
    assert_eq!(view_on(&screen).number(), second, "the second view stays");
    // The session's own page lands on the session's pane, and nothing of it in the view.
    let generation = screen.pane.history_generation();
    screen.handle_ui(landing(
        PaneKey::Session,
        "READ_FOR_THE_SESSION",
        generation,
    ));
    assert_eq!(drawn_with(&screen, "READ_FOR_THE_SESSION"), 1);
    assert_eq!(drawn_in_view(&screen, "READ_FOR_THE_SESSION"), 0);
    // And the watch of the view on screen is heard: one that failed takes its view with it, and
    // why is said.
    screen.handle_ui(UiEvent::Subagent {
        view: second,
        told: subagent::Told::Ended(subagent::Ended::Failed(meka_base::error::MekaError::Usage(
            "WHY_THE_WATCH_ENDED".to_string(),
        ))),
    });
    assert!(
        !matches!(screen.overlay, Some(Overlay::Subagent(_))),
        "the view goes"
    );
    assert!(panel_shows(&mut screen).contains("WHY_THE_WATCH_ENDED"));
    // With no view open, what is read for one lands nowhere.
    screen.handle_ui(landing(PaneKey::Subagent(second), "READ_FOR_NOBODY", 1));
    assert_eq!(drawn_with(&screen, "READ_FOR_NOBODY"), 0);
}

/// A stop reaches what runs before it closes the view of a sub-agent: with a `!command` running
/// it kills the command and the view stays, with a turn running it stops the turn and the view
/// stays, and with nothing running it closes the view. A question put while the view is open
/// takes the view's place.
#[tokio::test]
async fn a_stop_reaches_what_runs_before_it_closes_the_view() {
    let (_gate, reply) = gated_reply("SAID");
    let (_root, mut held, snapshot, sandbox, mut receiver, sender) =
        held_scripted_for_test(true, "", vec![reply], Vec::new()).await;
    let session = held.session().id().expect("a stored session");
    let store = held.runtime().store_for_test();
    let child = crate::tests::stored_subagent(&store, session, "CHILD_TASK").await;
    let mut screen =
        settled_screen_for_test(&mut held, snapshot, sandbox, &mut receiver, sender).await;
    let view_is_open = |screen: &Screen<'_>| matches!(screen.overlay, Some(Overlay::Subagent(_)));
    screen
        .run_command_line(format!("/subagent show {child}"))
        .await;
    screen.shell = Some(ShellRun {
        id: 0,
        started: Instant::now(),
        stop: tokio_util::sync::CancellationToken::new(),
        pid: None,
        ended: false,
    });
    screen.interrupt();
    assert!(screen.shell.is_none(), "the command is killed");
    assert!(view_is_open(&screen), "and the view stays");

    screen.start(Typed::Words("go".to_string()));
    pump_until(&mut screen, &mut receiver, |screen| {
        screen.pane.transcript.turn_running()
    })
    .await;
    screen.interrupt();
    assert!(view_is_open(&screen), "the stop is the turn's");
    pump_until(&mut screen, &mut receiver, |screen| !screen.is_busy()).await;

    screen.interrupt();
    assert!(!view_is_open(&screen), "with nothing running, it closes");

    screen
        .run_command_line(format!("/subagent show {child}"))
        .await;
    assert!(view_is_open(&screen));
    screen.ask(Question::Approval(ApprovalRequest {
        tool_name: "file_write".to_string(),
        input: serde_json::json!({"path": "notes.txt"}),
        subagent_id: None,
        prompt: PromptId(Uuid::new_v4()),
        turn: None,
    }));
    assert!(screen.overlay_is_question(), "asked in the view's place");
}

/// Watching a sub-agent changes nothing it does: an attempt whose stream breaks while it
/// reasons is tried again with its view open, as it is with nobody watching.
#[tokio::test]
async fn a_sub_agent_watched_as_it_reasons_keeps_its_retry() {
    let gate = tokio_util::sync::CancellationToken::new();
    let mut rounds = spawning_rounds(vec![
        meka_provider::mock::MockEvent::Hold { gate: gate.clone() },
        meka_provider::mock::MockEvent::ThinkingDelta {
            text: "CHILD_THOUGHT".to_string(),
        },
        meka_provider::mock::MockEvent::FailStream {
            message: "the stream broke".to_string(),
        },
    ]);
    // The sub-agent's second attempt, ahead of the session's own last round.
    rounds.insert(2, meka_provider::mock::text_round("CHILD_SAID"));
    let (_root, mut held, snapshot, sandbox, mut receiver, sender) =
        held_scripted_for_test(false, "", rounds, Vec::new()).await;
    let mut screen =
        settled_screen_for_test(&mut held, snapshot, sandbox, &mut receiver, sender).await;
    let (_, closing) = view_a_sub_agent_held_closing(&mut screen, &mut receiver, &gate).await;
    closing.open.notify_one();
    pump_until(&mut screen, &mut receiver, |screen| {
        view_says(screen).contains(" · finished") && !screen.is_busy()
    })
    .await;
    assert_eq!(drawn_in_view(&screen, "CHILD_SAID"), 1, "tried again");
}

/// Words that wait for a sub-agent at work when its view opens are drawn waiting, once: they
/// were left before the watch attached, so no stream tells of them.
#[tokio::test]
async fn a_view_opened_on_a_sub_agent_at_work_draws_the_words_that_wait_for_it() {
    let (_gate, child_reply) = gated_reply("CHILD_SAID");
    let provider = std::sync::Arc::new(meka_provider::mock::MockProvider::from_rounds(
        spawning_rounds(child_reply),
    ));
    let (_root, mut held, snapshot, sandbox, mut receiver, sender) = held_answered_for_test(
        false,
        "",
        std::sync::Arc::clone(&provider) as std::sync::Arc<dyn meka_provider::Provider>,
        Vec::new(),
    )
    .await;
    let mut screen =
        settled_screen_for_test(&mut held, snapshot, sandbox, &mut receiver, sender).await;
    screen.start(Typed::Words("delegate".to_string()));
    tokio::time::timeout(Duration::from_secs(30), provider.streams_reach(2))
        .await
        .expect("the sub-agent is asked for its reply");
    pump_until(&mut screen, &mut receiver, |screen| {
        !screen.children.is_empty()
    })
    .await;
    let child = *screen.children.iter().next().expect("a sub-agent at work");
    let left = meka_store::inbox::NewInboxItem::from_parts(
        child,
        InboxClass::Followup,
        None,
        "WAITS_ALREADY",
    )
    .expect("an item");
    screen
        .held
        .runtime()
        .store_for_test()
        .inbox_store()
        .enqueue(left)
        .await
        .expect("left in its inbox");
    screen
        .run_command_line(format!("/subagent show {child}"))
        .await;
    pump_until(&mut screen, &mut receiver, |screen| {
        drawn_in_view(screen, "CHILD_TASK") == 1 && !view_on(screen).pane.is_reading()
    })
    .await;
    assert_eq!(drawn_in_view(&screen, "WAITS_ALREADY"), 1, "drawn waiting");
}

/// The watch of a view closed while its sub-agent runs ends with the view: nothing more is told
/// for it, whatever the sub-agent goes on to say.
#[tokio::test]
async fn a_view_closed_while_its_sub_agent_runs_is_told_nothing_more() {
    let (gate, child_reply) = gated_reply("CHILD_SAID");
    let (_root, mut held, snapshot, sandbox, mut receiver, sender) =
        held_scripted_for_test(false, "", spawning_rounds(child_reply), Vec::new()).await;
    let mut screen =
        settled_screen_for_test(&mut held, snapshot, sandbox, &mut receiver, sender).await;
    screen.start(Typed::Words("delegate".to_string()));
    pump_until(&mut screen, &mut receiver, |screen| {
        !screen.children.is_empty()
    })
    .await;
    let child = *screen.children.iter().next().expect("a sub-agent at work");
    screen
        .run_command_line(format!("/subagent show {child}"))
        .await;
    pump_until(&mut screen, &mut receiver, |screen| {
        drawn_in_view(screen, "CHILD_TASK") == 1 && !view_on(screen).pane.is_reading()
    })
    .await;
    // What its watch had told is taken first; then the sub-agent goes on to say its reply and
    // end.
    screen.close_overlay();
    while let Ok(event) = receiver.try_recv() {
        screen.handle_ui(event);
    }
    gate.cancel();
    let mut told = 0;
    let counting = |event: UiEvent| {
        told += usize::from(matches!(event, UiEvent::Subagent { .. }));
        Some(event)
    };
    pump_each(&mut screen, &mut receiver, counting, |screen| {
        drawn_with(screen, "PARENT_SAID") == 1 && !screen.is_busy()
    })
    .await;
    assert_eq!(told, 0, "its watch ended with it");
}

/// The view pages through its sub-agent's history as the session's transcript does through its
/// own: the page above is read as the view nears its top, and the page below, which the bound on
/// the window let go of, as it nears its end again. Each lands in the view.
#[tokio::test]
async fn the_view_reads_the_pages_of_its_sub_agent_s_history_as_it_scrolls() {
    let (_root, mut held, snapshot, sandbox, mut receiver, sender) = held_on_for_test(true).await;
    let session = held.session().id().expect("a stored session");
    let store = held.runtime().store_for_test();
    let child = crate::tests::stored_subagent(&store, session, "OLDEST_ROW").await;
    let said = |words: String| {
        meka_base::conversation::Event::Append(meka_base::conversation::Message::user(words))
    };
    // Rows a sweep left no row at, as many as the window holds: the page they are on fills it.
    let swept = store
        .save_events_atomic_marking_inbox(
            child,
            (0..crate::model::HISTORY_WINDOW_ROWS)
                .map(|_| said("SWEPT".to_string()))
                .collect(),
            &[],
            None,
        )
        .await
        .expect("the rows are written")
        .0;
    store
        .run_sql_for_test(&format!(
            "DELETE FROM messages WHERE id BETWEEN {} AND {}",
            swept.first().expect("a row"),
            swept.last().expect("a row")
        ))
        .await;
    // One row beside the oldest, then the newest page, full.
    for row in 0..=crate::model::HISTORY_PAGE_ROWS {
        store
            .save_event_marking_inbox(child, &said(format!("ROW_{row}.")), &[], None)
            .await
            .expect("a row is written");
    }
    let newest = format!("ROW_{}.", crate::model::HISTORY_PAGE_ROWS);
    let mut screen =
        settled_screen_for_test(&mut held, snapshot, sandbox, &mut receiver, sender).await;
    screen
        .run_command_line(format!("/subagent show {child}"))
        .await;
    pump_until(&mut screen, &mut receiver, |screen| {
        drawn_in_view(screen, &newest) == 1
    })
    .await;
    assert_eq!(drawn_in_view(&screen, "OLDEST_ROW"), 0, "a page above");
    screen_rows(&mut screen);
    screen.shown_mut().viewport.scroll_to_top();
    screen.pump_history();
    pump_until(&mut screen, &mut receiver, |screen| {
        drawn_in_view(screen, "OLDEST_ROW") == 1
    })
    .await;
    assert_eq!(
        drawn_in_view(&screen, &newest),
        0,
        "the window let the newest page go"
    );
    // The two rows left fit the screen, which is thus near its end too.
    screen_rows(&mut screen);
    screen.pump_history();
    pump_until(&mut screen, &mut receiver, |screen| {
        drawn_in_view(screen, &newest) == 1
    })
    .await;
    assert_eq!(drawn_with(&screen, &newest), 0, "not in the session's");
    assert!(
        view_on(&screen).pane.transcript.is_attached(),
        "the page went below: the window ends where the log does again"
    );
}
