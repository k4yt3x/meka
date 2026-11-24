use super::*;

/// A URL question answers the server before it hands the URL back to be opened, and hands
/// it back for the one pick that opens it; one nobody waits on any more opens nothing.
#[test]
fn a_url_question_is_answered_before_its_url_is_opened() {
    let question = || {
        let (responder, answer) = tokio::sync::oneshot::channel();
        let question = UrlQuestion {
            url: "https://example.test/login".to_string(),
            responder,
        };
        (question, answer)
    };
    let (asked, mut answer) = question();
    assert_eq!(
        asked.answer(0).as_deref(),
        Some("https://example.test/login")
    );
    assert!(
        matches!(
            answer.try_recv(),
            Ok(ElicitationResponse::Accept { content: None })
        ),
        "the answer is in hand when the URL comes back"
    );
    for (index, declines) in [(1, false), (2, true)] {
        let (asked, mut answer) = question();
        assert_eq!(asked.answer(index), None, "only the first pick opens");
        assert_eq!(
            matches!(answer.try_recv(), Ok(ElicitationResponse::Decline)),
            declines
        );
    }
    let (asked, answer) = question();
    drop(answer);
    assert_eq!(asked.answer(0), None, "nobody waits on the answer");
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
#[tokio::test]
async fn an_approval_panel_names_the_sub_agent_asking() {
    use meka_base::frontend::{Frontend, PermissionRequest};
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    let frontend = std::sync::Arc::new(super::super::frontend::TuiFrontend::new(
        super::super::frontend::Ui::new(sender),
    ));
    let worker = uuid::Uuid::parse_str("3e9b51d0-0000-4000-8000-000000000000").expect("id");
    for (subagent_id, expected) in [
        (Some(worker), "Sub-agent 3e9b51d0: file_write"),
        (None, "file_write"),
    ] {
        let asking = tokio::spawn({
            let frontend = std::sync::Arc::clone(&frontend);
            async move {
                frontend
                    .request_permission(PermissionRequest {
                        tool_name: "file_write".to_string(),
                        primary_param: None,
                        input: serde_json::json!({ "path": "notes.txt" }),
                        cancellation: tokio_util::sync::CancellationToken::new(),
                        tool_call: None,
                        subagent_id,
                    })
                    .await
            }
        });
        let Some(UiEvent::Approval(request)) = receiver.recv().await else {
            panic!("the screen is asked");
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
        asking.abort();
    }
}

/// The asker stands ahead of the tool's name as a span of its own, so the name is drawn as on
/// the session's own prompt: an MCP tool's server prefix dimmed, its own name in the accent.
#[test]
fn a_sub_agent_s_heading_draws_the_tool_s_name_as_the_session_s_own_does() {
    let title = |subagent_id| {
        let (responder, _answer) = tokio::sync::oneshot::channel();
        approval_title(
            &ApprovalRequest {
                tool_name: "mcp__exa__web_search".to_string(),
                input: serde_json::Value::Null,
                subagent_id,
                cancellation: tokio_util::sync::CancellationToken::new(),
                responder,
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

fn line(level: tracing::Level, message: &str) -> crate::relay::LogLine {
    crate::relay::LogLine {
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
            level: meka_base::frontend::NoticeLevel::Warn,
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
    let store = crate::store::Store::for_test().await;
    let session = store
        .create_session(None, "test-profile".to_string())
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
        .save_event(
            session,
            &meka_base::conversation::Event::Append(message),
            None,
        )
        .await
        .expect("save");
    let page = store
        .log_page_before(session, None, 10)
        .await
        .expect("page");
    let pictures = page_pictures(&store, &page).await;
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
