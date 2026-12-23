use meka_runtime::event::{
    Event, MessageRef, OpenedOn, PartDelta, PartEvent, PartKind, PartRef, Recorded, Row,
    RowPosition, TurnEvent, TurnOpening,
};

use super::*;
use crate::model::Settings;

/// A turn a person opened, as the session tells it.
fn turn_opened() -> Event {
    Event::Turn(TurnEvent::Started(TurnOpening {
        turn_id: uuid::Uuid::new_v4(),
        source: meka_base::turn::TurnSource::Client,
        started_at: "2030-01-01T00:00:00Z".parse().expect("a time"),
        permission: meka_base::permission::Permission::Read,
        opened_on: OpenedOn::Nothing,
    }))
}

/// Block `index` of the first message a turn writes.
fn part(index: usize) -> PartRef {
    PartRef {
        turn_id: None,
        message: MessageRef(1),
        index,
    }
}

/// `block`, written whole as `part`.
fn completed(part: PartRef, block: meka_base::conversation::ContentBlock) -> Event {
    Event::Part(PartEvent::Completed {
        part,
        block: Box::new(block),
        live: None,
    })
}

/// The row of a compaction run between turns, which `record` records.
fn compacted(record: meka_base::conversation::CompactionRecord) -> Event {
    Event::Recorded(Recorded {
        position: RowPosition(1),
        turn_id: None,
        written_in: None,
        at: "2030-01-01T00:00:00Z".parse().expect("a time"),
        row: Row::Compaction {
            record,
            generation: 1,
        },
        preview: None,
    })
}

fn plain(lines: &[Line<'static>]) -> Vec<String> {
    lines
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect()
}

fn settings() -> Settings {
    Settings {
        show_session_id_on_create: false,
        turn_end_summary: meka_base::config::TurnEndFact::DEFAULT_SUMMARY.to_vec(),
        fold_steps: true,
        expand_streaming_thinking: false,
        prompt_padding: PromptPadding::Full,
    }
}

/// An item's lines at `width`, its paths shown against `/w`.
fn lines_at(entry: &Entry, width: usize) -> Vec<Line<'static>> {
    entry_lines(entry, width, Path::new("/w"), PromptPadding::Full)
}

fn entry(item: Item, expanded: bool) -> Entry {
    Entry {
        id: 1,
        item,
        expanded,
        revision: 1,
        compaction: None,
        left_to_replay: false,
    }
}

fn tool_call(state: ToolState, output: &str, result: Option<&str>) -> Item {
    Item::ToolCall {
        id: "1".into(),
        name: "shell_execute".into(),
        input: Some(serde_json::json!({"command": "ls -la"})),
        summary: Some("ls -la".into()),
        state,
        output: output.into(),
        result: result.map(str::to_string),
        result_images: 0,
        activity: String::new(),
        progress: None,
        change: None,
        exit_code: None,
    }
}

/// While an answer streams, the row after its last newline is laid out as markdown on its own:
/// an item still arriving already hangs under its marker. What it says yet never reaches back
/// into the rows above, which a `2` behind an item or a `1` behind a line would as a
/// paragraph's next word, and `---` under a paragraph as its heading underline; a line inside
/// a code block still open is a code row, not markdown.
#[test]
fn the_open_row_is_laid_out_as_it_will_be_once_it_ends() {
    let rows = |text: &str| {
        plain(&lines_at(
            &entry(
                Item::Text {
                    text: text.into(),
                    streaming: true,
                },
                false,
            ),
            30,
        ))
    };
    assert_eq!(
        rows("Done.\n\n1. an item still arriving, past the width"),
        vec![
            "  Done.",
            "",
            "  1. an item still arriving,",
            "     past the width",
        ]
    );
    let underlined = lines_at(
        &entry(
            Item::Text {
                text: "Done.\n---".into(),
                streaming: true,
            },
            false,
        ),
        30,
    );
    assert!(
        underlined
            .iter()
            .flat_map(|line| &line.spans)
            .filter(|span| span.content.contains("Done."))
            .all(|span| !span.style.add_modifier.contains(Modifier::BOLD)),
        "a paragraph is not made a heading by the line arriving under it: {underlined:?}"
    );
    assert_eq!(rows("1. a\n2"), vec!["  1. a", "  2"]);
    assert_eq!(rows("Steps:\n1"), vec!["  Steps:", "  1"]);
    assert_eq!(rows("```\nlet x = 1;\n# not a heading"), vec![
        "",
        "   let x = 1;",
        "   # not a heading",
        ""
    ]);
}

/// Every kind of item puts its glyph in column 0 and its text at the edge, so the whole
/// transcript shares one left margin. A line in Meka's voice starts with a capital and ends in
/// no period, whatever the sentence it was drawn from; a log row is drawn as written, less
/// its trailing whitespace.
#[test]
fn every_item_keeps_its_glyph_in_the_gutter_and_its_text_at_the_edge() {
    let cases: Vec<(Item, &str)> = vec![
        (
            Item::Text {
                text: "Answer.".into(),
                streaming: false,
            },
            "  Answer.",
        ),
        (
            Item::Thinking {
                text: "Hmm.".into(),
                estimate: None,
                ended: true,
            },
            "• Thinking · Hmm.",
        ),
        (
            tool_call(ToolState::Done { is_error: false }, "", None),
            "• shell_execute ls -la",
        ),
        (
            Item::Notice {
                level: meka_base::ports::NoticeLevel::Info,
                text: "slow today".into(),
            },
            "• Slow today",
        ),
        (
            Item::Notice {
                level: meka_base::ports::NoticeLevel::Warn,
                text: "careful".into(),
            },
            "! Careful",
        ),
        (
            Item::note("Checklist: items still open, continuing"),
            "• Checklist: items still open, continuing",
        ),
        (
            Item::note("Stopping 2 background tasks"),
            "• Stopping 2 background tasks",
        ),
        (Item::interrupted(), "! Interrupted"),
        (Item::Error("provider error".into()), "■ Provider error"),
        (Item::note("file_write allowed"), "• file_write allowed"),
        (
            Item::Log {
                target: "meka::agent::turn".into(),
                message: "turn started".into(),
            },
            "• meka::agent::turn: turn started",
        ),
        (
            Item::Log {
                target: "meka".into(),
                message: "resolved the config.".into(),
            },
            "• meka: resolved the config.",
        ),
        (Item::note("Rewound 1 turn."), "• Rewound 1 turn"),
        (Item::note("Still going..."), "• Still going..."),
        (Item::note("Approvals on"), "• Approvals on"),
        (Item::ShellOutput("total 0".into()), "  total 0"),
        (
            Item::SessionId {
                label: "Resuming session".into(),
                id: "abc".into(),
            },
            "• Resuming session abc",
        ),
        (Item::Image(draw::Picture::unread()), "• [image]"),
    ];
    for (item, expected) in cases {
        let rows = plain(&lines_at(&entry(item.clone(), false), 60));
        assert_eq!(rows[0], expected, "{item:?}");
    }
    let error = lines_at(&entry(Item::Error("x".into()), false), 60);
    assert_eq!(error[0].spans[0].style.fg, Some(Color::Red));
    let warning = lines_at(
        &entry(
            Item::Notice {
                level: meka_base::ports::NoticeLevel::Warn,
                text: "x".into(),
            },
            false,
        ),
        60,
    );
    assert_eq!(warning[0].spans[0].style.fg, Some(Color::Yellow));
    let log = Item::Log {
        target: "meka".into(),
        message: "kept\n  ".into(),
    };
    let rows = plain(&lines_at(&entry(log, false), 60));
    assert_eq!(rows, ["• meka: kept"], "{rows:?}");
}

/// No row an item lays out is wider than the width it was laid out at, whatever the content,
/// because the transcript clips what is wider: a token longer than the row, an address, a code
/// row, a table cell, a command, a diff line, a checklist item, a path. And no row holds a tab,
/// because the screen hands cells to the terminal and drops a tab with the indentation it
/// carried. Every kind, expanded and collapsed, at widths from a column to a wide pane, as the
/// viewport lays them out: what does not fit even a narrow one is cut at the edge.
#[test]
fn no_item_lays_out_a_row_wider_than_its_width_or_holding_a_tab() {
    let token = "x".repeat(300);
    let address = format!("https://example.invalid/{}", "p/".repeat(150));
    let markdown = format!(
        "# Heading {token}\n\nProse {address} end.\n\nInline `{token}` code.\n\n> Quote \
             {token}\n\n- Bullet {token}\n1. Numbered {address}\n\n| Column {token} | Other |\n\
             |---|---|\n| cell {address} | {token} |\n\n```bash\n    --flag={token}\n\tindented\n```\n\n\
             Tail\there."
    );
    let call = |name: &str, input: serde_json::Value, state: ToolState, change| Item::ToolCall {
        id: "1".into(),
        name: name.into(),
        input: Some(input),
        summary: Some(token.clone()),
        state,
        output: format!("\x1b[31m{token}\x1b[0m {address}\n\tindented\n"),
        result: Some(format!("{address}\tend")),
        result_images: 0,
        activity: format!("{token}\tnow"),
        progress: Some(format!("{address}\tstep")),
        change,
        exit_code: None,
    };
    let command = serde_json::json!({ "command": format!("\trun --flag={token} {address}") });
    let edit =
        serde_json::json!({ "path": format!("{token}.rs"), "old_string": "a", "new_string": "b" });
    let change = meka_base::conversation::Change::between(
        Some(&format!("old {token}\n")),
        Some(&format!("new {address}\n\tsecond {token}\n")),
    );
    let items = vec![
        Item::Prompt {
            text: format!("{token} {address}\n\tindented {token}"),
            class: Some(InboxClass::Steer),
            inbox_id: None,
            delivered: false,
            ran_under: RanUnder::Level(meka_base::permission::Permission::Read),
        },
        Item::Text {
            text: markdown.clone(),
            streaming: false,
        },
        Item::Text {
            text: markdown.clone(),
            streaming: true,
        },
        Item::Thinking {
            text: markdown.clone(),
            estimate: Some(12),
            ended: true,
        },
        Item::Thinking {
            text: markdown.clone(),
            estimate: None,
            ended: false,
        },
        call(
            "shell_execute",
            command.clone(),
            ToolState::Done { is_error: false },
            None,
        ),
        call(
            "shell_execute",
            command.clone(),
            ToolState::Done { is_error: true },
            None,
        ),
        call("shell_execute", command.clone(), ToolState::Running, None),
        call("shell_execute", command, ToolState::Composing, None),
        call(
            "file_edit",
            edit,
            ToolState::Done { is_error: false },
            Some(change),
        ),
        Item::Checklist {
            items: vec![
                meka_base::checklist::ChecklistItem {
                    id: 1,
                    text: format!("{token}\tnow"),
                    status: meka_base::checklist::ChecklistStatus::InProgress,
                    reason: None,
                    task: None,
                },
                meka_base::checklist::ChecklistItem {
                    id: 2,
                    text: address.clone(),
                    status: meka_base::checklist::ChecklistStatus::Deferred,
                    reason: Some(token.clone()),
                    task: Some(address.clone()),
                },
            ],
        },
        Item::Notice {
            level: meka_base::ports::NoticeLevel::Info,
            text: address.clone(),
        },
        Item::Notice {
            level: meka_base::ports::NoticeLevel::Warn,
            text: format!("{token}\t!"),
        },
        Item::Error(format!("{token}\t{address}")),
        Item::Log {
            target: address.clone(),
            message: format!("{token}\t{address}"),
        },
        Item::ShellOutput(format!("\x1b[32m{token}\x1b[0m\n\t{address}")),
        Item::SessionId {
            label: token.clone(),
            id: address.clone(),
        },
        Item::TurnEnd(format!(
            "Finished at 19:28 after 19m 19s with {token} tokens in"
        )),
        Item::Image(draw::Picture::unread()),
        Item::Banner {
            version: token.clone(),
            revision: Some(address.clone()),
            debug: true,
            mcp_servers: 2,
            skills: 12,
            memories: 48,
            instructions: 3,
        },
    ];
    let mut too_wide = Vec::new();
    for width in [1, 2, 5, 10, 16, 24, 40, 80, 200] {
        for (index, item) in items.iter().enumerate() {
            for expanded in [false, true] {
                let lines = entry_rows(
                    &entry(item.clone(), expanded),
                    width,
                    Path::new("/w"),
                    PromptPadding::Full,
                )
                .0;
                for line in &lines {
                    let text: String = line
                        .spans
                        .iter()
                        .map(|span| span.content.as_ref())
                        .collect();
                    let head: String = text.chars().take(60).collect();
                    let case = format!("item {index} at {width} columns, expanded {expanded}");
                    if display_width(&text) > width {
                        too_wide.push(format!("{case}: {} wide: {head:?}", display_width(&text)));
                    }
                    if text.contains('\t') {
                        too_wide.push(format!("{case}: holds a tab: {head:?}"));
                    }
                }
            }
        }
    }
    assert!(too_wide.is_empty(), "{too_wide:#?}");
}

/// The scroll thumb is as long as the share of the text in view and stands where the view
/// does, off an end that rows are out of view past and against one they are not; a view of
/// the whole text has none.
#[test]
fn the_scroll_thumb_stands_where_the_view_does() {
    assert_eq!(scroll_thumb(6, 0, 0), None, "the whole text shows");
    assert_eq!(scroll_thumb(0, 3, 3), None, "no row to stand in");
    for (rows, above, below, thumb) in [
        // Half the text in view: at its end, at its start, and between.
        (6, 6, 0, (3, 3)),
        (6, 0, 6, (0, 3)),
        (6, 3, 3, (2, 3)),
        // One row out of view moves it as far as a row.
        (11, 1, 0, (1, 10)),
        (11, 0, 1, (0, 10)),
        // A hundred times the rows: a row long, and off both ends in the middle.
        (6, 300, 300, (3, 1)),
        (6, 599, 1, (4, 1)),
        (6, 1, 599, (1, 1)),
        // Too few rows to stand off both ends.
        (1, 3, 2, (0, 1)),
    ] {
        assert_eq!(
            scroll_thumb(rows, above, below),
            Some(thumb),
            "{rows} rows, {above} above, {below} below"
        );
    }
}

/// A collapsed thinking block is one row; expanded it is the label, a blank row and the text,
/// and the label alone when the text lays out to no row.
#[test]
fn a_thinking_block_collapses_to_one_row() {
    let item = Item::Thinking {
        text: "First line.\n\nSecond paragraph.".into(),
        estimate: None,
        ended: true,
    };
    let collapsed = plain(&lines_at(&entry(item.clone(), false), 60));
    assert_eq!(collapsed, vec![
        "• Thinking · First line. Second paragraph."
    ]);
    let expanded = plain(&lines_at(&entry(item, true), 60));
    assert_eq!(expanded, vec![
        "• Thinking",
        "",
        "  First line.",
        "",
        "  Second paragraph."
    ]);
    let nothing_drawn = Item::Thinking {
        text: "[notes]: https://example.com".into(),
        estimate: None,
        ended: true,
    };
    assert_eq!(plain(&lines_at(&entry(nothing_drawn, true), 60)), vec![
        "• Thinking"
    ]);
}

/// A collapsed tool call is its row and a preview of its result under the connector;
/// expanded it shows every argument and the whole output.
#[test]
fn a_tool_call_expands_to_its_arguments_and_output() {
    let output: String = (1..=8).map(|n| format!("line {n}\n")).collect();
    let item = tool_call(ToolState::Done { is_error: false }, &output, None);
    let collapsed = plain(&lines_at(&entry(item.clone(), false), 60));
    assert_eq!(collapsed, vec![
        "• shell_execute ls -la",
        "  └ line 1",
        "    line 2",
        "    line 3",
        "    … +5 lines",
    ]);
    let expanded = plain(&lines_at(&entry(item, true), 60));
    assert_eq!(
        expanded[0], "• shell_execute",
        "the row carries no summary once the arguments are under it"
    );
    assert_eq!(
        expanded[1], "  $ ls -la",
        "the command hangs under the row behind its lead: {expanded:?}"
    );
    assert!(
        expanded.iter().any(|row| row == "  └ line 1"),
        "the output sits on the elbow: {expanded:?}"
    );
    assert!(
        expanded.iter().any(|row| row == "    line 4"),
        "every row of the output is shown: {expanded:?}"
    );
    let running = plain(&lines_at(
        &entry(tool_call(ToolState::Running, "", None), false),
        60,
    ));
    assert_eq!(running, vec!["• shell_execute ls -la", "  └ Running"]);
}

/// A finished call shows its result, which is what the log keeps and a resume shows, rather
/// than what it wrote while it ran.
#[test]
fn a_finished_call_shows_its_result_rather_than_its_stream() {
    let item = tool_call(
        ToolState::Done { is_error: false },
        "streamed\n",
        Some("kept\n"),
    );
    assert_eq!(plain(&lines_at(&entry(item, false), 60)), vec![
        "• shell_execute ls -la",
        "  └ kept",
    ]);
    let running = tool_call(ToolState::Running, "streamed\n", None);
    assert_eq!(plain(&lines_at(&entry(running, false), 60)), vec![
        "• shell_execute ls -la",
        "  └ streamed",
    ]);
}

/// A collapsed call shows its program's first line on its row and the next two on the bar
/// under it, then a count of the rest; a single line past the two is shown rather than
/// counted, since the count would take its row.
#[test]
fn a_command_shows_its_first_lines_and_counts_the_rest() {
    let call = |command: &str| {
        let item = Item::ToolCall {
            id: "1".into(),
            name: "shell_execute".into(),
            input: Some(serde_json::json!({"command": command})),
            summary: None,
            state: ToolState::Done { is_error: false },
            output: String::new(),
            result: Some("(no output)".into()),
            result_images: 0,
            activity: String::new(),
            progress: None,
            change: None,
            exit_code: None,
        };
        plain(&lines_at(&entry(item, false), 60))
    };
    assert_eq!(call("one\ntwo\nthree\nfour"), vec![
        "• shell_execute one",
        "  │ two",
        "  │ three",
        "  │ four",
        "  └ (no output)",
    ]);
    assert_eq!(call("one\ntwo\nthree\nfour\nfive"), vec![
        "• shell_execute one",
        "  │ two",
        "  │ three",
        "  │ … +2 lines",
        "  └ (no output)",
    ]);
    assert_eq!(call("ls\nfor i in 1 2; do echo $i; done"), vec![
        "• shell_execute ls",
        "  │ for i in 1 2; do echo $i; done",
        "  └ (no output)",
    ]);
}

/// A path a call names is shown as the status row shows a directory: relative to the
/// working directory under it, the directory itself as `.`, `~` for the home directory, and
/// a relative path as written.
#[test]
fn a_path_is_shown_against_the_working_directory() {
    let working_directory = if cfg!(windows) {
        Path::new(r"C:\w")
    } else {
        Path::new("/w")
    };
    let read = |path: &str| {
        let item = Item::ToolCall {
            id: "1".into(),
            name: "file_read".into(),
            input: Some(serde_json::json!({"path": path})),
            summary: Some(path.into()),
            state: ToolState::Done { is_error: false },
            output: String::new(),
            result: None,
            result_images: 0,
            activity: String::new(),
            progress: None,
            change: None,
            exit_code: None,
        };
        plain(&entry_lines(
            &entry(item, false),
            80,
            working_directory,
            PromptPadding::Full,
        ))
        .remove(0)
    };
    let under = working_directory.join("src/main.rs");
    assert_eq!(
        read(&under.display().to_string()),
        "• file_read src/main.rs"
    );
    assert_eq!(
        read(&working_directory.display().to_string()),
        "• file_read ."
    );
    assert_eq!(
        read("/elsewhere/notes.md"),
        "• file_read /elsewhere/notes.md"
    );
    assert_eq!(read("docs/a.md"), "• file_read docs/a.md");
    if let Some(home) = dirs::home_dir() {
        let inside = home.join("notes.md");
        assert_eq!(
            read(&inside.display().to_string()),
            "• file_read ~/notes.md"
        );
    }
}

/// A command that opens by changing into the directory it already runs in has that opening
/// dimmed, as it ran, so the part that does something stands out; a `cd` anywhere else is
/// part of the command.
#[test]
fn a_cd_into_the_working_directory_is_dimmed() {
    let dimmed = |command: &str| -> String {
        call_summary(
            "shell_execute",
            &serde_json::json!({ "command": command }),
            None,
            Path::new("/w"),
            80,
        )
        .iter()
        .filter(|span| span.style.fg == Some(Color::DarkGray))
        .map(|span| span.content.as_ref())
        .collect()
    };
    assert_eq!(dimmed("cd /w && ls"), "cd /w && ");
    assert_eq!(dimmed("cd '/w/' ; ls"), "cd '/w/' ; ");
    assert_eq!(dimmed("cd /other && ls"), "");
    assert_eq!(dimmed("cd /w"), "", "a lone cd is the whole command");
    assert_eq!(dimmed("cd /work && ls"), "", "only the directory itself");
    assert_eq!(idle_cd_columns("cd /w && ls", Path::new("")), 0);
}

/// Expanded, a call shows every argument whole: a command longer than the row wraps under
/// its key, with no marker in place of any of it, because what a cut hides is what the user
/// is reading the call to see.
#[test]
fn an_expanded_call_shows_a_long_command_whole() {
    let command = format!(
        "seq 1 5000 | tr '\\n' ' ' | rev | {} | fold -w 40 | head -1",
        "grep -v nothing | ".repeat(12)
    );
    let item = Item::ToolCall {
        id: "1".into(),
        name: "shell_execute".into(),
        input: Some(serde_json::json!({ "command": command })),
        summary: Some(command.clone()),
        state: ToolState::Done { is_error: false },
        output: "2 TOTAL: 719\n".into(),
        result: None,
        result_images: 0,
        activity: String::new(),
        progress: None,
        change: None,
        exit_code: None,
    };
    let rows = plain(&lines_at(&entry(item, true), 60));
    assert_eq!(rows[0], "• shell_execute", "{rows:?}");
    assert!(rows[1].starts_with("  $ seq 1 5000"), "{rows:?}");
    assert!(
        rows[2].starts_with("  │ "),
        "the continuation rows hang on the bar down to the result: {rows:?}"
    );
    let block: String = rows[1..]
        .iter()
        .take_while(|row| !row.contains('└'))
        .map(|row| row.trim_start().trim_start_matches(['$', '│', ' ']))
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        block.contains("head -1") && block.contains("seq 1 5000"),
        "both ends of the command are in the block: {rows:?}"
    );
    assert_eq!(
        block.matches("grep -v nothing").count(),
        12,
        "nothing in the middle is cut: {rows:?}"
    );
    assert!(
        rows[1..]
            .iter()
            .all(|row| !row.contains("...") && !row.contains('…')),
        "no marker stands in for any of it: {rows:?}"
    );
}

/// A preview row that does not fit stops at the edge with `…` rather than wrapping, and
/// the count under it is a count of lines; expanded, the same row wraps whole.
#[test]
fn a_preview_row_is_cut_at_the_edge_and_an_expanded_one_wraps() {
    let output = format!(
        "ID        Status     Tool                      What\n{}\n\nA finished task's full \
             result is delivered to you on its own.\n",
        "dca8209a  completed  mcp__exa__web_search_exa  top news headlines for today"
    );
    let item = tool_call(ToolState::Done { is_error: false }, &output, None);
    let collapsed = plain(&lines_at(&entry(item.clone(), false), 40));
    assert_eq!(collapsed, vec![
        "• shell_execute ls -la",
        "  └ ID        Status     Tool          …",
        "    dca8209a  completed  mcp__exa__web_…",
        "    … +2 lines",
    ]);
    assert!(
        collapsed.iter().all(|row| display_width(row) <= 40),
        "{collapsed:?}"
    );
    let expanded = plain(&lines_at(&entry(item, true), 40));
    assert!(
        expanded.iter().any(|row| row.ends_with("What"))
            && expanded.iter().any(|row| row.contains("for today")),
        "expanded, the long rows wrap whole: {expanded:?}"
    );
    assert!(
        expanded.iter().all(|row| !row.contains('…')),
        "and nothing is cut: {expanded:?}"
    );
}

/// A call that changed a file draws the change as a diff in place of the words the tool
/// wrote, with the counts on its row; collapsed, the first three rows are the line before,
/// the line taken out and the line put in.
#[test]
fn a_file_edit_draws_its_diff_under_the_row() {
    let item = Item::ToolCall {
        id: "1".into(),
        name: "file_edit".into(),
        input: Some(serde_json::json!({
            "path": "hello.py",
            "old_string": "print(\"Hello, World!\")",
            "new_string": "print(\"Hello, world!\")"
        })),
        summary: Some("hello.py".into()),
        state: ToolState::Done { is_error: false },
        output: String::new(),
        result: Some("Successfully edited 'hello.py': 1 occurrence(s)".into()),
        result_images: 0,
        activity: String::new(),
        progress: None,
        change: Some(meka_base::conversation::Change::between(
            Some("import sys\nprint(\"Hello, World!\")\nsys.exit(0)\n"),
            Some("import sys\nprint(\"Hello, world!\")\nsys.exit(0)\n"),
        )),
        exit_code: None,
    };
    let collapsed = plain(&lines_at(&entry(item.clone(), false), 60));
    assert_eq!(
        collapsed,
        vec![
            "• file_edit hello.py  +1 -1",
            "  └ 1   import sys",
            "    2 - print(\"Hello, World!\")",
            "    2 + print(\"Hello, world!\")",
            "    3   sys.exit(0)",
        ],
        "a small change shows whole even collapsed"
    );
    let rewrite = Item::ToolCall {
        id: "2".into(),
        name: "file_write".into(),
        input: Some(serde_json::json!({"path": "big.py"})),
        summary: Some("big.py".into()),
        state: ToolState::Done { is_error: false },
        output: String::new(),
        result: Some("Successfully wrote".into()),
        result_images: 0,
        activity: String::new(),
        progress: None,
        change: Some(meka_base::conversation::Change::between(
            None,
            Some(&(1..=60).map(|n| format!("line {n}\n")).collect::<String>()),
        )),
        exit_code: None,
    };
    let collapsed = plain(&lines_at(&entry(rewrite, false), 60));
    assert_eq!(
        collapsed.len(),
        1 + draw::DIFF_PREVIEW_ROWS + 1,
        "a long change shows its first rows and counts the rest: {collapsed:?}"
    );
    assert_eq!(
        collapsed.last().map(String::as_str),
        Some("    … +40 lines")
    );
    let expanded = plain(&lines_at(&entry(item, true), 60));
    assert!(
        expanded.iter().any(|row| row == "    3   sys.exit(0)"),
        "expanded, the line after shows too: {expanded:?}"
    );
    assert!(
        !expanded.iter().any(|row| row.contains("Successfully")),
        "the tool's words are not drawn beside the diff: {expanded:?}"
    );
    assert!(
        expanded.iter().any(|row| row == "  │ path: hello.py")
            && !expanded.iter().any(|row| row.contains("old_string")),
        "the arguments the diff already shows are left out of the block: {expanded:?}"
    );
}

/// A delete draws every line it removed, in red with its old number, and a memory's change
/// leaves the fields the diff shows out of the argument block, the way a file's does.
#[test]
fn a_delete_draws_every_line_removed() {
    let item = Item::ToolCall {
        id: "1".into(),
        name: "memory_delete".into(),
        input: Some(serde_json::json!({"name": "alice-timezone"})),
        summary: Some("alice-timezone".into()),
        state: ToolState::Done { is_error: false },
        output: String::new(),
        result: Some("Deleted memory 'alice-timezone'.".into()),
        result_images: 0,
        activity: String::new(),
        progress: None,
        change: Some(meka_base::conversation::Change::between(
            Some("---\ndescription: Alice is in Lisbon\n---\n\nSince 2024.\n"),
            None,
        )),
        exit_code: None,
    };
    let collapsed = plain(&lines_at(&entry(item, false), 60));
    assert_eq!(collapsed, vec![
        "• memory_delete alice-timezone  +0 -5",
        "  └ 1 - ---",
        "    2 - description: Alice is in Lisbon",
        "    3 - ---",
        "    4 -",
        "    5 - Since 2024.",
    ]);
    let write = Item::ToolCall {
        id: "2".into(),
        name: "memory_write".into(),
        input: Some(serde_json::json!({"name": "alice-timezone", "body": "Since 2025."})),
        summary: Some("alice-timezone".into()),
        state: ToolState::Done { is_error: false },
        output: String::new(),
        result: Some("Saved memory".into()),
        result_images: 0,
        activity: String::new(),
        progress: None,
        change: Some(meka_base::conversation::Change::between(
            Some("Since 2024.\n"),
            Some("Since 2025.\n"),
        )),
        exit_code: None,
    };
    let expanded = plain(&lines_at(&entry(write, true), 60));
    assert!(
        expanded.iter().any(|row| row == "  │ name: alice-timezone")
            && !expanded.iter().any(|row| row.contains("body")),
        "the fields the diff already shows are left out of the block: {expanded:?}"
    );
}

/// A failed call says so on its row, in red: the code a program exited with, or that it
/// failed. What a tool said of the failure is drawn in red under it; what a program wrote is
/// its output, without the line that states the code the row already states.
#[test]
fn a_failed_call_says_so_on_its_row() {
    let lines = lines_at(&entry(item_with_a_failure(), false), 60);
    assert_eq!(plain(&lines), vec![
        "• file_read /nope  failed",
        "  └ no such file"
    ]);
    let tag = lines[0].spans.last().expect("the tag");
    assert_eq!(
        (tag.content.as_ref(), tag.style.fg),
        ("failed", Some(Color::Red))
    );
    assert!(
        lines[1]
            .spans
            .iter()
            .any(|span| span.content.contains("no such file") && span.style.fg == Some(Color::Red)),
        "{lines:?}"
    );
    let mut long = item_with_a_failure();
    if let Item::ToolCall { result, .. } = &mut long {
        *result = Some(format!("{} {}", "a".repeat(20), "b".repeat(20)));
    }
    let expanded = plain(&lines_at(&entry(long, true), 30));
    assert_eq!(expanded, vec![
        "• file_read  failed",
        "  │ path: /nope",
        &format!("  └ {}", "a".repeat(20)),
        &format!("    {}", "b".repeat(20)),
    ]);

    let exited = Item::ToolCall {
        id: "1".into(),
        name: "shell_execute".into(),
        input: Some(serde_json::json!({"command": "make check"})),
        summary: None,
        state: ToolState::Done { is_error: true },
        output: String::new(),
        result: Some("make: *** No rule to make target 'check'.\n\nExit code: 2".into()),
        result_images: 0,
        activity: String::new(),
        progress: None,
        change: None,
        exit_code: Some(2),
    };
    let lines = lines_at(&entry(exited, false), 60);
    assert_eq!(plain(&lines), vec![
        "• shell_execute make check  exit 2",
        "  └ make: *** No rule to make target 'check'.",
    ]);
    assert!(
        lines[1]
            .spans
            .iter()
            .all(|span| span.style.fg != Some(Color::Red)),
        "a program's output is not the failure: {lines:?}"
    );
}

fn item_with_a_failure() -> Item {
    Item::ToolCall {
        id: "1".into(),
        name: "file_read".into(),
        input: Some(serde_json::json!({"path": "/nope"})),
        summary: None,
        state: ToolState::Done { is_error: true },
        output: String::new(),
        result: Some("no such file".into()),
        result_images: 0,
        activity: String::new(),
        progress: None,
        change: None,
        exit_code: None,
    }
}

fn call_named(name: &str, state: ToolState) -> Item {
    Item::ToolCall {
        id: name.into(),
        name: name.into(),
        input: Some(serde_json::json!({})),
        summary: None,
        state,
        output: String::new(),
        result: Some("done".into()),
        result_images: 0,
        activity: String::new(),
        progress: None,
        change: None,
        exit_code: None,
    }
}

fn thought() -> Item {
    Item::Thinking {
        text: "Hmm.".into(),
        estimate: None,
        ended: true,
    }
}

fn said(words: &str) -> Item {
    Item::Text {
        text: words.into(),
        streaming: false,
    }
}

/// The rows of a frame of `transcript` at 60 columns, trailing blanks dropped.
fn frame_rows(viewport: &mut Viewport, transcript: &Transcript, height: u16) -> Vec<String> {
    let backend = ratatui::backend::TestBackend::new(60, height);
    let mut terminal = ratatui::Terminal::new(backend).expect("a test terminal");
    terminal
        .draw(|frame| viewport.draw(frame, frame.area(), transcript))
        .expect("a frame");
    let buffer = terminal.backend().buffer().clone();
    (0..height)
        .map(|row| {
            (0..60)
                .map(|column| buffer[(column, row)].symbol().to_string())
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect()
}

/// Each row of a frame as text, with whether its first cell is drawn reversed, as the
/// keyboard's cursor is.
fn frame_rows_styled(
    viewport: &mut Viewport,
    transcript: &Transcript,
    height: u16,
) -> Vec<(String, bool)> {
    let backend = ratatui::backend::TestBackend::new(60, height);
    let mut terminal = ratatui::Terminal::new(backend).expect("a test terminal");
    terminal
        .draw(|frame| viewport.draw(frame, frame.area(), transcript))
        .expect("a frame");
    let buffer = terminal.backend().buffer().clone();
    (0..height)
        .map(|row| {
            let text = (0..60)
                .map(|column| buffer[(column, row)].symbol().to_string())
                .collect::<String>()
                .trim_end()
                .to_string();
            let reversed = buffer[(0, row)]
                .style()
                .add_modifier
                .contains(Modifier::REVERSED);
            (text, reversed)
        })
        .collect()
}

/// No item's words reach the last column, a prompt's included, while the prompt's gray does:
/// an answer wraps a column short of the edge, as the prompt above it does.
#[test]
fn the_transcript_keeps_the_last_column_clear_of_words() {
    let mut transcript = Transcript::new(settings());
    transcript.push(Item::Prompt {
        text: "x".repeat(58),
        class: None,
        inbox_id: None,
        delivered: true,
        ran_under: RanUnder::Level(meka_base::permission::Permission::Read),
    });
    transcript.push(said(&"y".repeat(58)));
    let backend = ratatui::backend::TestBackend::new(60, 10);
    let mut terminal = ratatui::Terminal::new(backend).expect("a test terminal");
    let mut viewport = Viewport::new();
    terminal
        .draw(|frame| viewport.draw(frame, frame.area(), &transcript))
        .expect("a frame");
    let buffer = terminal.backend().buffer();
    let row = |y: u16| {
        (0..60)
            .map(|x| buffer[(x, y)].symbol().to_string())
            .collect::<String>()
            .trim_end()
            .to_string()
    };
    let rows: Vec<String> = (0..10).map(row).filter(|row| !row.is_empty()).collect();
    assert_eq!(rows, vec![
        "▎".to_string(),
        format!("▎ {}", "x".repeat(57)),
        "▎ x".to_string(),
        "▎".to_string(),
        format!("  {}", "y".repeat(57)),
        "  y".to_string(),
    ]);
    assert_eq!(
        buffer[(59, 1)].bg,
        COMPOSER_BACKGROUND,
        "the prompt's gray runs to the edge"
    );
}

/// A finished run of two or more steps folds into one row that says what it did, in the
/// order it first did each, with its failures in red; a single step, a change and the words
/// around them stand as they are.
#[test]
fn a_finished_run_folds_into_one_row() {
    let mut transcript = Transcript::new(settings());
    transcript.push(thought());
    transcript.push(call_named("shell_execute", ToolState::Done {
        is_error: false,
    }));
    transcript.push(call_named("shell_execute", ToolState::Done {
        is_error: true,
    }));
    transcript.push(call_named("file_read", ToolState::Done { is_error: false }));
    transcript.push(thought());
    transcript.push(said("Now the change."));
    let mut edit = call_named("file_edit", ToolState::Done { is_error: false });
    if let Item::ToolCall { change, .. } = &mut edit {
        *change = Some(meka_base::conversation::Change::between(
            Some("a\n"),
            Some("b\n"),
        ));
    }
    transcript.push(edit);
    transcript.push(thought());
    transcript.push(said("Done."));
    let rows = frame_rows(&mut Viewport::new(), &transcript, 20);
    let shown: Vec<&str> = rows
        .iter()
        .map(String::as_str)
        .filter(|row| !row.is_empty())
        .collect();
    assert_eq!(shown, vec![
        "▸ Thought twice, ran 2 commands, read a file  1 failed",
        "  Now the change.",
        "• file_edit  +1 -1",
        "  └ 1 - a",
        "    1 + b",
        "• Thinking · Hmm.",
        "  Done.",
    ]);
}

/// A run the agent is still working through shows its steps; it folds once the agent says
/// something after it, and a run that finishes while the view is scrolled up waits until the
/// view is back at the bottom, so what the reader is looking at does not move.
#[test]
fn a_run_folds_once_finished_and_waits_for_the_bottom() {
    let mut transcript = Transcript::new(settings());
    transcript.take(&turn_opened());
    transcript.push(thought());
    transcript.push(call_named("shell_execute", ToolState::Done {
        is_error: false,
    }));
    let mut viewport = Viewport::new();
    let rows = frame_rows(&mut viewport, &transcript, 3);
    assert!(
        rows.iter().any(|row| row.starts_with("• shell_execute")),
        "an unfinished run shows its steps: {rows:?}"
    );
    viewport.scroll_to_top();
    transcript.push(said("Found it."));
    let rows = frame_rows(&mut viewport, &transcript, 3);
    assert!(
        rows.iter().any(|row| row.starts_with("• Thinking"))
            && !rows.iter().any(|row| row.starts_with(['▾', '▸'])),
        "scrolled up, the finished run waits as it was drawn, no row put above it: {rows:?}"
    );
    viewport.scroll_to_bottom();
    let rows = frame_rows(&mut viewport, &transcript, 3);
    assert!(
        rows.iter()
            .any(|row| row == "▸ Thought once, ran a command")
            && !rows.iter().any(|row| row.starts_with("• shell_execute")),
        "back at the bottom, it folds: {rows:?}"
    );
}

/// A run of a running turn stays open while its call is at work, even once a steer the turn
/// has read follows it, and while what follows is a steer still waiting to be delivered, which
/// the agent has not been told; so what the call writes, and what the steer comes after, stay
/// in view.
#[test]
fn a_run_whose_call_is_at_work_stays_open() {
    let steer = |delivered| Item::Prompt {
        text: "steer now".into(),
        class: Some(InboxClass::Steer),
        inbox_id: None,
        delivered,
        ran_under: RanUnder::Pending,
    };
    for (state, delivered) in [
        (ToolState::Running, true),
        (ToolState::Done { is_error: false }, false),
    ] {
        let mut transcript = Transcript::new(settings());
        transcript.take(&turn_opened());
        transcript.push(thought());
        transcript.push(call_named("shell_execute", state));
        transcript.push(steer(delivered));
        let rows = frame_rows(&mut Viewport::new(), &transcript, 20);
        assert!(
            rows.iter().any(|row| row.starts_with("• shell_execute"))
                && !rows.iter().any(|row| row.starts_with('▸')),
            "{state:?}, delivered={delivered}: {rows:?}"
        );
    }
}

/// Words of spaces alone and a `!command` beside the session are not said to the agent, so
/// the run before them goes on while the turn runs.
#[test]
fn what_is_not_said_to_the_agent_does_not_end_a_run() {
    for after in [said("  \n"), Item::Prompt {
        text: "!ls".into(),
        class: None,
        inbox_id: None,
        delivered: true,
        ran_under: RanUnder::Shell,
    }] {
        let mut transcript = Transcript::new(settings());
        transcript.take(&turn_opened());
        transcript.push(thought());
        transcript.push(call_named("shell_execute", ToolState::Done {
            is_error: false,
        }));
        transcript.push(after.clone());
        let rows = frame_rows(&mut Viewport::new(), &transcript, 20);
        assert!(
            !rows.iter().any(|row| row.starts_with('▸')),
            "{after:?}: {rows:?}"
        );
    }
}

/// A run the user opened stays open when the step it was first drawn under leaves it, as a
/// call that turns out to have changed a file does: its state is found by any step still in
/// it.
#[test]
fn a_run_stays_open_when_its_first_step_leaves_it() {
    let mut transcript = Transcript::new(settings());
    transcript.take(&completed(
        part(0),
        meka_base::conversation::ContentBlock::ToolUse {
            id: "file_edit".into(),
            name: "file_edit".into(),
            input: serde_json::json!({}),
            unparsed: None,
            provider_fields: None,
        },
    ));
    transcript.push(thought());
    transcript.push(call_named("shell_execute", ToolState::Done {
        is_error: false,
    }));
    transcript.push(said("Done."));
    let mut viewport = Viewport::new();
    frame_rows(&mut viewport, &transcript, 30);
    let run = viewport.run_at_row(0).expect("the run's row");
    viewport.toggle_run(run);
    frame_rows(&mut viewport, &transcript, 30);
    transcript.take(&Event::Part(PartEvent::Started {
        part: part(1),
        kind: PartKind::ToolResult {
            call: "file_edit".into(),
        },
    }));
    transcript.take(&completed(
        part(1),
        meka_base::conversation::ContentBlock::ToolResult {
            tool_use_id: "file_edit".into(),
            content: Vec::new(),
            is_error: false,
            display: Some(meka_base::conversation::ResultDisplay {
                change: Some(meka_base::conversation::Change::between(
                    Some("a\n"),
                    Some("b\n"),
                )),
                ..meka_base::conversation::ResultDisplay::default()
            }),
        },
    ));
    let rows = frame_rows(&mut viewport, &transcript, 30);
    assert!(
        rows.iter()
            .any(|row| row.starts_with("▾ Thought once, ran a command"))
            && rows.iter().any(|row| row.starts_with("• shell_execute")),
        "{rows:?}"
    );
}

/// The cursor stands on a stop of the frame it is drawn in: under a run that folds, it moves
/// to the run's own row and lights it.
#[test]
fn the_cursor_moves_to_a_run_s_row_when_the_run_folds() {
    let mut transcript = Transcript::new(settings());
    transcript.push(thought());
    transcript.push(call_named("shell_execute", ToolState::Done {
        is_error: false,
    }));
    transcript.push(said("Done."));
    let mut viewport = Viewport::new();
    frame_rows(&mut viewport, &transcript, 12);
    let run_row = viewport
        .cursor_before(&transcript, None)
        .expect("the run's row");
    viewport.set_cursor(Some(run_row));
    let run = viewport.run_under_cursor().expect("a run");
    viewport.toggle_run(run);
    frame_rows(&mut viewport, &transcript, 12);
    let first_step = viewport
        .cursor_after(&transcript, run_row)
        .expect("the first step");
    assert!(first_step.under_run);
    viewport.set_cursor(Some(first_step));
    viewport.toggle_run(run);
    let lit = frame_rows_styled(&mut viewport, &transcript, 12);
    assert_eq!(viewport.cursor(), Some(run_row), "{lit:?}");
    let reversed: Vec<&str> = lit
        .iter()
        .filter(|(_, reversed)| *reversed)
        .map(|(text, _)| text.as_str())
        .collect();
    assert_eq!(reversed, vec!["▸ Thought once, ran a command"]);
}

/// A cursor on a step stays on the step when a run forms around it and heads it with its row,
/// rather than passing to that row, which a toggle would fold.
#[test]
fn the_cursor_stays_on_a_step_a_run_forms_around() {
    let mut transcript = Transcript::new(Settings {
        fold_steps: false,
        expand_streaming_thinking: false,
        ..settings()
    });
    transcript.take(&turn_opened());
    transcript.push(thought());
    transcript.push(call_named("shell_execute", ToolState::Done {
        is_error: false,
    }));
    let mut viewport = Viewport::new();
    frame_rows(&mut viewport, &transcript, 12);
    let step = CursorStop {
        index: 0,
        under_run: false,
    };
    viewport.set_cursor(Some(step));
    assert_eq!(viewport.cursor(), Some(step), "a step on its own");
    transcript.push(said("Done."));
    frame_rows(&mut viewport, &transcript, 12);
    assert_eq!(
        viewport.cursor(),
        Some(CursorStop {
            index: 0,
            under_run: true,
        }),
        "the step, under the row of the run it now heads"
    );
    assert_eq!(viewport.run_under_cursor(), None);
}

/// The bar a prompt scrolled off the top is stuck in covers the top row, so that row copies as
/// nothing; where the top row is the only one, no bar is stuck over it.
#[test]
fn the_stuck_prompt_s_bar_copies_as_nothing_and_needs_a_second_row() {
    let mut transcript = Transcript::new(settings());
    transcript.push(Item::Prompt {
        text: "a question".into(),
        class: None,
        inbox_id: None,
        delivered: true,
        ran_under: RanUnder::Level(meka_base::permission::Permission::Read),
    });
    for words in 0..30 {
        transcript.push(said(&format!("words {words}")));
    }
    let mut viewport = Viewport::new();
    frame_rows(&mut viewport, &transcript, 8);
    assert!(
        viewport.sticky_prompt().is_some(),
        "the prompt is off the top"
    );
    assert_eq!(viewport.row_copy(0), draw::RowCopy::Padding);
    assert_eq!(viewport.row_copy(1), draw::RowCopy::Text);
    frame_rows(&mut viewport, &transcript, 1);
    assert!(viewport.sticky_prompt().is_none());
    assert_eq!(viewport.row_copy(0), draw::RowCopy::Text);
}

/// Opening an item where the whole transcript fits, and closing one at the bottom, leave the
/// view following the bottom, so the pill does not show and what comes next scrolls into
/// view.
#[test]
fn toggling_an_item_at_the_bottom_keeps_following_it() {
    let mut transcript = Transcript::new(settings());
    transcript.push(thought());
    transcript.push(said("Done."));
    let mut viewport = Viewport::new();
    frame_rows(&mut viewport, &transcript, 20);
    assert!(viewport.is_following());
    for _ in 0..2 {
        assert!(transcript.toggle(0));
        viewport.keep_in_place(0);
        frame_rows(&mut viewport, &transcript, 20);
        assert!(viewport.is_following(), "the transcript still fits");
    }
    // Taller than the view: the last item opened grows past the bottom, and closed again it
    // leaves the view at the bottom, following.
    for words in 0..30 {
        transcript.push(said(&format!("words {words}")));
    }
    transcript.push(Item::Thinking {
        text: (0..20).map(|line| format!("line {line}\n")).collect(),
        estimate: None,
        ended: true,
    });
    frame_rows(&mut viewport, &transcript, 20);
    let last = transcript.drawn().count() - 1;
    assert!(transcript.toggle(last));
    viewport.keep_in_place(last);
    frame_rows(&mut viewport, &transcript, 20);
    assert!(!viewport.is_following(), "what opened runs past the bottom");
    assert!(transcript.toggle(last));
    viewport.keep_in_place(last);
    frame_rows(&mut viewport, &transcript, 20);
    assert!(
        viewport.is_following(),
        "closed at the bottom, it follows again"
    );
}

/// A command's first line shows on its row and the next under it; a row too narrow for the
/// first shows neither, rather than a command that seems to start at its second line.
#[test]
fn a_command_too_narrow_for_its_first_line_shows_none_of_it() {
    let call = entry(
        Item::ToolCall {
            id: "c1".into(),
            name: "shell_execute".into(),
            input: Some(serde_json::json!({"command": "make\nmake check"})),
            summary: None,
            state: ToolState::Done { is_error: false },
            output: String::new(),
            result: Some("done".into()),
            result_images: 0,
            activity: String::new(),
            progress: None,
            change: None,
            exit_code: None,
        },
        false,
    );
    let shown = |width| -> Vec<String> {
        lines_at(&call, width)
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect()
    };
    assert!(
        shown(60).iter().any(|row| row.contains("make check")),
        "{:?}",
        shown(60)
    );
    assert!(
        !shown(20).iter().any(|row| row.contains("make")),
        "{:?}",
        shown(20)
    );
}

/// An open run is one block on its shade, from its row through its last step and the gaps
/// between them; nothing on it is drawn in the terminal's dark gray, which the shade would
/// swallow, and nothing past the run is shaded.
#[test]
fn an_open_run_is_one_shaded_block() {
    let mut transcript = Transcript::new(settings());
    transcript.push(thought());
    transcript.push(call_named("shell_execute", ToolState::Done {
        is_error: false,
    }));
    transcript.push(said("Done."));
    let mut viewport = Viewport::new();
    let backend = ratatui::backend::TestBackend::new(60, 10);
    let mut terminal = ratatui::Terminal::new(backend).expect("a test terminal");
    let mut draw = |viewport: &mut Viewport| {
        terminal
            .draw(|frame| viewport.draw(frame, frame.area(), &transcript))
            .expect("a frame");
        terminal.backend().buffer().clone()
    };
    let folded = draw(&mut viewport);
    assert!(
        (0..60).all(|column| folded[(column, 0)].bg == Color::Reset),
        "a folded run's row stands on no shade"
    );
    assert_eq!(folded[(0, 0)].symbol(), draw::FOLDED_GLYPH);
    let run = viewport.run_at_row(0).expect("the run's row");
    viewport.toggle_run(run);
    let open = draw(&mut viewport);
    let text = |row: u16| -> String {
        (0..60)
            .map(|column| open[(column, row)].symbol().to_string())
            .collect::<String>()
            .trim_end()
            .to_string()
    };
    assert_eq!(open[(0, 0)].symbol(), draw::OPENED_GLYPH);
    let last_step = (0..10)
        .rev()
        .find(|&row| text(row) == "  └ done")
        .expect("the step's result");
    for row in 0..=last_step {
        for column in 0..60 {
            let cell = &open[(column, row)];
            assert!(
                cell.bg == draw::RUN_BACKGROUND,
                "row {row} column {column} of the open run is shaded: {:?}",
                text(row)
            );
            assert_ne!(
                cell.fg,
                Color::DarkGray,
                "row {row} is drawn in a gray the shade swallows: {:?}",
                text(row)
            );
        }
    }
    assert_eq!(open[(0, 0)].bg, draw::RUN_BACKGROUND);
    let words = (0..10)
        .find(|&row| text(row) == "  Done.")
        .expect("the words");
    assert!(
        (0..60).all(|column| open[(column, words)].bg == Color::Reset),
        "the words after the run stand on no shade"
    );
}

/// What a folded run hides is not laid out until the run opens, since most of a long
/// session's history is steps nobody opens and each costs its highlighting.
#[test]
fn a_folded_run_lays_out_only_its_row() {
    let mut transcript = Transcript::new(settings());
    transcript.push(thought());
    transcript.push(call_named("shell_execute", ToolState::Done {
        is_error: false,
    }));
    transcript.push(said("Done."));
    let ids: Vec<u64> = transcript.drawn().map(|entry| entry.id).collect();
    let mut viewport = Viewport::new();
    viewport.lay_out_all(&transcript, 60);
    frame_rows(&mut viewport, &transcript, 12);
    assert!(
        viewport.cache.contains_key(&ids[0]),
        "the run's head is laid out"
    );
    assert!(
        !viewport.cache.contains_key(&ids[1]),
        "the step the run hides is not"
    );
    viewport.set_cursor(viewport.cursor_before(&transcript, None));
    let run = viewport.run_under_cursor().expect("a run");
    viewport.toggle_run(run);
    frame_rows(&mut viewport, &transcript, 12);
    assert!(
        viewport.cache.contains_key(&ids[1]),
        "it is laid out once the run opens"
    );
}

/// A compaction is a rule across the text labeled `→← Context compacted`, a boundary rather
/// than something said. It opens to what set it going and what set it apart, its checkpoint's
/// steps and its summary, one block on the shade an open run takes, and each step opens on its
/// own: a memory longer than a collapsed diff shows whole once its call is opened. One that
/// recorded nothing still opens, to what set it going.
#[test]
fn a_compaction_opens_to_its_checkpoint_and_summary() {
    use meka_base::conversation::{
        Change, CompactionRecord, CompactionTrigger, ContentBlock, Message, ResultDisplay, Role,
        ToolResultContent,
    };
    let memory: String = (1..=30).map(|line| format!("fact {line}\n")).collect();
    let record = CompactionRecord {
        trigger: CompactionTrigger::Requested,
        kept_recent: false,
        person_keeps_recent: None,
        checkpoint: [
            Message {
                role: Role::Assistant,
                content: vec![
                    ContentBlock::Thinking {
                        parts: vec![meka_base::conversation::ReasoningPart::reasoning("Hmm.")],
                        opaque: None,
                        provider_fields: None,
                    },
                    ContentBlock::ToolUse {
                        id: "call-0".into(),
                        name: "memory_search".into(),
                        input: serde_json::json!({"queries": ["release"]}),
                        unparsed: None,
                        provider_fields: None,
                    },
                    ContentBlock::ToolUse {
                        id: "call-1".into(),
                        name: "memory_write".into(),
                        input: serde_json::json!({"name": "notes", "content": memory}),
                        unparsed: None,
                        provider_fields: None,
                    },
                ],
                provider_fields: None,
            },
            Message {
                role: Role::User,
                content: vec![
                    ContentBlock::ToolResult {
                        tool_use_id: "call-0".into(),
                        content: vec![ToolResultContent::Text {
                            text: "No memories.".into(),
                        }],
                        is_error: false,
                        display: None,
                    },
                    ContentBlock::ToolResult {
                        tool_use_id: "call-1".into(),
                        content: vec![ToolResultContent::Text {
                            text: "Saved memory 'notes'.".into(),
                        }],
                        is_error: false,
                        display: Some(ResultDisplay {
                            change: Some(Change::between(None, Some(&memory))),
                            ..ResultDisplay::default()
                        }),
                    },
                ],
                provider_fields: None,
            },
        ]
        .into_iter()
        .map(meka_base::conversation::RecordedMessage::unrecorded)
        .collect(),
        written_summary: "**Done:** the release.".into(),
        ..CompactionRecord::for_test()
    };
    let mut transcript = Transcript::new(settings());
    transcript.take(&compacted(record));
    let mut viewport = Viewport::new();
    let backend = ratatui::backend::TestBackend::new(60, 80);
    let mut terminal = ratatui::Terminal::new(backend).expect("a test terminal");
    let mut draw = |viewport: &mut Viewport, transcript: &Transcript| {
        terminal
            .draw(|frame| viewport.draw(frame, frame.area(), transcript))
            .expect("a frame");
        let buffer = terminal.backend().buffer().clone();
        (0..80u16)
            .map(|row| {
                let text = (0..60u16)
                    .map(|column| buffer[(column, row)].symbol().to_string())
                    .collect::<String>()
                    .trim_end()
                    .to_string();
                let shaded = (0..60u16).all(|column| buffer[(column, row)].bg != Color::Reset);
                (text, shaded)
            })
            .collect::<Vec<(String, bool)>>()
    };
    let text = |rows: &[(String, bool)]| -> Vec<String> {
        rows.iter()
            .map(|(text, _)| text.clone())
            .filter(|text| !text.is_empty())
            .collect()
    };
    // The words are centered on the 59 columns a row of the transcript takes, a column short of
    // the edge, starting at column 21, the icon to their left.
    let rule = |glyph: &str| {
        format!(
            "{glyph} {} →← Context compacted {}",
            "─".repeat(15),
            "─".repeat(20)
        )
    };
    let folded = draw(&mut viewport, &transcript);
    assert_eq!(text(&folded), vec![rule("▸")]);
    let at = |index| CursorStop {
        index,
        under_run: false,
    };
    assert_eq!(
        viewport.cursor_after(&transcript, at(0)),
        None,
        "its contents are hidden"
    );
    assert!(transcript.toggle(0));
    let open = draw(&mut viewport, &transcript);
    let shown = text(&open);
    let position = |wanted: &dyn Fn(&str) -> bool| shown.iter().position(|row| wanted(row));
    let call = position(&|row| row.starts_with("• memory_write notes")).expect("the call");
    assert_eq!(
        shown[..5],
        [
            rule("▾").as_str(),
            "• The agent compacted the conversation",
            "• No recent turns were kept",
            "• Thinking · Hmm.",
            "• memory_search release",
        ],
        "it opens to what set it going, then its steps as themselves rather than folded"
    );
    assert_eq!(call, 6, "{shown:?}");
    assert!(
        position(&|row| row.ends_with("+ fact 1")).is_some(),
        "{shown:?}"
    );
    assert!(
        position(&|row| row.ends_with("+ fact 30")).is_none(),
        "a collapsed call shows the opening of its diff: {shown:?}"
    );
    let summary = position(&|row| row == "• Summary").expect("the summary");
    assert!(summary > call, "{shown:?}");
    assert_eq!(
        shown.last().map(String::as_str),
        Some("  Done: the release.")
    );
    let label = open
        .iter()
        .position(|(text, _)| text == "• Summary")
        .expect("the summary's label");
    let under: Vec<&str> = open[label..label + 3]
        .iter()
        .map(|(text, _)| text.as_str())
        .collect();
    assert_eq!(
        under,
        ["• Summary", "", "  Done: the release."],
        "the summary stands a row under its label"
    );
    let last = open
        .iter()
        .rposition(|(text, _)| text == "  Done: the release.")
        .expect("the summary's text");
    assert!(
        open.iter().take(last + 1).all(|(_, shaded)| *shaded),
        "the open compaction is one shaded block: {open:?}"
    );
    assert!(
        open.iter().skip(last + 1).all(|(_, shaded)| !*shaded),
        "nothing past it is shaded"
    );
    assert_eq!(
        viewport.cursor_after(&transcript, at(0)),
        Some(at(1)),
        "the cursor stops at its steps"
    );
    let row = open
        .iter()
        .position(|(text, _)| text.starts_with("• memory_write"))
        .expect("the call's row");
    let index = viewport.item_at_row(row).expect("the call is an item");
    assert!(transcript.toggle(index));
    let opened_call = text(&draw(&mut viewport, &transcript));
    assert!(
        opened_call.iter().any(|row| row.ends_with("+ fact 30")),
        "an opened call shows its whole diff: {opened_call:?}"
    );
    assert!(transcript.toggle(0));
    assert_eq!(text(&draw(&mut viewport, &transcript)), vec![rule("▸")]);

    let mut bare = Transcript::new(settings());
    bare.take(&compacted(CompactionRecord {
        trigger: CompactionTrigger::Manual,
        ..CompactionRecord::for_test()
    }));
    assert!(
        bare.toggle(0),
        "a compaction that recorded nothing still opens to what set it going"
    );
    assert_eq!(text(&draw(&mut Viewport::new(), &bare)), vec![
        rule("▾"),
        "• Compacted the conversation on user request".to_string(),
    ]);
}

/// An item opened while the view follows the bottom keeps its row where it was, and what
/// opens grows below it, rather than the view staying at the bottom and the row the user
/// clicked leaving the screen.
#[test]
fn an_opened_item_keeps_its_row_where_it_was() {
    let mut transcript = Transcript::new(settings());
    for _ in 0..3 {
        transcript.push(said("Words."));
    }
    transcript.push(Item::Thinking {
        text: (1..=12).map(|n| format!("line {n}\n\n")).collect(),
        estimate: None,
        ended: true,
    });
    transcript.push(said("More words."));
    let mut viewport = Viewport::new();
    let rows = frame_rows(&mut viewport, &transcript, 6);
    let row = rows
        .iter()
        .position(|row| row.starts_with("• Thinking"))
        .expect("the thinking row");
    let index = viewport.item_at_row(row).expect("an item");
    assert!(transcript.toggle(index));
    viewport.keep_in_place(index);
    let rows = frame_rows(&mut viewport, &transcript, 6);
    assert_eq!(
        rows[row], "• Thinking",
        "the row stays where it was: {rows:?}"
    );
    assert!(
        rows.get(row + 2).is_some_and(|below| below == "  line 1"),
        "and the block opens under it: {rows:?}"
    );
}

/// A folded run opens under a click on its row, or the cursor's Enter on it, and folds again
/// the same way; showing every call expanded opens every run, whatever was chosen for it.
#[test]
fn a_folded_run_opens_and_folds_again() {
    let mut transcript = Transcript::new(settings());
    transcript.push(thought());
    transcript.push(call_named("shell_execute", ToolState::Done {
        is_error: false,
    }));
    transcript.push(said("Done."));
    let mut viewport = Viewport::new();
    let rows = frame_rows(&mut viewport, &transcript, 12);
    let row = rows
        .iter()
        .position(|row| row == "▸ Thought once, ran a command")
        .expect("the run's row");
    let run = viewport.run_at_row(row).expect("a run is on its row");
    let run_row = CursorStop {
        index: 0,
        under_run: false,
    };
    assert_eq!(viewport.cursor_before(&transcript, None), Some(run_row));
    viewport.set_cursor(Some(run_row));
    assert_eq!(viewport.run_under_cursor(), Some(run));
    viewport.toggle_run(run);
    let rows = frame_rows(&mut viewport, &transcript, 12);
    let shown: Vec<&str> = rows
        .iter()
        .map(String::as_str)
        .filter(|row| !row.is_empty())
        .collect();
    assert_eq!(shown, vec![
        "▾ Thought once, ran a command",
        "• Thinking · Hmm.",
        "• shell_execute",
        "  └ done",
        "  Done.",
    ]);
    let first_step = CursorStop {
        index: 0,
        under_run: true,
    };
    assert_eq!(
        viewport.cursor_after(&transcript, run_row),
        Some(first_step),
        "an open run's first step is a stop of its own, under the run's row"
    );
    viewport.set_cursor(Some(first_step));
    assert_eq!(
        viewport.run_under_cursor(),
        None,
        "Enter there opens the step"
    );
    assert_eq!(
        viewport.cursor_after(&transcript, first_step),
        Some(CursorStop {
            index: 1,
            under_run: false
        }),
        "and the steps after it are stops of their own"
    );
    let lit = frame_rows_styled(&mut viewport, &transcript, 12);
    let reversed: Vec<&str> = lit
        .iter()
        .filter(|(_, reversed)| *reversed)
        .map(|(text, _)| text.as_str())
        .collect();
    assert_eq!(
        reversed,
        vec!["• Thinking · Hmm."],
        "the cursor is drawn on the step, inside the run's shade"
    );
    viewport.toggle_run(run);
    let rows = frame_rows(&mut viewport, &transcript, 12);
    assert!(
        !rows.iter().any(|row| row.starts_with("• shell_execute")),
        "folded again: {rows:?}"
    );
    transcript.set_tools_expanded(true);
    viewport.forget_run_choices();
    let rows = frame_rows(&mut viewport, &transcript, 12);
    assert!(
        rows.iter().any(|row| row.starts_with("• shell_execute")),
        "every call expanded opens the run: {rows:?}"
    );
}

/// The banner is Meka's mark beside three lines, two columns in from the edge under a blank
/// row: the letter in cyan with its shadow in a deep blue, which lies under a glyph where the
/// two share a cell and never under a space; then the name bold and white with the version
/// and the build dimmed beside it, then what the agent can do and what it knows a step down
/// in the palette's plain white. A release built from its tag shows the version alone.
#[test]
fn the_banner_is_the_mark_beside_three_lines() {
    let item = Item::Banner {
        version: "0.72.0".into(),
        revision: Some("a1b2c3d-dirty".into()),
        debug: true,
        mcp_servers: 2,
        skills: 1,
        memories: 48,
        instructions: 3,
    };
    let lines = lines_at(&entry(item, false), 80);
    assert_eq!(plain(&lines), vec![
        "",
        "   ██▖ ▗██▌  Meka v0.72.0 (a1b2c3d-dirty, debug)",
        "  ▐█▝▙▟▘█▌   2 MCP servers · 1 skill",
        "  █▌ ▀▘▐█▌   48 memories · 3 instructions",
    ]);
    assert!(
        lines
            .iter()
            .flat_map(|line| line.spans.iter())
            .all(|span| span.style.bg.is_none() || !span.content.contains(' ')),
        "no space has a background: {lines:?}"
    );
    let style_at = |line: &Line<'static>, column: usize| {
        let mut start = 0;
        line.spans.iter().find_map(|span| {
            let width = display_width(&span.content);
            let found = (column < start + width).then_some(span.style);
            start += width;
            found
        })
    };
    let face = Style::default().fg(Color::Cyan);
    assert_eq!(style_at(&lines[1], 3), Some(face), "the letter is cyan");
    assert_eq!(
        style_at(&lines[1], 10),
        Some(Style::default().fg(BANNER_SHADOW)),
        "a cell of shadow alone is drawn in the shadow's color"
    );
    assert_eq!(
        style_at(&lines[1], 5),
        Some(face.bg(BANNER_SHADOW)),
        "a cell of both is the letter over the shadow"
    );
    let spans = &lines[1].spans;
    let at = spans
        .iter()
        .position(|span| span.content == "Meka")
        .expect("the name");
    let name = &spans[at];
    assert_eq!(name.style.fg, Some(draw::WHITE));
    assert!(
        name.style.add_modifier.contains(Modifier::BOLD),
        "the name is bold: {name:?}"
    );
    let version = &spans[at + 1];
    assert_eq!(version.content.as_ref(), " v0.72.0 (a1b2c3d-dirty, debug)");
    assert_eq!(
        version.style.fg,
        Some(Color::DarkGray),
        "the version and the build are dimmed"
    );
    assert_eq!(
        lines[2].spans.last().map(|span| span.style.fg),
        Some(Some(Color::Gray)),
        "the facts are the palette's plain white, a step down from the name"
    );
    let release = lines_at(
        &entry(
            Item::Banner {
                version: "0.72.0".into(),
                revision: None,
                debug: false,
                mcp_servers: 0,
                skills: 0,
                memories: 1,
                instructions: 0,
            },
            false,
        ),
        60,
    );
    assert_eq!(plain(&release)[1..], [
        "   ██▖ ▗██▌  Meka v0.72.0",
        "  ▐█▝▙▟▘█▌   0 MCP servers · 0 skills",
        "  █▌ ▀▘▐█▌   1 memory · 0 instructions",
    ]);
}

/// A prompt keeps the zero-width joiners of what the user typed, so a family emoji stays
/// one glyph rather than the four it is built from.
#[test]
fn a_prompt_keeps_its_joiners() {
    let family = "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}";
    let sent = entry(
        Item::Prompt {
            text: format!("look {family}"),
            class: None,
            inbox_id: None,
            delivered: true,
            ran_under: RanUnder::Level(meka_base::permission::Permission::Read),
        },
        false,
    );
    let lines = lines_at(&sent, 60);
    assert_eq!(lines[1].spans[1].content.as_ref(), format!("look {family}"));
}

/// A prompt that went to the inbox says what it is and whether the loop has read it, on the
/// composer's block with a row of it above and below the words and the composer's bar down
/// every row, in the color of what it ran under.
#[test]
fn a_steer_says_it_is_waiting_until_delivered() {
    let waiting = entry(
        Item::Prompt {
            text: "also check the logs".into(),
            class: Some(InboxClass::Steer),
            inbox_id: None,
            delivered: false,
            ran_under: RanUnder::Level(meka_base::permission::Permission::Read),
        },
        false,
    );
    let lines = lines_at(&waiting, 60);
    let rows = plain(&lines);
    assert_eq!(rows, vec![
        "▎",
        "▎ also check the logs",
        "▎ (steer, waiting)",
        "▎"
    ]);
    let read = color(meka_base::permission::Permission::Read.indicator_color());
    assert!(
        lines
            .iter()
            .all(|line| line.spans[0].content.starts_with(draw::COMPOSER_BAR)
                && line.spans[0].style.fg == Some(read)),
        "the bar is the level's color on every row: {lines:?}"
    );
    let bar_of = |ran_under: RanUnder| {
        let sent = entry(
            Item::Prompt {
                text: "ls".into(),
                class: None,
                inbox_id: None,
                delivered: true,
                ran_under,
            },
            false,
        );
        lines_at(&sent, 60)[1].spans[0].style.fg
    };
    assert_eq!(bar_of(RanUnder::Shell), Some(Color::Red));
    assert_eq!(bar_of(RanUnder::Unrecorded), Some(draw::DIM_ON_SHADE));
    assert_eq!(bar_of(RanUnder::Pending), Some(draw::DIM_ON_SHADE));
    assert!(
        lines.iter().all(|line| line.width() == 60
            && line
                .spans
                .iter()
                .all(|span| span.style.bg == Some(COMPOSER_BACKGROUND))),
        "every row is the composer's block across the whole width: {lines:?}"
    );
    let (_, copies) = entry_rows(&waiting, 60, Path::new("/w"), PromptPadding::Full);
    assert_eq!(
        copies,
        vec![
            draw::RowCopy::Padding,
            draw::RowCopy::Text,
            draw::RowCopy::Padding,
            draw::RowCopy::Padding
        ],
        "the padding and the screen's note copy as nothing"
    );
    let words = &lines[1].spans[1];
    assert_eq!(words.content.as_ref(), "also check the logs");
    assert!(
        words.style.fg == Some(draw::WHITE) && !words.style.add_modifier.contains(Modifier::BOLD),
        "the words are white, not bold: {words:?}"
    );
}

/// Without padding a prompt is its words and the screen's note on them, still the composer's
/// block across the width, and the note still copies as nothing.
#[test]
fn a_prompt_without_padding_is_its_words_and_its_note() {
    let waiting = entry(
        Item::Prompt {
            text: "also check the logs".into(),
            class: Some(InboxClass::Steer),
            inbox_id: None,
            delivered: false,
            ran_under: RanUnder::Level(meka_base::permission::Permission::Read),
        },
        false,
    );
    let (lines, copies) = entry_rows(&waiting, 60, Path::new("/w"), PromptPadding::None);
    assert_eq!(plain(&lines), vec![
        "▎ also check the logs",
        "▎ (steer, waiting)"
    ]);
    assert_eq!(copies, vec![draw::RowCopy::Text, draw::RowCopy::Padding]);
    assert!(
        lines.iter().all(|line| line.width() == 60
            && line
                .spans
                .iter()
                .all(|span| span.style.bg == Some(COMPOSER_BACKGROUND))),
        "every row is the composer's block across the whole width: {lines:?}"
    );
}

/// A half row is the composer's gray in the half of each cell next to the words and the
/// terminal's own background in the other, across the whole width, with no bar; it copies as
/// nothing, and the words between keep their bar and their gray.
#[test]
fn a_half_padded_prompt_is_gray_only_in_the_half_next_to_its_words() {
    let sent = entry(
        Item::Prompt {
            text: "also check the logs".into(),
            class: None,
            inbox_id: None,
            delivered: true,
            ran_under: RanUnder::Level(meka_base::permission::Permission::Read),
        },
        false,
    );
    let (lines, copies) = entry_rows(&sent, 60, Path::new("/w"), PromptPadding::Half);
    assert_eq!(plain(&lines), vec![
        "▄".repeat(60),
        "▎ also check the logs".to_string(),
        "▀".repeat(60)
    ]);
    assert_eq!(copies, vec![
        draw::RowCopy::Padding,
        draw::RowCopy::Text,
        draw::RowCopy::Padding
    ]);
    for padding in [&lines[0], &lines[2]] {
        assert!(
            padding
                .spans
                .iter()
                .all(|span| span.style.fg == Some(COMPOSER_BACKGROUND)
                    && span.style.bg == Some(Color::Reset)),
            "the gray is the glyph, the rest the terminal's: {padding:?}"
        );
    }
    assert!(
        lines[1].width() == 60
            && lines[1]
                .spans
                .iter()
                .all(|span| span.style.bg == Some(COMPOSER_BACKGROUND)),
        "the words' row is the block across the whole width: {lines:?}"
    );
}

/// A selection lights a half padding row as it lights a whole one, so the light stays one band
/// across a prompt rather than moving the gray to the half away from the words.
#[test]
fn a_selected_half_padding_row_lights_as_a_whole_one() {
    let sent = entry(
        Item::Prompt {
            text: "ls".into(),
            class: None,
            inbox_id: None,
            delivered: true,
            ran_under: RanUnder::Level(meka_base::permission::Permission::Read),
        },
        false,
    );
    let lit = |padding| {
        let (lines, _) = entry_rows(&sent, 8, Path::new("/w"), padding);
        let mut buffer = Buffer::empty(Rect::new(0, 0, 8, 3));
        for (y, line) in (0..).zip(&lines) {
            buffer.set_line(0, y, line, 8);
        }
        for cell in &mut buffer.content {
            light_selected(cell);
        }
        buffer
    };
    let (half, full) = (lit(PromptPadding::Half), lit(PromptPadding::Full));
    // Past the bar, which a half row does not carry.
    for (x, y) in (TEXT_EDGE as u16..8).flat_map(|x| [(x, 0), (x, 2)]) {
        assert_eq!(half[(x, y)], full[(x, y)], "the cell at {x}, {y}");
    }
    assert_eq!(
        half[(3, 1)],
        full[(3, 1)],
        "the words' row lights as before"
    );
}

/// A prompt's words stop a column short of the right edge, as the space after the bar keeps
/// one at the left, while its gray still runs to the edge.
#[test]
fn a_prompt_s_words_keep_a_column_clear_at_the_right_edge() {
    let sent = entry(
        Item::Prompt {
            text: "x".repeat(58),
            class: None,
            inbox_id: None,
            delivered: true,
            ran_under: RanUnder::Level(meka_base::permission::Permission::Read),
        },
        false,
    );
    let lines = lines_at(&sent, 60);
    assert_eq!(plain(&lines), vec![
        "▎".to_string(),
        format!("▎ {}", "x".repeat(57)),
        "▎ x".to_string(),
        "▎".to_string()
    ]);
    assert!(
        lines.iter().all(|line| line.width() == 60),
        "every row is the block across the whole width: {lines:?}"
    );
}

/// A list row too long for the width is cut a column short of the right edge, the picked
/// row's bar still reaching it; a question's words stop there too.
#[test]
fn a_list_row_and_a_question_stop_a_column_short_of_the_edge() {
    let rows = vec![ListRow {
        value: "/x".to_string(),
        description: Some("y".repeat(40)),
    }];
    let lines = list_lines(&rows, 0, 30, ListLayout::Column);
    assert_eq!(plain(&lines), vec![format!("  /x  {}…", "y".repeat(22))]);
    assert_eq!(lines[0].width(), 30, "the bar runs to the edge: {lines:?}");

    let backend = ratatui::backend::TestBackend::new(30, 3);
    let mut terminal = ratatui::Terminal::new(backend).expect("a test terminal");
    terminal
        .draw(|frame| {
            draw_question(
                frame,
                frame.area(),
                &Line::from("• MCP server 'forms':"),
                &[Line::from(format!("  {}", "b".repeat(40)))],
                &mut super::super::panel::BodyScroll::default(),
                "name: ",
                &"a".repeat(40),
            );
        })
        .expect("a frame");
    let buffer = terminal.backend().buffer();
    for y in 1..3 {
        assert_eq!(buffer[(28, y)].symbol(), if y == 1 { "b" } else { "a" });
        assert_eq!(
            buffer[(29, y)].symbol(),
            " ",
            "row {y} keeps the last column clear"
        );
        assert_eq!(buffer[(29, y)].style().bg, Some(COMPOSER_BACKGROUND));
    }
}

/// Who asks keeps the first row of a question and the field its last whatever the length of
/// what is asked: a message longer than the rows between them scrolls there, under a footer
/// that says how much of it is out of view, so the server's name is never what is cut.
#[test]
fn a_long_question_scrolls_under_the_name_of_who_asks() {
    let body: Vec<Line<'static>> = (1..=20)
        .map(|n| Line::from(format!("  word {n}")))
        .collect();
    let mut scroll = super::super::panel::BodyScroll::default();
    let draw = |scroll: &mut super::super::panel::BodyScroll| {
        let backend = ratatui::backend::TestBackend::new(50, 6);
        let mut terminal = ratatui::Terminal::new(backend).expect("a test terminal");
        terminal
            .draw(|frame| {
                draw_question(
                    frame,
                    frame.area(),
                    &Line::from("• MCP server 'forms':"),
                    &body,
                    scroll,
                    "name (string): ",
                    "Ada",
                );
            })
            .expect("a frame");
        let buffer = terminal.backend().buffer();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol().to_string())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect::<Vec<String>>()
    };
    assert_eq!(draw(&mut scroll), [
        "• MCP server 'forms':",
        "  word 1",
        "  word 2",
        "  word 3",
        "  name (string): Ada",
        "  PgUp PgDn scroll · 17 below",
    ]);
    scroll.page_down(100);
    assert_eq!(draw(&mut scroll), [
        "• MCP server 'forms':",
        "  word 4",
        "  word 5",
        "  word 6",
        "  name (string): Ada",
        "  PgUp PgDn scroll · 3 above · 14 below",
    ]);
    scroll.scroll_to_end();
    let shown = draw(&mut scroll);
    assert_eq!(shown[0], "• MCP server 'forms':");
    assert_eq!(shown[3], "  word 20");
    assert_eq!(shown[5], "  PgUp PgDn scroll · 17 above");
}

/// The list shows at most `COMPLETION_ROWS`, keeps the pick on screen, and lines the
/// descriptions up in one column.
#[test]
fn the_completion_list_is_capped_and_its_descriptions_line_up() {
    let rows: Vec<ListRow> = (0..30)
        .map(|index| ListRow {
            value: format!("/c{index}"),
            description: Some(format!("command {index}")),
        })
        .collect();
    let backend = ratatui::backend::TestBackend::new(40, 20);
    let mut terminal = ratatui::Terminal::new(backend).expect("a test terminal");
    let shown = |terminal: &ratatui::Terminal<ratatui::backend::TestBackend>| -> Vec<String> {
        let buffer = terminal.backend().buffer();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol().to_string())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .filter(|row| !row.is_empty())
            .collect()
    };
    terminal
        .draw(|frame| draw_completions(frame, frame.area(), &rows, 0))
        .expect("a frame");
    let drawn = shown(&terminal);
    assert_eq!(drawn.len(), COMPLETION_ROWS, "{drawn:#?}");
    assert_eq!(drawn[0], "  /c0   command 0");
    assert_eq!(drawn[9], "  /c9   command 9");
    terminal
        .draw(|frame| draw_completions(frame, frame.area(), &rows, 29))
        .expect("a frame");
    let drawn = shown(&terminal);
    assert_eq!(
        drawn[9], "  /c29  command 29",
        "the pick scrolls into view: {drawn:#?}"
    );
    let buffer = terminal.backend().buffer();
    let last_row = buffer.area.height - 1;
    let picked_cell = |x: u16| buffer[(x, last_row)].style();
    assert!(
        picked_cell(0).add_modifier.contains(Modifier::REVERSED)
            && picked_cell(buffer.area.width - 1)
                .add_modifier
                .contains(Modifier::REVERSED),
        "the pick is one bar from edge to edge"
    );
    assert_eq!(
        picked_cell(10).fg,
        picked_cell(0).fg,
        "nothing on the picked row is dimmed"
    );
}

/// The bar is dim, so it reads as a reminder rather than the prompt, and lights under the
/// mouse.
#[test]
fn the_sticky_bar_is_dim_until_the_mouse_is_on_it() {
    let line = Line::from(vec![
        Span::styled("▎ ", Style::default().fg(draw::DIM_ON_SHADE)),
        Span::styled("words", Style::default().fg(draw::WHITE)),
    ]);
    let backend = ratatui::backend::TestBackend::new(20, 1);
    let mut terminal = ratatui::Terminal::new(backend).expect("a test terminal");
    for (hovered, expected) in [(false, draw::DIM_ON_SHADE), (true, draw::WHITE)] {
        terminal
            .draw(|frame| draw_sticky_prompt(frame, frame.area(), line.clone(), hovered))
            .expect("a frame");
        let buffer = terminal.backend().buffer();
        assert_eq!(
            buffer[(0, 0)].style().fg,
            Some(expected),
            "the glyph, hovered={hovered}"
        );
        assert_eq!(
            buffer[(2, 0)].style().fg,
            Some(expected),
            "the words, hovered={hovered}"
        );
        assert_eq!(
            buffer[(2, 0)].style().bg,
            Some(super::super::input::COMPOSER_BACKGROUND)
        );
    }
}

/// The pill sits centered in the row it is given, on the composer's gray; on a working row
/// whose words reach the center it moves to the right edge, and stays centered where they
/// do not.
#[test]
fn the_back_to_bottom_pill_is_centered_in_the_gap() {
    let backend = ratatui::backend::TestBackend::new(60, 1);
    let mut terminal = ratatui::Terminal::new(backend).expect("a test terminal");
    let mut pill = Rect::default();
    terminal
        .draw(|frame| pill = draw_back_to_bottom(frame, frame.area(), 0, false))
        .expect("a frame");
    let label_width = display_width(BACK_TO_BOTTOM) as u16 + 2;
    assert_eq!(pill.width, label_width);
    assert_eq!(pill.x, (60 - label_width) / 2);
    let cell = &terminal.backend().buffer()[(pill.x + 1, 0)];
    assert_eq!(cell.symbol(), "↓");
    assert_eq!(cell.bg, COMPOSER_BACKGROUND);
    terminal
        .draw(|frame| pill = draw_back_to_bottom(frame, frame.area(), 40, false))
        .expect("a frame");
    assert_eq!(pill.x, 60 - label_width, "clear of the working row's words");
    terminal
        .draw(|frame| pill = draw_back_to_bottom(frame, frame.area(), 10, false))
        .expect("a frame");
    assert_eq!(
        pill.x,
        (60 - label_width) / 2,
        "centered where the words end early"
    );
}

/// A hint stands against the right edge of the row above the composer, a column clear of it;
/// past what the row's start holds it is cut to the room left, and left out where too little
/// of it would show.
#[test]
fn a_hint_stands_at_the_right_end_of_the_row_above_the_composer() {
    let backend = ratatui::backend::TestBackend::new(30, 1);
    let mut terminal = ratatui::Terminal::new(backend).expect("a test terminal");
    let mut row = |taken: u16| -> String {
        terminal
            .draw(|frame| draw_hint(frame, frame.area(), "Copied 12 rows", taken))
            .expect("a frame");
        let buffer = terminal.backend().buffer();
        (0..30)
            .map(|x| buffer[(x, 0)].symbol().to_string())
            .collect()
    };
    assert_eq!(row(0), format!("{}Copied 12 rows ", " ".repeat(15)));
    assert_eq!(
        row(20),
        format!("{}Copied… ", " ".repeat(22)),
        "cut past the row's start"
    );
    assert_eq!(row(26), " ".repeat(30), "left out with too little room");
}

/// Under the pointer, the pill swaps its gray and its words, and the pointer is on it exactly
/// over the cells it covers.
#[test]
fn the_pill_lights_under_the_pointer() {
    let backend = ratatui::backend::TestBackend::new(60, 1);
    let mut terminal = ratatui::Terminal::new(backend).expect("a test terminal");
    let mut pill = Rect::default();
    terminal
        .draw(|frame| pill = draw_back_to_bottom(frame, frame.area(), 0, true))
        .expect("a frame");
    let cell = &terminal.backend().buffer()[(pill.x + 1, 0)];
    assert_eq!((cell.fg, cell.bg), (COMPOSER_BACKGROUND, draw::WHITE));
    assert!(is_on_pill(Some(pill), pill.x, 0));
    assert!(is_on_pill(Some(pill), pill.x + pill.width - 1, 0));
    assert!(!is_on_pill(Some(pill), pill.x + pill.width, 0));
    assert!(!is_on_pill(Some(pill), pill.x.saturating_sub(1), 0));
    assert!(!is_on_pill(Some(pill), pill.x, 1));
    assert!(!is_on_pill(None, pill.x, 0));
}

/// Over a half padding row the pill's foot fills the upper half of the cells under it with
/// the pill's color, the block's gray staying in the lower: gray on gray, so the two are one
/// shape, and white on gray while the pill is lit. The pointer on the foot is on the pill,
/// and a pill of one row has no foot.
#[test]
fn the_pill_s_foot_joins_it_to_a_half_padding_row() {
    let backend = ratatui::backend::TestBackend::new(60, 2);
    let mut terminal = ratatui::Terminal::new(backend).expect("a test terminal");
    let mut drawn = |rows: u16, hovered: bool| -> (Rect, Buffer) {
        let mut pill = Rect::default();
        terminal
            .draw(|frame| {
                let area = frame.area();
                pill = draw_back_to_bottom(frame, Rect { height: 1, ..area }, 0, hovered);
                pill.height = rows;
                frame.render_widget(
                    Paragraph::new(half_padding_row(PaddingSide::Above, 60)),
                    Rect {
                        y: 1,
                        height: 1,
                        ..area
                    },
                );
                draw_pill_foot(frame, pill, hovered);
            })
            .expect("a frame");
        (pill, terminal.backend().buffer().clone())
    };
    let colors = |buffer: &Buffer, x: u16| {
        let cell = &buffer[(x, 1)];
        (cell.symbol().to_string(), cell.fg, cell.bg)
    };
    let half = |upper: Color| (HALF_PADDING_ABOVE.to_string(), COMPOSER_BACKGROUND, upper);

    let (pill, buffer) = drawn(2, false);
    for x in pill.x..pill.x + pill.width {
        assert_eq!(colors(&buffer, x), half(COMPOSER_BACKGROUND), "column {x}");
    }
    for x in [pill.x - 1, pill.x + pill.width] {
        assert_eq!(colors(&buffer, x), half(Color::Reset), "column {x}");
    }
    assert!(is_on_pill(Some(pill), pill.x, 1));
    assert!(!is_on_pill(Some(pill), pill.x - 1, 1));
    assert!(!is_on_pill(Some(pill), pill.x, 2));

    let (pill, buffer) = drawn(2, true);
    for x in pill.x..pill.x + pill.width {
        assert_eq!(colors(&buffer, x), half(draw::WHITE), "column {x}, lit");
    }

    let (pill, buffer) = drawn(1, true);
    assert_eq!(
        colors(&buffer, pill.x),
        half(Color::Reset),
        "a pill of one row leaves the row under it alone"
    );
}

/// The working row names what the agent is doing, with how long the work has run, as the row
/// that closes a turn states a duration, and the stop key after it; the stop key goes first when
/// the row is too narrow, and the row stands still, without it, while the turn waits on the user.
#[test]
fn the_working_row_says_what_the_agent_is_doing() {
    let text = |line: Line<'static>| -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    };
    let seconds = Duration::from_secs(12);
    assert_eq!(
        text(working_line(&Activity::Working, seconds, 0, 80)),
        "⠋ Working · 12s · Esc to stop"
    );
    assert_eq!(
        text(working_line(&Activity::UsingTool, seconds, 3, 80)),
        "⠸ Using a tool · 12s · Esc to stop"
    );
    assert_eq!(
        text(working_line(&Activity::Thinking, seconds, 0, 20)),
        "⠋ Thinking · 12s",
        "the stop key is the first to go"
    );
    assert_eq!(
        text(working_line(&Activity::Waiting, seconds, 7, 80)),
        "• Waiting for your answer · 12s"
    );
    assert_eq!(
        text(working_line(
            &Activity::Working,
            Duration::from_secs(203),
            0,
            80
        )),
        "⠋ Working · 3m 23s · Esc to stop"
    );
    assert_eq!(spinner_frame(Duration::from_millis(1050)), 0);
    assert_eq!(spinner_frame(Duration::from_millis(350)), 3);
}

/// The stream moves the word: a delta names the thinking or the answer, a call the tool
/// use, and a call's end or a thinking block's leaves plain work; what says nothing about
/// the agent's doing leaves the word alone.
#[test]
fn the_activity_follows_the_stream() {
    use meka_base::conversation::ContentBlock;
    let mut activity = Activity::Working;
    activity.take(&Event::Part(PartEvent::Delta {
        part: part(0),
        delta: PartDelta::Reasoning("hm".into()),
    }));
    assert_eq!(activity, Activity::Thinking);
    activity.take(&completed(part(0), ContentBlock::Thinking {
        parts: Vec::new(),
        opaque: None,
        provider_fields: None,
    }));
    assert_eq!(activity, Activity::Working);
    activity.take(&Event::Part(PartEvent::Started {
        part: part(1),
        kind: PartKind::ToolUse {
            call: "1".into(),
            name: "file_read".into(),
        },
    }));
    assert_eq!(activity, Activity::UsingTool);
    activity.take(&completed(part(1), ContentBlock::ToolUse {
        id: "1".into(),
        name: "file_read".into(),
        input: serde_json::json!({}),
        unparsed: None,
        provider_fields: None,
    }));
    assert_eq!(activity, Activity::UsingTool);
    activity.take(&Event::Checklist(Vec::new()));
    assert_eq!(activity, Activity::UsingTool);
    activity.take(&completed(part(2), ContentBlock::ToolResult {
        tool_use_id: "1".into(),
        content: Vec::new(),
        is_error: false,
        display: None,
    }));
    assert_eq!(activity, Activity::Working);
    activity.take(&Event::Part(PartEvent::Delta {
        part: part(3),
        delta: PartDelta::Text("Sure".into()),
    }));
    assert_eq!(activity, Activity::Answering);
}

/// A flag drawn one frame and gone the next leaves its second cell untouched by ratatui's
/// own diff; the refresh makes that cell rewrite itself.
#[test]
fn the_cell_after_a_departed_flag_is_rewritten() {
    let area = Rect::new(0, 0, 10, 1);
    let mut before = Buffer::empty(area);
    before.set_string(0, 0, "\u{1F1FA}\u{1F1F8} x", Style::default());
    let wide = wide_symbols(&before);
    assert_eq!(wide, vec![(0, 0, 2)]);
    let mut after = Buffer::empty(area);
    after.set_string(0, 0, "a  x", Style::default());
    let untouched: Vec<(u16, u16)> = before
        .diff(&after)
        .into_iter()
        .map(|(x, y, _)| (x, y))
        .collect();
    assert!(
        !untouched.contains(&(1, 0)),
        "ratatui alone leaves the flag's second cell alone: {untouched:?}"
    );
    refresh_after_wide_symbols(&mut after, &wide);
    let refreshed: Vec<(u16, u16)> = before
        .diff(&after)
        .into_iter()
        .map(|(x, y, _)| (x, y))
        .collect();
    assert!(refreshed.contains(&(1, 0)), "{refreshed:?}");
}

/// The status row has what the next prompt goes under and where the session works against
/// the left, each after a dot, the level in its color, the profile in white and the model
/// dimmed, then the path and the project, and its live readings against the right edge, one
/// column clear of it; where the row is narrow the left side gives way from its end, the level
/// last.
#[test]
fn the_status_row_has_the_next_send_and_the_place_left_and_the_readings_right() {
    let text = |line: &Line<'static>| -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    };
    let facts = |work: RunningWork| StatusFacts {
        shown: &[
            meka_base::config::StatusFact::Profile,
            meka_base::config::StatusFact::Model,
            meka_base::config::StatusFact::Path,
            meka_base::config::StatusFact::Project,
            meka_base::config::StatusFact::Context,
            meka_base::config::StatusFact::Tasks,
            meka_base::config::StatusFact::Subagents,
        ],
        permission: meka_base::permission::Permission::Workspace,
        path: Some("~/projects".into()),
        project: Some("webdev".into()),
        profile: Some("work".into()),
        model: Some("claude-opus-4-8".into()),
        context: Some("34%".into()),
        work,
        shell_mode: false,
    };
    let idle = status_line(&facts(RunningWork::default()), 80);
    assert_eq!(
        text(&idle),
        format!(
            "  workspace · work · claude-opus-4-8 · ~/projects · webdev{}34%",
            " ".repeat(18)
        )
    );
    let level = color(meka_base::permission::Permission::Workspace.indicator_color());
    let style_of = |word: &str| {
        idle.spans
            .iter()
            .find(|span| span.content == word)
            .map(|span| span.style.fg)
    };
    assert_eq!(style_of("workspace"), Some(Some(level)));
    assert_eq!(
        style_of("work"),
        Some(None),
        "the profile is in the terminal's own color"
    );
    assert_eq!(
        style_of("claude-opus-4-8"),
        Some(Some(Color::DarkGray)),
        "what is dimmed is in the terminal's dark gray, with no shade to swallow it"
    );
    let running = RunningWork {
        tasks: 2,
        subagents: 1,
    };
    let busy = text(&status_line(&facts(running), 120));
    assert!(
        busy.ends_with("34% · 2 background tasks · 1 sub-agent") && display_width(&busy) == 119,
        "the work running beside the turn is counted after the gauge: {busy:?}"
    );
    let at = |width| text(&status_line(&facts(RunningWork::default()), width));
    assert_eq!(
        at(50),
        format!(
            "  workspace · work · claude-opus-4-8 · …ects{}34%",
            " ".repeat(2)
        ),
        "the fact that no longer fits is cut, a path from its start, and the rest give way"
    );
    assert_eq!(
        at(30),
        format!("  workspace · work{}34%", " ".repeat(8)),
        "a fact with too little room to read is dropped with its dot"
    );
    assert_eq!(
        at(16),
        format!("  workspace{}", " ".repeat(4)),
        "the level stays whole and the readings give way to it, none cut past reading"
    );
    let running = |width| {
        text(&status_line(
            &facts(RunningWork {
                tasks: 2,
                subagents: 1,
            }),
            width,
        ))
    };
    for width in 12..60 {
        let row = running(width);
        assert!(
            !row.trim_end().ends_with('·')
                && !row.contains("·…")
                && !row.contains("· …")
                && display_width(&row) < width.max(12),
            "no dot left behind and no bare ellipsis at {width}: {row:?}"
        );
        assert!(row.starts_with("  workspace"), "{row:?}");
    }
    let gauged = |width| {
        text(&status_line(
            &StatusFacts {
                context: Some("0 / 200.0k (0%)".into()),
                ..facts(RunningWork::default())
            },
            width,
        ))
    };
    for width in 12..40 {
        let row = gauged(width);
        assert!(
            row.contains("0 / 200.0k (0%)") || !row.contains("0 /"),
            "a reading is whole or not there, never cut to another number: {row:?}"
        );
    }
    let placed = |path: &str, width| {
        text(&status_line(
            &StatusFacts {
                shown: &[
                    meka_base::config::StatusFact::Profile,
                    meka_base::config::StatusFact::Path,
                ],
                path: Some(path.into()),
                ..facts(RunningWork::default())
            },
            width,
        ))
    };
    assert_eq!(
        placed("~/projects", 32),
        "  workspace · work · ~/projects",
        "with nothing on the right, the facts take the gap the readings would keep"
    );
    let hearts = "\u{2764}\u{fe0f}".repeat(10);
    for width in 12..60 {
        let row = placed(&format!("~/{hearts}"), width);
        assert!(
            display_width(&row) < width,
            "a fact cut by the width it takes beside what is before it: {width} {row:?}"
        );
        assert!(
            !row.contains('\u{2764}') || row.trim_end().ends_with('\u{fe0f}'),
            "a path cut from its start keeps its end: {width} {row:?}"
        );
        assert!(
            !row.contains("…\u{fe0f}"),
            "a cut never parts an emoji from its selector: {width} {row:?}"
        );
        let row = text(&status_line(
            &StatusFacts {
                profile: Some(hearts.clone()),
                ..facts(RunningWork::default())
            },
            width,
        ));
        assert!(display_width(&row) < width, "{width} {row:?}");
    }
}

/// The gauge shows from the first frame at zero occupancy, and only an unknown window hides it.
#[test]
fn the_context_gauge_shows_from_the_first_frame() {
    assert_eq!(
        context_gauge_text(0, 1_000_000).as_deref(),
        Some("0 / 1.0M (0%)")
    );
    assert_eq!(
        context_gauge_text(128_400, 1_000_000).as_deref(),
        Some("128.4k / 1.0M (13%)")
    );
    assert_eq!(context_gauge_text(0, 0), None);
    assert_eq!(context_gauge_text(5, 0), None);
}

/// The status row shows the facts the config lists, the level always; in the shell mode, what
/// Enter does instead, in red, in place of the level and the place, as the bar down the
/// composer is red.
#[test]
fn the_status_row_follows_the_list_and_says_the_shell_mode() {
    use meka_base::config::StatusFact;
    let text = |line: &Line<'static>| -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect::<String>()
            .trim_end()
            .to_string()
    };
    let facts = |shown: &'static [StatusFact], shell_mode: bool| StatusFacts {
        shown,
        permission: meka_base::permission::Permission::Workspace,
        path: Some("~/x".into()),
        project: None,
        profile: Some("work".into()),
        model: Some("claude-opus-4-8".into()),
        context: None,
        work: RunningWork::default(),
        shell_mode,
    };
    assert_eq!(
        text(&status_line(&facts(&StatusFact::DEFAULT_ROW, false), 60)),
        "  workspace · work · ~/x",
        "the default leaves the model out, and a session on no project shows none"
    );
    assert_eq!(
        text(&status_line(
            &facts(
                &[StatusFact::Path, StatusFact::Model, StatusFact::Profile],
                false
            ),
            60
        )),
        "  workspace · ~/x · claude-opus-4-8 · work",
        "the facts after the level follow the list's order"
    );
    assert_eq!(text(&status_line(&facts(&[], false), 60)), "  workspace");
    let level = color(meka_base::permission::Permission::Workspace.indicator_color());
    assert_eq!(composer_bar_color(&facts(&[], false)), level);
    let shell = facts(&StatusFact::ALL, true);
    let line = status_line(&shell, 60);
    assert_eq!(text(&line), format!("  {SHELL_MODE_LABEL}"));
    assert!(
        line.spans
            .iter()
            .filter(|span| !span.content.trim().is_empty())
            .all(|span| span.style.fg == Some(Color::Red)),
        "{line:?}"
    );
    assert_eq!(composer_bar_color(&shell), Color::Red);
}

/// Items laid out ahead at a width are not laid out again by a frame drawn at it, so a frame
/// after a resize does no more than place the rows its layout already made.
#[test]
fn a_frame_at_the_width_laid_out_ahead_lays_nothing_out() {
    let mut transcript = Transcript::new(settings());
    transcript.push(Item::note("outcome"));
    transcript.push(Item::Text {
        text: "An answer long enough to wrap at the width it is drawn at.".into(),
        streaming: false,
    });
    let mut viewport = Viewport::new();
    let rows_made = |viewport: &Viewport| -> Vec<*const ratatui::text::Line<'static>> {
        let mut made: Vec<_> = viewport
            .cache
            .values()
            .map(|cached| cached.lines.as_ptr())
            .collect();
        made.sort();
        made
    };
    viewport.lay_out_all(&transcript, 30);
    let ahead = rows_made(&viewport);
    let mut terminal =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(30, 8)).expect("terminal");
    terminal
        .draw(|frame| viewport.draw(frame, frame.area(), &transcript))
        .expect("a frame");
    assert_eq!(rows_made(&viewport), ahead);
}

/// A collapsible item lights up under the mouse: its dimmed text turns white while the
/// pointer is on one of its rows, and goes back to gray when the pointer leaves. An item
/// that cannot expand does not answer.
#[test]
fn a_collapsible_item_lights_up_under_the_mouse() {
    let mut transcript = Transcript::new(settings());
    transcript.push(Item::note("outcome"));
    transcript.push(Item::Thinking {
        text: "Hmm.".into(),
        estimate: None,
        ended: true,
    });
    let mut viewport = Viewport::new();
    let backend = ratatui::backend::TestBackend::new(40, 6);
    let mut terminal = ratatui::Terminal::new(backend).expect("a test terminal");
    let glyph_fg = |terminal: &ratatui::Terminal<ratatui::backend::TestBackend>, row: u16| {
        terminal.backend().buffer()[(0, row)].fg
    };
    terminal
        .draw(|frame| viewport.draw(frame, frame.area(), &transcript))
        .expect("a frame");
    assert_eq!(
        glyph_fg(&terminal, 2),
        Color::DarkGray,
        "the thinking row starts dim"
    );
    assert!(
        viewport.set_hover_row(Some(2)),
        "the light moved onto the item"
    );
    terminal
        .draw(|frame| viewport.draw(frame, frame.area(), &transcript))
        .expect("a frame");
    assert_eq!(
        glyph_fg(&terminal, 2),
        draw::WHITE,
        "and lights up under the mouse"
    );
    assert_eq!(
        glyph_fg(&terminal, 0),
        Color::DarkGray,
        "the row above is untouched"
    );
    assert!(viewport.set_hover_row(Some(0)), "the light moved off it");
    terminal
        .draw(|frame| viewport.draw(frame, frame.area(), &transcript))
        .expect("a frame");
    assert_eq!(
        glyph_fg(&terminal, 2),
        Color::DarkGray,
        "it goes back to gray"
    );
    assert_eq!(
        glyph_fg(&terminal, 0),
        Color::DarkGray,
        "an outcome row cannot expand, so it does not answer"
    );
}

/// A page loaded above the view leaves what is on screen where it is: the view is anchored
/// to the item at its top, not to a line number.
#[test]
fn a_page_loaded_above_leaves_the_view_where_it_was() {
    use meka_base::conversation::{ContentBlock, Message, Role};
    let page = |first: i64, words: &[&str], more: bool| meka_runtime::history::HistoryPage {
        entries: words
            .iter()
            .enumerate()
            .map(|(offset, text)| Recorded {
                position: RowPosition(first + offset as i64),
                turn_id: None,
                written_in: None,
                at: "2030-01-01T00:00:00Z".parse().expect("a time"),
                row: Row::Message {
                    body: std::sync::Arc::new(Message {
                        role: Role::Assistant,
                        content: vec![ContentBlock::Text {
                            text: (*text).to_string(),
                            provider_fields: None,
                        }],
                        provider_fields: None,
                    }),
                    reply: None,
                },
                preview: None,
            })
            .collect(),
        more,
        position: RowPosition(20),
    };
    let mut transcript = Transcript::new(settings());
    transcript.set_log_end(Some(20));
    transcript.load_history_above(page(
        11,
        &[
            "r11", "r12", "r13", "r14", "r15", "r16", "r17", "r18", "r19", "r20",
        ],
        true,
    ));
    let mut viewport = Viewport::new();
    let backend = ratatui::backend::TestBackend::new(20, 6);
    let mut terminal = ratatui::Terminal::new(backend).expect("a test terminal");
    let top_row = |terminal: &ratatui::Terminal<ratatui::backend::TestBackend>| {
        let buffer = terminal.backend().buffer();
        (0..buffer.area.width)
            .map(|x| buffer[(x, 0)].symbol().to_string())
            .collect::<String>()
            .trim_end()
            .to_string()
    };
    terminal
        .draw(|frame| viewport.draw(frame, frame.area(), &transcript))
        .expect("a frame");
    viewport.scroll_by(-7);
    terminal
        .draw(|frame| viewport.draw(frame, frame.area(), &transcript))
        .expect("a frame");
    let held = top_row(&terminal);
    assert!(
        held.starts_with("  r1"),
        "scrolled up into the page: {held:?}"
    );
    transcript.load_history_above(page(1, &["r1", "r2", "r3", "r4", "r5"], false));
    terminal
        .draw(|frame| viewport.draw(frame, frame.area(), &transcript))
        .expect("a frame");
    assert_eq!(
        top_row(&terminal),
        held,
        "the rows loaded above did not move what was on screen"
    );
}

/// The viewport maps a row of the last frame back to the item drawn there, gaps excluded.
#[test]
fn a_row_maps_back_to_the_item_drawn_on_it() {
    let mut transcript = Transcript::new(settings());
    transcript.push(Item::note("one"));
    transcript.push(Item::note("two"));
    let mut viewport = Viewport::new();
    let backend = ratatui::backend::TestBackend::new(40, 10);
    let mut terminal = ratatui::Terminal::new(backend).expect("a test terminal");
    terminal
        .draw(|frame| viewport.draw(frame, frame.area(), &transcript))
        .expect("a frame");
    assert_eq!(viewport.item_at_row(0), Some(0));
    assert_eq!(viewport.item_at_row(1), None, "the gap belongs to nobody");
    assert_eq!(viewport.item_at_row(2), Some(1));
    assert_eq!(viewport.item_at_row(3), None);
}

/// Following the bottom holds as items arrive; scrolling up releases it and reaching the
/// bottom again takes it back.
#[test]
fn following_releases_on_scroll_up_and_resumes_at_the_bottom() {
    let mut transcript = Transcript::new(settings());
    for index in 0..20 {
        transcript.push(Item::note(format!("row {index}")));
    }
    let mut viewport = Viewport::new();
    let backend = ratatui::backend::TestBackend::new(40, 6);
    let mut terminal = ratatui::Terminal::new(backend).expect("a test terminal");
    let mut frame = |viewport: &mut Viewport| {
        terminal
            .draw(|frame| viewport.draw(frame, frame.area(), &transcript))
            .expect("a frame");
    };
    frame(&mut viewport);
    assert!(viewport.is_following());
    viewport.scroll_by(-3);
    assert!(!viewport.is_following());
    frame(&mut viewport);
    viewport.scroll_by(3);
    assert!(viewport.is_following(), "the bottom resumes following");
}

/// The prompt nearest above the top row sticks as a bar; a jump puts it just under the bar,
/// which then holds the prompt before it, and the first prompt at the very top sticks nothing.
#[test]
fn the_last_prompt_above_the_view_sticks_and_a_jump_walks_back() {
    let mut transcript = Transcript::new(settings());
    let prompt = |text: &str| Item::Prompt {
        text: text.into(),
        class: None,
        inbox_id: None,
        delivered: true,
        ran_under: RanUnder::Level(meka_base::permission::Permission::Read),
    };
    transcript.push(prompt("first"));
    transcript.push(Item::Text {
        text: (1..=8).map(|n| format!("a{n}\n\n")).collect(),
        streaming: false,
    });
    transcript.push(prompt("second"));
    transcript.push(Item::Text {
        text: (1..=8).map(|n| format!("b{n}\n\n")).collect(),
        streaming: false,
    });
    let mut viewport = Viewport::new();
    let backend = ratatui::backend::TestBackend::new(40, 6);
    let mut terminal = ratatui::Terminal::new(backend).expect("a test terminal");
    let mut draw = |viewport: &mut Viewport| {
        terminal
            .draw(|frame| viewport.draw(frame, frame.area(), &transcript))
            .expect("a frame");
    };
    draw(&mut viewport);
    let (line, start) = viewport
        .sticky_prompt()
        .expect("the second prompt is above");
    assert_eq!(plain(&[line])[0], "▎ second");
    viewport.scroll_to(start.saturating_sub(1));
    draw(&mut viewport);
    let (line, start) = viewport
        .sticky_prompt()
        .expect("with the second at the top, the first sticks");
    assert_eq!(plain(&[line])[0], "▎ first");
    assert!(!viewport.is_following());
    viewport.scroll_to(start.saturating_sub(1));
    draw(&mut viewport);
    assert!(
        viewport.sticky_prompt().is_none(),
        "the first prompt is on screen, nothing is above it"
    );
}
