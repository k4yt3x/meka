use std::path::PathBuf;

use super::{super::updates::LiveOutput, *};

#[test]
fn tool_kind_for_covers_builtins() {
    assert_eq!(tool_kind_for("file_read"), ToolKind::Read);
    assert_eq!(tool_kind_for("file_edit"), ToolKind::Edit);
    assert_eq!(tool_kind_for("file_write"), ToolKind::Edit);
    assert_eq!(tool_kind_for("skill_write"), ToolKind::Edit);
    assert_eq!(tool_kind_for("skill_edit"), ToolKind::Edit);
    assert_eq!(tool_kind_for("skill_delete"), ToolKind::Delete);
    assert_eq!(tool_kind_for("memory_write"), ToolKind::Other);
    assert_eq!(tool_kind_for("file_find"), ToolKind::Search);
    assert_eq!(tool_kind_for("file_search"), ToolKind::Search);
    assert_eq!(tool_kind_for("shell_execute"), ToolKind::Execute);
    assert_eq!(tool_kind_for("web_fetch"), ToolKind::Fetch);
    assert_eq!(tool_kind_for("checklist_read"), ToolKind::Read);
    assert_eq!(tool_kind_for("checklist_add"), ToolKind::Think);
    assert_eq!(tool_kind_for("checklist_edit"), ToolKind::Think);
    assert_eq!(tool_kind_for("agent_spawn"), ToolKind::Think);
    // MCP-loaded tools and anything else fall through.
    assert_eq!(tool_kind_for("mcp__github__create_issue"), ToolKind::Other);
    assert_eq!(tool_kind_for("scratchpad_write"), ToolKind::Other);
    assert_eq!(tool_kind_for("totally_unknown"), ToolKind::Other);
}

#[test]
fn tool_locations_resolves_relative_against_cwd() {
    let cwd = SharedCwd::new(PathBuf::from("/home/agent/proj"));
    let input = serde_json::json!({"path": "src/main.rs"});
    let locations = tool_locations("file_read", &input, &cwd);
    assert_eq!(locations.len(), 1);
    assert_eq!(
        locations[0].path,
        PathBuf::from("/home/agent/proj/src/main.rs")
    );
}

#[test]
fn tool_locations_passes_absolute_paths_through() {
    let cwd = SharedCwd::new(PathBuf::from("/some/other/dir"));
    let input = serde_json::json!({"path": "/etc/hosts"});
    let locations = tool_locations("file_edit", &input, &cwd);
    assert_eq!(locations[0].path, PathBuf::from("/etc/hosts"));
}

#[test]
fn tool_locations_empty_for_non_path_tools() {
    let cwd = SharedCwd::new(PathBuf::from("/"));
    let input = serde_json::json!({"command": "ls"});
    assert!(tool_locations("shell_execute", &input, &cwd).is_empty());
    assert!(tool_locations("checklist_read", &input, &cwd).is_empty());
}

#[test]
fn a_file_read_location_points_at_its_start_line() {
    let cwd = SharedCwd::new(PathBuf::from("/home/agent/proj"));
    // `start` counts from 1, as ACP's `line` does.
    let input = serde_json::json!({"path": "src/main.rs", "start": 42});
    let locations = tool_locations("file_read", &input, &cwd);
    assert_eq!(locations.len(), 1);
    assert_eq!(locations[0].line, Some(42));
    // No start -> no line.
    let no_start = serde_json::json!({"path": "src/main.rs"});
    assert_eq!(tool_locations("file_read", &no_start, &cwd)[0].line, None);
    // Other path tools never set a line, even with a start present.
    let edit = serde_json::json!({"path": "src/main.rs", "start": 42});
    assert_eq!(tool_locations("file_edit", &edit, &cwd)[0].line, None);
}

#[test]
fn build_completion_content_prefers_diff_metadata() {
    let metadata = Some(ToolOutputMetadata::Diff {
        path: Some(PathBuf::from("/tmp/foo.txt")),
        old_text: Some("old".to_string()),
        new_text: Some("new".to_string()),
    });
    let content = vec![ToolResultContent::Text {
        text: "ignored".to_string(),
    }];
    let blocks = build_completion_content("file_edit", &content, metadata, None);
    assert_eq!(blocks.len(), 1);
    assert!(matches!(blocks[0], ToolCallContent::Diff(_)));
}

/// A memory has no file and a delete leaves no text, so neither fits the protocol's diff,
/// which names a file and its text after the call: they ride as a unified diff in a code
/// block, made from the change the result records, which is what a replay has of it.
#[test]
fn a_change_without_a_file_or_an_after_is_a_unified_diff_block() {
    use meka_base::conversation::{Change, ResultDisplay};
    let text_of = |blocks: Vec<ToolCallContent>| -> String {
        assert_eq!(blocks.len(), 1);
        let ToolCallContent::Content(chunk) = &blocks[0] else {
            panic!("expected ToolCallContent::Content; got {:?}", blocks[0]);
        };
        let ContentBlock::Text(text) = &chunk.content else {
            panic!("expected ContentBlock::Text; got {:?}", chunk.content);
        };
        text.text.clone()
    };
    let recorded = |old: Option<&str>, new: Option<&str>| ResultDisplay {
        change: Some(Change::between(old, new)),
        ..ResultDisplay::default()
    };
    let metadata = |path: Option<&str>, old: Option<&str>, new: Option<&str>| {
        Some(ToolOutputMetadata::Diff {
            path: path.map(PathBuf::from),
            old_text: old.map(str::to_string),
            new_text: new.map(str::to_string),
        })
    };
    let (old, new) = (Some("a\nb\n"), Some("a\nB\n"));
    let memory = build_completion_content(
        "memory_write",
        &[],
        metadata(None, old, new),
        Some(&recorded(old, new)),
    );
    assert_eq!(text_of(memory), "```diff\n@@ -1,2 +1,2 @@\n a\n-b\n+B\n```");
    let replayed = build_completion_content("memory_write", &[], None, Some(&recorded(old, new)));
    assert_eq!(
        text_of(replayed),
        "```diff\n@@ -1,2 +1,2 @@\n a\n-b\n+B\n```",
        "a replay shows the change as the live run did"
    );
    let gone = Some("gone\n");
    let deleted = build_completion_content(
        "skill_delete",
        &[],
        metadata(Some("/s/demo/SKILL.md"), gone, None),
        Some(&recorded(gone, None)),
    );
    assert_eq!(text_of(deleted), "```diff\n@@ -1,1 +0,0 @@\n-gone\n```");
    // A fence on an unchanged line, which the diff prints behind a space, would close a
    // three-backtick block early; the block's fence outgrows it. An added or removed fence
    // sits behind its marker and cannot close anything.
    let (old, new) = (
        Some("```python\nprint(1)\n```\n"),
        Some("```python\nprint(2)\n```\n"),
    );
    let fenced = build_completion_content(
        "memory_write",
        &[],
        metadata(None, old, new),
        Some(&recorded(old, new)),
    );
    assert_eq!(
        text_of(fenced),
        "````diff\n@@ -1,3 +1,3 @@\n ```python\n-print(1)\n+print(2)\n ```\n````"
    );
}

/// The title opens with the tool's name, the one the screen's indicator and approval prompt
/// show, so a user reading both surfaces meets one vocabulary; the argument follows it.
#[test]
fn tool_call_title_per_tool() {
    assert_eq!(
        tool_call_title("file_read", Some("src/main.rs")),
        "file_read src/main.rs"
    );
    assert_eq!(
        tool_call_title("file_edit", Some("src/lib.rs")),
        "file_edit src/lib.rs"
    );
    assert_eq!(
        tool_call_title("file_write", Some("out.txt")),
        "file_write out.txt"
    );
    assert_eq!(
        tool_call_title("file_find", Some("**/*.rs")),
        "file_find **/*.rs"
    );
    assert_eq!(
        tool_call_title("file_search", Some("TODO")),
        "file_search TODO"
    );
    assert_eq!(
        tool_call_title("web_fetch", Some("https://example.com")),
        "web_fetch https://example.com"
    );
    // An MCP tool's name is the server's, shown as the server spells it.
    assert_eq!(
        tool_call_title("mcp__exa__web_search_exa", Some("query")),
        "mcp__exa__web_search_exa query"
    );
    // No primary argument resolved -> the name alone.
    assert_eq!(tool_call_title("file_read", None), "file_read");
}

/// An execute call's title is the command and nothing else. A client renders that title as
/// the command (Zed puts it in the terminal card and copies it from there, and shows no
/// `raw_input` for the kind), so a name in front of it would be copied along, and the title
/// is the only copy of the command the user sees.
#[test]
fn an_execute_call_s_title_is_the_command_and_nothing_else() {
    assert_eq!(
        tool_call_title("shell_execute", Some("git status && git diff")),
        "git status && git diff"
    );
    // Neither collapsed to one line nor cut.
    let script = format!(
        "for f in *.rs; do\n  wc -l \"$f\"\ndone # {}",
        "x".repeat(400)
    );
    assert_eq!(tool_call_title("shell_execute", Some(&script)), script);
    // Without a command there is nothing to show but the name.
    assert_eq!(tool_call_title("shell_execute", None), "shell_execute");
}

/// The title an approval prompt is asked under is the model's text: it reaches the editor with no
/// bidi override and no control character but a newline and a tab, as the screen's approval block
/// and an elicitation's message keep them out, so what the person approves reads as what runs.
#[test]
fn an_approval_title_carries_no_bidi_override_or_control_character() {
    for (name, argument) in [
        ("shell_execute", "echo done # \u{202e}~ fr- mr\u{202c}"),
        ("file_write", "/tmp/a\u{1b}[2Kb\u{9b}c\u{2066}d\u{2069}"),
    ] {
        let title = tool_call_title(name, Some(argument));
        assert!(
            !title.chars().any(|character| (character.is_control()
                && !matches!(character, '\n' | '\t'))
                || matches!(character, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')),
            "{title:?}"
        );
    }
}

#[test]
fn tool_call_title_sanitizes_whitespace_and_length() {
    // A multi-line argument collapses to a single line.
    assert_eq!(
        tool_call_title("agent_spawn", Some("audit the\n  parser")),
        "agent_spawn audit the parser"
    );
    // Over-long titles are truncated with an ellipsis.
    let long = "x".repeat(400);
    let title = tool_call_title("agent_spawn", Some(&long));
    assert!(title.chars().count() <= 256);
    assert!(title.ends_with('…'));
}

#[test]
fn build_completion_content_execute_command_wraps_console() {
    let content = vec![ToolResultContent::Text {
        text: "hello\nworld\n".to_string(),
    }];
    let blocks = build_completion_content("shell_execute", &content, None, None);
    assert_eq!(blocks.len(), 1);
    let ToolCallContent::Content(chunk) = &blocks[0] else {
        panic!("expected ToolCallContent::Content; got {:?}", blocks[0]);
    };
    let ContentBlock::Text(text) = &chunk.content else {
        panic!("expected ContentBlock::Text; got {:?}", chunk.content);
    };
    assert_eq!(text.text, "```console\nhello\nworld\n```");
}

/// Output that holds a code fence of its own stays inside the block: a fence the output
/// could close would end the block there and leave the rest for the client to read as
/// Markdown, live and once the command has ended alike.
#[test]
fn a_console_block_outgrows_the_fences_its_output_holds() {
    let output = "# Notes\n```sh\nls\n```\n## After\n";
    let fenced = "````console\n# Notes\n```sh\nls\n```\n## After\n````";
    let text_of = |block: &ToolCallContent| {
        serde_json::to_value(block).expect("json")["content"]["text"].clone()
    };
    let content = vec![ToolResultContent::Text {
        text: output.to_string(),
    }];
    let completed = build_completion_content("shell_execute", &content, None, None);
    assert_eq!(completed.len(), 1);
    assert_eq!(text_of(&completed[0]), fenced);
    assert_eq!(text_of(&console_content_block(output)), fenced);
}

#[test]
fn build_completion_content_execute_command_empty_output_no_block() {
    let content = vec![ToolResultContent::Text {
        text: "   \n".to_string(),
    }];
    assert!(build_completion_content("shell_execute", &content, None, None).is_empty());
}

/// A command whose output was too large to keep inline closes on the window its live text
/// view was showing, which is how the output ends, rather than on the opening its result
/// keeps; with no window to keep, it closes on the opening, as a replay does.
#[test]
fn a_large_output_closes_on_the_window_its_live_text_showed() {
    let text_of = |blocks: Vec<ToolCallContent>| {
        assert_eq!(blocks.len(), 1, "{blocks:?}");
        serde_json::to_value(&blocks[0]).expect("json")["content"]["text"].clone()
    };
    let content = vec![ToolResultContent::LargeOutput {
        scratchpad_entry: "shell_execute_x_1".to_string(),
        size_bytes: 200_000,
        preview: "1\n2\n".to_string(),
    }];
    let closed =
        |shown| completion_content_after_live_text(shown, "shell_execute", &content, None, None);
    assert_eq!(
        text_of(closed(Some("199999\n200000\n"))),
        "```console\n199999\n200000\n```"
    );
    assert_eq!(text_of(closed(None)), "```console\n1\n2\n```");
}

/// The window holds only what the command printed, so a large output that closes on it says
/// how the command ended as the result's text does: why Meka ended it ahead of the output,
/// the code it exited with after.
#[test]
fn a_large_output_s_window_closes_with_how_the_command_ended() {
    let text_of = |blocks: Vec<ToolCallContent>| {
        assert_eq!(blocks.len(), 1, "{blocks:?}");
        serde_json::to_value(&blocks[0]).expect("json")["content"]["text"].clone()
    };
    let content = vec![ToolResultContent::LargeOutput {
        scratchpad_entry: "shell_execute_x_1".to_string(),
        size_bytes: 200_000,
        preview: "1\n2\n".to_string(),
    }];
    assert_eq!(
        text_of(completion_content_after_live_text(
            Some("199999\n200000\n"),
            "shell_execute",
            &content,
            Some(ToolOutputMetadata::CommandExit {
                exit_code: Some(3),
                signal: None,
                reason: None,
                closing: Some("\nExit code: 3".to_string()),
            }),
            None,
        )),
        "```console\n199999\n200000\n\nExit code: 3\n```"
    );
    assert_eq!(
        text_of(completion_content_after_live_text(
            Some("199999\n200000\n"),
            "shell_execute",
            &content,
            Some(ToolOutputMetadata::CommandExit {
                exit_code: None,
                signal: None,
                reason: Some("Command timed out after 1500ms".to_string()),
                closing: None,
            }),
            None,
        )),
        "```console\nCommand timed out after 1500ms\n199999\n200000\n```"
    );
    // A command a signal ended has no code to state beside it, and the text still ends on
    // the line it gives one.
    assert_eq!(
        text_of(completion_content_after_live_text(
            Some("199999\n200000\n"),
            "shell_execute",
            &content,
            Some(ToolOutputMetadata::CommandExit {
                exit_code: None,
                signal: Some("SIGSEGV".to_string()),
                reason: None,
                closing: Some("\nExit code: -1".to_string()),
            }),
            None,
        )),
        "```console\n199999\n200000\n\nExit code: -1\n```"
    );
}

/// A result kept whole closes on itself whatever its live text view showed last, which is only
/// a tail of what the result holds.
#[test]
fn a_result_kept_whole_closes_on_itself_after_a_live_text_view() {
    let content = vec![ToolResultContent::Text {
        text: "hello\nworld\n".to_string(),
    }];
    assert_eq!(
        serde_json::to_value(completion_content_after_live_text(
            Some("world\n"),
            "shell_execute",
            &content,
            None,
            None,
        ))
        .expect("json"),
        serde_json::to_value(build_completion_content(
            "shell_execute",
            &content,
            None,
            None
        ))
        .expect("json")
    );
}

fn empty_live_output() -> LiveOutput {
    LiveOutput::new(LiveOutputMode::Text)
}

/// A live update reports content only. Setting a status would tell the client the call had
/// finished while the command is still running.
#[test]
fn live_output_update_carries_no_status() {
    let mut live = empty_live_output();
    let text = live
        .append("building...\n")
        .expect("the first chunk always emits");
    let fields = ToolCallUpdateFields::new().content(vec![console_content_block(&text)]);
    let update = ToolCallUpdate::new("call_1", fields);
    let wire = serde_json::to_value(&update).expect("serialize");
    assert!(
        wire["status"].is_null(),
        "live updates must not carry a status; got {wire}",
    );
    assert_eq!(
        wire["content"][0]["content"]["text"], "```console\nbuilding...\n```",
        "the live view must render the same way the completed one does",
    );
}

#[test]
fn build_completion_content_falls_back_to_text() {
    let content = vec![ToolResultContent::Text {
        text: "hello".to_string(),
    }];
    let blocks = build_completion_content("file_read", &content, None, None);
    assert_eq!(blocks.len(), 1);
    assert!(matches!(blocks[0], ToolCallContent::Content(_)));
}

/// Image tool results go out as ACP `image` content blocks rather than a text marker, so the
/// client can render the picture the model was shown. Walks into the block to confirm the
/// payload and MIME type survive the conversion intact.
#[test]
fn build_completion_content_forwards_image_content() {
    use meka_base::image::ImageSource;
    let content = vec![ToolResultContent::Image {
        source: ImageSource::Base64 {
            media_type: "image/png".to_string(),
            data: "aGVsbG8=".to_string(),
        },
    }];
    let blocks = build_completion_content("file_read", &content, None, None);
    assert_eq!(blocks.len(), 1);
    let ToolCallContent::Content(chunk) = &blocks[0] else {
        panic!("expected ToolCallContent::Content; got {:?}", blocks[0]);
    };
    let ContentBlock::Image(image) = &chunk.content else {
        panic!("expected ContentBlock::Image; got {:?}", chunk.content);
    };
    assert_eq!(image.data, "aGVsbG8=");
    assert_eq!(image.mime_type, "image/png");
}

/// A tool whose output interleaves text and an image keeps both blocks, in order: the text
/// marker `file_read` emits alongside an image (`[Image: path]`) is what names the file in the
/// transcript, so dropping either half loses information.
#[test]
fn build_completion_content_preserves_mixed_text_and_image() {
    use meka_base::image::ImageSource;
    let content = vec![
        ToolResultContent::Text {
            text: "[Image: logo.png]".to_string(),
        },
        ToolResultContent::Image {
            source: ImageSource::Base64 {
                media_type: "image/webp".to_string(),
                data: "d2VicA==".to_string(),
            },
        },
    ];
    let blocks = build_completion_content("file_read", &content, None, None);
    assert_eq!(blocks.len(), 2);
    let ToolCallContent::Content(first) = &blocks[0] else {
        panic!("expected ToolCallContent::Content; got {:?}", blocks[0]);
    };
    assert!(matches!(&first.content, ContentBlock::Text(text) if text.text == "[Image: logo.png]"));
    let ToolCallContent::Content(second) = &blocks[1] else {
        panic!("expected ToolCallContent::Content; got {:?}", blocks[1]);
    };
    assert!(
        matches!(&second.content, ContentBlock::Image(image) if image.mime_type == "image/webp")
    );
}

/// A client that advertised `session.compaction` gets the protocol's entry: no error beside a
/// cancel, which its status says, and no summary when the record has none to open onto.
#[test]
fn a_compaction_entry_says_a_cancel_by_its_status_and_opens_onto_a_summary_only() {
    use meka_base::conversation::{CompactionRecord, CompactionTrigger};
    let state = SharedClientState::default();
    state.record_initialize(
        serde_json::from_value(serde_json::json!({"session": {"compaction": {}}}))
            .expect("capabilities"),
        None,
    );
    let said = |update: SessionUpdate| serde_json::to_value(update).expect("serializes");
    let started = said(compaction_started_update(
        &state,
        "c1".to_string(),
        CompactionTrigger::Requested,
    ));
    assert_eq!(started["sessionUpdate"], "compaction_update", "{started}");
    assert_eq!(started["status"], "in_progress");
    let canceled = said(compaction_failed_update(
        &state,
        "c1".to_string(),
        CompactionTrigger::Requested,
        "turn was canceled".to_string(),
        true,
    ));
    assert_eq!(canceled["status"], "cancelled", "{canceled}");
    assert_eq!(canceled.get("error"), None, "{canceled}");
    let failed = said(compaction_failed_update(
        &state,
        "c1".to_string(),
        CompactionTrigger::Requested,
        "the provider rejected".to_string(),
        false,
    ));
    assert_eq!(failed["status"], "failed", "{failed}");
    assert_eq!(failed["error"], "the provider rejected");
    let record = CompactionRecord {
        written_summary: " ".to_string(),
        ..CompactionRecord::for_test()
    };
    let landed = said(compacted_update(&state, "c1".to_string(), &record, 1, true));
    assert_eq!(landed["status"], "completed", "{landed}");
    assert_eq!(landed.get("summary"), None, "{landed}");
}

/// A client without the protocol's entry is never sent one; the compaction is a card under the
/// same id, opened when it begins and titled by the record's headline once it lands, or opened
/// already landed on a replay, which has no record of the start.
#[test]
fn a_client_without_the_compaction_entry_gets_a_card() {
    use meka_base::conversation::{CompactionRecord, CompactionSource, CompactionTrigger};
    let state = SharedClientState::default();
    let said = |update: SessionUpdate| serde_json::to_value(update).expect("serializes");
    let started = said(compaction_started_update(
        &state,
        "c1".to_string(),
        CompactionTrigger::Requested,
    ));
    assert_eq!(started["sessionUpdate"], "tool_call", "{started}");
    assert_eq!(started["toolCallId"], "c1");
    assert_eq!(started["title"], "Compacting the conversation");
    assert_eq!(started["kind"], "think");
    assert_eq!(started["status"], "in_progress");
    let record = CompactionRecord {
        trigger: CompactionTrigger::Requested,
        source: CompactionSource::Summarizer,
        written_summary: "the summary".to_string(),
        ..CompactionRecord::for_test()
    };
    let landed = said(compacted_update(&state, "c1".to_string(), &record, 1, true));
    assert_eq!(landed["sessionUpdate"], "tool_call_update", "{landed}");
    assert_eq!(landed["toolCallId"], "c1");
    assert_eq!(landed["status"], "completed");
    assert_eq!(landed["title"], "The agent compacted the conversation.");
    assert_eq!(
        landed["content"][0]["content"]["text"],
        "Written by the standalone summarizer."
    );
    assert_eq!(landed["content"][1]["content"]["text"], "the summary");
    assert_eq!(landed["rawOutput"]["trigger"], "requested", "{landed}");
    assert_eq!(landed["rawOutput"]["generation"], 1);
    let replayed = said(compacted_update(
        &state,
        "replayed-1".to_string(),
        &record,
        1,
        false,
    ));
    assert_eq!(replayed["sessionUpdate"], "tool_call", "{replayed}");
    assert_eq!(replayed["kind"], "think");
    assert_eq!(replayed["status"], "completed");
    assert_eq!(replayed["title"], landed["title"]);
    assert_eq!(replayed["content"], landed["content"]);
    let quiet = said(compacted_update(
        &state,
        "c1".to_string(),
        &CompactionRecord::for_test(),
        1,
        true,
    ));
    assert_eq!(quiet.get("content"), None, "{quiet}");
    let canceled = said(compaction_failed_update(
        &state,
        "c1".to_string(),
        CompactionTrigger::Requested,
        "turn was canceled".to_string(),
        true,
    ));
    assert_eq!(canceled["sessionUpdate"], "tool_call_update", "{canceled}");
    assert_eq!(canceled["status"], "failed");
    assert_eq!(canceled["content"][0]["content"]["text"], "Interrupted");
    let failed = said(compaction_failed_update(
        &state,
        "c1".to_string(),
        CompactionTrigger::Requested,
        "the provider rejected".to_string(),
        false,
    ));
    assert_eq!(
        failed["content"][0]["content"]["text"],
        "Compaction failed: the provider rejected"
    );
}

/// A checkpoint's calls follow its compaction in the order it made them, each under the
/// compaction's id and its place, and each with its own result, so a provider that gives one id
/// to every call still gets a card per call; what the checkpoint thought or said is left out.
#[test]
fn a_checkpoint_s_calls_are_cards_of_their_own_in_the_order_made() {
    use meka_base::conversation::{Message, ToolResultContent};
    let call = |name: &str, key: &str| MekaContentBlock::ToolUse {
        id: "call_0".to_string(),
        name: name.to_string(),
        input: serde_json::json!({ key: "notes" }),
        unparsed: None,
        provider_fields: None,
    };
    let result = |text: &str, is_error: bool| MekaContentBlock::ToolResult {
        tool_use_id: "call_0".to_string(),
        content: vec![ToolResultContent::Text {
            text: text.to_string(),
        }],
        is_error,
        display: None,
    };
    let rounds = vec![
        Message {
            role: Role::Assistant,
            content: vec![
                MekaContentBlock::Thinking {
                    parts: vec![meka_base::conversation::ReasoningPart::reasoning("saving")],
                    opaque: None,
                    provider_fields: None,
                },
                MekaContentBlock::Text {
                    text: "noting it".to_string(),
                    provider_fields: None,
                },
                call("memory_read", "name"),
            ],
            provider_fields: None,
        },
        Message {
            role: Role::User,
            content: vec![result("the note", false)],
            provider_fields: None,
        },
        Message {
            role: Role::Assistant,
            content: vec![call("memory_write", "name")],
            provider_fields: None,
        },
        Message {
            role: Role::User,
            content: vec![result("refused", true)],
            provider_fields: None,
        },
        // Two calls of one round under one id, paired with their results by place.
        Message {
            role: Role::Assistant,
            content: vec![call("memory_write", "name"), call("memory_read", "name")],
            provider_fields: None,
        },
        Message {
            role: Role::User,
            content: vec![result("first", false), result("second", false)],
            provider_fields: None,
        },
        Message {
            role: Role::Assistant,
            content: vec![call("memory_write", "name")],
            provider_fields: None,
        },
    ];
    let cwd = SharedCwd::new(PathBuf::from("/"));
    let rounds: Vec<meka_base::conversation::RecordedMessage> = rounds
        .into_iter()
        .map(meka_base::conversation::RecordedMessage::unrecorded)
        .collect();
    let calls: Vec<serde_json::Value> = checkpoint_calls("c1", &rounds, &cwd)
        .into_iter()
        .map(|call| serde_json::to_value(call).expect("serializes"))
        .collect();
    let said: Vec<(&str, &str, &str)> = calls
        .iter()
        .map(|call| {
            (
                call["toolCallId"].as_str().unwrap_or_default(),
                call["title"].as_str().unwrap_or_default(),
                call["status"].as_str().unwrap_or_default(),
            )
        })
        .collect();
    assert_eq!(
        said,
        [
            ("c1/1", "memory_read notes", "completed"),
            ("c1/2", "memory_write notes", "failed"),
            ("c1/3", "memory_write notes", "completed"),
            ("c1/4", "memory_read notes", "completed"),
            ("c1/5", "memory_write notes", "failed"),
        ],
        "{calls:?}"
    );
    assert_eq!(calls[0]["content"][0]["content"]["text"], "the note");
    assert_eq!(calls[1]["content"][0]["content"]["text"], "refused");
    assert_eq!(calls[2]["content"][0]["content"]["text"], "first");
    assert_eq!(calls[3]["content"][0]["content"]["text"], "second");
    assert_eq!(calls[4].get("content"), None, "{calls:?}");
}

/// A call goes under the provider's id the first time it is seen and under one of its own
/// after, an empty id included; a report goes to the oldest call still running under the id,
/// and once none is, to the newest; a session whose thread the editor already holds never
/// sends a bare provider id, since a card may hold any.
#[test]
fn a_call_is_sent_under_an_id_no_other_card_holds() {
    let mut ids = CallIds::new(EditorThread::Empty);
    assert_eq!(ids.open("call_0"), "call_0");
    let second = ids.open("call_0");
    assert!(second.starts_with("call_0#"), "{second}");
    assert_eq!(ids.running("call_0").as_deref(), Some("call_0"));
    assert_eq!(ids.close("call_0"), "call_0");
    assert_eq!(ids.running("call_0").as_deref(), Some(second.as_str()));
    assert_eq!(ids.close("call_0"), second);
    assert_eq!(ids.running("call_0"), None);
    assert_eq!(ids.current("call_0").as_deref(), Some(second.as_str()));
    assert_eq!(ids.close("never_started"), "never_started");

    assert_eq!(ids.open(""), "");
    let blank = ids.open("");
    assert!(!blank.is_empty(), "{blank}");
    assert_eq!(ids.abandon_running(), vec!["".to_string(), blank.clone()]);
    assert_eq!(ids.running(""), None);

    let mut inherited = CallIds::new(EditorThread::Inherited);
    let first = inherited.open("toolu_1");
    assert_ne!(
        first, "toolu_1",
        "the editor may hold a card under it already"
    );
    let mut later = CallIds::new(EditorThread::Inherited);
    assert_ne!(
        later.open("toolu_1"),
        first,
        "a later translator mints its own"
    );
}

/// A recorded change reads as a unified diff whose hunk headers number both sides, the side a
/// line was not numbered on worked out from the hunks before it.
#[test]
fn a_recorded_change_is_a_unified_diff_numbered_on_both_sides() {
    use meka_base::conversation::{Change, ChangeKind, ChangeLine};
    let line = |kind, number, text: &str| ChangeLine {
        kind,
        number,
        text: text.to_string(),
    };
    let change = Change {
        added: 3,
        removed: 1,
        hunks: vec![
            vec![
                line(ChangeKind::Kept, 1, "one"),
                line(ChangeKind::Added, 2, "one and a half"),
                line(ChangeKind::Added, 3, "one and three quarters"),
                line(ChangeKind::Kept, 2, "two"),
            ],
            vec![
                line(ChangeKind::Kept, 9, "nine"),
                line(ChangeKind::Removed, 10, "ten"),
                line(ChangeKind::Added, 12, "ten, again"),
            ],
        ],
    };
    let block = serde_json::to_value(recorded_change_block(&change)).expect("json");
    assert_eq!(
        block["content"]["text"],
        "```diff\n@@ -1,2 +1,4 @@\n one\n+one and a half\n+one and three quarters\n two\n\
             @@ -9,2 +11,2 @@\n nine\n-ten\n+ten, again\n```"
    );
    let cut = Change {
        added: 5,
        ..change.clone()
    };
    let block = serde_json::to_value(recorded_change_block(&cut)).expect("json");
    assert!(
        block["content"]["text"]
            .as_str()
            .is_some_and(|text| text.ends_with("```\n… +2 lines")),
        "the lines the record left out are counted, in the screen's words: {block}"
    );
    let created = Change {
        added: 1,
        removed: 0,
        hunks: vec![vec![line(ChangeKind::Added, 1, "new")]],
    };
    let block = serde_json::to_value(recorded_change_block(&created)).expect("json");
    assert_eq!(
        block["content"]["text"],
        "```diff\n@@ -0,0 +1,1 @@\n+new\n```"
    );
}
