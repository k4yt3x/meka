use super::*;

/// A result records what a screen draws of it only when there is something to record, so a
/// result with nothing more to show is stored with no record at all, and one with a record
/// reads back whole.
#[test]
fn a_tool_result_records_what_it_shows_only_when_it_has_something() {
    let result = |display: Option<ResultDisplay>| ContentBlock::ToolResult {
        tool_use_id: "call-1".into(),
        content: vec![ToolResultContent::Text { text: "ok".into() }],
        is_error: false,
        display,
    };
    let bare = serde_json::to_value(result(None)).expect("json");
    assert_eq!(
        bare,
        serde_json::json!({
            "type": "tool_result",
            "tool_use_id": "call-1",
            "content": [{"type": "text", "text": "ok"}],
            "is_error": false
        })
    );
    assert_eq!(
        serde_json::from_value::<ContentBlock>(bare).expect("a result"),
        result(None)
    );
    assert_eq!(ResultDisplay::default().recorded(), None);
    let recorded = result(
        ResultDisplay {
            exit_code: Some(2),
            change: Some(Change::between(Some("a\nb\n"), Some("a\nc\n"))),
            checklist: Some(Vec::new()),
            background: None,
        }
        .recorded(),
    );
    let stored = serde_json::to_string(&recorded).expect("json");
    assert!(stored.contains("\"exit_code\":2"), "{stored}");
    assert_eq!(
        serde_json::from_str::<ContentBlock>(&stored).expect("a result"),
        recorded
    );
}

/// A change is numbered as a diff reads: what stayed and what went by the old text, what came
/// by the new, with one line of what stayed on either side of each change.
#[test]
fn a_change_numbers_its_lines_in_the_text_each_belongs_to() {
    let change = Change::between(Some("a\nb\nc\nd\n"), Some("a\nB\nc\nd\ne\n"));
    assert_eq!((change.added, change.removed), (2, 1));
    let lines: Vec<(ChangeKind, usize, &str)> = change
        .hunks
        .iter()
        .flatten()
        .map(|line| (line.kind, line.number, line.text.as_str()))
        .collect();
    assert_eq!(lines, vec![
        (ChangeKind::Kept, 1, "a"),
        (ChangeKind::Removed, 2, "b"),
        (ChangeKind::Added, 2, "B"),
        (ChangeKind::Kept, 3, "c"),
        (ChangeKind::Kept, 4, "d"),
        (ChangeKind::Added, 5, "e"),
    ]);
    let deleted = Change::between(Some("x\n"), None);
    assert_eq!((deleted.added, deleted.removed), (0, 1));
    assert_eq!(deleted.lines_left_out(), 0);
    // A lone carriage return ends no line, as `file_read` reads it.
    let returned = Change::between(Some("x\ry\nz\n"), Some("x\ry\nZ\n"));
    let lines: Vec<(ChangeKind, usize, &str)> = returned
        .hunks
        .iter()
        .flatten()
        .map(|line| (line.kind, line.number, line.text.as_str()))
        .collect();
    assert_eq!(lines, vec![
        (ChangeKind::Kept, 1, "x\ry"),
        (ChangeKind::Removed, 2, "z"),
        (ChangeKind::Added, 2, "Z"),
    ]);
}

/// A change keeps the lines of its hunks up to its budget, each line costing its text and
/// its fields, and counts the rest, so a file written whole is in the log once, however short
/// its lines; a hunk cut short ends on its last change, and a line around a change too long
/// for what is left is let go without the change.
#[test]
fn a_change_keeps_what_its_budget_holds_and_counts_the_rest() {
    let line = "x".repeat(99);
    let written: String = (0..1_000).map(|_| format!("{line}\n")).collect();
    let change = Change::between(None, Some(&written));
    assert_eq!((change.added, change.removed), (1_000, 0));
    let kept: usize = change.hunks.iter().flatten().count();
    assert_eq!(
        kept,
        MAX_INLINE_RESULT_BYTES / (99 + Change::LINE_FIELDS_BYTES)
    );
    assert_eq!(change.lines_left_out(), 1_000 - kept);
    let blank = "\n".repeat(100_000);
    let change = Change::between(None, Some(&blank));
    assert_eq!(
        change.hunks.iter().flatten().count(),
        MAX_INLINE_RESULT_BYTES / Change::LINE_FIELDS_BYTES,
        "a blank line costs its fields"
    );
    // Two hunks, the first long enough that the budget runs out just past the second's
    // opening context line: the second holds no change, and is not kept.
    let long = "x".repeat(MAX_INLINE_RESULT_BYTES - 200);
    let old = format!("a\n{long}\ny\nz\nb\n");
    let new = format!("A\n{long}\ny\nz\nB\n");
    let change = Change::between(Some(&old), Some(&new));
    assert_eq!(change.hunks.len(), 1, "{:?}", change.hunks);
    assert_eq!(change.lines_left_out(), 2);
    // A line around a change that the budget cannot hold is let go, and the change is kept.
    let huge = "x".repeat(MAX_INLINE_RESULT_BYTES);
    let change = Change::between(
        Some(&format!("{huge}\nb\n{huge}\n")),
        Some(&format!("{huge}\nc\n{huge}\n")),
    );
    let lines: Vec<(ChangeKind, usize, &str)> = change
        .hunks
        .iter()
        .flatten()
        .map(|line| (line.kind, line.number, line.text.as_str()))
        .collect();
    assert_eq!(lines, vec![
        (ChangeKind::Removed, 2, "b"),
        (ChangeKind::Added, 2, "c")
    ]);
    assert_eq!(change.lines_left_out(), 0);
}

/// An image counts wherever it sits, attached or inside a tool result, and a tool reference is
/// not one.
#[test]
fn count_images_counts_attached_and_tool_result_images() {
    let image = || ImageSource::Base64 {
        media_type: "image/png".to_string(),
        data: "QUJD".to_string(),
    };
    let messages = [
        Message::user_with_images("look at this", vec![image()]),
        Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: "call_1".to_string(),
                content: vec![
                    ToolResultContent::ImageCaption {
                        caption: "Image: a.png".to_string(),
                    },
                    ToolResultContent::Image { source: image() },
                    ToolResultContent::ToolReference {
                        tool_name: "file_read".to_string(),
                    },
                ],
                is_error: false,
                display: None,
            }],
            provider_fields: None,
        },
        Message::user("plain"),
    ];
    assert_eq!(count_images(&messages), 2);
    assert_eq!(count_images(&messages[2..]), 0);
}

/// The title is the user's words and nothing that rode in front of them, flattened and cut the
/// same way for every surface that labels a session.
#[test]
fn a_title_is_the_first_user_words_collapsed_and_cut() {
    let mut conversation = Conversation::new();
    conversation.append(Message::user_turn(
        "<context>\n[Environment context]\n</context>",
        "find\tall\n\n  rust files",
        Vec::new(),
    ));
    conversation.append(Message::assistant_text("ok"));
    conversation.append(Message::user("a later prompt"));
    assert_eq!(
        conversation.title_within(TITLE_CHARS),
        "find all rust files"
    );

    let long = Conversation::from_vec(vec![Message::user("x".repeat(TITLE_CHARS + 20))]);
    let title = long.title_within(TITLE_CHARS);
    assert_eq!(title.chars().count(), TITLE_CHARS, "{title:?}");
    assert!(title.ends_with('…'), "{title:?}");
}

/// No words, no title: a session nobody has spoken to, and one whose first turn carried no
/// text, until a later turn brings words.
#[test]
fn a_title_is_empty_until_a_user_message_carries_words() {
    assert_eq!(Conversation::new().title_within(TITLE_CHARS), "");
    let mut conversation = Conversation::from_vec(vec![Message {
        role: Role::User,
        content: vec![ContentBlock::TurnContext {
            text: "<context/>".to_string(),
        }],
        provider_fields: None,
    }]);
    assert_eq!(conversation.title_within(TITLE_CHARS), "");
    conversation.append(Message::user("   "));
    assert_eq!(
        conversation.title_within(TITLE_CHARS),
        "",
        "whitespace is not words"
    );
    conversation.append(Message::user("now with words"));
    assert_eq!(conversation.title_within(TITLE_CHARS), "now with words");
}

/// A compaction summary is not what the user said. The title is read from the log, where the
/// summary is a boundary rather than a user `Append`, so reopening a compacted session labels
/// it with the first user's words and not with the summary that replaced them in the view.
#[test]
fn a_title_after_a_compaction_is_still_the_first_users_words() {
    let conversation = Conversation::from_events(vec![
        Event::Append(Message::user_turn(
            "<context/>",
            "find rust files",
            Vec::new(),
        )),
        Event::Append(Message::assistant_text("ok")),
        Event::CompactBoundary {
            summary: Message::user("[Conversation summary from session compaction] found them"),
            replaced_count: 2,
            record: crate::conversation::CompactionRecord::for_test(),
            loaded_tools_snapshot: Default::default(),
            checklist_snapshot: Default::default(),
        },
        Event::Append(Message::user_turn(
            "<context/>",
            "and python ones",
            Vec::new(),
        )),
    ]);
    assert_eq!(conversation.title_within(TITLE_CHARS), "find rust files");
}

/// A session opened on an invocation is named by the words typed with it, or by what it
/// invoked when none were, never by the body it expanded to; a resource an editor attached is
/// not words, and the words after it name the session.
#[test]
fn a_title_reads_an_invocation_and_not_its_body() {
    let invoked = |directive: &str| {
        Conversation::from_vec(vec![Message {
            role: Role::User,
            content: vec![
                ContentBlock::TurnContext {
                    text: "<context/>".to_string(),
                },
                ContentBlock::Invocation {
                    kind: InvocationKind::Skill,
                    name: "review".to_string(),
                    directive: directive.to_string(),
                    text: format!("{directive}\n\nBase directory for this skill: /skills/review"),
                },
            ],
            provider_fields: None,
        }])
    };
    assert_eq!(
        invoked("the parser").title_within(TITLE_CHARS),
        "the parser"
    );
    assert_eq!(invoked(" ").title_within(TITLE_CHARS), "review");
    let attached = Conversation::from_vec(vec![Message {
        role: Role::User,
        content: vec![
            ContentBlock::Resource {
                uri: "file:///a.rs".to_string(),
                name: "a.rs".to_string(),
                text: "<resource uri=\"file:///a.rs\">fn main() {}</resource>".to_string(),
            },
            ContentBlock::Text {
                text: "explain it".to_string(),
                provider_fields: None,
            },
        ],
        provider_fields: None,
    }]);
    assert_eq!(attached.title_within(TITLE_CHARS), "explain it");
}

/// A boundary writes the tools loaded at it in one order, by name, however they were
/// gathered, so the same compaction is the same row and an archive of it the same bytes.
#[test]
fn a_boundary_lists_its_loaded_tools_by_name() {
    let names = [
        "web_fetch",
        "mcp__exa__search",
        "scratchpad_read",
        "agent_spawn",
        "mcp__notion__fetch",
        "file_find",
        "skill_read",
        "memory_search",
    ];
    let boundary = Event::CompactBoundary {
        summary: Message::user("summary"),
        replaced_count: 1,
        loaded_tools_snapshot: names.iter().map(|name| name.to_string()).collect(),
        checklist_snapshot: Default::default(),
        record: CompactionRecord::for_test(),
    };
    let written = serde_json::to_value(&boundary).expect("serializes");
    let mut sorted = names.to_vec();
    sorted.sort_unstable();
    assert_eq!(
        written["CompactBoundary"]["loaded_tools_snapshot"],
        serde_json::json!(sorted)
    );
}

/// An explanation is a string with something in it, without the whitespace around it: a
/// provider with nothing to say states `null`, a blank string or nothing, and a value of another
/// type is no explanation either. A surface says the explanation of a stop that left the reply
/// unfinished, and none of a reply that ended as an answer or as a round of calls.
#[test]
fn an_explanation_is_a_string_that_says_something() {
    let stated = serde_json::json!(" Flagged.\n");
    assert_eq!(
        Stop::explanation_in(Some(&stated)).as_deref(),
        Some("Flagged.")
    );
    for reason in StopReason::ALL {
        let stop = Stop {
            explanation: Stop::explanation_in(Some(&stated)),
            ..Stop::of(reason)
        };
        let said = !matches!(reason, StopReason::EndTurn | StopReason::ToolUse);
        assert_eq!(reason.left_the_reply_unfinished(), said, "{reason}");
        assert_eq!(
            stop.said_explanation(),
            said.then_some("Flagged."),
            "{reason}"
        );
    }
    for nothing in [
        serde_json::Value::Null,
        serde_json::json!(""),
        serde_json::json!(" \n"),
        serde_json::json!(7),
        serde_json::json!({"text": "Flagged."}),
    ] {
        assert_eq!(Stop::explanation_in(Some(&nothing)), None, "{nothing}");
    }
    assert_eq!(Stop::explanation_in(None), None);
}

/// A reply that did not end as an answer or a round of calls is exported with how it stopped,
/// what its provider said of that after the class when it said, and one cut short with what cut
/// it, as `conversation_read` reads them.
#[test]
fn the_export_says_how_a_reply_stopped_when_it_did_not_end_as_an_answer() {
    let record = |stop: Option<StopReason>, cut: Option<ReplyCut>| ReplyRecord {
        stop: stop.map(Stop::of),
        cut,
        model: None,
        profile: None,
        usage: None,
        provider_fields: None,
    };
    let declined = ReplyRecord {
        stop: Some(Stop {
            explanation: Some("Safeguards flagged this message.".to_string()),
            ..Stop::of(StopReason::Refusal)
        }),
        ..record(None, None)
    };
    let events = [
        (
            Event::Append(Message::assistant_text("half")),
            record(Some(StopReason::MaxTokens), None),
        ),
        (Event::Append(Message::assistant_text("no")), declined),
        (
            Event::Append(Message::assistant_text("so far")),
            record(None, Some(ReplyCut::Interrupted)),
        ),
        (
            Event::Append(Message::assistant_text("done")),
            record(Some(StopReason::EndTurn), None),
        ),
    ];
    let markdown = format_session_as_markdown(
        uuid::Uuid::nil(),
        events.iter().map(|(event, record)| (event, Some(record))),
        &std::collections::HashMap::new(),
    );
    assert!(
        markdown.contains("half\n\n*[stop: max_tokens]*"),
        "{markdown}"
    );
    assert!(
        markdown.contains("no\n\n*[stop: refusal: Safeguards flagged this message.]*"),
        "{markdown}"
    );
    assert!(
        markdown.contains("so far\n\n*[cut: interrupted]*"),
        "{markdown}"
    );
    assert!(markdown.trim_end().ends_with("done"), "{markdown}");
}

/// The Markdown export says what was done, as every history does: an invocation as what was
/// invoked and the words typed with it, an attached file as its mention, never the skill's body
/// or the file's contents.
#[test]
fn the_export_shows_an_invocation_and_a_file_as_what_was_done() {
    let event = Event::Append(Message::invoked_with_a_resource_for_test());
    let markdown = format_session_as_markdown(
        uuid::Uuid::nil(),
        [(&event, None)],
        &std::collections::HashMap::new(),
    );
    assert!(markdown.contains("*Running skill 'review'.*"), "{markdown}");
    assert!(markdown.contains("the parser"), "{markdown}");
    assert!(
        markdown.contains("compare @a.rs with the old one"),
        "{markdown}"
    );
    assert!(!markdown.contains("the skill's body"), "{markdown}");
    assert!(!markdown.contains("fn a() {}"), "{markdown}");
}

/// The Markdown export says a compaction that failed on a spent login in the shell's words,
/// which name the command that signs in again.
#[test]
fn the_export_words_a_failed_compaction_s_refusal_as_the_shell_does() {
    let event = Event::CompactionFailed(FailedCompaction {
        trigger: CompactionTrigger::Manual,
        memories_written: Vec::new(),
        checkpoint: Vec::new(),
        summarizer: Vec::new(),
        error: Some(crate::error::RecordedFailure::of(
            &crate::error::MekaError::AccountLoginSpent {
                account: "sub".to_string(),
                message: "refresh token expired".to_string(),
            },
        )),
    });
    let markdown = format_session_as_markdown(
        uuid::Uuid::nil(),
        [(&event, None)],
        &std::collections::HashMap::new(),
    );
    assert!(
        markdown.contains(
            "*Compaction failed: account 'sub' must sign in again; run `meka account login sub`*"
        ),
        "{markdown}"
    );
}

/// A session opened on an inbox item is named by the message, not by the header Meka wrote
/// above it.
#[test]
fn a_title_skips_the_header_above_an_inbox_item() {
    let item = |source: Option<&str>, body: &str| Message {
        role: Role::User,
        content: vec![ContentBlock::Inbox {
            item_id: None,
            class: Some(InboxClass::Followup),
            source: source.map(str::to_string),
            body: body.to_string(),
            text: match source {
                Some(source) => {
                    format!("[Message from {source}, arrived 2026-09-16 05:41 +00:00]\n{body}")
                }
                None => {
                    format!("[Message arrived 2026-09-16 05:41 +00:00]\n{body}")
                }
            },
        }],
        provider_fields: None,
    };
    let mut log = Conversation::new();
    log.append(item(Some("telegram"), "What is 5+5?"));
    assert_eq!(log.title_within(TITLE_CHARS), "What is 5+5?");
    let mut unnamed = Conversation::new();
    unnamed.append(item(None, "What is 6+6?"));
    assert_eq!(unnamed.title_within(TITLE_CHARS), "What is 6+6?");
}

/// What Meka put in place of an attachment is a note, not words, and is not a title: a first
/// turn that carried only an image has none, whether the image was redacted by the budget or
/// replaced by another note, until a user says something.
#[test]
fn a_title_skips_what_meka_put_in_place_of_an_attachment() {
    let image = ImageSource::Base64 {
        media_type: "image/png".to_string(),
        data: "QUJD".to_string(),
    };
    let mut conversation = Conversation::from_events(vec![
        Event::Append(Message::user_turn("<context/>", "", vec![image])),
        Event::Redact {
            images: vec![RedactedImage {
                from_end: 1,
                block: 1,
                item: None,
            }],
        },
    ]);
    assert_eq!(
        conversation.title_within(TITLE_CHARS),
        "",
        "a redacted image is not words"
    );
    // The shapes a compaction re-appends verbatim from a view that carried the stand-ins.
    conversation.append(Message {
        role: Role::User,
        content: vec![
            ContentBlock::TurnContext {
                text: "<context/>".to_string(),
            },
            ContentBlock::HarnessNote {
                note: BUDGET_REDACTION_NOTE.to_string(),
            },
        ],
        provider_fields: None,
    });
    conversation.append(Message {
        role: Role::User,
        content: vec![ContentBlock::HarnessNote {
            note: "An image here was removed.".to_string(),
        }],
        provider_fields: None,
    });
    assert_eq!(conversation.title_within(TITLE_CHARS), "", "nor is a note");
    conversation.append(Message::user("what is in the picture?"));
    assert_eq!(
        conversation.title_within(TITLE_CHARS),
        "what is in the picture?"
    );
}

/// Words a person typed are words, whatever they look like: a prompt that opens with Meka's
/// label, or spells a note's sentence, titles its session like any other.
#[test]
fn a_prompt_that_looks_like_a_note_is_a_title() {
    let mut conversation = Conversation::new();
    conversation.append(Message::user(harness_note_text(
        "what does this label mean?",
    )));
    assert_eq!(
        conversation.title_within(TITLE_CHARS),
        "[Meka harness] what does this label mean?"
    );
    let mut placeholder = Conversation::new();
    placeholder.append(Message::user(BUDGET_REDACTION_NOTE));
    assert_eq!(placeholder.title_within(TITLE_CHARS), BUDGET_REDACTION_NOTE);
}

/// A note recorded beside the user's words is its own paragraph on a single-string wire, behind
/// Meka's label, and Meka's in the export, not a suffix of what they typed.
#[test]
fn a_users_words_and_a_note_are_separate_paragraphs() {
    let message = Message {
        role: Role::User,
        content: vec![
            ContentBlock::TurnContext {
                text: "<context/>".to_string(),
            },
            ContentBlock::Text {
                text: "look at this".to_string(),
                provider_fields: None,
            },
            ContentBlock::HarnessNote {
                note: BUDGET_REDACTION_NOTE.to_string(),
            },
        ],
        provider_fields: None,
    };
    assert_eq!(
        message.wire_text(),
        format!("<context/>\n\nlook at this\n\n[Meka harness] {BUDGET_REDACTION_NOTE}")
    );
    let mut output = String::new();
    write_message_markdown(&mut output, &message, &std::collections::HashMap::new());
    assert!(
        output.contains(&format!("## Meka\n\n{BUDGET_REDACTION_NOTE}\n"))
            && output.contains("## User\n\nlook at this\n"),
        "{output}"
    );
    assert_eq!(
        Message::assistant_text("one").text_content(),
        "one",
        "assistant text keeps its join"
    );
}

/// What rode a round's results or a nudge is the person's, under its own heading after what
/// it rode: the results the model read first, then the words it read with them; the nudge
/// as Meka's, then the words.
#[test]
fn an_inbox_item_that_rode_a_round_or_a_nudge_exports_after_what_it_rode() {
    let mut envelope = user_with_tool_result("call_1");
    envelope.content.push(ContentBlock::Text {
        text: "[Message from a client, arrived now]\nand name the file".to_string(),
        provider_fields: None,
    });
    let mut output = String::new();
    write_message_markdown(&mut output, &envelope, &std::collections::HashMap::new());
    let results_at = output
        .find("<summary>Tool result</summary>")
        .expect("the results");
    let words_at = output
        .find("## User\n\n[Message from a client")
        .expect("the words");
    assert!(results_at < words_at, "{output}");

    let mut nudge = Message::nudge_message(NudgeKind::Checklist, "[Checklist: open]");
    nudge.content.push(ContentBlock::Text {
        text: "[Message from a client, arrived now]\nstop".to_string(),
        provider_fields: None,
    });
    let mut output = String::new();
    write_message_markdown(&mut output, &nudge, &std::collections::HashMap::new());
    let nudge_at = output
        .find("## Meka\n\n[Checklist: open]")
        .expect("Meka's words");
    let words_at = output
        .find("## User\n\n[Message from a client")
        .expect("the words");
    assert!(nudge_at < words_at, "{output}");
}

/// A turn opened with no words exports as a marked line rather than a heading over nothing.
#[test]
fn a_turn_with_no_words_exports_as_a_marked_line() {
    let mut output = String::new();
    write_message_markdown(
        &mut output,
        &Message::user_turn("<context/>", "", Vec::new()),
        &std::collections::HashMap::new(),
    );
    assert!(
        output.contains("## User\n\n*Meka opened this turn with no words"),
        "{output}"
    );
}

fn assistant_with_tool_use(use_id: &str) -> Message {
    Message {
        role: Role::Assistant,
        content: vec![ContentBlock::ToolUse {
            id: use_id.to_string(),
            name: "file_read".to_string(),
            input: serde_json::json!({"path": "/tmp/x"}),
            unparsed: None,
            provider_fields: None,
        }],
        provider_fields: None,
    }
}

fn user_with_tool_result(use_id: &str) -> Message {
    Message {
        role: Role::User,
        content: vec![ContentBlock::ToolResult {
            tool_use_id: use_id.to_string(),
            content: vec![crate::conversation::ToolResultContent::Text {
                text: "ok".to_string(),
            }],
            is_error: false,
            display: None,
        }],
        provider_fields: None,
    }
}

/// A plain appended prompt is withdrawable; anything appended after it is not.
#[test]
fn a_turn_opening_is_recognized_only_while_it_is_the_tail() {
    let mut conversation = Conversation::new();
    assert!(
        !conversation.ends_on_a_turn_opening(),
        "an empty conversation has no prompt to withdraw"
    );

    conversation.append(Message::user("check the news"));
    assert!(conversation.ends_on_a_turn_opening());

    conversation.append(assistant_with_tool_use("call_1"));
    assert!(!conversation.ends_on_a_turn_opening(), "the model replied");

    conversation.append(user_with_tool_result("call_1"));
    assert!(
        !conversation.ends_on_a_turn_opening(),
        "a tool result is a User message, but it did not open the turn"
    );
}

/// A compaction that failed is on record and changes nothing in the view, so a log that holds one
/// after a prompt, as a stored log does where the log in memory never does, still ends on that
/// prompt; looking past it looks past nothing else.
#[test]
fn a_failed_compaction_after_a_prompt_leaves_the_log_ending_on_it() {
    let failed = Event::CompactionFailed(FailedCompaction {
        trigger: CompactionTrigger::Proactive,
        memories_written: Vec::new(),
        checkpoint: Vec::new(),
        summarizer: Vec::new(),
        error: None,
    });
    let prompt = Event::Append(Message::user("check the news"));
    assert!(
        Conversation::from_events(vec![prompt.clone(), failed.clone()]).ends_on_a_turn_opening()
    );
    assert!(
        !Conversation::from_events(vec![
            prompt,
            Event::Append(Message::assistant_text("done")),
            failed,
        ])
        .ends_on_a_turn_opening(),
        "a reply before the failed compaction still answered the prompt"
    );
}

/// The trap this guard exists for. A compaction summary is itself a plain `User` message, so a
/// compaction that keeps no tail leaves a materialized view whose last entry looks exactly like
/// a turn-opening prompt. Withdrawing it would delete the summary standing in for the entire
/// conversation, which is unrecoverable -- the events it replaced are below the view's logical
/// start. Only the shape of the event log tells the two apart.
#[test]
fn a_compaction_summary_is_not_mistaken_for_a_withdrawable_prompt() {
    let mut conversation = Conversation::new();
    conversation.append(Message::user("first"));
    conversation.append(Message::assistant_text("reply"));
    conversation.replace_for_compaction(
        Message::user("[summary of everything above]"),
        Vec::new(),
        Default::default(),
        Default::default(),
        CompactionRecord::for_test(),
    );

    assert!(
        conversation
            .last()
            .is_some_and(|message| message.role == Role::User),
        "the summary really does look like a prompt from the outside"
    );
    assert!(
        !conversation.ends_on_a_turn_opening(),
        "but it is carried by a boundary, not appended, so it is not withdrawable"
    );

    // The next real turn's prompt, appended on top of the summary, is withdrawable again.
    conversation.append(Message::user("check the news"));
    assert!(conversation.ends_on_a_turn_opening());
}

/// A repair that rewrites the whole view, as a provider's rejection of its content does, puts
/// a copy of the summary back at the head; the boundary and the list it recorded stand with
/// it. Only a repair that puts nothing back, the rewind of everything, takes them away.
#[test]
fn a_repair_that_rewrites_the_summary_keeps_the_boundarys_checklist() {
    let mut snapshot = crate::checklist::ChecklistState::default();
    snapshot.add(vec![crate::checklist::NewItem {
        text: "from before".to_string(),
        status: crate::checklist::ChecklistStatus::Pending,
    }]);
    let mut conversation = Conversation::new();
    conversation.append(Message::user("first"));
    conversation.append(Message::assistant_text("reply"));
    conversation.replace_for_compaction(
        Message::user("[summary of everything above]"),
        vec![Message::user("kept"), Message::assistant_text("kept reply")],
        Default::default(),
        snapshot.clone(),
        CompactionRecord::for_test(),
    );
    let (baseline, after) = conversation.checklist_baseline();
    assert_eq!(baseline, snapshot);
    assert_eq!(after.len(), 2);

    let rewritten: Vec<Message> = conversation.as_slice().to_vec();
    conversation.replace_tail(rewritten.len(), rewritten);
    let (baseline, after) = conversation.checklist_baseline();
    assert_eq!(
        baseline, snapshot,
        "the rewritten summary still heads the boundary"
    );
    assert_eq!(after.len(), 2);

    conversation.replace_tail(conversation.len(), Vec::new());
    let (baseline, after) = conversation.checklist_baseline();
    assert!(baseline.items.is_empty() && after.is_empty());
}

/// The interaction that makes `run_turn`'s withdrawal guard need *both* of its conditions.
///
/// A compaction can legitimately keep the running turn's prompt as its tail, and then the tail
/// is once again an appended, turn-opening `User` message, indistinguishable from an untouched
/// prompt by inspection. Only the event count records that a whole compaction happened in
/// between, which is why `run_turn` compares it against the value taken at the append rather
/// than trusting the shape of the tail alone.
#[test]
fn a_compaction_that_keeps_the_prompt_still_moves_the_event_count() {
    let mut conversation = Conversation::new();
    conversation.append(Message::user("first"));
    conversation.append(Message::assistant_text("reply"));
    let prompt = Message::user("the turn's prompt");
    conversation.append(prompt.clone());
    let at_the_prompt = conversation.events_len();
    assert!(conversation.ends_on_a_turn_opening());

    conversation.replace_for_compaction(
        Message::user("[summary of everything above]"),
        vec![prompt],
        Default::default(),
        Default::default(),
        CompactionRecord::for_test(),
    );

    assert!(
        conversation.ends_on_a_turn_opening(),
        "the tail looks exactly as it did before the compaction"
    );
    assert_ne!(
        conversation.events_len(),
        at_the_prompt,
        "but the log remembers, which is what stops the withdrawal"
    );
}

/// The flag tracks "came off disk with something in it", which is the only condition under
/// which the model can be holding a belief the restart invalidated.
#[test]
fn resumed_notice_is_set_only_by_hydration_and_taken_once() {
    let mut hydrated = Conversation::from_events(vec![Event::Append(Message::user("earlier"))]);
    assert!(hydrated.take_resumed_notice());
    assert!(
        !hydrated.take_resumed_notice(),
        "saying it twice would make it scenery"
    );

    // Withdrawn by a turn that failed and popped its user message, and offered again after.
    hydrated.restore_resumed_notice();
    assert!(hydrated.take_resumed_notice());

    // A session with no turns behind it has nothing to be stale about, and a log built up in
    // this process was never restored at all.
    assert!(!Conversation::from_events(Vec::new()).take_resumed_notice());
    let mut fresh = Conversation::new();
    fresh.append(Message::user("first"));
    assert!(!fresh.take_resumed_notice());
}

#[test]
fn message_log_append_and_read() {
    let mut log = Conversation::new();
    log.append(Message::user("first"));
    log.append(Message::assistant_text("second"));
    log.append(Message::user("third"));

    assert_eq!(log.len(), 3);
    assert!(!log.is_empty());
    assert_eq!(log.as_slice().len(), 3);
    assert_eq!(log.as_slice()[0].text_content(), "first");
    assert_eq!(log.last().unwrap().text_content(), "third");
    let collected: Vec<&Message> = log.iter().collect();
    assert_eq!(collected.len(), 3);
}

/// A reply a wire split into text blocks reads as one run of words wherever it is shown, as it
/// streamed, while words on either side of another block stay apart and a person's blocks are
/// left as they are.
#[test]
fn a_reply_s_adjacent_text_blocks_read_as_one_run() {
    let text = |words: &str| ContentBlock::Text {
        text: words.to_string(),
        provider_fields: None,
    };
    let reply = Message {
        role: Role::Assistant,
        content: vec![
            text("The answer is "),
            text("42"),
            text(", as cited."),
            ContentBlock::reasoning("then", None),
            text("After."),
        ],
        provider_fields: None,
    };
    assert_eq!(reply.shown_content().into_owned(), vec![
        text("The answer is 42, as cited."),
        ContentBlock::reasoning("then", None),
        text("After."),
    ]);
    let mut log = Conversation::new();
    log.append(Message::user("q"));
    log.append(reply.clone());
    assert_eq!(
        log.last_assistant_text().as_deref(),
        Some("The answer is 42, as cited.\n\nAfter.")
    );
    let mut markdown = String::new();
    write_message_markdown(&mut markdown, &reply, &std::collections::HashMap::new());
    assert!(
        markdown.contains("The answer is 42, as cited.\n"),
        "{markdown}"
    );
    let asked = Message {
        role: Role::User,
        content: vec![text("one"), text("two")],
        provider_fields: None,
    };
    assert!(matches!(
        asked.shown_content(),
        std::borrow::Cow::Borrowed(blocks) if blocks == asked.content.as_slice()
    ));
}

/// A call whose arguments Meka could not read is exported as the model sent them, not as the
/// empty arguments it was refused with; its result says why.
#[test]
fn an_unread_call_is_exported_as_the_model_sent_it() {
    let reply = Message {
        role: Role::Assistant,
        content: vec![ContentBlock::ToolUse {
            id: "call-1".to_string(),
            name: "file_read".to_string(),
            input: serde_json::json!({}),
            unparsed: Some(UnparsedArguments {
                text: Some("{\"path\": ".to_string()),
                error: "EOF while parsing".to_string(),
            }),
            provider_fields: None,
        }],
        provider_fields: None,
    };
    let mut markdown = String::new();
    write_message_markdown(&mut markdown, &reply, &std::collections::HashMap::new());
    assert!(markdown.contains("```\n{\"path\": \n```"), "{markdown}");
    assert!(!markdown.contains("```json"), "{markdown}");
}

#[test]
fn last_assistant_text_walks_past_tool_results() {
    // Sub-agent turn shape after a tool-use round: assistant emits a tool_use, then the loop
    // appends the matching tool_result as a Role::User trailer. `last()` would return that
    // trailer, not the assistant's text; the helper has to walk backward.
    let mut log = Conversation::new();
    log.append(Message::user("kick off"));
    log.append(Message::assistant_text("final assistant answer"));
    log.append(user_with_tool_result("call_id"));

    assert_eq!(
        log.last_assistant_text().as_deref(),
        Some("final assistant answer")
    );
}

/// A reply's parts are joined when its words are read, a blank line apart, so text the provider
/// returned in two parts is not glued into one sentence; a reply with no words reads as none.
#[test]
fn the_last_reply_reads_its_parts_apart_and_a_blank_one_as_none() {
    let mut log = Conversation::new();
    log.append(Message {
        role: Role::Assistant,
        content: vec![
            ContentBlock::Text {
                text: "First part.".to_string(),
                provider_fields: None,
            },
            ContentBlock::Thinking {
                parts: vec![crate::conversation::ReasoningPart::reasoning("late")],
                opaque: None,
                provider_fields: None,
            },
            ContentBlock::Text {
                text: "Second part.".to_string(),
                provider_fields: None,
            },
        ],
        provider_fields: None,
    });
    assert_eq!(
        log.last_assistant_text().as_deref(),
        Some("First part.\n\nSecond part.")
    );
    log.append(Message {
        role: Role::Assistant,
        content: vec![ContentBlock::Thinking {
            parts: vec![crate::conversation::ReasoningPart::reasoning(
                "nothing to say",
            )],
            opaque: None,
            provider_fields: None,
        }],
        provider_fields: None,
    });
    assert_eq!(log.last_assistant_text(), None);
}

#[test]
fn last_assistant_text_none_on_empty() {
    let log = Conversation::new();
    assert_eq!(log.last_assistant_text(), None);
}

#[test]
fn last_assistant_text_none_when_no_assistant_message() {
    let mut log = Conversation::new();
    log.append(Message::user("only user message"));
    assert_eq!(log.last_assistant_text(), None);
}

#[test]
fn message_log_replace_for_compaction_replaces_all() {
    let mut log = Conversation::new();
    log.append(Message::user("m1"));
    log.append(Message::assistant_text("m2"));
    log.append(Message::user("m3"));

    let summary = Message::user("[summary]");
    let tail = vec![Message::assistant_text("kept-1"), Message::user("kept-2")];
    log.replace_for_compaction(
        summary,
        tail,
        Default::default(),
        Default::default(),
        CompactionRecord::for_test(),
    );

    let view = log.as_slice();
    assert_eq!(view.len(), 3);
    assert_eq!(view[0].text_content(), "[summary]");
    assert_eq!(view[1].text_content(), "kept-1");
    assert_eq!(view[2].text_content(), "kept-2");
}

#[test]
fn message_log_replace_for_compaction_empty_tail() {
    let mut log = Conversation::new();
    log.append(Message::user("m1"));
    log.replace_for_compaction(
        Message::user("[summary]"),
        Vec::new(),
        Default::default(),
        Default::default(),
        CompactionRecord::for_test(),
    );
    assert_eq!(log.len(), 1);
    assert_eq!(log.as_slice()[0].text_content(), "[summary]");
}

#[test]
fn message_log_pop_unsaved() {
    let mut log = Conversation::new();
    log.append(Message::user("staying"));
    log.append(Message::user("rolling-back"));

    let popped = log.pop_unsaved();
    assert!(popped.is_some());
    assert_eq!(popped.unwrap().text_content(), "rolling-back");
    assert_eq!(log.len(), 1);
    assert_eq!(log.as_slice()[0].text_content(), "staying");
}

#[test]
fn message_log_pop_unsaved_on_empty() {
    let mut log = Conversation::new();
    assert!(log.pop_unsaved().is_none());
}

/// Taking the Claude thinking out of a message leaves the reasoning readable and nothing
/// Claude would check: a signed block loses its signature and keeps its text, one with no text
/// goes, a redacted block goes, and another wire's reasoning stays as it was.
#[test]
fn a_message_without_claude_thinking_keeps_the_readable_reasoning() {
    let signed = |thinking: &str| ContentBlock::Thinking {
        parts: vec![crate::conversation::ReasoningPart::reasoning(
            thinking.to_string(),
        )],
        opaque: Some(OpaqueReasoning::Signed {
            signature: "sig".to_string(),
        }),
        provider_fields: None,
    };
    let sealed = ContentBlock::Thinking {
        parts: vec![crate::conversation::ReasoningPart::reasoning("summary")],
        opaque: Some(OpaqueReasoning::Sealed {
            encrypted_content: "sealed".to_string(),
            id: None,
            origin: Some("https://chatgpt.com".to_string()),
        }),
        provider_fields: None,
    };
    let message = Message {
        role: Role::Assistant,
        content: vec![
            signed("the reasoning"),
            signed(""),
            ContentBlock::RedactedThinking {
                data: "redacted".to_string(),
                provider_fields: None,
            },
            sealed.clone(),
            ContentBlock::Text {
                text: "the answer".to_string(),
                provider_fields: None,
            },
        ],
        provider_fields: None,
    };
    let without = message.without_claude_thinking().expect("it carried some");
    assert_eq!(
        serde_json::to_value(&without.content).expect("serializes"),
        serde_json::to_value(vec![
            ContentBlock::Thinking {
                parts: vec![crate::conversation::ReasoningPart::reasoning(
                    "the reasoning"
                )],
                opaque: None,
                provider_fields: None,
            },
            sealed.clone(),
            ContentBlock::Text {
                text: "the answer".to_string(),
                provider_fields: None,
            },
        ])
        .expect("serializes")
    );
    assert!(without.without_claude_thinking().is_none());
    assert!(
        Message::assistant_text("plain")
            .without_claude_thinking()
            .is_none()
    );
    assert!(
        Message {
            role: Role::Assistant,
            content: vec![sealed],
            provider_fields: None,
        }
        .without_claude_thinking()
        .is_none(),
        "another wire's reasoning is not Claude's to check"
    );
}

/// An unsign takes the Claude thinking out of the messages ahead of it and leaves one appended
/// after it signed, the same on a reload; it is undone like a repair, and an export marks
/// where it happened while keeping each message once.
#[test]
fn an_unsign_strips_the_thinking_ahead_of_it_and_no_further() {
    let signed = |thinking: &str| Message {
        role: Role::Assistant,
        content: vec![
            ContentBlock::Thinking {
                parts: vec![crate::conversation::ReasoningPart::reasoning(
                    thinking.to_string(),
                )],
                opaque: Some(OpaqueReasoning::Signed {
                    signature: "sig".to_string(),
                }),
                provider_fields: None,
            },
            ContentBlock::Text {
                text: "an answer".to_string(),
                provider_fields: None,
            },
        ],
        provider_fields: None,
    };
    let mut log = Conversation::new();
    log.append(Message::user("first question"));
    log.append(signed("first reasoning"));
    log.append(Message::user("second question"));
    assert!(matches!(log.unsign_thinking(), Some(Event::Unsign)));
    log.append(signed("second reasoning"));

    for view in [
        log.as_slice().to_vec(),
        Conversation::from_events(log.events().to_vec())
            .as_slice()
            .to_vec(),
    ] {
        assert_eq!(view.len(), 4);
        assert!(!view[1].carries_claude_thinking());
        assert!(matches!(
            &view[1].content[0],
            ContentBlock::Thinking { parts, opaque: None, .. } if reasoning_text(parts) == "first reasoning"
        ));
        assert!(view[3].carries_claude_thinking(), "appended after it");
    }

    let markdown = format_session_as_markdown(
        uuid::Uuid::nil(),
        log.events().iter().map(|event| (event, None)),
        &std::collections::HashMap::new(),
    );
    assert!(
        markdown.contains("no longer sent to the model"),
        "{markdown}"
    );
    assert_eq!(markdown.matches("first question").count(), 1, "{markdown}");

    let mut undone = Conversation::new();
    undone.append(Message::user("a question"));
    undone.append(signed("reasoning"));
    assert!(undone.unsign_thinking().is_some());
    assert!(undone.pop_repair());
    assert!(undone.as_slice()[1].carries_claude_thinking(), "put back");
    let mut plain = Conversation::new();
    plain.append(Message::user("a question"));
    assert!(plain.unsign_thinking().is_none(), "nothing to take");
    assert_eq!(plain.events().len(), 1);
}

#[test]
fn replace_tail_swaps_the_trailing_messages() {
    let mut log = Conversation::new();
    log.append(Message::user("kept"));
    log.append(assistant_with_tool_use("call_1"));
    log.append(user_with_tool_result("call_1"));

    log.replace_tail(2, vec![
        Message::assistant_text("degraded assistant"),
        Message::user("degraded result"),
    ]);

    let view = log.as_slice();
    assert_eq!(view.len(), 3);
    assert_eq!(view[0].text_content(), "kept");
    assert_eq!(view[1].text_content(), "degraded assistant");
    assert_eq!(view[2].text_content(), "degraded result");
}

/// A failed repair has to leave nothing behind, or a misdiagnosed rejection would permanently
/// cost a good tool result.
#[test]
fn pop_repair_restores_the_originals_exactly() {
    let mut log = Conversation::new();
    log.append(Message::user("kept"));
    log.append(assistant_with_tool_use("call_1"));
    log.append(user_with_tool_result("call_1"));
    let before: Vec<String> = log.iter().map(|m| format!("{m:?}")).collect();

    log.replace_tail(2, vec![Message::assistant_text("degraded")]);
    assert_eq!(log.len(), 2);

    assert!(log.pop_repair());
    let after: Vec<String> = log.iter().map(|m| format!("{m:?}")).collect();
    assert_eq!(before, after);
    // And the event log is clean, not carrying a repair that cancels another repair.
    assert_eq!(log.events().len(), 3);
}

/// The rollback compaction takes when its write fails. Getting this wrong is silent: the model
/// would keep reasoning from a summary the database never accepted.
#[test]
fn pop_compaction_restores_the_pre_compaction_view() {
    let mut log = Conversation::new();
    log.append(Message::user("one"));
    log.append(Message::assistant_text("two"));
    log.append(Message::user("three"));
    let before: Vec<String> = log.iter().map(|m| format!("{m:?}")).collect();
    let events_before = log.events().len();

    log.replace_for_compaction(
        Message::user("summary"),
        vec![Message::user("three")],
        Default::default(),
        Default::default(),
        CompactionRecord::for_test(),
    );
    assert_ne!(log.len(), before.len(), "compaction must have rewritten it");

    assert!(log.pop_compaction());
    assert_eq!(
        before,
        log.iter().map(|m| format!("{m:?}")).collect::<Vec<_>>()
    );
    assert_eq!(
        log.events().len(),
        events_before,
        "the boundary and its re-appended tail must both be gone"
    );
}

/// The second compaction of a session must roll back to the *first* boundary's view, not past
/// it. `rposition` picking the wrong boundary would resurrect turns the earlier compaction
/// legitimately retired.
#[test]
fn pop_compaction_on_an_already_compacted_session() {
    let mut log = Conversation::new();
    log.append(Message::user("old"));
    log.append(Message::assistant_text("older"));
    log.replace_for_compaction(
        Message::user("summary one"),
        Vec::new(),
        Default::default(),
        Default::default(),
        CompactionRecord::for_test(),
    );
    log.append(Message::user("after the first summary"));
    let before: Vec<String> = log.iter().map(|m| format!("{m:?}")).collect();

    log.replace_for_compaction(
        Message::user("summary two"),
        vec![Message::user("kept")],
        Default::default(),
        Default::default(),
        CompactionRecord::for_test(),
    );
    assert!(log.pop_compaction());
    assert_eq!(
        before,
        log.iter().map(|m| format!("{m:?}")).collect::<Vec<_>>(),
        "rollback must land on the first boundary's view"
    );
}

#[test]
fn pop_compaction_without_a_boundary_is_a_no_op() {
    let mut log = Conversation::new();
    log.append(Message::user("only"));
    assert!(!log.pop_compaction());
    assert_eq!(log.len(), 1);
}

#[test]
fn pop_repair_ignores_a_non_repair_tail() {
    let mut log = Conversation::new();
    log.append(Message::user("only"));
    assert!(!log.pop_repair());
    assert_eq!(log.len(), 1);
}

/// A repair is position-relative, so removing an earlier event must not retarget it.
#[test]
fn repair_survives_orphan_sanitization_of_an_earlier_event() {
    let mut log = Conversation::new();
    log.append(Message::user("first"));
    // Orphaned: no tool_result follows.
    log.append(assistant_with_tool_use("orphan"));
    log.append(Message::user("second"));
    log.append(Message::assistant_text("rejected"));
    log.replace_tail(1, vec![Message::assistant_text("degraded")]);

    let dropped = log.sanitize_orphans();
    assert_eq!(dropped.len(), 1);
    assert_eq!(log.len(), 3);
    assert_eq!(log.as_slice()[0].text_content(), "first");
    assert_eq!(log.as_slice()[1].text_content(), "second");
    assert_eq!(log.as_slice()[2].text_content(), "degraded");
}

fn base64_of(format: image::ImageFormat) -> String {
    use base64::Engine as _;
    let mut bytes = Vec::new();
    let mut cursor = std::io::Cursor::new(&mut bytes);
    if format == image::ImageFormat::Jpeg {
        image::RgbImage::from_pixel(4, 4, image::Rgb([1, 2, 3]))
            .write_to(&mut cursor, format)
            .expect("encode");
    } else {
        image::RgbaImage::from_pixel(4, 4, image::Rgba([1, 2, 3, 255]))
            .write_to(&mut cursor, format)
            .expect("encode");
    }
    base64::engine::general_purpose::STANDARD.encode(&bytes)
}

fn image_block(data: String, media_type: &str) -> ContentBlock {
    ContentBlock::Image {
        source: crate::image::ImageSource::Base64 {
            media_type: media_type.to_string(),
            data,
        },
    }
}

#[test]
fn materialization_replaces_a_mislabeled_image() {
    let mut log = Conversation::new();
    log.append(Message {
        role: Role::User,
        content: vec![
            ContentBlock::Text {
                text: "look".to_string(),
                provider_fields: None,
            },
            image_block(base64_of(image::ImageFormat::Jpeg), "image/png"),
        ],
        provider_fields: None,
    });

    assert_eq!(log.invalid_images_replaced(), 1);
    let content = &log.as_slice()[0].content;
    assert!(
        matches!(content[0], ContentBlock::Text { .. }),
        "text is kept"
    );
    match &content[1] {
        ContentBlock::HarnessNote { note } => assert!(note.contains("image/png"), "{note}"),
        other => panic!("expected the image to become a note, got {other:?}"),
    }
}

#[test]
fn materialization_marks_a_repaired_tool_result_as_an_error() {
    let mut log = Conversation::new();
    log.append(Message {
        role: Role::User,
        content: vec![ContentBlock::ToolResult {
            tool_use_id: "call_1".to_string(),
            content: vec![crate::conversation::ToolResultContent::Image {
                source: crate::image::ImageSource::Base64 {
                    media_type: "image/png".to_string(),
                    data: base64_of(image::ImageFormat::Jpeg),
                },
            }],
            is_error: false,
            display: None,
        }],
        provider_fields: None,
    });

    assert_eq!(log.invalid_images_replaced(), 1);
    match &log.as_slice()[0].content[0] {
        ContentBlock::ToolResult {
            tool_use_id,
            content,
            is_error,
            ..
        } => {
            assert_eq!(tool_use_id, "call_1");
            assert!(is_error);
            assert!(matches!(
                content[0],
                crate::conversation::ToolResultContent::HarnessNote { .. }
            ));
        }
        other => panic!("expected ToolResult, got {other:?}"),
    }
}

/// A correctly-labeled image, and one whose bytes this build simply can't identify, both have
/// to survive: the second may be a format the provider accepts and we don't decode.
#[test]
fn materialization_leaves_valid_and_unidentifiable_images_alone() {
    let mut log = Conversation::new();
    log.append(Message {
        role: Role::User,
        content: vec![
            image_block(base64_of(image::ImageFormat::Png), "image/png"),
            image_block("BASE64DATA".to_string(), "image/png"),
        ],
        provider_fields: None,
    });

    assert_eq!(log.invalid_images_replaced(), 0);
    assert!(
        log.as_slice()[0]
            .content
            .iter()
            .all(|block| matches!(block, ContentBlock::Image { .. }))
    );
}

/// The repair lives in materialization, not in a one-shot pass, precisely so a later rebuild
/// can't quietly put the refused bytes back.
#[test]
fn materialization_repair_survives_a_later_rebuild() {
    let mut log = Conversation::new();
    log.append(Message::user("turn one"));
    log.append(Message::assistant_text("answer one"));
    log.append(Message {
        role: Role::User,
        content: vec![image_block(
            base64_of(image::ImageFormat::Jpeg),
            "image/png",
        )],
        provider_fields: None,
    });
    log.append(Message::assistant_text("answer two"));

    // Any operation that re-derives the view from the event log.
    assert!(log.rewind(1).is_some());

    assert!(
        log.iter()
            .flat_map(|message| message.content.iter())
            .all(|block| !matches!(block, ContentBlock::Image { .. })),
        "the mislabeled image must not come back"
    );
}

#[test]
fn rewind_drops_whole_turns_and_snaps_to_a_user_boundary() {
    let mut log = Conversation::new();
    log.append(Message::user("turn one"));
    log.append(Message::assistant_text("answer one"));
    log.append(Message::user("turn two"));
    log.append(assistant_with_tool_use("call_1"));
    log.append(user_with_tool_result("call_1"));
    log.append(Message::assistant_text("answer two"));

    assert!(log.rewind(1).is_some());

    let view = log.as_slice();
    assert_eq!(
        view.len(),
        2,
        "the whole second turn goes, results included"
    );
    assert_eq!(view[0].text_content(), "turn one");
    assert_eq!(view[1].text_content(), "answer one");
    assert!(
        orphan_positions(&replay(log.events().iter()).placed).is_empty(),
        "the cut must not separate a tool_use from its tool_result"
    );
}

/// A nudge is a user-role message the loop writes inside the model's turn, so it must not be
/// where a rewind cuts or a turn label starts; a tool round's envelope never was. Both stay
/// prompts to the model, which is what a compaction splits on.
#[test]
fn a_nudge_continues_the_turn_it_answers() {
    let checklist_nudge = Message::nudge_message(
        NudgeKind::Checklist,
        "[Checklist: items are still open, so this turn is not over.]\n\nOpen:\n",
    );
    let thinking_nudge = Message::nudge_message(NudgeKind::VisibleReply, THINKING_ONLY_NUDGE);
    for nudge in [&checklist_nudge, &thinking_nudge] {
        assert!(nudge.is_nudge());
        assert!(nudge.is_prompt(), "the model has it to answer");
        assert!(!nudge.opens_turn());
    }
    let envelope = user_with_tool_result("call_1");
    assert!(envelope.carries_tool_results() && !envelope.is_prompt());
    assert!(!envelope.opens_turn() && !envelope.is_nudge());
    let typed = Message::user("[Checklist: the user's own words, were they ever first]");
    assert!(
        !typed.is_nudge(),
        "words alone are never a nudge, whatever they open with"
    );
    let mut ridden = checklist_nudge.clone();
    ridden.content.push(ContentBlock::Text {
        text: "[Message from a client, arrived now]\nstop".to_string(),
        provider_fields: None,
    });
    assert!(
        ridden.is_nudge(),
        "an item riding behind the block leaves it a nudge"
    );

    let mut log = Conversation::new();
    log.append(Message::user("turn one"));
    log.append(Message::assistant_text("answer one"));
    log.append(Message::user("plan and do it"));
    log.append(Message::assistant_text("I have planned it."));
    log.append(checklist_nudge);
    log.append(assistant_with_tool_use("call_1"));
    log.append(user_with_tool_result("call_1"));
    log.append(Message::assistant_text("Done."));
    assert!(
        !log.ends_on_a_turn_opening(),
        "the turn was answered before the nudge"
    );

    assert!(log.rewind(1).is_some());
    let view = log.as_slice();
    assert_eq!(view.len(), 2, "the whole nudged turn goes: {view:?}");
    assert_eq!(view[1].text_content(), "answer one");
}

/// A summary heading the view is no turn and is never taken: a rewind past every turn after
/// it answers nothing to drop rather than emptying the context. The rounds a compaction kept
/// from inside a turn are the rest of that turn and count as one.
#[test]
fn a_rewind_never_takes_the_summary_heading_the_view() {
    let compacted = |after: Vec<Message>| {
        Conversation::from_events(
            [
                Event::Append(Message::user("old turn")),
                Event::CompactBoundary {
                    summary: Message::user("summary"),
                    replaced_count: 1,
                    record: CompactionRecord::for_test(),
                    loaded_tools_snapshot: Default::default(),
                    checklist_snapshot: Default::default(),
                },
            ]
            .into_iter()
            .chain(after.into_iter().map(Event::Append))
            .collect(),
        )
    };
    let texts = |log: &Conversation| -> Vec<String> {
        log.as_slice().iter().map(Message::text_content).collect()
    };

    assert!(compacted(Vec::new()).rewind(1).is_none());

    let mut log = compacted(vec![
        Message::user("new turn"),
        Message::assistant_text("new answer"),
    ]);
    assert!(log.rewind(2).is_none(), "one turn follows the summary");
    assert!(log.rewind(1).is_some());
    assert_eq!(texts(&log), ["summary"]);
    assert!(log.rewind(1).is_none());

    let mut log = compacted(vec![
        assistant_with_tool_use("call_1"),
        user_with_tool_result("call_1"),
        Message::assistant_text("kept answer"),
        Message::user("new turn"),
        Message::assistant_text("new answer"),
    ]);
    assert!(log.rewind(3).is_none());
    assert!(log.rewind(2).is_some(), "the kept rounds count as a turn");
    assert_eq!(texts(&log), ["summary"]);
}

/// A repair that puts nothing back spans the events from the earliest one a dropped message
/// stood for to its own. A repair's replacement stands for the message it replaced, position
/// by position, so a cut at the second of them leaves the first's event out. A summary stands
/// for everything it replaced, so a repair that takes it takes the turns before it too, and
/// counts it as a turn. A prompt taken back and appended again with a message joined to it is
/// marked as such, and stands for the prompt it took the place of; a summary taken back so
/// spans the repair alone, the turns before it staying where they are.
#[test]
fn a_rewind_spans_the_events_its_dropped_messages_stood_for() {
    let stamped = |log: &Conversation| -> Vec<(usize, Event)> {
        log.events().iter().cloned().enumerate().collect()
    };
    let rewind = |first, until, at, turns, rejoined| Rewind {
        first,
        until,
        at,
        turns,
        rejoined,
    };
    let mut log = Conversation::new();
    log.append(Message::user("turn one"));
    log.append(Message::assistant_text("answer one"));
    log.append(Message::user("turn two"));
    log.append(assistant_with_tool_use("call_1"));
    log.append(user_with_tool_result("call_1"));
    log.replace_tail(4, vec![
        Message::assistant_text("answer one"),
        Message::user("turn two"),
        assistant_with_tool_use("call_1"),
        user_with_tool_result("call_1"),
    ]);
    log.append(Message::assistant_text("answer two"));
    assert!(log.rewind(1).is_some());
    assert_eq!(rewinds(&stamped(&log)), vec![rewind(2, 7, 7, 1, false)]);

    let mut compacted = Conversation::from_events(vec![
        Event::Append(Message::user("old turn")),
        Event::CompactBoundary {
            summary: Message::user("summary"),
            replaced_count: 1,
            record: CompactionRecord::for_test(),
            loaded_tools_snapshot: Default::default(),
            checklist_snapshot: Default::default(),
        },
        Event::Append(Message::user("new turn")),
        Event::Append(Message::assistant_text("new answer")),
    ]);
    compacted.replace_tail(3, Vec::new());
    assert_eq!(rewinds(&stamped(&compacted)), vec![rewind(
        0, 4, 4, 2, false
    )]);

    let mut joined = Conversation::new();
    joined.append(Message::user("turn one"));
    joined.append(Message::assistant_text("answer one"));
    joined.append(Message::user("turn two"));
    joined.replace_tail(1, Vec::new());
    let mut both = Message::user("turn two");
    both.content.push(ContentBlock::Text {
        text: "and this".to_string(),
        provider_fields: None,
    });
    joined.append(both);
    joined.append(Message::assistant_text("answer two"));
    assert!(joined.rewind(1).is_some());
    assert_eq!(rewinds(&stamped(&joined)), vec![
        rewind(2, 3, 3, 1, true),
        rewind(2, 6, 6, 1, false),
    ]);

    let mut steered = Message::user("summary");
    steered.content.push(ContentBlock::Text {
        text: "and this".to_string(),
        provider_fields: None,
    });
    let summary_joined = Conversation::from_events(vec![
        Event::Append(Message::user("old turn")),
        Event::CompactBoundary {
            summary: Message::user("summary"),
            replaced_count: 1,
            record: CompactionRecord::for_test(),
            loaded_tools_snapshot: Default::default(),
            checklist_snapshot: Default::default(),
        },
        Event::Repair {
            replaced_count: 1,
            messages: Vec::new(),
        },
        Event::Append(steered),
    ]);
    assert_eq!(rewinds(&stamped(&summary_joined)), vec![rewind(
        2, 2, 2, 1, true
    )]);
}

/// Items an interrupt joins onto a lone summary leave the summary standing for its boundary:
/// the checklist the boundary recorded is still the baseline, and the log's reader still sees
/// the compaction.
#[test]
fn a_summary_something_joined_still_stands_for_its_boundary() {
    let mut checklist = crate::checklist::ChecklistState::default();
    checklist.add(vec![crate::checklist::NewItem {
        text: "keep going".to_string(),
        status: crate::checklist::ChecklistStatus::Pending,
    }]);
    let mut steered = Message::user("summary");
    steered.content.push(ContentBlock::Text {
        text: "and this".to_string(),
        provider_fields: None,
    });
    let events = vec![
        Event::Append(Message::user("old turn")),
        Event::CompactBoundary {
            summary: Message::user("summary"),
            replaced_count: 1,
            record: CompactionRecord::for_test(),
            loaded_tools_snapshot: Default::default(),
            checklist_snapshot: checklist.clone(),
        },
        Event::Repair {
            replaced_count: 1,
            messages: Vec::new(),
        },
        Event::Append(steered),
    ];
    let conversation = Conversation::from_events(events.clone());
    assert_eq!(conversation.checklist_baseline().0, checklist);
    let stamped: Vec<(usize, Event)> = events.into_iter().enumerate().collect();
    let view = materialize_annotated(&stamped);
    assert!(
        view.markers[0].is_some(),
        "the compaction left the log's view"
    );
}

/// A message joined in memory onto a lone summary, the summary taken back and appended again
/// with more, reads as a replay of the same log does: the summary still heads the view, with the
/// checklist its boundary recorded, and a rewind counts the turns alike.
#[test]
fn a_summary_joined_in_memory_reads_as_the_log_replays() {
    let mut checklist = crate::checklist::ChecklistState::default();
    checklist.add(vec![crate::checklist::NewItem {
        text: "keep going".to_string(),
        status: crate::checklist::ChecklistStatus::Pending,
    }]);
    let mut conversation = Conversation::new();
    conversation.append(Message::user("old turn"));
    conversation.append(Message::assistant_text("old answer"));
    conversation.replace_for_compaction(
        Message::user("summary"),
        Vec::new(),
        Default::default(),
        checklist.clone(),
        CompactionRecord::for_test(),
    );
    let mut joined = Message::user("summary");
    joined.content.push(ContentBlock::Text {
        text: "and this".to_string(),
        provider_fields: None,
    });
    conversation.replace_tail(1, Vec::new());
    conversation.append(joined);

    let replayed = Conversation::from_events(conversation.events().to_vec());
    assert_eq!(conversation.as_slice(), replayed.as_slice(), "one view");
    assert_eq!(
        replayed.checklist_baseline().0,
        checklist,
        "precondition: a replay keeps the boundary's list"
    );
    assert_eq!(
        conversation.checklist_baseline().0,
        checklist,
        "memory keeps the boundary's list"
    );
    assert_eq!(
        conversation.turns(),
        replayed.turns(),
        "a rewind counts alike"
    );
}

#[test]
fn rewind_past_the_start_returns_none() {
    let mut log = Conversation::new();
    log.append(Message::user("only turn"));
    log.append(Message::assistant_text("answer"));

    assert!(log.rewind(2).is_none(), "only one turn exists");
    assert!(log.rewind(0).is_none());
    assert_eq!(log.len(), 2, "a refused rewind leaves the log alone");
}

#[test]
fn rewind_all_turns_empties_the_view() {
    let mut log = Conversation::new();
    log.append(Message::user("turn one"));
    log.append(Message::assistant_text("answer one"));
    log.append(Message::user("turn two"));
    log.append(Message::assistant_text("answer two"));

    assert!(log.rewind(2).is_some());
    assert!(log.is_empty());
}

/// A redaction names one image, tail-relative, and the replay puts Meka's note exactly there:
/// an input image by block, a tool result's image by item, and nothing else.
#[test]
fn a_redaction_replaces_the_image_it_names_and_nothing_else() {
    let image = crate::image::ImageSource::Base64 {
        media_type: "image/png".to_string(),
        data: "aGk=".to_string(),
    };
    let mut log = Conversation::new();
    log.append(Message::user_with_images("look", vec![image.clone()]));
    log.append(Message {
        role: Role::User,
        content: vec![ContentBlock::ToolResult {
            tool_use_id: "u1".to_string(),
            content: vec![
                ToolResultContent::ImageCaption {
                    caption: "Image: x.png".to_string(),
                },
                ToolResultContent::Image {
                    source: image.clone(),
                },
            ],
            is_error: false,
            display: None,
        }],
        provider_fields: None,
    });
    log.append(Message::assistant_text("seen"));

    let event = log.redact_images(vec![
        RedactedImage {
            from_end: 3,
            block: 1,
            item: None,
        },
        RedactedImage {
            from_end: 2,
            block: 0,
            item: Some(1),
        },
        // A position naming text, which a stale address could: left alone.
        RedactedImage {
            from_end: 3,
            block: 0,
            item: None,
        },
    ]);
    assert!(matches!(event, Event::Redact { .. }));

    let check = |view: &[Message]| {
        assert!(matches!(&view[0].content[0], ContentBlock::Text { text, .. } if text == "look"));
        assert!(
            matches!(&view[0].content[1], ContentBlock::HarnessNote { note } if note == BUDGET_REDACTION_NOTE),
            "{:?}",
            view[0].content
        );
        match &view[1].content[0] {
            ContentBlock::ToolResult { content, .. } => {
                assert!(
                    matches!(&content[0], ToolResultContent::ImageCaption { caption } if caption == "Image: x.png")
                );
                assert!(
                    matches!(&content[1], ToolResultContent::HarnessNote { note } if note == BUDGET_REDACTION_NOTE)
                );
            }
            other => panic!("expected the tool result, got {other:?}"),
        }
        assert_eq!(view[2].text_content(), "seen");
    };
    check(log.as_slice());
    // And the same from the store's replay of the same events.
    check(Conversation::from_events(log.events().to_vec()).as_slice());
}

/// A compaction after a resume that dropped an orphan replaces the whole view when the store
/// replays it, not the whole view minus one.
///
/// `sanitize_orphans` shortens the log in memory only, so the `replaced_count` a compaction
/// then records is one short of what the store holds. Truncating by it would leave the session's
/// first message standing above the summary on every later turn, and each compaction after a
/// dropped orphan would widen the gap by one.
#[test]
fn a_compaction_after_an_orphan_dropping_resume_replaces_the_whole_view() {
    // What the store holds: a crash left a tool call without its result.
    let stored = vec![
        Event::Append(Message::user("first")),
        Event::Append(Message::assistant_text("second")),
        Event::Append(assistant_with_tool_use("u1")),
    ];
    // The resume drops the orphan in memory, then the session compacts.
    let mut resumed = Conversation::from_events(stored.clone());
    assert_eq!(resumed.sanitize_orphans().len(), 1);
    resumed.replace_for_compaction(
        Message::assistant_text("summary"),
        Vec::new(),
        Default::default(),
        Default::default(),
        CompactionRecord::for_test(),
    );
    let boundary = resumed
        .events()
        .last()
        .cloned()
        .expect("the boundary was recorded");
    // The next resume replays the store, which still has the orphan.
    let mut replayed = stored;
    replayed.push(boundary);
    let view = Conversation::from_events(replayed);
    assert_eq!(
        view.as_slice()
            .iter()
            .map(|message| message.text_content())
            .collect::<Vec<_>>(),
        vec!["summary".to_string()],
        "nothing from before the boundary may survive it"
    );
}

#[test]
fn message_log_sanitize_orphans_drops_unmatched_tool_use() {
    let mut log = Conversation::new();
    log.append(Message::user("hello"));
    log.append(assistant_with_tool_use("u1"));
    // No matching tool_result follows; the assistant message is orphaned.

    let dropped = log.sanitize_orphans();
    assert_eq!(dropped.len(), 1);
    assert_eq!(log.len(), 1);
    assert_eq!(log.as_slice()[0].text_content(), "hello");
}

#[test]
fn message_log_sanitize_orphans_drops_truncated_multi_tool_use_tail() {
    // Reproduces the real corruption shape: a model response truncated at `max_tokens` while
    // emitting tools, persisted as a trailing assistant message with leading text plus several
    // `tool_use` blocks and no following `tool_result`. Anthropic rejects this on the next turn
    // ("tool_use ids were found without tool_result blocks"); sanitize must drop the whole
    // message regardless of the leading text or the number of tool_use blocks.
    let mut log = Conversation::new();
    log.append(Message::user("read the diff and explain it"));
    log.append(Message {
        role: Role::Assistant,
        content: vec![
            ContentBlock::Text {
                text: "I'll check the uncommitted changes.".to_string(),
                provider_fields: None,
            },
            ContentBlock::ToolUse {
                id: "u1".to_string(),
                name: "shell_execute".to_string(),
                input: serde_json::json!({"command": "git diff"}),
                unparsed: None,
                provider_fields: None,
            },
            ContentBlock::ToolUse {
                id: "u2".to_string(),
                name: "scratchpad_read".to_string(),
                input: serde_json::json!({"name": "tool_1_output"}),
                unparsed: None,
                provider_fields: None,
            },
        ],
        provider_fields: None,
    });

    let dropped = log.sanitize_orphans();
    assert_eq!(dropped.len(), 1);
    assert_eq!(log.len(), 1);
    assert_eq!(
        log.as_slice()[0].text_content(),
        "read the diff and explain it"
    );
    // Idempotent: a second pass on the now-clean log is a no-op.
    assert!(log.sanitize_orphans().is_empty());
}

#[test]
fn message_log_sanitize_orphans_preserves_matched_tool_use() {
    let mut log = Conversation::new();
    log.append(Message::user("ask"));
    log.append(assistant_with_tool_use("u1"));
    log.append(user_with_tool_result("u1"));

    let dropped = log.sanitize_orphans();
    assert!(dropped.is_empty());
    assert_eq!(log.len(), 3);
}

#[test]
fn message_log_clone_independent() {
    let mut log = Conversation::new();
    log.append(Message::user("original"));
    let mut cloned = log.clone();
    cloned.append(Message::user("only-in-clone"));

    assert_eq!(log.len(), 1);
    assert_eq!(cloned.len(), 2);
}

#[test]
fn message_log_into_iter_for_ref() {
    let mut log = Conversation::new();
    log.append(Message::user("a"));
    log.append(Message::user("b"));
    let texts: Vec<String> = (&log).into_iter().map(|m| m.text_content()).collect();
    assert_eq!(texts, vec!["a", "b"]);
}

#[test]
fn events_are_append_only_after_compaction() {
    // After replace_for_compaction, the prior Append events MUST still be present in the events
    // log, even though the materialized view has truncated them. This is the structural
    // invariant: events in the log only ever grow.
    let mut log = Conversation::new();
    log.append(Message::user("m1"));
    log.append(Message::assistant_text("m2"));
    log.append(Message::user("m3"));
    let pre_event_count = log.events().len();

    log.replace_for_compaction(
        Message::user("[summary]"),
        vec![Message::user("tail")],
        Default::default(),
        Default::default(),
        CompactionRecord::for_test(),
    );

    let post_event_count = log.events().len();
    // pre + 1 boundary + 1 tail Append = pre + 2.
    assert_eq!(post_event_count, pre_event_count + 2);
    // The original three Append events are still there.
    let append_count = log
        .events()
        .iter()
        .filter(|e| matches!(e, Event::Append(_)))
        .count();
    assert_eq!(append_count, pre_event_count + 1); // 3 + 1 tail
}

#[test]
fn materialize_with_compact_boundary() {
    let mut log = Conversation::new();
    for i in 1..=5 {
        log.append(Message::user(format!("m{i}")));
    }
    log.replace_for_compaction(
        Message::user("[summary]"),
        vec![Message::assistant_text("kept-1"), Message::user("kept-2")],
        Default::default(),
        Default::default(),
        CompactionRecord::for_test(),
    );

    let view = log.as_slice();
    assert_eq!(view.len(), 3);
    assert_eq!(view[0].text_content(), "[summary]");
    assert_eq!(view[1].text_content(), "kept-1");
    assert_eq!(view[2].text_content(), "kept-2");
}

#[test]
fn pop_unsaved_only_removes_trailing_append() {
    // After a CompactBoundary, the next legal call is `append`. A failed-save rollback after
    // that should remove the failed append, not the boundary.
    let mut log = Conversation::new();
    log.append(Message::user("pre"));
    log.replace_for_compaction(
        Message::user("[summary]"),
        Vec::new(),
        Default::default(),
        Default::default(),
        CompactionRecord::for_test(),
    );
    log.append(Message::user("post-comp"));

    let popped = log.pop_unsaved();
    assert!(popped.is_some());
    assert_eq!(popped.unwrap().text_content(), "post-comp");

    // Boundary's summary survives.
    assert_eq!(log.len(), 1);
    assert_eq!(log.as_slice()[0].text_content(), "[summary]");

    // Calling pop_unsaved again must NOT eat the boundary.
    assert!(log.pop_unsaved().is_none());
    assert_eq!(log.len(), 1);
}

#[test]
fn from_vec_produces_append_events() {
    let log = Conversation::from_vec(vec![Message::user("a"), Message::assistant_text("b")]);
    assert_eq!(log.events().len(), 2);
    assert!(log.events().iter().all(|e| matches!(e, Event::Append(_))));
}

fn record(
    trigger: CompactionTrigger,
    source: CompactionSource,
    memories: &[&str],
    kept_recent: bool,
) -> CompactionRecord {
    CompactionRecord {
        trigger,
        source,
        memories_written: memories.iter().map(|name| name.to_string()).collect(),
        kept_recent,
        person_keeps_recent: None,
        written_summary: String::new(),
        checkpoint: Vec::new(),
        summarizer: Vec::new(),
    }
}

/// A turn that ran a compaction alone ends as its last reply stopped, the summarizer's ahead of
/// the checkpoint's, except that a round that stopped for its calls ended on nothing left to
/// run, since the compaction ran them; a reply that recorded no stop ended as an answer. What
/// the provider said of a stop that left that reply unfinished is the turn's to say.
#[test]
fn a_compaction_turn_ends_as_its_last_reply_stopped() {
    let replied = |reason: Option<StopReason>| RecordedMessage {
        message: Message::assistant_text("words"),
        reply: Some(ReplyRecord {
            stop: reason.map(|reason| Stop {
                explanation: Some(format!("why {reason}")),
                ..Stop::of(reason)
            }),
            cut: None,
            model: None,
            profile: None,
            usage: None,
            provider_fields: None,
        }),
    };
    let mut compaction = record(
        CompactionTrigger::Manual,
        CompactionSource::Checkpoint,
        &[],
        true,
    );
    assert_eq!(compaction.last_stop(), StopReason::EndTurn);
    assert_eq!(compaction.last_stop_explanation(), None);
    compaction.checkpoint = vec![
        replied(Some(StopReason::MaxTokens)),
        replied(Some(StopReason::ToolUse)),
    ];
    assert_eq!(compaction.last_stop(), StopReason::EndTurn);
    assert_eq!(compaction.last_stop_explanation(), None);
    compaction.summarizer = vec![replied(Some(StopReason::Refusal))];
    assert_eq!(compaction.last_stop(), StopReason::Refusal);
    assert_eq!(compaction.last_stop_explanation(), Some("why refusal"));
    compaction.summarizer = vec![replied(None)];
    assert_eq!(compaction.last_stop(), StopReason::EndTurn);
    assert_eq!(compaction.last_stop_explanation(), None);
}

/// The note names what the checkpoint wrote, because a memory is durable and instance-scoped:
/// notes accumulating unmentioned under an event called a compaction is the surprise this
/// reporting exists to prevent.
#[test]
fn compaction_note_names_memories_written() {
    let line = record(
        CompactionTrigger::Manual,
        CompactionSource::Checkpoint,
        &["deploy-quirks", "rate-limits"],
        true,
    )
    .note();
    assert_eq!(
        line,
        "Compacted the conversation on user request. Wrote 2 memories: deploy-quirks, \
             rate-limits."
    );
}

/// Each trigger has its own sentence, and the ordinary case adds nothing to it.
#[test]
fn compaction_note_says_what_set_the_compaction_going() {
    let note = |trigger| record(trigger, CompactionSource::Checkpoint, &[], true).note();
    assert_eq!(
        note(CompactionTrigger::Reactive),
        "Autocompacted the conversation after context usage crossed the ceiling."
    );
    assert_eq!(
        note(CompactionTrigger::Proactive),
        "Autocompacted the conversation ahead of a turn that would have crossed the ceiling."
    );
    assert_eq!(
        note(CompactionTrigger::Requested),
        "The agent compacted the conversation."
    );
    assert_eq!(
        note(CompactionTrigger::Emergency),
        "Compacted the conversation after the provider rejected the request as too large."
    );
    assert_eq!(
        note(CompactionTrigger::Retention),
        "Autocompacted the conversation to summarize turns older than the retention window."
    );
}

/// Both departures from the ordinary case are named. A user comparing one compaction against
/// another needs to know the summary was not the one the agent chose to write.
#[test]
fn compaction_note_reports_a_fallback_and_a_discarded_tail() {
    let line = record(
        CompactionTrigger::Emergency,
        CompactionSource::Summarizer,
        &[],
        false,
    )
    .note();
    assert_eq!(
        line,
        "Compacted the conversation after the provider rejected the request as too large. No \
             recent turns were kept. Written by the standalone summarizer."
    );
}

/// A compaction a person asks for keeps no tail unless asked, so keeping none when they asked
/// for none is no departure, and keeping none when they asked for a tail is, as it is for a
/// person's compaction that recorded no answer. The answer survives the row.
#[test]
fn a_person_s_compaction_says_it_kept_no_tail_only_when_they_asked_for_one() {
    let asked = |person_keeps_recent: Option<bool>| CompactionRecord {
        person_keeps_recent,
        ..record(
            CompactionTrigger::Manual,
            CompactionSource::Checkpoint,
            &[],
            false,
        )
    };
    let unasked = asked(Some(false));
    assert!(
        unasked.departures().is_empty(),
        "{:?}",
        unasked.departures()
    );
    assert_eq!(
        unasked.note(),
        "Compacted the conversation on user request."
    );
    for answer in [Some(true), None] {
        assert_eq!(
            asked(answer).departures(),
            ["No recent turns were kept."],
            "{answer:?}"
        );
    }

    let boundary = |record: CompactionRecord| Event::CompactBoundary {
        summary: Message::user("summary"),
        replaced_count: 2,
        loaded_tools_snapshot: Default::default(),
        checklist_snapshot: Default::default(),
        record,
    };
    let encoded = serde_json::to_value(boundary(unasked.clone())).expect("encodes");
    assert_eq!(encoded["CompactBoundary"]["person_keeps_recent"], false);
    let Event::CompactBoundary { record, .. } = serde_json::from_value(encoded).expect("decodes")
    else {
        panic!("a boundary decodes as one");
    };
    assert_eq!(record, unasked);
    let unrecorded = serde_json::to_value(boundary(asked(None))).expect("encodes");
    assert!(
        unrecorded["CompactBoundary"]
            .get("person_keeps_recent")
            .is_none(),
        "{unrecorded}"
    );
}

/// The record is four keys beside the boundary's own, which is the shape the migration module
/// writes too, and each spelling is the one the value enums name.
#[test]
fn a_boundary_carries_its_record_as_flat_keys() {
    let event = Event::CompactBoundary {
        summary: Message::user("summary"),
        replaced_count: 2,
        loaded_tools_snapshot: Default::default(),
        checklist_snapshot: Default::default(),
        record: CompactionRecord {
            trigger: CompactionTrigger::Requested,
            source: CompactionSource::Summarizer,
            memories_written: vec!["notes".to_string()],
            kept_recent: false,
            person_keeps_recent: None,
            written_summary: "what was done".to_string(),
            checkpoint: Vec::new(),
            summarizer: Vec::new(),
        },
    };
    let encoded = serde_json::to_value(&event).expect("encodes");
    let boundary = &encoded["CompactBoundary"];
    assert_eq!(boundary["trigger"], "requested");
    assert_eq!(boundary["source"], "summarizer");
    assert_eq!(boundary["memories_written"], serde_json::json!(["notes"]));
    assert_eq!(boundary["kept_recent"], false);
    assert_eq!(boundary["written_summary"], "what was done");
    assert_eq!(
        boundary["summary"]["role"], "user",
        "the message keeps its own key"
    );
    let decoded: Event = serde_json::from_value(encoded).expect("decodes");
    let Event::CompactBoundary { record, .. } = decoded else {
        panic!("a boundary decodes as one");
    };
    assert_eq!(record.trigger, CompactionTrigger::Requested);
    assert_eq!(record.source, CompactionSource::Summarizer);
    assert!(
        serde_json::from_str::<Event>(
            r#"{"CompactBoundary":{"summary":{"role":"user","content":[]},"replaced_count":1,"loaded_tools_snapshot":[],"checklist_snapshot":{"next_id":1,"items":[]}}}"#
        )
        .is_err(),
        "a boundary without its record is not one this build reads; the migration writes it"
    );
}

#[test]
fn event_serializes_round_trip() {
    // Serialize one of each event variant and round-trip through JSON.
    let append = Event::Append(Message::user("hi"));
    let json = serde_json::to_string(&append).expect("serialize append");
    let back: Event = serde_json::from_str(&json).expect("deserialize append");
    match back {
        Event::Append(m) => assert_eq!(m.text_content(), "hi"),
        _ => panic!("wrong variant"),
    }

    let snapshot: std::collections::BTreeSet<String> =
        ["mcp__notion__fetch".to_string()].into_iter().collect();
    let boundary = Event::CompactBoundary {
        summary: Message::user("[summary]"),
        replaced_count: 5,
        record: crate::conversation::CompactionRecord::for_test(),
        loaded_tools_snapshot: snapshot,
        checklist_snapshot: Default::default(),
    };
    let json = serde_json::to_string(&boundary).expect("serialize boundary");
    let back: Event = serde_json::from_str(&json).expect("deserialize boundary");
    match back {
        Event::CompactBoundary {
            replaced_count,
            loaded_tools_snapshot,
            ..
        } => {
            assert_eq!(replaced_count, 5);
            assert!(loaded_tools_snapshot.contains("mcp__notion__fetch"));
        }
        _ => panic!("wrong variant"),
    }
}

#[test]
fn sanitize_orphans_does_not_touch_compact_boundary() {
    let mut log = Conversation::new();
    log.append(Message::user("u1"));
    log.append(Message::assistant_text("a1"));
    log.replace_for_compaction(
        Message::user("[summary]"),
        Vec::new(),
        Default::default(),
        Default::default(),
        CompactionRecord::for_test(),
    );
    // Synthetic summary is a plain user message; sanitize must leave it.
    log.sanitize_orphans();
    assert_eq!(log.len(), 1);
    assert_eq!(log.as_slice()[0].text_content(), "[summary]");
}

/// One spelling per retention on every surface: `name()` round-trips through `FromStr`,
/// `Display` and serde, and anything else is refused naming what would have been accepted.
#[test]
fn every_retention_round_trips_through_its_one_spelling_and_no_other() {
    for retention in PromptRetention::ALL {
        assert_eq!(retention.name().parse::<PromptRetention>(), Ok(retention));
        assert_eq!(retention.to_string(), retention.name());
        let json = serde_json::to_string(&retention).expect("serialize");
        assert_eq!(json, format!("\"{}\"", retention.name()));
        assert_eq!(
            serde_json::from_str::<PromptRetention>(&json).expect("deserialize"),
            retention
        );
        assert!(
            retention
                .name()
                .to_uppercase()
                .parse::<PromptRetention>()
                .is_err(),
            "{} must be the only spelling of {retention}",
            retention.name()
        );
    }
    let refusal = "drop"
        .parse::<PromptRetention>()
        .expect_err("not a retention");
    assert!(
        refusal.contains("keep, withdraw"),
        "the refusal lists what would have been accepted: {refusal}"
    );
}

/// One spelling per change line's kind, per nudge kind and per role, the one the store and
/// archives already hold, and no other.
#[test]
fn every_change_line_kind_nudge_kind_and_role_has_its_one_spelling() {
    crate::text::assert_one_spelling(
        &ChangeKind::ALL,
        &["kept", "removed", "added"],
        "changed",
        "kept, removed, added",
    );
    crate::text::assert_one_spelling(
        &NudgeKind::ALL,
        &["visible_reply", "checklist"],
        "visibleReply",
        "visible_reply, checklist",
    );
    crate::text::assert_one_spelling(
        &Role::ALL,
        &["user", "assistant"],
        "system",
        "user, assistant",
    );
}

fn user_msg(text: &str) -> crate::conversation::Message {
    crate::conversation::Message::user(text)
}

fn assistant_text(text: &str) -> crate::conversation::Message {
    crate::conversation::Message::assistant_text(text)
}

fn assistant_tool_use(id: &str, name: &str) -> crate::conversation::Message {
    crate::conversation::Message {
        role: crate::conversation::Role::Assistant,
        content: vec![crate::conversation::ContentBlock::ToolUse {
            id: id.to_string(),
            name: name.to_string(),
            input: serde_json::json!({}),
            unparsed: None,
            provider_fields: None,
        }],
        provider_fields: None,
    }
}

fn tool_result(tool_use_id: &str) -> crate::conversation::Message {
    crate::conversation::Message {
        role: crate::conversation::Role::User,
        content: vec![crate::conversation::ContentBlock::ToolResult {
            tool_use_id: tool_use_id.to_string(),
            content: vec![crate::conversation::ToolResultContent::Text {
                text: "ok".to_string(),
            }],
            is_error: false,
            display: None,
        }],
        provider_fields: None,
    }
}

fn build_log(messages: Vec<crate::conversation::Message>) -> crate::conversation::Conversation {
    crate::conversation::Conversation::from_vec(messages)
}

#[test]
fn validate_valid_chain() {
    let mut log = build_log(vec![
        user_msg("hello"),
        assistant_tool_use("c1", "file_read"),
        tool_result("c1"),
        assistant_text("done"),
    ]);
    let dropped = log.sanitize_orphans();
    assert!(dropped.is_empty());
    assert_eq!(log.len(), 4);
}

#[test]
fn validate_orphaned_tool_use_dropped() {
    let mut log = build_log(vec![
        user_msg("hello"),
        assistant_tool_use("c1", "file_read"),
        // Missing tool_result for c1
        assistant_text("done"),
    ]);
    let dropped = log.sanitize_orphans();
    assert_eq!(dropped.len(), 1);
    assert_eq!(log.len(), 2);
    let view = log.as_slice();
    assert_eq!(view[0].role, crate::conversation::Role::User);
    assert_eq!(view[1].role, crate::conversation::Role::Assistant);
    assert_eq!(view[1].text_content(), "done");
}

#[test]
fn validate_orphaned_at_end() {
    let mut log = build_log(vec![
        user_msg("hello"),
        assistant_tool_use("c1", "file_read"),
    ]);
    log.sanitize_orphans();
    assert_eq!(log.len(), 1);
    assert_eq!(log.as_slice()[0].text_content(), "hello");
}

#[test]
fn validate_mismatched_ids() {
    let mut log = build_log(vec![
        user_msg("hello"),
        assistant_tool_use("c1", "file_read"),
        tool_result("c2"), // Wrong ID
    ]);
    log.sanitize_orphans();
    // The assistant message is dropped because c1 has no matching result.
    assert_eq!(log.len(), 2);
}

#[test]
fn validate_text_only_preserved() {
    let mut log = build_log(vec![
        user_msg("hello"),
        assistant_text("hi"),
        user_msg("bye"),
    ]);
    log.sanitize_orphans();
    assert_eq!(log.len(), 3);
}

#[test]
fn validate_multiple_chains() {
    let mut log = build_log(vec![
        user_msg("start"),
        assistant_tool_use("c1", "file_read"),
        tool_result("c1"),
        assistant_tool_use("c2", "file_write"),
        // Missing tool_result for c2
        assistant_text("done"),
    ]);
    log.sanitize_orphans();
    // c2 should be dropped, rest preserved.
    assert_eq!(log.len(), 4);
    assert_eq!(log.as_slice()[3].text_content(), "done");
}

#[test]
fn export_without_compaction_renders_plain_turns() {
    let mut log = crate::conversation::Conversation::new();
    log.append(user_msg("hello"));
    log.append(assistant_text("hi there"));
    let markdown = crate::conversation::format_session_as_markdown(
        uuid::Uuid::nil(),
        log.events().iter().map(|event| (event, None)),
        &std::collections::HashMap::new(),
    );
    assert!(markdown.contains("## User") && markdown.contains("hello"));
    assert!(markdown.contains("## Assistant") && markdown.contains("hi there"));
    // No compaction happened, so no boundary marker.
    assert!(!markdown.contains("Session compaction"));
}

/// Every block a message row can hold, each with whatever it says only when it has something to
/// say, for the tests below that hold a stored shape to what this build writes.
fn every_block() -> Vec<ContentBlock> {
    serde_json::from_value(serde_json::json!([
        {"type": "text", "text": "t", "provider_fields": {"annotations": []}},
        {"type": "refusal", "text": "no", "provider_fields": {"x": 1}},
        {"type": "unrecognized", "parts": [{"kind": "z"}]},
        {"type": "nudge", "kind": "visible_reply", "text": "n"},
        {"type": "harness_note", "note": "h"},
        {"type": "summary", "text": "s"},
        {"type": "turn_context", "text": "c"},
        {"type": "inbox", "item_id": "11111111-1111-4111-8111-111111111111", "class": "steer",
         "source": "bridge", "body": "b", "text": "i"},
        {"type": "scheduled", "schedule_id": "sch", "prompt": "p", "text": "f"},
        {"type": "background_report", "task_ids": ["t1"], "text": "r"},
        {"type": "invocation", "kind": "skill", "name": "n", "directive": "d", "text": "x"},
        {"type": "resource", "uri": "file:///a", "name": "a", "text": "body"},
        {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AA=="}},
        {"type": "image", "source": {"type": "blob", "hash": "h", "media_type": "image/png",
         "size": 1}},
        {"type": "thinking", "parts": [{"kind": "reasoning", "text": "r"}],
         "opaque": {"type": "signed", "signature": "S"}, "provider_fields": {"y": 2}},
        {"type": "thinking", "parts": [{"kind": "summary", "text": "s"}],
         "opaque": {"type": "sealed", "encrypted_content": "E", "id": "rs_1",
                    "origin": "https://chatgpt.com"}},
        {"type": "thinking", "parts": [], "opaque": {"type": "sealed", "encrypted_content": "E",
         "origin": null}},
        {"type": "thinking", "parts": [{"kind": "summary", "text": "s"}],
         "opaque": {"type": "thought_signature", "signature": "G",
                    "origin": "https://generativelanguage.googleapis.com"}},
        {"type": "thinking", "parts": [], "opaque": {"type": "thought_signature", "signature": "G",
         "origin": null}},
        {"type": "thinking", "parts": [{"kind": "reasoning", "text": "v"}],
         "opaque": {"type": "verbatim"}},
        {"type": "redacted_thinking", "data": "D", "provider_fields": {"z": 3}},
        {"type": "tool_use", "id": "c1", "name": "file_read", "input": {"path": "a"},
         "unparsed": {"text": "{", "error": "eof"}, "provider_fields": {"w": 4}},
        {"type": "tool_result", "tool_use_id": "c1", "is_error": false,
         "content": [
            {"type": "text", "text": "ok"},
            {"type": "image", "source": {"type": "base64", "media_type": "image/png",
             "data": "AA=="}},
            {"type": "tool_reference", "tool_name": "file_read"},
            {"type": "harness_note", "note": "n"},
            {"type": "image_caption", "caption": "c"},
            {"type": "large_output", "scratchpad_entry": "e", "size_bytes": 9, "preview": "p"},
         ],
         "display": {
            "exit_code": 0,
            "change": {"added": 1, "removed": 0,
                       "hunks": [[{"kind": "added", "number": 1, "text": "x"}]]},
            "checklist": [{"id": 1, "text": "a", "status": "deferred", "reason": "r",
                           "task": "t"}],
            "background": {"task": "t", "subagent": "11111111-1111-4111-8111-111111111111"},
         }},
    ]))
    .expect("every block, in the shape this build writes")
}

/// A message row's blocks are read only in the shape this build writes them: every key the
/// writer always writes is required, so no reader carries a block another Meka wrote.
#[test]
fn every_key_a_message_row_writes_is_required() {
    assert_eq!(
        crate::conversation::testing::keys_a_decode_fills_in(&every_block()),
        Vec::<String>::new()
    );
    let message = Message {
        role: Role::Assistant,
        content: every_block(),
        provider_fields: serde_json::from_value(serde_json::json!({"phase": "final"}))
            .expect("fields"),
    };
    assert_eq!(
        crate::conversation::testing::keys_a_decode_fills_in(&message),
        Vec::<String>::new()
    );
}

/// An event row is read only in the shape this build writes it, every kind of event included.
#[test]
fn every_key_an_event_row_writes_is_required() {
    let reply = serde_json::json!({
        "stop": {"reason": "end_turn", "word": "end_turn", "explanation": "e",
                 "details": {"a": 1}},
        "cut": "stopped",
        "model": "m",
        "profile": "p",
        "usage": {"input_tokens": 1, "output_tokens": 2, "cache_creation_input_tokens": 3,
                  "cache_read_input_tokens": 4},
        "provider_fields": {"x": 1},
    });
    let recorded = serde_json::json!({
        "role": "assistant",
        "content": [{"type": "text", "text": "kept"}],
        "reply": reply,
    });
    let events: Vec<Event> = serde_json::from_value(serde_json::json!([
        {"Append": {"role": "user", "content": every_block()}},
        {"CompactBoundary": {
            "summary": {"role": "user", "content": [{"type": "summary", "text": "s"}]},
            "replaced_count": 3,
            "loaded_tools_snapshot": ["web_fetch"],
            "checklist_snapshot": {"next_id": 2, "items": [
                {"id": 1, "text": "a", "status": "in_progress"},
            ]},
            "trigger": "manual",
            "source": "checkpoint",
            "memories_written": ["m"],
            "kept_recent": true,
            "person_keeps_recent": false,
            "checkpoint": [recorded.clone()],
            "summarizer": [recorded.clone()],
            "written_summary": "w",
        }},
        {"Repair": {"replaced_count": 1, "messages": [
            {"role": "user", "content": [{"type": "text", "text": "again"}]},
        ]}},
        {"Redact": {"images": [
            {"from_end": 0, "block": 1, "item": null},
            {"from_end": 1, "block": 0, "item": 2},
        ]}},
        {"CompactionFailed": {
            "trigger": "reactive",
            "memories_written": [],
            "checkpoint": [recorded.clone()],
            "summarizer": [recorded],
            "error": {"refusal": "account_login_spent", "account": "a"},
        }},
        {"CompactionFailed": {"trigger": "manual", "memories_written": [], "error": "broke"}},
        "Unsign",
    ]))
    .expect("every event, in the shape this build writes");
    assert_eq!(
        crate::conversation::testing::keys_a_decode_fills_in(&events),
        Vec::<String>::new()
    );
    let reply: ReplyRecord = serde_json::from_value(reply).expect("a reply record");
    assert_eq!(
        crate::conversation::testing::keys_a_decode_fills_in(&reply),
        Vec::<String>::new()
    );
}

/// A result read as one string keeps each tool reference on a line of its own: two loaded tools
/// are two names, not one run together, a name beside words is set apart from them on either
/// side, and nothing leads or trails the text. A note keeps its blank line whatever precedes it.
#[test]
fn a_tool_reference_reads_on_a_line_of_its_own() {
    let reference = |tool_name: &str| ToolResultContent::ToolReference {
        tool_name: tool_name.to_string(),
    };
    let text = |text: &str| ToolResultContent::Text {
        text: text.to_string(),
    };
    let read = |content: &[ToolResultContent]| ContentBlock::tool_result_text_content(content);

    assert_eq!(
        read(&[
            reference("mcp__ops__convert_currency"),
            reference("mcp__ops__lookup_order"),
        ]),
        "mcp__ops__convert_currency\nmcp__ops__lookup_order"
    );
    assert_eq!(
        read(&[text("loaded"), reference("mcp__ops__a"), text("and more")]),
        "loaded\nmcp__ops__a\nand more"
    );
    assert_eq!(
        read(&[text("ends in a line\n"), reference("mcp__ops__a")]),
        "ends in a line\nmcp__ops__a"
    );
    assert_eq!(read(&[reference("mcp__ops__a")]), "mcp__ops__a");
    let noted = read(&[reference("mcp__ops__a"), ToolResultContent::HarnessNote {
        note: "a note".to_string(),
    }]);
    assert!(
        noted.starts_with("mcp__ops__a\n\n") && !noted.starts_with("mcp__ops__a\n\n\n"),
        "{noted:?}"
    );
    assert_eq!(
        read(&[text("a"), text("b")]),
        "ab",
        "words stay as they are"
    );
}
