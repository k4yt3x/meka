use std::sync::Arc;

use meka_agent::{
    Agent,
    testing::{
        AwaitFinished, EnqueueWhileRunning, GatedFixture, a_stalled_answer, agent_for_test,
        agent_that_compacts_for_test, agent_with_registry_for_test, agent_with_session,
        answer_round, background_round, build_test_agent, call, checklist_call_round,
        complete_round, enqueue_later, register_checklist_tools, tool_round,
    },
};
use meka_base::{
    conversation::{Conversation, Event, Message},
    error::Result,
    frontend::Notice,
};
use meka_provider::{
    ToolDefinition,
    mock::{MockEvent, MockProvider, text_round},
};
use meka_store::{LogPage, LogRow, Store, inbox::NewInboxItem};

use super::*;

/// A replayed image draws the picture its page's loader read from the store, by the hash it
/// rests under; one whose bytes were not read stands as its label.
#[test]
fn a_replayed_image_draws_the_picture_read_for_its_page() {
    let mut png = Vec::new();
    image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
        4,
        4,
        image::Rgba([9, 9, 9, 255]),
    ))
    .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
    .expect("encode");
    let picture = crate::render::tui::Picture::from_bytes(&png);
    let message = Message {
        role: Role::User,
        content: vec![ContentBlock::Image {
            source: meka_base::image::ImageSource::Blob {
                hash: "h1".into(),
                media_type: "image/png".into(),
                size: 10,
            },
        }],
        provider_fields: None,
    };
    let mut read = transcript();
    read.set_pictures(std::collections::HashMap::from([(
        "h1".to_string(),
        picture.clone(),
    )]));
    read.load_page_above(page(vec![Event::Append(message.clone())], 1, false));
    assert!(
        matches!(items(&read)[..], [Item::Image(shown)] if *shown == picture),
        "{:?}",
        items(&read)
    );
    let mut unread = transcript();
    unread.load_page_above(page(vec![Event::Append(message)], 1, false));
    assert!(
        matches!(items(&unread)[..], [Item::Image(shown)]
            if *shown == crate::render::tui::Picture::unread()),
        "{:?}",
        items(&unread)
    );
}

/// A replayed prompt runs under the level its turn recorded, and one whose turn the log has
/// no record of is drawn as unrecorded. Live, a prompt runs under the level its turn opened
/// under, as the turn's record says on a replay: one sent ahead of the opening takes it then,
/// and one that joins a running turn, delivered or arriving, takes the running turn's.
#[test]
fn a_prompt_runs_under_the_level_its_turn_recorded() {
    use meka_base::permission::Permission;
    let recorded = Uuid::new_v4();
    let mut replayed = transcript();
    let mut record = closed_turn(recorded, TurnStatus::Succeeded);
    record.permission = Permission::Workspace;
    replayed.set_turn_records(vec![record]);
    replayed.load_page_above(LogPage {
        rows: vec![
            LogRow {
                id: 1,
                turn_id: Some(recorded),
                created_at: String::new(),
                said: None,
                event: Event::Append(Message::user("in a recorded turn")),
                reply: None,
            },
            LogRow {
                id: 2,
                turn_id: None,
                created_at: String::new(),
                said: None,
                event: Event::Append(Message::user("before turns were recorded")),
                reply: None,
            },
        ],
        more: false,
    });
    let ran = |transcript: &Transcript| -> Vec<RanUnder> {
        items(transcript)
            .into_iter()
            .filter_map(|item| match item {
                Item::Prompt { ran_under, .. } => Some(*ran_under),
                _ => None,
            })
            .collect()
    };
    assert_eq!(ran(&replayed), vec![
        RanUnder::Level(Permission::Workspace),
        RanUnder::Unrecorded
    ]);
    let mut live = transcript();
    let pending = |text: &str, inbox_id: Option<Uuid>| Item::Prompt {
        text: text.to_string(),
        class: inbox_id.map(|_| InboxClass::Steer),
        inbox_id,
        delivered: inbox_id.is_none(),
        ran_under: RanUnder::Pending,
    };
    live.push(pending("typed", None));
    let steer = Uuid::new_v4();
    live.push(pending("a steer", Some(steer)));
    live.apply(FrontendEvent::TurnOpened {
        permission: Permission::Workspace,
    });
    assert_eq!(ran(&live), vec![
        RanUnder::Level(Permission::Workspace),
        RanUnder::Pending
    ]);
    live.mark_delivered(&[steer]);
    live.apply(FrontendEvent::MessageAppended {
        message: Message {
            role: Role::User,
            content: vec![ContentBlock::Inbox {
                item_id: None,
                class: Some(InboxClass::Steer),
                source: Some("bridge".to_string()),
                body: "from another client".to_string(),
                text: "from another client".to_string(),
            }],
            provider_fields: None,
        },
        outcomes: Vec::new(),
        late: Vec::new(),
    });
    assert_eq!(
        ran(&live),
        vec![RanUnder::Level(Permission::Workspace); 3],
        "a steer delivered and an item arriving join the running turn"
    );
    live.apply(FrontendEvent::TurnEnded {
        turn_id: Uuid::new_v4(),
        ending: meka_base::turn::TurnEnding::succeeded(
            meka_base::conversation::StopReason::EndTurn,
            meka_base::turn::TurnUsage::default(),
        ),
    });
    let followup = live.push(pending("a followup", None));
    live.send_followup(followup, "a followup".to_string());
    assert_eq!(ran(&live)[3], RanUnder::Pending, "no turn is running");
    live.apply(FrontendEvent::TurnOpened {
        permission: Permission::Read,
    });
    assert_eq!(ran(&live)[3], RanUnder::Level(Permission::Read));
}

fn transcript() -> Transcript {
    Transcript::new(Settings {
        show_session_id_on_create: false,
        turn_end_summary: TurnEndFact::DEFAULT_SUMMARY.to_vec(),
        fold_steps: true,
        expand_streaming_thinking: false,
        prompt_padding: PromptPadding::Full,
    })
}

fn items(transcript: &Transcript) -> Vec<&Item> {
    transcript.drawn().map(|entry| &entry.item).collect()
}

fn page(events: Vec<Event>, first_row: i64, more: bool) -> LogPage {
    LogPage {
        rows: events
            .into_iter()
            .enumerate()
            .map(|(offset, event)| LogRow {
                id: first_row + offset as i64,
                turn_id: None,
                created_at: String::new(),
                said: None,
                event,
                reply: None,
            })
            .collect(),
        more,
    }
}

fn said(words: &str) -> Event {
    Event::Append(Message {
        role: Role::Assistant,
        content: vec![ContentBlock::Text {
            text: words.to_string(),
            provider_fields: None,
        }],
        provider_fields: None,
    })
}

/// Deltas of one answer land in one item, and reasoning that arrives mid-answer never joins
/// it: the answer resumes in an item of its own.
#[test]
fn an_answer_and_its_reasoning_never_share_an_item() {
    let mut transcript = transcript();
    transcript.apply(FrontendEvent::AssistantTextDelta("part ".into()));
    transcript.apply(FrontendEvent::AssistantTextDelta("one".into()));
    transcript.apply(FrontendEvent::ThinkingDelta("second thoughts".into()));
    transcript.apply(FrontendEvent::AssistantTextDelta("part two".into()));
    let shown = items(&transcript);
    assert_eq!(shown.len(), 3, "{shown:?}");
    assert_eq!(shown[0], &Item::Text {
        text: "part one".into(),
        streaming: false,
    });
    assert!(
        matches!(shown[1], Item::Thinking { text, ended: true, .. } if text == "second thoughts")
    );
    assert_eq!(shown[2], &Item::Text {
        text: "part two".into(),
        streaming: true,
    });
}

/// A tool call is one item from the moment the model starts writing it to its result.
#[test]
fn a_tool_call_is_one_item_from_composing_to_its_result() {
    let mut transcript = transcript();
    transcript.apply(FrontendEvent::ToolCallComposing {
        id: "call-1".into(),
        name: "shell_execute".into(),
    });
    transcript.apply(FrontendEvent::ToolCallStarted {
        id: "call-1".into(),
        name: "shell_execute".into(),
        input: serde_json::json!({"command": "ls"}),
        display_summary: Some("ls".into()),
        unparsed: None,
    });
    transcript.apply(FrontendEvent::ToolCallOutputDelta {
        id: "call-1".into(),
        chunk: "a\nb\n".into(),
    });
    transcript.apply(FrontendEvent::ToolCallCompleted {
        id: "call-1".into(),
        name: "shell_execute".into(),
        is_error: false,
        content: vec![ToolResultContent::Text {
            text: "a\nb\n".into(),
        }],
        metadata: None,
        display: None,
    });
    let shown = items(&transcript);
    assert_eq!(shown.len(), 1, "{shown:?}");
    assert!(matches!(
        shown[0],
        Item::ToolCall { state: ToolState::Done { is_error: false }, output, result: Some(result), summary: Some(summary), .. }
            if output == "a\nb\n" && result == "a\nb\n" && summary == "ls"
    ));
}

/// A finished call's row keeps the tail it streamed when its result is a large output, which
/// keeps the opening alone, so the row still ends where the output ended. A row that streamed
/// nothing shows the opening, as a replay does; one closed with a result kept whole shows the
/// result.
#[test]
fn a_large_output_s_row_keeps_the_tail_it_streamed() {
    let large = ToolResultContent::LargeOutput {
        scratchpad_entry: "shell_execute_x_1".into(),
        size_bytes: 200_000,
        preview: "1\n2\n".into(),
    };
    let closed = |streamed: &str, content: Vec<ToolResultContent>| {
        let mut transcript = transcript();
        transcript.apply(FrontendEvent::ToolCallStarted {
            id: "call-1".into(),
            name: "shell_execute".into(),
            input: serde_json::json!({"command": "seq 200000"}),
            display_summary: None,
            unparsed: None,
        });
        if !streamed.is_empty() {
            transcript.apply(FrontendEvent::ToolCallOutputDelta {
                id: "call-1".into(),
                chunk: streamed.into(),
            });
        }
        transcript.apply(FrontendEvent::ToolCallCompleted {
            id: "call-1".into(),
            name: "shell_execute".into(),
            is_error: false,
            content,
            metadata: None,
            display: None,
        });
        match items(&transcript)[0] {
            Item::ToolCall { result, .. } => result.clone(),
            other => panic!("a call: {other:?}"),
        }
    };
    assert_eq!(
        closed("199999\n200000\n", vec![large.clone()]).as_deref(),
        Some("199999\n200000\n")
    );
    assert_eq!(closed("", vec![large]).as_deref(), Some("1\n2\n"));
    assert_eq!(
        closed("streamed\n", vec![ToolResultContent::Text {
            text: "the result\n".into()
        }])
        .as_deref(),
        Some("the result\n")
    );
}

/// The tail a row streamed is the command's own output, so a large output's row that keeps it
/// is led by why Meka ended the command, as the result's text is.
#[test]
fn a_large_output_s_row_is_led_by_why_meka_ended_the_command() {
    let mut transcript = transcript();
    transcript.apply(FrontendEvent::ToolCallStarted {
        id: "call-1".into(),
        name: "shell_execute".into(),
        input: serde_json::json!({"command": "seq 200000; sleep 60"}),
        display_summary: None,
        unparsed: None,
    });
    transcript.apply(FrontendEvent::ToolCallOutputDelta {
        id: "call-1".into(),
        chunk: "199999\n200000\n".into(),
    });
    transcript.apply(FrontendEvent::ToolCallCompleted {
        id: "call-1".into(),
        name: "shell_execute".into(),
        is_error: true,
        content: vec![ToolResultContent::LargeOutput {
            scratchpad_entry: "shell_execute_x_1".into(),
            size_bytes: 200_000,
            preview: "Command timed out after 1500ms\n1\n2\n".into(),
        }],
        metadata: Some(meka_base::frontend::ToolOutputMetadata::CommandExit {
            exit_code: None,
            signal: None,
            reason: Some("Command timed out after 1500ms".into()),
            closing: Some("\n(the pipe was left open)".into()),
        }),
        display: None,
    });
    match items(&transcript)[0] {
        Item::ToolCall { result, .. } => assert_eq!(
            result.as_deref(),
            Some("Command timed out after 1500ms\n199999\n200000\n\n(the pipe was left open)")
        ),
        other => panic!("a call: {other:?}"),
    }
}

/// What is said while a switch to another session is awaited is said of the session being
/// opened, so it outlives the transcript the switch lets go, even when it was drawn first;
/// what was said before the switch was asked for goes with the session left, and a switch
/// that was refused keeps nothing for the next one.
#[test]
fn what_opening_a_session_says_outlives_the_switch_to_it() {
    let warn = |text: &str| Item::Notice {
        level: NoticeLevel::Warn,
        text: text.to_string(),
    };
    let texts = |transcript: &Transcript| -> Vec<String> {
        items(transcript)
            .into_iter()
            .filter_map(|item| match item {
                Item::Notice { text, .. } | Item::Error(text) => Some(text.clone()),
                _ => None,
            })
            .collect()
    };
    let mut transcript = transcript();
    transcript.push(warn("said of the session left"));
    transcript.expect_switch();
    transcript.push(warn("the recorded directory no longer exists"));
    transcript.push(Item::Error("said of the opening too".to_string()));
    transcript.push(Item::Prompt {
        text: "typed meanwhile".to_string(),
        class: None,
        inbox_id: None,
        delivered: false,
        ran_under: RanUnder::Pending,
    });
    transcript.forget_session();
    assert_eq!(texts(&transcript), [
        "the recorded directory no longer exists",
        "said of the opening too"
    ]);
    assert_eq!(items(&transcript).len(), 2, "and nothing else is kept");

    // A switch that was refused is settled, and what it said goes with the session then left.
    transcript.expect_switch();
    transcript.push(warn("said while a refused switch was awaited"));
    transcript.settle_switch();
    transcript.forget_session();
    assert!(texts(&transcript).is_empty(), "{:?}", texts(&transcript));
}

/// A call that went to the background is drawn from what its result records, the task and the
/// sub-agent, whatever the words it was answered with say.
#[test]
fn a_call_in_the_background_is_drawn_from_its_record() {
    let mut transcript = transcript();
    transcript.apply(FrontendEvent::ToolCallStarted {
        id: "call-1".into(),
        name: "agent_spawn".into(),
        input: serde_json::json!({"prompt": "count the files", "background": true}),
        display_summary: None,
        unparsed: None,
    });
    transcript.apply(FrontendEvent::ToolCallCompleted {
        id: "call-1".into(),
        name: "agent_spawn".into(),
        is_error: false,
        content: vec![ToolResultContent::Text {
            text: "Started, in words a screen does not read.".into(),
        }],
        metadata: None,
        display: Some(ResultDisplay {
            background: Some(meka_base::conversation::BackgroundStart {
                task: "7f3a1c22-0000-4000-8000-000000000000".to_string(),
                subagent: Some(
                    uuid::Uuid::parse_str("3e9b51d0-0000-4000-8000-000000000000").expect("a uuid"),
                ),
            }),
            ..ResultDisplay::default()
        }),
    });
    assert!(matches!(
        &items(&transcript)[0],
        Item::ToolCall { result: Some(result), .. }
            if result == "Background task 7f3a1c22 running sub-agent 3e9b51d0"
    ));
}

/// A tool's result records the change it made, which its completion carries; the transcript
/// keeps it as the call's change, a deleted entry's with no after.
#[test]
fn a_call_keeps_the_change_it_reported() {
    let started = |name: &str| FrontendEvent::ToolCallStarted {
        id: "call-1".into(),
        name: name.into(),
        input: serde_json::json!({"path": "/tmp/hello.py"}),
        display_summary: None,
        unparsed: None,
    };
    let completed = |name: &str, new_text: Option<&str>| FrontendEvent::ToolCallCompleted {
        id: "call-1".into(),
        name: name.into(),
        is_error: false,
        content: vec![ToolResultContent::Text {
            text: "done".into(),
        }],
        metadata: None,
        display: Some(ResultDisplay {
            change: Some(Change::between(Some("a\nb\n"), new_text)),
            ..ResultDisplay::default()
        }),
    };
    let mut edited = transcript();
    edited.apply(started("file_edit"));
    edited.apply(completed("file_edit", Some("a\nB\n")));
    assert!(matches!(
        items(&edited)[0],
        Item::ToolCall { change: Some(change), .. }
            if *change == Change::between(Some("a\nb\n"), Some("a\nB\n"))
    ));
    let mut deleted = transcript();
    deleted.apply(started("skill_delete"));
    deleted.apply(completed("skill_delete", None));
    assert!(matches!(
        items(&deleted)[0],
        Item::ToolCall { change: Some(change), .. }
            if *change == Change::between(Some("a\nb\n"), None)
    ));
}

/// A prompt posted to the inbox stays pending until the loop names its id.
#[test]
fn a_steer_is_pending_until_the_loop_reads_it() {
    let mut transcript = transcript();
    let id = Uuid::new_v4();
    transcript.push(Item::Prompt {
        text: "also check the logs".into(),
        class: Some(InboxClass::Steer),
        inbox_id: Some(id),
        delivered: false,
        ran_under: RanUnder::Level(meka_base::permission::Permission::Read),
    });
    transcript.apply(FrontendEvent::InboxDelivered {
        item_ids: vec![Uuid::new_v4()],
    });
    assert!(matches!(items(&transcript)[0], Item::Prompt {
        delivered: false,
        ..
    }));
    transcript.apply(FrontendEvent::InboxDelivered { item_ids: vec![id] });
    assert!(matches!(items(&transcript)[0], Item::Prompt {
        delivered: true,
        ..
    }));
}

/// A steer the inbox gave up on or took back no longer says it waits: it is a prompt nothing
/// ran, and the others keep their marks.
#[test]
fn a_steer_the_inbox_lets_go_of_no_longer_says_it_waits() {
    let mut transcript = transcript();
    let steer = |id| Item::Prompt {
        text: "also check the logs".into(),
        class: Some(InboxClass::Steer),
        inbox_id: Some(id),
        delivered: false,
        ran_under: RanUnder::Level(meka_base::permission::Permission::Read),
    };
    let given_up = Uuid::new_v4();
    let still_waiting = Uuid::new_v4();
    transcript.push(steer(given_up));
    transcript.push(steer(still_waiting));
    transcript.mark_withdrawn(&[given_up]);
    assert!(
        matches!(items(&transcript)[0], Item::Prompt {
            class: None,
            inbox_id: None,
            delivered: false,
            ran_under: RanUnder::Unrecorded,
            ..
        }),
        "{:?}",
        items(&transcript)[0]
    );
    assert_eq!(items(&transcript)[1], &steer(still_waiting));
}

/// Two checklist updates with nothing between them are one item, the latest; one after an
/// answer is a new fact.
#[test]
fn a_checklist_update_replaces_the_one_it_follows() {
    let mut transcript = transcript();
    let item = |text: &str| ChecklistItem {
        id: 1,
        text: text.into(),
        status: meka_base::checklist::ChecklistStatus::Pending,
        reason: None,
        task: None,
    };
    transcript.apply(FrontendEvent::ChecklistUpdated {
        items: vec![item("first")],
    });
    transcript.apply(FrontendEvent::ChecklistUpdated {
        items: vec![item("second")],
    });
    assert_eq!(transcript.drawn_len(), 1);
    assert!(
        matches!(items(&transcript)[0], Item::Checklist { items } if items[0].text == "second")
    );
    transcript.apply(FrontendEvent::AssistantTextDelta("done".into()));
    transcript.apply(FrontendEvent::ChecklistUpdated {
        items: vec![item("third")],
    });
    assert_eq!(transcript.drawn_len(), 3);
}

/// A compaction landing live is a row in the words a replay of its boundary uses, with the
/// same steps and summary under it, so a resumed session reads as this one did; the call that
/// handed the summary in is the summary, so it is not a step. Its opening and a failure draw
/// nothing, since the working row says a compaction runs.
#[test]
fn a_compaction_is_a_row_in_the_words_its_boundary_replays() {
    let rounds = vec![
        Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Thinking {
                    parts: vec![meka_base::conversation::ReasoningPart::reasoning(
                        "saving the notes first",
                    )],
                    opaque: None,
                    provider_fields: None,
                },
                ContentBlock::ToolUse {
                    id: "call-1".into(),
                    name: "memory_write".into(),
                    input: serde_json::json!({"name": "notes"}),
                    unparsed: None,
                    provider_fields: None,
                },
            ],
            provider_fields: None,
        },
        Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: "call-1".into(),
                content: vec![ToolResultContent::Text {
                    text: "Saved memory 'notes'.".into(),
                }],
                is_error: false,
                display: None,
            }],
            provider_fields: None,
        },
        Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: "call-2".into(),
                name: "context_replace".into(),
                input: serde_json::json!({"summary": "a summary"}),
                unparsed: None,
                provider_fields: None,
            }],
            provider_fields: None,
        },
    ];
    let record = meka_base::conversation::CompactionRecord {
        trigger: meka_base::conversation::CompactionTrigger::Manual,
        source: meka_base::conversation::CompactionSource::Checkpoint,
        memories_written: vec!["notes".to_string()],
        kept_recent: true,
        person_keeps_recent: None,
        // A summary that carries an earlier summary's section heading over, as a second
        // compaction's often does: the record holds it as written.
        written_summary: "a summary\n\n[Checklist]\n\n1. carried over\n".to_string(),
        checkpoint: rounds
            .into_iter()
            .map(meka_base::conversation::RecordedMessage::unrecorded)
            .collect(),
        summarizer: Vec::new(),
    };
    let mut live = transcript();
    live.apply(FrontendEvent::CompactionStarted {
        id: "c0".to_string(),
        trigger: record.trigger,
    });
    live.apply(FrontendEvent::CompactionFailed {
        id: "c0".to_string(),
        trigger: record.trigger,
        error: meka_base::error::RecordedFailure::Sentence("the summarizer failed".to_string()),
        interrupted: false,
    });
    live.apply(FrontendEvent::CompactionStarted {
        id: "c1".to_string(),
        trigger: record.trigger,
    });
    assert!(items(&live).is_empty(), "{:?}", items(&live));
    live.apply(FrontendEvent::Compacted {
        id: "c1".to_string(),
        record: record.clone(),
        generation: 1,
    });
    let mut resumed = transcript();
    resumed.load_page_above(page(
        vec![Event::CompactBoundary {
            summary: Message {
                role: Role::User,
                content: vec![ContentBlock::Summary {
                    text: "[Conversation summary from session compaction]\n\na summary\n\n\
                               [Checklist]\n\n1. carried over\n\n[Checklist]\n\n[Continue the \
                               work.]"
                        .to_string(),
                }],
                provider_fields: None,
            },
            replaced_count: 3,
            record: record.clone(),
            loaded_tools_snapshot: Default::default(),
            checklist_snapshot: Default::default(),
        }],
        1,
        false,
    ));
    let shown = items(&live);
    assert_eq!(
        shown,
        items(&resumed),
        "the replay shows what the live run did"
    );
    let [
        Item::Compaction {
            headline,
            departures,
        },
        Item::Thinking { .. },
        Item::ToolCall {
            name,
            result: Some(_),
            ..
        },
        Item::CompactionSummary { text },
    ] = shown.as_slice()
    else {
        panic!("a compaction row and its three items: {shown:?}");
    };
    assert_eq!(
        headline, "Compacted the conversation on user request.",
        "the row says what set it going, and the memory it wrote is one of its steps"
    );
    assert!(departures.is_empty(), "{departures:?}");
    assert_eq!(name, "memory_write");
    assert_eq!(text, "a summary\n\n[Checklist]\n\n1. carried over");
    for transcript in [&live, &resumed] {
        let entries: Vec<&Entry> = transcript.drawn().collect();
        let head = entries.first().map(|entry| entry.id);
        assert!(
            entries
                .iter()
                .skip(1)
                .all(|entry| entry.compaction.is_some() && entry.compaction == head),
            "every item after the row is the compaction's own: {entries:?}"
        );
    }
    assert!(
        record
            .note()
            .starts_with("Compacted the conversation on user request. Wrote 1 memory: notes."),
    );
}

/// A stage direction and an advisory are told apart by the notice's kind, not its words.
#[test]
fn a_notice_lands_in_its_register() {
    let mut transcript = transcript();
    transcript.apply(FrontendEvent::Notice(Notice::warn("the provider retried")));
    transcript.apply(FrontendEvent::Notice(Notice::checklist_nudged(2, 1, 3)));
    let shown = items(&transcript);
    assert!(
        matches!(shown[0], Item::Notice {
            level: NoticeLevel::Warn,
            ..
        }),
        "{shown:?}"
    );
    assert!(
        matches!(shown[1], Item::Notice {
            level: NoticeLevel::Info,
            ..
        }),
        "{shown:?}"
    );
}

/// The token estimate never runs backwards, a block that opens anew starts its own count, and
/// one that ended with no words is let go, as a replay of the log draws none.
#[test]
fn a_thinking_estimate_holds_its_peak() {
    let mut transcript = transcript();
    for estimate in [100, 150, 100] {
        transcript.apply(FrontendEvent::ThinkingProgress {
            estimated_tokens: Some(estimate),
        });
    }
    assert!(matches!(items(&transcript)[0], Item::Thinking {
        estimate: Some(150),
        ..
    }));
    transcript.apply(FrontendEvent::ThinkingEnded);
    transcript.apply(FrontendEvent::ThinkingProgress {
        estimated_tokens: Some(20),
    });
    let shown = items(&transcript);
    assert_eq!(shown.len(), 1, "{shown:?}");
    assert!(matches!(shown[0], Item::Thinking {
        estimate: Some(20),
        ..
    }));
}

/// A replayed `file_edit` the log recorded no change for stands for the change its input
/// describes; a failed one stands for none, and a write, whose old content is not in its
/// input, for none either.
#[test]
fn a_replayed_edit_derives_its_change_from_the_call() {
    let replay = |name: &str, input: serde_json::Value, is_error: bool| {
        let mut transcript = transcript();
        transcript.load_page_above(page(
            vec![
                Event::Append(Message {
                    role: Role::Assistant,
                    content: vec![ContentBlock::ToolUse {
                        id: "call-1".into(),
                        name: name.into(),
                        input,
                        unparsed: None,
                        provider_fields: None,
                    }],
                    provider_fields: None,
                }),
                Event::Append(Message {
                    role: Role::User,
                    content: vec![ContentBlock::ToolResult {
                        tool_use_id: "call-1".into(),
                        content: vec![ToolResultContent::Text {
                            text: "done".into(),
                        }],
                        is_error,
                        display: None,
                    }],
                    provider_fields: None,
                }),
            ],
            1,
            false,
        ));
        match items(&transcript).into_iter().next() {
            Some(Item::ToolCall { change, .. }) => change.clone(),
            other => panic!("a tool call: {other:?}"),
        }
    };
    let edit = serde_json::json!({
        "path": "/tmp/hello.py",
        "old_string": "a\n",
        "new_string": "b\n"
    });
    assert_eq!(
        replay("file_edit", edit.clone(), false),
        Some(Change::between(Some("a\n"), Some("b\n")))
    );
    assert_eq!(
        replay("file_edit", edit, true),
        None,
        "a failed edit changed nothing"
    );
    assert_eq!(
        replay(
            "file_write",
            serde_json::json!({"path": "/tmp/x", "content": "all"}),
            false
        ),
        None,
        "a write's old content is not on record"
    );
    assert_eq!(
        replay(
            "memory_write",
            serde_json::json!({"name": "note", "body": "all"}),
            false
        ),
        None,
        "a memory's old text is not on record either"
    );
}

/// A call resumed from the log draws as the live run drew it: the change with the file's own
/// numbers, the code a command exited with, the argument an MCP call is shown by and the
/// checklist a batch left, because the log records with each result what the screen draws.
#[test]
fn a_resumed_call_reads_as_the_live_one() {
    use meka_base::frontend::ToolOutputMetadata;
    let calls: Vec<(&str, serde_json::Value, bool, Option<ToolOutputMetadata>)> = vec![
        (
            "file_edit",
            serde_json::json!({"path": "a.txt", "old_string": "b\n", "new_string": "B\n"}),
            false,
            Some(ToolOutputMetadata::Diff {
                path: None,
                old_text: Some("a\nb\nc\n".into()),
                new_text: Some("a\nB\nc\n".into()),
            }),
        ),
        (
            "file_write",
            serde_json::json!({"path": "new.txt", "content": "one\n"}),
            false,
            Some(ToolOutputMetadata::Diff {
                path: None,
                old_text: Some("old\n".into()),
                new_text: Some("one\n".into()),
            }),
        ),
        (
            "shell_execute",
            serde_json::json!({"command": "make\nmake check"}),
            true,
            Some(ToolOutputMetadata::CommandExit {
                exit_code: Some(2),
                signal: None,
                reason: None,
                closing: None,
            }),
        ),
        (
            "mcp__exa__web_search_exa",
            serde_json::json!({"query": "ratatui", "numResults": 3}),
            false,
            None,
        ),
        (
            "checklist_add",
            serde_json::json!({"items": ["first thing"]}),
            false,
            None,
        ),
    ];
    let listed = vec![meka_base::checklist::ChecklistItem {
        id: 1,
        text: "first thing".into(),
        status: meka_base::checklist::ChecklistStatus::Pending,
        reason: None,
        task: None,
    }];
    let text = |name: &str| match name {
        "shell_execute" => "built\n\nExit code: 2".to_string(),
        _ => "done".to_string(),
    };
    // What the dispatcher records with each result and announces with its end.
    let display_of = |name: &str, metadata: &Option<ToolOutputMetadata>| {
        let mut display = metadata
            .as_ref()
            .map(ToolOutputMetadata::display)
            .unwrap_or_default();
        if meka_tools::checklist::changes_the_list(name) {
            display.checklist = Some(listed.clone());
        }
        display.recorded()
    };

    let mut live = transcript();
    for (index, (name, input, is_error, metadata)) in calls.iter().enumerate() {
        let id = format!("call-{index}");
        live.apply(FrontendEvent::ToolCallStarted {
            id: id.clone(),
            name: (*name).into(),
            input: input.clone(),
            display_summary: meka_tools::resolve_primary_param(name, input),
            unparsed: None,
        });
        live.apply(FrontendEvent::ToolCallOutputDelta {
            id: id.clone(),
            chunk: "streamed while it ran\n".into(),
        });
        live.apply(FrontendEvent::ToolCallCompleted {
            id,
            name: (*name).into(),
            is_error: *is_error,
            content: vec![ToolResultContent::Text { text: text(name) }],
            metadata: metadata.clone(),
            display: display_of(name, metadata),
        });
    }
    live.apply(FrontendEvent::ChecklistUpdated {
        items: listed.clone(),
    });

    let uses = calls
        .iter()
        .enumerate()
        .map(|(index, (name, input, ..))| ContentBlock::ToolUse {
            id: format!("call-{index}"),
            name: (*name).into(),
            input: input.clone(),
            unparsed: None,
            provider_fields: None,
        })
        .collect();
    let results = calls
        .iter()
        .enumerate()
        .map(
            |(index, (name, _, is_error, metadata))| ContentBlock::ToolResult {
                tool_use_id: format!("call-{index}"),
                content: vec![ToolResultContent::Text { text: text(name) }],
                is_error: *is_error,
                display: display_of(name, metadata),
            },
        )
        .collect();
    let mut resumed = transcript();
    resumed.load_page_above(page(
        vec![
            Event::Append(Message {
                role: Role::Assistant,
                content: uses,
                provider_fields: None,
            }),
            Event::Append(Message {
                role: Role::User,
                content: results,
                provider_fields: None,
            }),
        ],
        1,
        false,
    ));

    let drawn = |transcript: &Transcript| -> Vec<String> {
        transcript
            .drawn()
            .flat_map(|entry| {
                super::super::view::entry_lines(
                    entry,
                    80,
                    std::path::Path::new("/w"),
                    PromptPadding::Full,
                )
            })
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect()
    };
    let (live, resumed) = (drawn(&live), drawn(&resumed));
    assert_eq!(live, resumed, "the resumed calls draw as the live ones did");
    for expected in [
        "• file_edit a.txt  +1 -1",
        "    2 - b",
        "• file_write new.txt  +1 -1",
        "• shell_execute make  exit 2",
        "• mcp__exa__web_search_exa ratatui",
        "  └ □ first thing",
    ] {
        assert!(
            live.iter().any(|row| row == expected),
            "{expected:?} in {live:#?}"
        );
    }
    assert!(
        !live
            .iter()
            .any(|row| row.contains("Exit code") || row.contains("streamed")),
        "the code is on the row and the result stands for what streamed: {live:#?}"
    );
}

/// A batch of checklist calls replays the list it left after the batch, only when the list
/// changed, and an emptied list draws nothing.
#[test]
fn a_replayed_checklist_shows_the_list_each_batch_left() {
    use meka_base::checklist::{ChecklistItem, ChecklistStatus};
    let item = |status| ChecklistItem {
        id: 1,
        text: "first thing".into(),
        status,
        reason: None,
        task: None,
    };
    let batch = |id: &str, list: Option<Vec<ChecklistItem>>| {
        vec![
            Event::Append(Message {
                role: Role::Assistant,
                content: vec![ContentBlock::ToolUse {
                    id: id.into(),
                    name: "checklist_edit".into(),
                    input: serde_json::json!({"id": 1}),
                    unparsed: None,
                    provider_fields: None,
                }],
                provider_fields: None,
            }),
            Event::Append(Message {
                role: Role::User,
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: id.into(),
                    content: vec![ToolResultContent::Text { text: "ok".into() }],
                    is_error: false,
                    display: list.map(|items| ResultDisplay {
                        checklist: Some(items),
                        ..Default::default()
                    }),
                }],
                provider_fields: None,
            }),
        ]
    };
    let mut events = batch("a", Some(vec![item(ChecklistStatus::Pending)]));
    events.extend(batch("b", Some(vec![item(ChecklistStatus::Pending)])));
    events.extend(batch("c", Some(vec![item(ChecklistStatus::InProgress)])));
    events.extend(batch("d", Some(Vec::new())));
    let mut transcript = transcript();
    transcript.load_page_above(page(events, 1, false));
    let lists: Vec<&Vec<ChecklistItem>> = items(&transcript)
        .into_iter()
        .filter_map(|item| match item {
            Item::Checklist { items } => Some(items),
            _ => None,
        })
        .collect();
    assert_eq!(
        lists,
        vec![&vec![item(ChecklistStatus::Pending)], &vec![item(
            ChecklistStatus::InProgress
        )],],
        "the unchanged list is not drawn again, and the emptied one draws nothing"
    );
}

/// What Meka wrote into a result for the model alone is left out of the screen or said for
/// a reader: a note, the caption naming an image, the tools a load made callable, the
/// directions around a large output and around a call sent to the background.
#[test]
fn a_result_is_shown_without_the_directions_written_for_the_model() {
    let image = ToolResultContent::Image {
        source: meka_base::image::ImageSource::Base64 {
            media_type: "image/png".into(),
            data: String::new(),
        },
    };
    let text = |text: &str| ToolResultContent::Text { text: text.into() };
    let caption = ToolResultContent::ImageCaption {
        caption: "Image: logo.png".into(),
    };
    assert_eq!(
        result_text(&[caption.clone(), image.clone()]),
        (String::new(), 1)
    );
    assert_eq!(
        result_text(&[caption]),
        ("[Image: logo.png]".to_string(), 0),
        "without the image, the caption is what is left of it"
    );
    assert_eq!(
        result_text(&[text("done"), ToolResultContent::HarnessNote {
            note: "Called without loading its schema.".into(),
        },]),
        ("done".to_string(), 0),
        "a note is the model's"
    );
    assert_eq!(
        result_text(&[ToolResultContent::ToolReference {
            tool_name: "mcp__exa__web_search_exa".into(),
        }]),
        (String::new(), 0)
    );
    let started = |subagent| meka_base::conversation::BackgroundStart {
        task: "7f3a1c22-0000-4000-8000-000000000000".to_string(),
        subagent,
    };
    assert_eq!(background_row(&started(None)), "Background task 7f3a1c22");
    assert_eq!(
        background_row(&started(Some(
            uuid::Uuid::parse_str("3e9b51d0-0000-4000-8000-000000000000").expect("a uuid")
        ))),
        "Background task 7f3a1c22 running sub-agent 3e9b51d0"
    );
    assert_eq!(
        background_row(&meka_base::conversation::BackgroundStart {
            task: "7f3a1c22".to_string(),
            subagent: None,
        }),
        "Background task 7f3a1c22",
        "a task named by its prefix alone"
    );
    let spilled = ToolResultContent::LargeOutput {
        scratchpad_entry: "shell_execute_x_1".into(),
        size_bytes: 47_000,
        preview: "hello".into(),
    };
    assert_eq!(result_text(&[spilled]).0, "hello");
}

/// A stored conversation replays as the items the live run would have shown, with each call's
/// result attached to it.
#[test]
fn a_stored_conversation_replays_as_items() {
    let mut transcript = transcript();
    let messages = vec![
        Message {
            role: Role::User,
            content: vec![
                ContentBlock::TurnContext {
                    text: "[context]".into(),
                },
                ContentBlock::Text {
                    text: "list the files".into(),
                    provider_fields: None,
                },
            ],
            provider_fields: None,
        },
        Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Thinking {
                    parts: vec![meka_base::conversation::ReasoningPart::reasoning(
                        "ls will do",
                    )],
                    opaque: None,
                    provider_fields: None,
                },
                ContentBlock::ToolUse {
                    id: "call-1".into(),
                    name: "shell_execute".into(),
                    input: serde_json::json!({"command": "ls"}),
                    unparsed: None,
                    provider_fields: None,
                },
            ],
            provider_fields: None,
        },
        Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: "call-1".into(),
                content: vec![ToolResultContent::Text { text: "a b".into() }],
                is_error: false,
                display: None,
            }],
            provider_fields: None,
        },
        Message {
            role: Role::Assistant,
            content: vec![ContentBlock::Text {
                text: "Two files.".into(),
                provider_fields: None,
            }],
            provider_fields: None,
        },
    ];
    transcript.load_page_above(page(
        messages.into_iter().map(Event::Append).collect(),
        1,
        false,
    ));
    let shown = items(&transcript);
    assert_eq!(shown.len(), 4, "{shown:?}");
    assert!(matches!(shown[0], Item::Prompt { text, .. } if text == "list the files"));
    assert!(matches!(shown[1], Item::Thinking { ended: true, .. }));
    assert!(
        matches!(shown[2], Item::ToolCall { result: Some(result), state: ToolState::Done { is_error: false }, .. } if result == "a b")
    );
    assert!(matches!(shown[3], Item::Text { text, streaming: false } if text == "Two files."));
}

/// An invocation is said as what was invoked with the words typed with it under it, live and
/// on a replay alike, never as the body it expanded to; the words an editor sent around a
/// resource replay as one prompt, the resource as its mention.
#[test]
fn an_invocation_reads_alike_live_and_replayed() {
    let opening = Message {
        role: Role::User,
        content: vec![
            ContentBlock::TurnContext {
                text: "[context]".into(),
            },
            ContentBlock::Invocation {
                kind: meka_base::conversation::InvocationKind::Skill,
                name: "review".into(),
                directive: "the parser".into(),
                text: "the parser\n\nBase directory for this skill: /skills/review".into(),
            },
            ContentBlock::Image {
                source: meka_base::image::ImageSource::Blob {
                    hash: "0".repeat(64),
                    media_type: "image/png".into(),
                    size: 3,
                },
            },
        ],
        provider_fields: None,
    };
    let mut live = transcript();
    live.apply(FrontendEvent::MessageAppended {
        message: opening.clone(),
        outcomes: Vec::new(),
        late: Vec::new(),
    });
    let mut replayed = transcript();
    replayed.load_page_above(page(vec![Event::Append(opening)], 1, false));
    for shown in [items(&live), items(&replayed)] {
        assert_eq!(shown.len(), 3, "{shown:?}");
        assert!(
            matches!(shown[0], Item::Notice { text, .. } if text == "Running skill 'review'."),
            "{shown:?}"
        );
        assert!(
            matches!(shown[1], Item::Prompt { text, .. } if text == "the parser"),
            "{shown:?}"
        );
        assert!(matches!(shown[2], Item::Image(_)), "{shown:?}");
    }

    let mentioned = Message {
        role: Role::User,
        content: vec![
            ContentBlock::Text {
                text: "compare ".into(),
                provider_fields: None,
            },
            ContentBlock::Resource {
                uri: "file:///src/a.rs".into(),
                name: "a.rs".into(),
                text: "<resource uri=\"file:///src/a.rs\">fn a() {}</resource>".into(),
            },
            ContentBlock::Text {
                text: " with the old one".into(),
                provider_fields: None,
            },
        ],
        provider_fields: None,
    };
    let mut replayed = transcript();
    replayed.load_page_above(page(vec![Event::Append(mentioned)], 1, false));
    let shown = items(&replayed);
    assert_eq!(shown.len(), 1, "{shown:?}");
    assert!(
        matches!(shown[0], Item::Prompt { text, .. } if text == "compare @a.rs with the old one"),
        "{shown:?}"
    );
}

/// The global toggles move every item of their kind and decide what a new one starts as.
#[test]
fn a_global_toggle_moves_every_item_of_its_kind() {
    let mut transcript = transcript();
    transcript.apply(FrontendEvent::ThinkingBlock {
        content: "one".into(),
    });
    assert!(!transcript.tail()[0].expanded);
    transcript.set_thinking_shown(true);
    assert!(transcript.tail()[0].expanded);
    transcript.apply(FrontendEvent::ThinkingBlock {
        content: "two".into(),
    });
    assert!(
        transcript.tail()[1].expanded,
        "a new block starts as the toggle says"
    );
    transcript.toggle(1);
    assert!(!transcript.tail()[1].expanded);
    transcript.toggle(0);
    assert!(!transcript.tail()[0].expanded);
}

/// A page read above the window goes in front of it, keeps every id the window had, and a
/// result on the newer page reaches its call on the older one.
#[test]
fn a_page_above_goes_in_front_and_keeps_the_ids_below_it() {
    let mut transcript = transcript();
    transcript.set_log_end(Some(6));
    let result = Event::Append(Message {
        role: Role::User,
        content: vec![ContentBlock::ToolResult {
            tool_use_id: "call-1".into(),
            content: vec![ToolResultContent::Text { text: "a b".into() }],
            is_error: false,
            display: None,
        }],
        provider_fields: None,
    });
    transcript.load_page_above(page(vec![result, said("Two files.")], 5, true));
    let before: Vec<u64> = transcript.drawn().map(|entry| entry.id).collect();
    assert_eq!(before.len(), 1, "the result waits for its call");
    assert!(transcript.has_more_above());
    assert_eq!(transcript.window_floor(), Some(5));
    let call = Event::Append(Message {
        role: Role::Assistant,
        content: vec![ContentBlock::ToolUse {
            id: "call-1".into(),
            name: "shell_execute".into(),
            input: serde_json::json!({"command": "ls"}),
            unparsed: None,
            provider_fields: None,
        }],
        provider_fields: None,
    });
    transcript.load_page_above(page(vec![said("Earlier."), call], 3, false));
    let shown = items(&transcript);
    assert_eq!(shown.len(), 3, "{shown:?}");
    assert!(matches!(shown[0], Item::Text { text, .. } if text == "Earlier."));
    assert!(
        matches!(shown[1], Item::ToolCall { result: Some(result), .. } if result == "a b"),
        "the orphaned result found its call: {shown:?}"
    );
    let after: Vec<u64> = transcript.drawn().map(|entry| entry.id).collect();
    assert_eq!(
        &after[2..],
        &before[..],
        "the rows already shown keep their ids"
    );
    assert!(!transcript.has_more_above());
    assert_eq!(transcript.window_floor(), Some(3));
}

/// The window holds a bounded number of rows: a page above past the bound drops the newest
/// page and detaches the tail; a page below brings it back; returning to the bottom lets the
/// window go.
#[test]
fn the_window_is_bounded_and_the_tail_is_drawn_only_at_its_end() {
    let mut transcript = transcript();
    transcript.set_log_end(Some(10_000));
    transcript.push(Item::Text {
        text: "live".into(),
        streaming: false,
    });
    let rows = HISTORY_WINDOW_ROWS as i64;
    // Four pages of a quarter of the bound each fill the window exactly.
    let quarter = rows / 4;
    let mut first = 10_000 - quarter + 1;
    for _ in 0..4 {
        let events: Vec<Event> = (0..quarter).map(|n| said(&format!("row {n}"))).collect();
        transcript.load_page_above(page(events, first, true));
        first -= quarter;
    }
    assert!(transcript.is_attached());
    assert_eq!(
        transcript.drawn_len(),
        rows as usize + 1,
        "the window and the tail"
    );
    let events: Vec<Event> = (0..quarter).map(|n| said(&format!("older {n}"))).collect();
    transcript.load_page_above(page(events, first, true));
    assert!(
        !transcript.is_attached(),
        "the newest page went to keep the bound, taking the tail off screen"
    );
    assert_eq!(transcript.drawn_len(), rows as usize);
    assert!(
        !items(&transcript)
            .iter()
            .any(|item| matches!(item, Item::Text { text, .. } if text == "live")),
        "the tail is not drawn while the window is cut from it"
    );
    let ceiling = transcript.window_ceiling().expect("a window");
    let events: Vec<Event> = (0..quarter).map(|n| said(&format!("newer {n}"))).collect();
    transcript.load_page_below(page(events, ceiling + 1, false));
    assert!(transcript.is_attached(), "the page reached the opening row");
    assert!(
        items(&transcript)
            .iter()
            .any(|item| matches!(item, Item::Text { text, .. } if text == "live")),
        "and the tail is drawn again"
    );
    assert!(
        transcript.has_more_above(),
        "the oldest page went to keep the bound"
    );
    transcript.drop_window();
    assert_eq!(
        transcript.drawn_len(),
        1,
        "only the tail, until the last page is read again"
    );
    assert!(transcript.is_attached() && transcript.has_more_above());
}

/// A compaction and a rewind show as rows of their own, the rewind counting the turns its
/// stretch took; a repair shows nothing, and so does a rewind on a screen that could not read
/// the session's stretches, since its row alone cannot say what it took.
#[test]
fn a_boundary_and_a_rewind_are_rows_and_a_repair_is_not() {
    let rows = || {
        vec![
            Event::CompactBoundary {
                summary: Message::user("summary"),
                replaced_count: 4,
                record: meka_base::conversation::CompactionRecord::for_test(),
                loaded_tools_snapshot: Default::default(),
                checklist_snapshot: Default::default(),
            },
            Event::Repair {
                replaced_count: 2,
                messages: Vec::new(),
            },
            Event::Repair {
                replaced_count: 1,
                messages: vec![Message::user("fixed")],
            },
        ]
    };
    let mut transcript = transcript();
    transcript.set_log_end(Some(3));
    transcript.set_rewound(vec![meka_store::Rewound {
        rows: Vec::new(),
        at: 2,
        joined: false,
        turns: 1,
    }]);
    transcript.load_page_above(page(rows(), 1, false));
    let shown = items(&transcript);
    assert_eq!(shown.len(), 2, "{shown:?}");
    assert!(
        matches!(shown[0], Item::Compaction { headline, departures }
            if headline == "Autocompacted the conversation after context usage crossed the ceiling."
                && departures.is_empty()),
        "{shown:?}"
    );
    let mut older = Transcript::new(Settings {
        show_session_id_on_create: false,
        turn_end_summary: TurnEndFact::DEFAULT_SUMMARY.to_vec(),
        fold_steps: true,
        expand_streaming_thinking: false,
        prompt_padding: PromptPadding::Full,
    });
    older.load_page_above(page(
        vec![Event::CompactBoundary {
            summary: Message::user("summary"),
            replaced_count: 4,
            record: meka_base::conversation::CompactionRecord {
                memories_written: vec!["release-notes".to_string()],
                ..meka_base::conversation::CompactionRecord::for_test()
            },
            loaded_tools_snapshot: Default::default(),
            checklist_snapshot: Default::default(),
        }],
        1,
        false,
    ));
    assert!(
        matches!(items(&older)[..], [
            Item::Compaction { .. },
            Item::ToolCall { name, input: Some(input), .. },
        ] if name == "memory_write" && input["name"] == "release-notes"),
        "a boundary that recorded no rounds shows the memories its record names: {:?}",
        items(&older)
    );
    assert!(matches!(shown[1], Item::Notice { text, .. } if text == "Rewound 1 turn"));
    let mut unread = self::transcript();
    unread.set_log_end(Some(3));
    unread.load_page_above(page(rows(), 1, false));
    assert_eq!(items(&unread).len(), 1, "{:?}", items(&unread));
}

/// The banner stands only while nothing but notices stand with it: the first prompt takes it
/// down, and so does a page of the log, whichever door it came in by.
#[test]
fn the_banner_goes_when_the_conversation_starts() {
    let banner = || Item::Banner {
        version: "0.1.0".into(),
        revision: None,
        debug: false,
        mcp_servers: 0,
        skills: 0,
        memories: 0,
        instructions: 0,
    };
    let mut transcript = transcript();
    transcript.push(banner());
    transcript.push(Item::note("sandbox: bubblewrap not found"));
    transcript.push(Item::Log {
        target: "meka::sandbox".into(),
        message: "probing bubblewrap".into(),
    });
    assert!(matches!(items(&transcript)[0], Item::Banner { .. }));
    transcript.push(Item::Prompt {
        text: "hi".into(),
        class: None,
        inbox_id: None,
        delivered: true,
        ran_under: RanUnder::Level(meka_base::permission::Permission::Read),
    });
    let shown = items(&transcript);
    assert_eq!(shown.len(), 3, "{shown:#?}");
    assert!(matches!(shown[0], Item::Notice { .. }));
    assert!(matches!(shown[1], Item::Log { .. }));
    assert!(matches!(shown[2], Item::Prompt { .. }));

    let mut resumed = self::tests::transcript();
    resumed.set_log_end(Some(1));
    resumed.push(banner());
    resumed.load_page_above(page(vec![said("older")], 1, false));
    assert!(
        !items(&resumed)
            .iter()
            .any(|item| matches!(item, Item::Banner { .. })),
        "a page of the log is a conversation: {:#?}",
        items(&resumed)
    );
}

fn with_summary(facts: Vec<TurnEndFact>) -> Transcript {
    Transcript::new(Settings {
        show_session_id_on_create: false,
        turn_end_summary: facts,
        fold_steps: true,
        expand_streaming_thinking: false,
        prompt_padding: PromptPadding::Full,
    })
}

fn asked(words: &str) -> Event {
    Event::Append(Message {
        role: Role::User,
        content: vec![ContentBlock::Text {
            text: words.to_string(),
            provider_fields: None,
        }],
        provider_fields: None,
    })
}

/// A page whose rows name their turns, with the ids `ids` gives them.
fn in_turns(rows: Vec<(Uuid, Event)>, ids: &[i64], more: bool) -> LogPage {
    LogPage {
        rows: rows
            .into_iter()
            .zip(ids)
            .map(|((turn, event), id)| LogRow {
                id: *id,
                turn_id: Some(turn),
                created_at: String::new(),
                said: None,
                event,
                reply: None,
            })
            .collect(),
        more,
    }
}

fn closed_turn(id: Uuid, status: TurnStatus) -> TurnRecord {
    TurnRecord {
        id,
        source: meka_base::turn::TurnSource::Client,
        started_at: "2026-10-12T12:00:00+00:00".to_string(),
        ended_at: Some("2026-10-12T12:19:19+00:00".to_string()),
        status: Some(status),
        stop_reason: None,
        error: None,
        reason: None,
        profile: None,
        permission: meka_base::permission::Permission::Read,
        usage: meka_base::turn::TurnUsage::default(),
    }
}

fn kinds(transcript: &Transcript) -> Vec<&'static str> {
    transcript
        .drawn()
        .map(|entry| match &entry.item {
            Item::Prompt { .. } => "prompt",
            Item::Text { .. } => "text",
            Item::TurnEnd(_) => "end",
            Item::Notice { .. } => "note",
            _ => "other",
        })
        .collect()
}

fn turn_end_texts(transcript: &Transcript) -> Vec<String> {
    transcript
        .drawn()
        .filter_map(|entry| match &entry.item {
            Item::TurnEnd(text) => Some(text.clone()),
            _ => None,
        })
        .collect()
}

/// A turn that succeeded closes at once with the facts the summary lists, in their order.
#[test]
fn a_turn_closes_with_the_row_its_summary_lists() {
    let mut transcript = with_summary(TurnEndFact::ALL.to_vec());
    let turn = Uuid::new_v4();
    transcript.apply(FrontendEvent::TurnStarted { turn_id: turn });
    transcript.apply(FrontendEvent::AssistantTextDelta("Done.".into()));
    transcript.apply(FrontendEvent::TurnFinished);
    transcript.apply(FrontendEvent::TurnEnded {
        turn_id: turn,
        ending: meka_base::turn::TurnEnding::succeeded(
            meka_base::conversation::StopReason::EndTurn,
            meka_base::turn::TurnUsage {
                input_tokens: 1000,
                output_tokens: 200,
                cache_creation_input_tokens: 0,
                cache_read_input_tokens: 500,
            },
        ),
    });
    assert_eq!(kinds(&transcript), vec!["text", "end"]);
    let text = &turn_end_texts(&transcript)[0];
    assert!(text.starts_with("Finished at "), "{text}");
    assert!(text.contains(" after "), "{text}");
    assert!(text.ends_with("tokens in, 200 out, 33% cached"), "{text}");
}

/// A turn that was interrupted or failed closes after the row that says so, which the host
/// draws once the agent has returned, or when the host says the turn is over.
#[test]
fn an_interrupted_turn_s_row_follows_the_one_that_says_so() {
    let mut transcript = with_summary(TurnEndFact::DEFAULT_SUMMARY.to_vec());
    let turn = Uuid::new_v4();
    transcript.apply(FrontendEvent::TurnStarted { turn_id: turn });
    transcript.apply(FrontendEvent::AssistantTextDelta("Half an".into()));
    transcript.apply(FrontendEvent::TurnEnded {
        turn_id: turn,
        ending: meka_base::turn::TurnEnding::canceled(
            meka_base::turn::TurnUsage::default(),
            meka_base::turn::CancelReason::Client,
        ),
    });
    assert_eq!(
        kinds(&transcript),
        vec!["text"],
        "held until the host has spoken"
    );
    transcript.push(Item::interrupted());
    assert_eq!(kinds(&transcript), vec!["text", "note", "end"]);
    assert!(
        turn_end_texts(&transcript)[0].starts_with("Interrupted at "),
        "{:?}",
        turn_end_texts(&transcript)
    );

    let mut quiet = with_summary(TurnEndFact::DEFAULT_SUMMARY.to_vec());
    quiet.apply(FrontendEvent::TurnStarted { turn_id: turn });
    quiet.apply(FrontendEvent::TurnEnded {
        turn_id: turn,
        ending: meka_base::turn::TurnEnding::failed(
            &meka_base::error::MekaError::Interrupted,
            meka_base::turn::TurnUsage::default(),
        ),
    });
    quiet.flush_turn_end();
    assert_eq!(kinds(&quiet), vec!["end"]);
    assert!(turn_end_texts(&quiet)[0].starts_with("Failed at "));
    quiet.flush_turn_end();
    assert_eq!(kinds(&quiet), vec!["end"], "flushing twice draws once");
}

#[test]
fn no_summary_listed_is_no_row() {
    let mut transcript = with_summary(Vec::new());
    let turn = Uuid::new_v4();
    transcript.apply(FrontendEvent::TurnStarted { turn_id: turn });
    transcript.apply(FrontendEvent::AssistantTextDelta("Done.".into()));
    transcript.apply(FrontendEvent::TurnEnded {
        turn_id: turn,
        ending: meka_base::turn::TurnEnding::succeeded(
            meka_base::conversation::StopReason::EndTurn,
            meka_base::turn::TurnUsage::default(),
        ),
    });
    assert_eq!(kinds(&transcript), vec!["text"]);
}

/// A resume shows what the live screen showed: an inbox item as the prompt it is, labeled by
/// its class and tied to its row; a scheduled fire and a background report as the stage
/// directions the live screen said, the report's naming the tasks from the rows the page came
/// with, or saying only that one reported when the store no longer holds them.
#[test]
fn a_replay_shows_what_meka_relayed_as_the_live_screen_did() {
    use meka_base::{
        conversation::InboxClass,
        task::{BackgroundTask, TaskStatus},
    };
    let finished_at = Utc::now();
    let mut transcript = transcript();
    transcript.remember_background_tasks(vec![BackgroundTask {
        id: "7f3a1c22-0000-4000-8000-000000000000".to_string(),
        session_id: Uuid::nil(),
        tool: "shell_execute".to_string(),
        label: "cargo test".to_string(),
        status: TaskStatus::Completed,
        outcome: Some("ok".to_string()),
        scratchpad_entry: None,
        started_at: finished_at - chrono::Duration::seconds(30),
        finished_at: Some(finished_at),
        announced_at: None,
        delivered_at: Some(finished_at),
        subagent_id: None,
    }]);
    let item_id = Uuid::new_v4();
    let user = |content: Vec<ContentBlock>| {
        Event::Append(Message {
            role: Role::User,
            content,
            provider_fields: None,
        })
    };
    let context = || ContentBlock::TurnContext {
        text: "<context/>".to_string(),
    };
    transcript.load_page_above(page(
        vec![
            user(vec![ContentBlock::Inbox {
                item_id: Some(item_id),
                class: Some(InboxClass::Steer),
                source: Some("telegram".to_string()),
                body: "also check the logs".to_string(),
                text: "[Message from telegram, arrived now]\nalso check the logs".to_string(),
            }]),
            said("Noted."),
            user(vec![context(), ContentBlock::Scheduled {
                schedule_id: "1a2b3c4d-0000-4000-8000-000000000000".to_string(),
                prompt: "remind me to stretch".to_string(),
                text: "[Schedule 1a2b3c4d fired now]\n\nremind me to stretch".to_string(),
            }]),
            said("Stretching."),
            user(vec![context(), ContentBlock::BackgroundReport {
                task_ids: vec!["7f3a1c22-0000-4000-8000-000000000000".to_string()],
                text: "[Background task reporting at now]\nok".to_string(),
            }]),
            said("Good."),
            user(vec![context(), ContentBlock::BackgroundReport {
                task_ids: vec!["deadbeef".to_string()],
                text: "[Background task reporting at now]\ngone".to_string(),
            }]),
        ],
        1,
        false,
    ));
    let shown = items(&transcript);
    assert!(
        matches!(
            shown[0],
            Item::Prompt {
                text,
                class: Some(InboxClass::Steer),
                inbox_id: Some(id),
                delivered: true,
                ran_under: RanUnder::Unrecorded,
            } if text == "also check the logs" && *id == item_id
        ),
        "an inbox item is the prompt it was, labeled: {:?}",
        shown[0]
    );
    let notes: Vec<&str> = shown
        .iter()
        .filter_map(|item| match item {
            Item::Notice { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(notes, vec![
        "Schedule 1a2b3c4d fired: remind me to stretch",
        "Background task 7f3a1c22 finished after 30s",
        "Background task report",
    ]);
    assert!(
        !shown.iter().any(|item| matches!(item, Item::Prompt { text, .. } if text.contains("[Schedule ") || text.contains("[Background"))),
        "nothing Meka wrote is shown as a prompt: {shown:?}"
    );
}

/// A replay leaves out the rows a rewind took, with the rows closing their turns, and says at
/// the rewind how many turns went from there. The turn before it closes ahead of that note,
/// since a rewind is written between turns, and once, wherever a page's edge falls. A turn
/// taking its prompt back to join a message to it is no rewind: the prompt shows once, in the
/// message it joined, with no note, in a log that names its turns or one written before turns
/// were recorded. A prompt withdrawn because the provider rejected it stays, as it did live,
/// with no note either.
#[allow(
    clippy::single_range_in_vec_init,
    reason = "a stretch's rows are a list of runs, and these hold one run"
)]
#[test]
fn a_replay_leaves_out_what_a_rewind_took() {
    use meka_store::Rewound;
    let turns = [
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
    ];
    let taken = || Event::Repair {
        replaced_count: 1,
        messages: Vec::new(),
    };
    let log = vec![
        (Some(turns[0]), asked("one?")),
        (Some(turns[0]), said("One.")),
        (Some(turns[1]), asked("two?")),
        (Some(turns[1]), taken()),
        (Some(turns[1]), asked("two? and this")),
        (Some(turns[1]), said("Two.")),
        (Some(turns[2]), asked("three?")),
        (Some(turns[2]), said("Three.")),
        (None, taken()),
        (None, taken()),
        (Some(turns[3]), asked("four?")),
        (Some(turns[3]), said("Four.")),
    ];
    // Turn two joined a message to its prompt at row 4; turn three was rewound at row 9, then
    // turn two at row 10, which took from the prompt the joined message stands for.
    let joined = Rewound {
        rows: vec![3..=3],
        at: 4,
        joined: true,
        turns: 0,
    };
    let rewound = vec![
        joined.clone(),
        Rewound {
            rows: vec![7..=8],
            at: 9,
            joined: false,
            turns: 1,
        },
        Rewound {
            rows: vec![3..=9],
            at: 10,
            joined: false,
            turns: 2,
        },
    ];
    let page = |rows: &[(Option<Uuid>, Event)], first: i64, more: bool| LogPage {
        rows: rows
            .iter()
            .cloned()
            .enumerate()
            .map(|(offset, (turn_id, event))| LogRow {
                id: first + offset as i64,
                turn_id,
                created_at: String::new(),
                said: None,
                event,
                reply: None,
            })
            .collect(),
        more,
    };
    let replayed = |pages: Vec<LogPage>, rewound: Vec<Rewound>| {
        let mut transcript = with_summary(TurnEndFact::DEFAULT_SUMMARY.to_vec());
        transcript.set_turn_records(
            turns
                .iter()
                .map(|turn| closed_turn(*turn, TurnStatus::Succeeded))
                .collect(),
        );
        transcript.set_rewound(rewound);
        for page in pages {
            transcript.load_page_above(page);
        }
        transcript
    };
    let whole = replayed(vec![page(&log, 1, false)], rewound.clone());
    assert_eq!(kinds(&whole), vec![
        "prompt", "text", "end", "note", "prompt", "text", "end"
    ]);
    assert!(
        matches!(items(&whole)[3], Item::Notice { text, .. } if text == "Rewound 2 turns"),
        "{:?}",
        items(&whole)
    );
    for edge in 1..log.len() {
        let split = replayed(
            vec![
                page(&log[edge..], edge as i64 + 1, true),
                page(&log[..edge], 1, false),
            ],
            rewound.clone(),
        );
        assert_eq!(kinds(&split), kinds(&whole), "split after row {edge}");
    }
    // A log written before turns were recorded names none, and a join in it is no rewind
    // either: its repair row says nothing.
    let unturned: Vec<(Option<Uuid>, Event)> = log[..6]
        .iter()
        .map(|(_, event)| (None, event.clone()))
        .collect();
    let joined_unturned = replayed(vec![page(&unturned, 1, false)], vec![joined.clone()]);
    assert_eq!(
        kinds(&joined_unturned),
        vec!["prompt", "text", "prompt", "text"],
        "{:?}",
        items(&joined_unturned)
    );
    let joined_only = replayed(vec![page(&log[..6], 1, false)], vec![joined]);
    assert_eq!(kinds(&joined_only), vec![
        "prompt", "text", "end", "prompt", "text", "end"
    ]);
    assert!(
        matches!(items(&joined_only)[3], Item::Prompt { text, .. } if text == "two? and this"),
        "{:?}",
        items(&joined_only)
    );
    let withdrawn = replayed(vec![page(&log[..4], 1, false)], Vec::new());
    assert_eq!(kinds(&withdrawn), vec![
        "prompt", "text", "end", "prompt", "end"
    ]);
}

/// A prompt a compaction kept, standing alone once turn retention took the row it was said
/// in, is drawn in the level of the turn that said it, as it was live, not that of the turn
/// whose compaction wrote the copy.
#[test]
fn a_kept_prompt_standing_alone_shows_the_level_it_was_said_under() {
    use meka_base::permission::Permission;
    let (said_in, compacting) = (Uuid::new_v4(), Uuid::new_v4());
    let mut transcript = with_summary(TurnEndFact::DEFAULT_SUMMARY.to_vec());
    let mut said_record = closed_turn(said_in, TurnStatus::Succeeded);
    said_record.permission = Permission::Workspace;
    transcript.set_turn_records(vec![
        said_record,
        closed_turn(compacting, TurnStatus::Succeeded),
    ]);
    let said = meka_store::SaidStamp {
        turn_id: Some(said_in),
        created_at: "2026-10-12T12:00:00+00:00".to_string(),
    };
    transcript.load_page_above(LogPage {
        rows: vec![LogRow {
            id: 7,
            turn_id: Some(compacting),
            created_at: String::new(),
            said: Some(said),
            event: asked("kept?"),
            reply: None,
        }],
        more: false,
    });
    assert!(
        matches!(items(&transcript)[0], Item::Prompt {
            ran_under: RanUnder::Level(Permission::Workspace),
            ..
        }),
        "{:?}",
        items(&transcript)
    );
}

/// A call no result answered by the time its turn ended never ran: the live screen takes it
/// out as the turn ends, and a replay of the log, whose record keeps the reply that made it,
/// draws it nowhere. A call that was answered stays on both.
#[test]
fn a_call_that_never_ran_is_gone_live_and_on_a_replay() {
    let calls = |transcript: &Transcript| -> Vec<String> {
        items(transcript)
            .into_iter()
            .filter_map(|item| match item {
                Item::ToolCall { id, .. } => Some(id.clone()),
                _ => None,
            })
            .collect()
    };
    let call = |id: &str| ContentBlock::ToolUse {
        id: id.to_string(),
        name: "file_read".to_string(),
        input: serde_json::json!({}),
        unparsed: None,
        provider_fields: None,
    };
    let turn = Uuid::new_v4();
    let mut live = with_summary(TurnEndFact::DEFAULT_SUMMARY.to_vec());
    live.apply(FrontendEvent::TurnStarted { turn_id: turn });
    live.apply(FrontendEvent::ToolCallStarted {
        id: "never".to_string(),
        name: "file_read".to_string(),
        input: serde_json::json!({}),
        display_summary: None,
        unparsed: None,
    });
    live.apply(FrontendEvent::TurnEnded {
        turn_id: turn,
        ending: meka_base::turn::TurnEnding::canceled(
            meka_base::turn::TurnUsage::default(),
            meka_base::turn::CancelReason::Client,
        ),
    });
    assert!(calls(&live).is_empty(), "{:?}", calls(&live));

    let (answered, stopped) = (Uuid::new_v4(), Uuid::new_v4());
    let mut replayed = with_summary(TurnEndFact::DEFAULT_SUMMARY.to_vec());
    replayed.set_turn_records(vec![
        closed_turn(answered, TurnStatus::Succeeded),
        closed_turn(stopped, TurnStatus::Canceled),
    ]);
    let reply = |id: &str| {
        Event::Append(Message {
            role: Role::Assistant,
            content: vec![call(id)],
            provider_fields: None,
        })
    };
    replayed.load_page_above(in_turns(
        vec![
            (answered, asked("one?")),
            (answered, reply("ran")),
            (
                answered,
                Event::Append(Message {
                    role: Role::User,
                    content: vec![ContentBlock::ToolResult {
                        tool_use_id: "ran".into(),
                        content: vec![ToolResultContent::Text { text: "ok".into() }],
                        is_error: false,
                        display: None,
                    }],
                    provider_fields: None,
                }),
            ),
            (answered, said("One.")),
            (stopped, asked("two?")),
            (stopped, reply("never")),
        ],
        &[1, 2, 3, 4, 5, 6],
        false,
    ));
    assert_eq!(calls(&replayed), ["ran"]);
}

/// A call that never ran is drawn nowhere on a replay whichever page holds it: a cut reply's
/// by its record, wherever its turn ends, and one whose turn ends on another page, whether
/// that page was drawn first and the call's read above it, or the call's was drawn first and
/// the other read below it on the way back down.
#[test]
fn a_call_that_never_ran_is_gone_across_pages_and_when_cut() {
    use meka_base::conversation::{ReplyCut, ReplyRecord};
    let calls = |transcript: &Transcript| -> Vec<String> {
        items(transcript)
            .into_iter()
            .filter_map(|item| match item {
                Item::ToolCall { id, .. } => Some(id.clone()),
                _ => None,
            })
            .collect()
    };
    let reply = |id: &str| {
        Event::Append(Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: id.to_string(),
                name: "file_read".to_string(),
                input: serde_json::json!({}),
                unparsed: None,
                provider_fields: None,
            }],
            provider_fields: None,
        })
    };
    let mut cut = transcript();
    let mut page = page(vec![asked("one?"), reply("cut")], 1, false);
    page.rows[1].reply = Some(ReplyRecord {
        stop: None,
        cut: Some(ReplyCut::Stopped),
        model: None,
        profile: None,
        usage: None,
        provider_fields: None,
    });
    cut.load_page_above(page);
    assert!(calls(&cut).is_empty(), "{:?}", calls(&cut));

    let (stopped, after) = (Uuid::new_v4(), Uuid::new_v4());
    let mut paged = with_summary(TurnEndFact::DEFAULT_SUMMARY.to_vec());
    paged.set_turn_records(vec![
        closed_turn(stopped, TurnStatus::Canceled),
        closed_turn(after, TurnStatus::Succeeded),
    ]);
    paged.load_page_above(in_turns(
        vec![
            (stopped, said("Partial.")),
            (after, asked("two?")),
            (after, said("Two.")),
        ],
        &[3, 4, 5],
        true,
    ));
    paged.load_page_above(in_turns(
        vec![(stopped, asked("one?")), (stopped, reply("never"))],
        &[1, 2],
        false,
    ));
    assert!(calls(&paged).is_empty(), "{:?}", calls(&paged));

    let older = Uuid::new_v4();
    let mut scrolled = with_summary(TurnEndFact::DEFAULT_SUMMARY.to_vec());
    scrolled.set_turn_records(vec![
        closed_turn(older, TurnStatus::Succeeded),
        closed_turn(stopped, TurnStatus::Canceled),
        closed_turn(after, TurnStatus::Succeeded),
    ]);
    let newest = || {
        in_turns(
            vec![(after, asked("two?")), (after, said("Two."))],
            &[1500, 1501],
            true,
        )
    };
    let middle = || {
        in_turns(
            vec![(stopped, asked("one?")), (stopped, reply("never"))],
            &[1000, 1001],
            true,
        )
    };
    scrolled.load_page_above(newest());
    scrolled.load_page_above(middle());
    // A page this long leaves the window room for itself alone, which drops both newer ones.
    scrolled.load_page_above(in_turns(
        vec![(older, asked("zero?")), (older, said("Zero."))],
        &[1, 1999],
        false,
    ));
    scrolled.load_page_below(middle());
    scrolled.load_page_below(LogPage {
        more: false,
        ..newest()
    });
    assert!(calls(&scrolled).is_empty(), "{:?}", calls(&scrolled));
}

/// On a replay each recorded turn closes where its rows end: inside a page where the next
/// turn's rows begin, and at the log's end for the last one. A turn still open or unknown
/// closes nothing.
#[test]
fn a_replayed_turn_closes_where_its_rows_end() {
    let (first, second, open, unknown) = (
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
    );
    let mut transcript = with_summary(TurnEndFact::DEFAULT_SUMMARY.to_vec());
    let mut never_closed = closed_turn(open, TurnStatus::Succeeded);
    never_closed.ended_at = None;
    never_closed.status = None;
    transcript.set_turn_records(vec![
        closed_turn(first, TurnStatus::Succeeded),
        closed_turn(second, TurnStatus::Canceled),
        never_closed,
    ]);
    transcript.load_page_above(in_turns(
        vec![
            (first, asked("one?")),
            (first, said("One.")),
            (second, asked("two?")),
            (second, said("Tw")),
            (open, asked("three?")),
            (open, said("Three.")),
            (unknown, asked("four?")),
            (unknown, said("Four.")),
        ],
        &[1, 2, 3, 4, 5, 6, 7, 8],
        false,
    ));
    assert_eq!(kinds(&transcript), vec![
        "prompt", "text", "end", "prompt", "text", "end", "prompt", "text", "prompt", "text"
    ]);
    let texts = turn_end_texts(&transcript);
    assert!(
        texts[0].starts_with("Finished on 2026-10-1") && texts[0].ends_with("after 19m 19s"),
        "{texts:?}"
    );
    assert!(
        texts[1].starts_with("Interrupted on 2026-10-1"),
        "{texts:?}"
    );
}

/// A turn whose rows cross a page boundary closes once, where its rows end, whichever page
/// loads first; a turn that ends exactly at a boundary closes at the join.
#[test]
fn a_turn_across_two_pages_closes_once() {
    let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
    let records = || {
        vec![
            closed_turn(first, TurnStatus::Succeeded),
            closed_turn(second, TurnStatus::Succeeded),
        ]
    };
    // The second turn's rows straddle the pages.
    let mut straddling = with_summary(TurnEndFact::DEFAULT_SUMMARY.to_vec());
    straddling.set_turn_records(records());
    straddling.load_page_above(in_turns(vec![(second, said("rest."))], &[5], true));
    straddling.load_page_above(in_turns(
        vec![
            (first, asked("one?")),
            (first, said("One.")),
            (second, asked("two?")),
            (second, said("The first part and the ")),
        ],
        &[1, 2, 3, 4],
        false,
    ));
    assert_eq!(kinds(&straddling), vec![
        "prompt", "text", "end", "prompt", "text", "text", "end"
    ]);
    // The first turn ends exactly where the newer page begins.
    let mut at_the_join = with_summary(TurnEndFact::DEFAULT_SUMMARY.to_vec());
    at_the_join.set_turn_records(records());
    at_the_join.load_page_above(in_turns(
        vec![(second, asked("two?")), (second, said("Two."))],
        &[3, 4],
        true,
    ));
    at_the_join.load_page_above(in_turns(
        vec![(first, asked("one?")), (first, said("One."))],
        &[1, 2],
        false,
    ));
    assert_eq!(kinds(&at_the_join), vec![
        "prompt", "text", "end", "prompt", "text", "end"
    ]);
}

/// A page dropped from the window's end and read back below it finds the join's closing row
/// already drawn by the page above, and draws it no second time. Three pages, because two
/// that do not fit the window together can never meet in it.
#[test]
fn a_page_read_back_below_the_window_does_not_close_a_turn_twice() {
    let (zero, first, second) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let mut transcript = with_summary(TurnEndFact::DEFAULT_SUMMARY.to_vec());
    transcript.set_turn_records(vec![
        closed_turn(zero, TurnStatus::Succeeded),
        closed_turn(first, TurnStatus::Succeeded),
        closed_turn(second, TurnStatus::Canceled),
    ]);
    let newest = || {
        in_turns(
            vec![(second, asked("two?")), (second, said("Two."))],
            &[1500, 1501],
            true,
        )
    };
    transcript.load_page_above(newest());
    transcript.load_page_above(in_turns(
        vec![(first, asked("one?")), (first, said("One."))],
        &[1000, 1001],
        true,
    ));
    // Wide enough in row ids to push the newest page out of the window.
    transcript.load_page_above(in_turns(
        vec![(zero, asked("zero?")), (zero, said("Zero."))],
        &[1, 1998],
        false,
    ));
    assert_eq!(
        kinds(&transcript),
        vec!["prompt", "text", "end", "prompt", "text", "end"],
        "the newest page is out and the middle one still closes its turn at the join"
    );
    let mut back = newest();
    back.more = false;
    transcript.load_page_below(back);
    assert_eq!(kinds(&transcript), vec![
        "prompt", "text", "end", "prompt", "text", "end"
    ]);
    let texts = turn_end_texts(&transcript);
    assert!(
        texts[0].starts_with("Finished") && texts[1].starts_with("Interrupted"),
        "the oldest page went, the middle one kept its row and the newest closed itself: {texts:?}"
    );
}
/// The message a turn opens with is said as the stage directions a replay of the log says:
/// what reported, then the fire with its lateness, which only the live announcement knows.
/// The person's words are drawn as typed and the context block is Meka's, so neither says
/// anything here.
#[test]
fn a_turn_s_opening_says_its_report_and_its_fire_as_directions() {
    use meka_base::{
        conversation::{ContentBlock, Role},
        task::{BackgroundTask, TaskStatus},
    };
    let finished_at = Utc::now();
    let task = BackgroundTask {
        id: "7f3a1c22-0000-4000-8000-000000000000".to_string(),
        session_id: Uuid::nil(),
        tool: "shell_execute".to_string(),
        label: "cargo test".to_string(),
        status: TaskStatus::Completed,
        outcome: Some("ok".to_string()),
        scratchpad_entry: None,
        started_at: finished_at - chrono::Duration::seconds(30),
        finished_at: Some(finished_at),
        announced_at: None,
        delivered_at: Some(finished_at),
        subagent_id: None,
    };
    let mut transcript = transcript();
    transcript.apply(FrontendEvent::MessageAppended {
        message: Message {
            role: Role::User,
            content: vec![
                ContentBlock::TurnContext {
                    text: "[Context]".to_string(),
                },
                ContentBlock::BackgroundReport {
                    task_ids: vec![task.id.clone()],
                    text: "[Background task reporting]\nok".to_string(),
                },
                ContentBlock::Scheduled {
                    schedule_id: "1a2b3c4d-0000-4000-8000-000000000000".to_string(),
                    prompt: "stretch".to_string(),
                    text: "[Schedule 1a2b3c4d fired]\n\nstretch".to_string(),
                },
                ContentBlock::Text {
                    text: "typed".to_string(),
                    provider_fields: None,
                },
            ],
            provider_fields: None,
        },
        outcomes: vec![task],
        late: vec![meka_base::frontend::LateFire {
            block: 2,
            lateness: meka_base::frontend::FireLateness {
                late_by: chrono::Duration::hours(2),
                coalesced: 0,
            },
        }],
    });
    let drawn = items(&transcript);
    let notes: Vec<&str> = drawn
        .iter()
        .filter_map(|item| match item {
            Item::Notice { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(notes, [
        "Background task 7f3a1c22 finished after 30s",
        "Schedule 1a2b3c4d fired 2h late, replacing 1 missed occurrence: stretch",
    ]);
    assert!(
        !drawn
            .iter()
            .any(|item| matches!(item, Item::Prompt { text, .. } if text == "typed")),
        "the words are drawn as typed, not again on their announcement: {drawn:?}"
    );
}
/// An inbox item another client posted is drawn when the model reads it with a turn's
/// opening, as a replay draws it, and the delivery mark reaches it as it reaches the
/// screen's own; one the screen enqueued itself is not drawn a second time.
#[test]
fn an_inbox_item_from_elsewhere_is_drawn_when_the_opening_carries_it() {
    use meka_base::conversation::{ContentBlock, InboxClass, Role};
    let mut transcript = transcript();
    let own = Uuid::new_v4();
    transcript.push(Item::Prompt {
        text: "mine".to_string(),
        class: Some(InboxClass::Steer),
        inbox_id: Some(own),
        delivered: false,
        ran_under: RanUnder::Level(meka_base::permission::Permission::Read),
    });
    let foreign = Uuid::new_v4();
    let inbox = |id: Uuid, body: &str| ContentBlock::Inbox {
        item_id: Some(id),
        class: Some(InboxClass::Steer),
        source: Some("telegram".to_string()),
        body: body.to_string(),
        text: format!("[Message from telegram, arrived now]\n{body}"),
    };
    transcript.apply(FrontendEvent::MessageAppended {
        message: Message {
            role: Role::User,
            content: vec![
                ContentBlock::TurnContext {
                    text: "[Context]".to_string(),
                },
                inbox(own, "mine"),
                inbox(foreign, "from afar"),
            ],
            provider_fields: None,
        },
        outcomes: Vec::new(),
        late: Vec::new(),
    });
    let prompts = |transcript: &Transcript| -> Vec<(String, bool)> {
        items(transcript)
            .iter()
            .filter_map(|item| match item {
                Item::Prompt {
                    text, delivered, ..
                } => Some((text.clone(), *delivered)),
                _ => None,
            })
            .collect()
    };
    assert_eq!(
        prompts(&transcript),
        [
            ("mine".to_string(), false),
            ("from afar".to_string(), false)
        ],
        "the screen's own once, the other client's drawn as its words"
    );
    transcript.apply(FrontendEvent::InboxDelivered {
        item_ids: vec![own, foreign],
    });
    assert_eq!(prompts(&transcript), [
        ("mine".to_string(), true),
        ("from afar".to_string(), true)
    ]);
}

/// The list a resumed session hydrates is the list its replay drew last, which says nothing
/// new; a list that differs is drawn.
#[test]
fn a_resumed_session_shows_its_checklist_once() {
    let listed = vec![ChecklistItem {
        id: 1,
        text: "first thing".into(),
        status: meka_base::checklist::ChecklistStatus::Pending,
        reason: None,
        task: None,
    }];
    let mut transcript = transcript();
    // As a resume runs: the list the session hydrates is announced before the first page of
    // its log is read.
    transcript.set_log_end(Some(2));
    transcript.apply(FrontendEvent::ChecklistUpdated {
        items: listed.clone(),
    });
    transcript.load_page_above(page(
        vec![
            Event::Append(Message {
                role: Role::Assistant,
                content: vec![ContentBlock::ToolUse {
                    id: "c1".into(),
                    name: "checklist_add".into(),
                    input: serde_json::json!({"items": ["first thing"]}),
                    unparsed: None,
                    provider_fields: None,
                }],
                provider_fields: None,
            }),
            Event::Append(Message {
                role: Role::User,
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: "c1".into(),
                    content: vec![ToolResultContent::Text { text: "ok".into() }],
                    is_error: false,
                    display: Some(ResultDisplay {
                        checklist: Some(listed.clone()),
                        ..ResultDisplay::default()
                    }),
                }],
                provider_fields: None,
            }),
        ],
        1,
        false,
    ));
    let lists = |transcript: &Transcript| {
        items(transcript)
            .into_iter()
            .filter(|item| matches!(item, Item::Checklist { .. }))
            .count()
    };
    assert_eq!(lists(&transcript), 1);
    transcript.apply(FrontendEvent::ChecklistUpdated {
        items: listed.clone(),
    });
    assert_eq!(lists(&transcript), 1, "{:?}", items(&transcript));
    let mut moved = listed;
    moved[0].status = meka_base::checklist::ChecklistStatus::InProgress;
    transcript.apply(FrontendEvent::ChecklistUpdated { items: moved });
    assert_eq!(lists(&transcript), 2);
}

/// A reset lets go of what a replay of the log draws again in its own words, a nudge's stage
/// direction among it, and keeps what the host and the agent said that the log does not: a
/// warning, and a `!command` with its output.
#[test]
fn a_reset_keeps_what_the_log_does_not_say() {
    let mut transcript = transcript();
    transcript.apply(FrontendEvent::Nudged {
        kind: meka_base::conversation::NudgeKind::Checklist,
        text: "[Checklist: items are still open.]".into(),
    });
    transcript.apply(FrontendEvent::Notice(Notice::checklist_nudged(2, 1, 3)));
    transcript.apply(FrontendEvent::Notice(Notice::checklist_left_open(
        2, 3, false,
    )));
    transcript.push(Item::Prompt {
        text: "!ls".into(),
        class: None,
        inbox_id: None,
        delivered: true,
        ran_under: RanUnder::Shell,
    });
    transcript.push(Item::ShellOutput("total 0".into()));
    transcript.reset(None);
    let kept: Vec<String> = items(&transcript)
        .into_iter()
        .map(|item| match item {
            Item::Notice { text, .. } => text.clone(),
            Item::Prompt { text, .. } => text.clone(),
            Item::ShellOutput(text) => text.clone(),
            other => format!("{other:?}"),
        })
        .collect();
    assert_eq!(kept, vec![
        "Checklist: 2 items left open after 3 nudges".to_string(),
        "!ls".to_string(),
        "total 0".to_string(),
    ]);
}

/// A reply that made calls and stopped at the output limit is said in one row, live and on a
/// replay of the log, where its record says how it stopped: after the round's results and the
/// list they left. A round that stopped to have its calls run says nothing, and nor does a
/// reply whose calls never ran.
#[test]
fn a_round_cut_short_is_said_live_and_on_a_replay() {
    use meka_base::conversation::{ReplyRecord, Stop, StopReason};
    let listed = vec![ChecklistItem {
        id: 1,
        text: "first thing".into(),
        status: meka_base::checklist::ChecklistStatus::Pending,
        reason: None,
        task: None,
    }];
    let row = |id: i64, event: Event, reply: Option<ReplyRecord>| LogRow {
        id,
        turn_id: None,
        created_at: String::new(),
        said: None,
        event,
        reply,
    };
    let page = |stop_reason, answered: bool| {
        let mut rows = vec![row(
            1,
            Event::Append(Message {
                role: Role::Assistant,
                content: vec![ContentBlock::ToolUse {
                    id: "call-1".to_string(),
                    name: "checklist_add".to_string(),
                    input: serde_json::json!({}),
                    unparsed: None,
                    provider_fields: None,
                }],
                provider_fields: None,
            }),
            Some(ReplyRecord {
                stop: Some(Stop::of(stop_reason)),
                cut: None,
                model: None,
                profile: None,
                usage: None,
                provider_fields: None,
            }),
        )];
        if answered {
            rows.push(row(
                2,
                Event::Append(Message {
                    role: Role::User,
                    content: vec![ContentBlock::ToolResult {
                        tool_use_id: "call-1".into(),
                        content: vec![ToolResultContent::Text { text: "ok".into() }],
                        is_error: false,
                        display: Some(ResultDisplay {
                            checklist: Some(listed.clone()),
                            ..ResultDisplay::default()
                        }),
                    }],
                    provider_fields: None,
                }),
                None,
            ));
        }
        LogPage { rows, more: false }
    };
    let notes = |transcript: &Transcript| -> Vec<String> {
        items(transcript)
            .into_iter()
            .filter_map(|item| match item {
                Item::Notice { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect()
    };
    let mut live = transcript();
    live.apply(FrontendEvent::ReplyStopped {
        stop_reason: StopReason::MaxTokens,
    });
    let mut replayed = transcript();
    replayed.load_page_above(page(StopReason::MaxTokens, true));
    assert_eq!(notes(&live), ["Reply hit the output limit"]);
    assert_eq!(notes(&replayed), notes(&live));
    assert!(
        matches!(items(&replayed)[..], [
            Item::ToolCall { .. },
            Item::Checklist { .. },
            Item::Notice { .. }
        ]),
        "{:?}",
        items(&replayed)
    );
    let mut round = transcript();
    round.load_page_above(page(StopReason::ToolUse, true));
    assert!(notes(&round).is_empty(), "{:?}", notes(&round));
    let mut never_ran = transcript();
    never_ran.load_page_above(page(StopReason::MaxTokens, false));
    assert!(notes(&never_ran).is_empty(), "{:?}", notes(&never_ran));
}

/// A reply a wire split into text blocks is drawn as one text, on a replay as live, where its
/// words streamed into one.
#[test]
fn a_reply_split_into_text_blocks_is_one_text_on_a_replay() {
    let text = |words: &str| ContentBlock::Text {
        text: words.to_string(),
        provider_fields: None,
    };
    let mut live = transcript();
    live.apply(FrontendEvent::AssistantTextDelta("The answer is ".into()));
    live.apply(FrontendEvent::AssistantTextDelta("42.".into()));
    live.apply(FrontendEvent::TurnFinished);
    let mut replayed = transcript();
    replayed.load_page_above(page(
        vec![Event::Append(Message {
            role: Role::Assistant,
            content: vec![text("The answer is "), text("42.")],
            provider_fields: None,
        })],
        1,
        false,
    ));
    let texts = |transcript: &Transcript| -> Vec<String> {
        items(transcript)
            .into_iter()
            .filter_map(|item| match item {
                Item::Text { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect()
    };
    assert_eq!(texts(&replayed), ["The answer is 42."]);
    assert_eq!(texts(&replayed), texts(&live));
}

/// A thinking block with no words is no step, live or on a replay of the log: the live run
/// lets its counter go as it ends, a whole block that comes with no words is not drawn, and
/// a replay draws none, so the folds count alike. A reply that held nothing else is said to be
/// empty, in one wording on both.
#[test]
fn a_thinking_block_with_no_words_is_no_step() {
    let mut live = transcript();
    live.apply(FrontendEvent::ThinkingProgress {
        estimated_tokens: Some(40),
    });
    live.apply(FrontendEvent::ThinkingEnded);
    live.apply(FrontendEvent::ThinkingBlock {
        content: String::new(),
    });
    live.apply(FrontendEvent::NoAnswer);
    assert_eq!(items(&live), vec![&Item::note(NO_ANSWER)]);
    let mut replayed = transcript();
    replayed.load_page_above(page(
        vec![Event::Append(Message {
            role: Role::Assistant,
            content: vec![ContentBlock::Thinking {
                parts: vec![meka_base::conversation::ReasoningPart::reasoning("")],
                opaque: None,
                provider_fields: None,
            }],
            provider_fields: None,
        })],
        1,
        false,
    ));
    assert_eq!(items(&replayed), vec![&Item::note(NO_ANSWER)]);
}

/// A reply cut short before it answered did not end, so a replay says nothing of an answer for
/// it, as the live screen said nothing: its turn's row says what cut it.
#[test]
fn a_reply_cut_before_it_answered_is_not_said_to_have_answered_nothing() {
    use meka_base::conversation::{ReplyCut, ReplyRecord};
    let mut replayed = transcript();
    replayed.load_page_above(LogPage {
        rows: vec![LogRow {
            id: 1,
            turn_id: None,
            created_at: String::new(),
            said: None,
            event: Event::Append(Message {
                role: Role::Assistant,
                content: vec![ContentBlock::Thinking {
                    parts: vec![meka_base::conversation::ReasoningPart::reasoning("Working")],
                    opaque: None,
                    provider_fields: None,
                }],
                provider_fields: None,
            }),
            reply: Some(ReplyRecord {
                stop: None,
                cut: Some(ReplyCut::Failed),
                model: None,
                profile: None,
                usage: None,
                provider_fields: None,
            }),
        }],
        more: false,
    });
    assert!(
        !items(&replayed).contains(&&Item::note(NO_ANSWER)),
        "{:?}",
        items(&replayed)
    );
}

/// What the log never holds is not left drawn live: answer text of spaces alone once its
/// stream closes, and a call still being written when its turn ended.
#[test]
fn what_the_log_never_holds_is_not_left_drawn() {
    let mut transcript = transcript();
    transcript.apply(FrontendEvent::AssistantTextDelta("  \n".into()));
    transcript.apply(FrontendEvent::ToolCallComposing {
        id: "c1".into(),
        name: "shell_execute".into(),
    });
    assert!(
        matches!(items(&transcript)[..], [Item::ToolCall { .. }]),
        "{:?}",
        items(&transcript)
    );
    transcript.apply(FrontendEvent::TurnEnded {
        turn_id: Uuid::new_v4(),
        ending: meka_base::turn::TurnEnding::succeeded(
            meka_base::conversation::StopReason::EndTurn,
            meka_base::turn::TurnUsage::default(),
        ),
    });
    assert!(
        !items(&transcript)
            .iter()
            .any(|item| matches!(item, Item::ToolCall { .. })),
        "{:?}",
        items(&transcript)
    );
}

/// A result read on a page below goes to the last call with its id on the page above that
/// has none, which is its own where a provider reuses call ids round to round.
#[test]
fn a_result_from_the_page_below_goes_to_its_own_call() {
    let call = || {
        Event::Append(Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: "call_0".into(),
                name: "shell_execute".into(),
                input: serde_json::json!({"command": "ls"}),
                unparsed: None,
                provider_fields: None,
            }],
            provider_fields: None,
        })
    };
    let result = |text: &str| {
        Event::Append(Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: "call_0".into(),
                content: vec![ToolResultContent::Text { text: text.into() }],
                is_error: false,
                display: None,
            }],
            provider_fields: None,
        })
    };
    let results = |above: Vec<Event>| {
        let rows = above.len() as i64;
        let mut transcript = transcript();
        transcript.load_page_above(page(vec![result("second")], rows + 1, true));
        transcript.load_page_above(page(above, 1, false));
        items(&transcript)
            .into_iter()
            .filter_map(|item| match item {
                Item::ToolCall { result, .. } => Some(result.clone()),
                _ => None,
            })
            .collect::<Vec<Option<String>>>()
    };
    assert_eq!(
        results(vec![call(), result("first"), call()]),
        vec![Some("first".to_string()), Some("second".to_string())],
        "the result goes to the call that has none"
    );
    assert_eq!(
        results(vec![call(), call(), result("first")]),
        vec![Some("second".to_string()), Some("first".to_string())],
        "a call that has its result keeps it"
    );
    assert_eq!(
        results(vec![call(), call()]),
        vec![None, Some("second".to_string())],
        "of two calls with none, the later is the one the result follows"
    );
}

/// What the screen draws for an event that comes before the log has a row for it stands
/// where the log puts it: a compaction before the turn opens, and a report its opening
/// carries ahead of the words, above the prompt typed for it.
#[test]
fn what_comes_before_a_turn_s_words_stands_above_its_prompt() {
    let pending = Item::Prompt {
        text: "typed".into(),
        class: None,
        inbox_id: None,
        delivered: true,
        ran_under: RanUnder::Pending,
    };
    let shape = |transcript: &Transcript| -> Vec<&'static str> {
        items(transcript)
            .into_iter()
            .map(|item| match item {
                Item::Prompt { .. } => "prompt",
                Item::Compaction { .. } => "compaction",
                Item::Notice { .. } => "note",
                _ => "other",
            })
            .collect()
    };
    let mut compacted = transcript();
    compacted.push(pending.clone());
    compacted.apply(FrontendEvent::TurnStarted {
        turn_id: Uuid::new_v4(),
    });
    compacted.apply(FrontendEvent::Compacted {
        id: "c1".into(),
        record: meka_base::conversation::CompactionRecord::for_test(),
        generation: 1,
    });
    assert_eq!(shape(&compacted), vec!["compaction", "prompt"]);
    let mut reported = transcript();
    reported.push(pending);
    reported.apply(FrontendEvent::TurnStarted {
        turn_id: Uuid::new_v4(),
    });
    reported.apply(FrontendEvent::TurnOpened {
        permission: meka_base::permission::Permission::Read,
    });
    reported.apply(FrontendEvent::MessageAppended {
        message: Message {
            role: Role::User,
            content: vec![
                ContentBlock::BackgroundReport {
                    task_ids: Vec::new(),
                    text: "[Background task reporting]".into(),
                },
                ContentBlock::Text {
                    text: "typed".into(),
                    provider_fields: None,
                },
            ],
            provider_fields: None,
        },
        outcomes: Vec::new(),
        late: Vec::new(),
    });
    assert_eq!(shape(&reported), vec!["note", "prompt"]);
}

/// A call still being written when its turn ended is let go without moving the answer the
/// turn was streaming off its place, so the answer still closes when the turn's last row
/// comes.
#[test]
fn letting_a_half_written_call_go_keeps_the_answer_open_where_it_is() {
    let mut transcript = transcript();
    transcript.apply(FrontendEvent::ToolCallComposing {
        id: "c1".into(),
        name: "shell_execute".into(),
    });
    transcript.apply(FrontendEvent::AssistantTextDelta("- one\n  two".into()));
    transcript.apply(FrontendEvent::TurnEnded {
        turn_id: Uuid::new_v4(),
        ending: meka_base::turn::TurnEnding::failed(
            &meka_base::error::MekaError::Interrupted,
            meka_base::turn::TurnUsage::default(),
        ),
    });
    transcript.push(Item::Error("Stopped".into()));
    assert!(
        matches!(items(&transcript)[0], Item::Text {
            streaming: false,
            ..
        }),
        "{:?}",
        items(&transcript)
    );
}

/// A checklist nudge's counted direction stands for the nudge, which a replay of the log says
/// in its own words, so a reset lets it go; a nudge that says nothing marks no notice, and the
/// warning after it stays.
#[test]
fn only_a_checklist_nudge_s_direction_is_the_log_s() {
    let notes = |transcript: &Transcript| -> Vec<String> {
        items(transcript)
            .into_iter()
            .filter_map(|item| match item {
                Item::Notice { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect()
    };
    let mut nudged = transcript();
    nudged.apply(FrontendEvent::Nudged {
        kind: meka_base::conversation::NudgeKind::Checklist,
        text: "[Checklist]".into(),
    });
    nudged.apply(FrontendEvent::Notice(Notice::checklist_nudged(2, 1, 3)));
    assert_eq!(notes(&nudged), vec![
        "Checklist: 2 open items, continuing, nudge 1 of 3".to_string()
    ]);
    nudged.reset(None);
    assert!(notes(&nudged).is_empty(), "the log says it");
    let mut quiet = transcript();
    quiet.apply(FrontendEvent::Nudged {
        kind: meka_base::conversation::NudgeKind::VisibleReply,
        text: "[Answer]".into(),
    });
    quiet.apply(FrontendEvent::Notice(Notice::checklist_left_open(
        1, 3, false,
    )));
    assert_eq!(notes(&quiet), vec![
        "Checklist: 1 item left open after 3 nudges".to_string()
    ]);
    quiet.reset(None);
    assert_eq!(notes(&quiet).len(), 1, "the log does not say it");
}

/// A prompt sent for a turn that never opened, one refused before it began, is drawn as no
/// turn's once the host has answered, and a later turn's opening does not take it.
#[test]
fn a_refused_prompt_takes_no_later_turn_s_level() {
    let mut transcript = transcript();
    transcript.push(Item::Prompt {
        text: "first".into(),
        class: None,
        inbox_id: None,
        delivered: true,
        ran_under: RanUnder::Pending,
    });
    transcript.settle_unopened_prompts();
    transcript.apply(FrontendEvent::TurnOpened {
        permission: meka_base::permission::Permission::Workspace,
    });
    assert!(
        matches!(items(&transcript)[0], Item::Prompt {
            ran_under: RanUnder::Unrecorded,
            ..
        }),
        "{:?}",
        items(&transcript)
    );
}

/// Switching to another session lets go of everything the screen showed of the last, its
/// notes and its shell's output among them.
#[test]
fn switching_sessions_lets_the_last_one_go() {
    let mut transcript = transcript();
    transcript.push(Item::note("Connected to 'exa'"));
    transcript.push(Item::ShellOutput("marker".into()));
    transcript.forget_session();
    assert!(items(&transcript).is_empty(), "{:?}", items(&transcript));
}

/// Another client's message that lands at a round boundary is drawn as a prompt, and one the
/// screen enqueued itself is not drawn twice.
#[test]
fn another_client_s_message_is_drawn_where_it_lands() {
    let mine = Uuid::new_v4();
    let mut transcript = transcript();
    transcript.push(Item::Prompt {
        text: "mine".into(),
        class: Some(InboxClass::Steer),
        inbox_id: Some(mine),
        delivered: false,
        ran_under: RanUnder::Pending,
    });
    let block = |id: Uuid, body: &str| ContentBlock::Inbox {
        item_id: Some(id),
        class: Some(InboxClass::Steer),
        source: None,
        body: body.into(),
        text: body.into(),
    };
    transcript.apply(FrontendEvent::InboxAppended {
        blocks: vec![block(mine, "mine"), block(Uuid::new_v4(), "from afar")],
        late: Vec::new(),
    });
    let prompts: Vec<&str> = items(&transcript)
        .into_iter()
        .filter_map(|item| match item {
            Item::Prompt { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(prompts, vec!["mine", "from afar"]);
}

/// A fire read behind a round's results is said where it lands, as the stage direction a
/// replay says, with how late it ran when the announcement names it; a replay of the message
/// says the same row after the round's results, without the lateness.
#[test]
fn a_fire_read_behind_a_round_is_said_where_it_lands_and_replayed_there() {
    let schedule_id = "1a2b3c4d-0000-4000-8000-000000000000";
    let fire = || ContentBlock::Scheduled {
        schedule_id: schedule_id.into(),
        prompt: "check the deploy".into(),
        text: "[Schedule 1a2b3c4d fired now]\n\ncheck the deploy".into(),
    };
    let shown = |transcript: &Transcript| -> Vec<String> {
        items(transcript)
            .into_iter()
            .map(|item| match item {
                Item::ToolCall { id, .. } => format!("call {id}"),
                Item::Notice { text, .. } => text.clone(),
                other => format!("{other:?}"),
            })
            .collect()
    };
    let live = |late: Vec<meka_base::frontend::LateFire>| {
        let mut transcript = transcript();
        transcript.apply(FrontendEvent::ToolCallStarted {
            id: "c1".into(),
            name: "shell_execute".into(),
            input: serde_json::json!({"command": "ls"}),
            display_summary: Some("ls".into()),
            unparsed: None,
        });
        transcript.apply(FrontendEvent::ToolCallCompleted {
            id: "c1".into(),
            name: "shell_execute".into(),
            is_error: false,
            content: vec![ToolResultContent::Text { text: "a\n".into() }],
            metadata: None,
            display: None,
        });
        transcript.apply(FrontendEvent::InboxAppended {
            blocks: vec![fire()],
            late,
        });
        shown(&transcript)
    };
    assert_eq!(
        live(vec![meka_base::frontend::LateFire {
            block: 0,
            lateness: meka_base::frontend::FireLateness {
                late_by: chrono::Duration::hours(2),
                coalesced: 2,
            },
        }]),
        [
            "call c1",
            "Schedule 1a2b3c4d fired 2h late, replacing 3 missed occurrences: check the deploy"
        ]
    );
    let on_time = live(Vec::new());
    assert_eq!(on_time, [
        "call c1",
        "Schedule 1a2b3c4d fired: check the deploy"
    ]);

    let mut replayed = transcript();
    replayed.load_page_above(page(
        vec![
            Event::Append(Message {
                role: Role::Assistant,
                content: vec![ContentBlock::ToolUse {
                    id: "c1".into(),
                    name: "shell_execute".into(),
                    input: serde_json::json!({"command": "ls"}),
                    unparsed: None,
                    provider_fields: None,
                }],
                provider_fields: None,
            }),
            Event::Append(Message {
                role: Role::User,
                content: vec![
                    ContentBlock::ToolResult {
                        tool_use_id: "c1".into(),
                        content: vec![ToolResultContent::Text { text: "a\n".into() }],
                        is_error: false,
                        display: None,
                    },
                    fire(),
                ],
                provider_fields: None,
            }),
        ],
        1,
        false,
    ));
    assert_eq!(shown(&replayed), on_time);
}

/// Two fires of one schedule read together, as a rewind that put an older one back beside the
/// one waiting leaves them, each say how late they ran.
#[test]
fn two_fires_of_one_schedule_read_together_each_say_their_own_lateness() {
    let fire = || ContentBlock::Scheduled {
        schedule_id: "1a2b3c4d-0000-4000-8000-000000000000".into(),
        prompt: "check the deploy".into(),
        text: "[Schedule 1a2b3c4d fired]\n\ncheck the deploy".into(),
    };
    let late = |block, hours, coalesced| meka_base::frontend::LateFire {
        block,
        lateness: meka_base::frontend::FireLateness {
            late_by: chrono::Duration::hours(hours),
            coalesced,
        },
    };
    let mut transcript = transcript();
    transcript.apply(FrontendEvent::InboxAppended {
        blocks: vec![fire(), fire()],
        late: vec![late(0, 2, 2), late(1, 1, 0)],
    });
    let drawn = items(&transcript);
    let notes: Vec<&str> = drawn
        .iter()
        .filter_map(|item| match item {
            Item::Notice { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(notes, [
        "Schedule 1a2b3c4d fired 2h late, replacing 3 missed occurrences: check the deploy",
        "Schedule 1a2b3c4d fired 1h late, replacing 1 missed occurrence: check the deploy",
    ]);
}

fn succeeded() -> FrontendEvent {
    FrontendEvent::TurnEnded {
        turn_id: Uuid::new_v4(),
        ending: meka_base::turn::TurnEnding::succeeded(
            meka_base::conversation::StopReason::EndTurn,
            meka_base::turn::TurnUsage::default(),
        ),
    }
}

/// A batch's checklist is replayed where the live screen drew it: after the batch's results
/// and ahead of a report and a message that rode the same message, which live are announced
/// after the list.
#[test]
fn a_replayed_batch_s_checklist_comes_before_what_arrived_behind_it() {
    use meka_base::checklist::{ChecklistItem, ChecklistStatus};
    let list = vec![ChecklistItem {
        id: 1,
        text: "first thing".into(),
        status: ChecklistStatus::Pending,
        reason: None,
        task: None,
    }];
    let events = vec![
        Event::Append(Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: "a".into(),
                name: "checklist_add".into(),
                input: serde_json::json!({"items": ["first thing"]}),
                unparsed: None,
                provider_fields: None,
            }],
            provider_fields: None,
        }),
        Event::Append(Message {
            role: Role::User,
            content: vec![
                ContentBlock::ToolResult {
                    tool_use_id: "a".into(),
                    content: vec![ToolResultContent::Text { text: "ok".into() }],
                    is_error: false,
                    display: Some(ResultDisplay {
                        checklist: Some(list.clone()),
                        ..Default::default()
                    }),
                },
                ContentBlock::BackgroundReport {
                    task_ids: vec!["7f3a1c22".into()],
                    text: "[Background task reporting]".into(),
                },
                ContentBlock::Inbox {
                    item_id: None,
                    class: Some(InboxClass::Steer),
                    source: None,
                    body: "look here".into(),
                    text: "look here".into(),
                },
            ],
            provider_fields: None,
        }),
    ];
    let mut transcript = transcript();
    transcript.load_page_above(page(events, 1, false));
    let kinds: Vec<&str> = items(&transcript)
        .into_iter()
        .map(|item| match item {
            Item::ToolCall { .. } => "call",
            Item::Checklist { .. } => "checklist",
            Item::Notice { .. } => "report",
            Item::Prompt { .. } => "prompt",
            _ => "other",
        })
        .collect();
    assert_eq!(kinds, ["call", "checklist", "report", "prompt"]);
}

/// A call the turn never ran, written whole and cut before it was run, goes when the turn
/// ends, as one still being written does: the log holds neither.
#[test]
fn a_call_the_turn_never_ran_goes_when_it_ends() {
    let mut transcript = transcript();
    transcript.apply(FrontendEvent::ToolCallStarted {
        id: "ran".into(),
        name: "file_read".into(),
        input: serde_json::json!({"path": "a.txt"}),
        display_summary: Some("a.txt".into()),
        unparsed: None,
    });
    transcript.apply(FrontendEvent::ToolCallCompleted {
        id: "ran".into(),
        name: "file_read".into(),
        is_error: false,
        content: Vec::new(),
        metadata: None,
        display: None,
    });
    transcript.apply(FrontendEvent::ToolCallStarted {
        id: "cut".into(),
        name: "file_read".into(),
        input: serde_json::json!({"path": "b.txt"}),
        display_summary: Some("b.txt".into()),
        unparsed: None,
    });
    transcript.apply(succeeded());
    let calls: Vec<&str> = items(&transcript)
        .into_iter()
        .filter_map(|item| match item {
            Item::ToolCall { id, .. } => Some(id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(calls, ["ran"]);
}

/// A call its round dropped goes at once, while the turn goes on, and a later call under the
/// same id keeps its row: the log holds none of the dropped one.
#[test]
fn a_call_its_round_dropped_goes_while_the_turn_goes_on() {
    let mut transcript = transcript();
    let started = |path: &str| FrontendEvent::ToolCallStarted {
        id: "call_0".into(),
        name: "file_read".into(),
        input: serde_json::json!({ "path": path }),
        display_summary: Some(path.to_string()),
        unparsed: None,
    };
    transcript.apply(started("a.txt"));
    transcript.apply(FrontendEvent::ToolCallDropped {
        id: "call_0".into(),
        started: true,
    });
    transcript.apply(started("b.txt"));
    let calls: Vec<String> = items(&transcript)
        .into_iter()
        .filter_map(|item| match item {
            Item::ToolCall { summary, .. } => Some(format!("{summary:?}")),
            _ => None,
        })
        .collect();
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert!(calls[0].contains("b.txt"), "{calls:?}");
}

/// A drop names the call by its state as well as its id: one whose arguments never finished
/// goes, while a running call under another drop's id stays.
#[test]
fn a_dropped_call_goes_by_its_state() {
    let mut transcript = transcript();
    transcript.apply(FrontendEvent::ToolCallComposing {
        id: "a".into(),
        name: "file_write".into(),
    });
    transcript.apply(FrontendEvent::ToolCallDropped {
        id: "a".into(),
        started: false,
    });
    transcript.apply(FrontendEvent::ToolCallStarted {
        id: "b".into(),
        name: "file_read".into(),
        input: serde_json::json!({"path": "b.txt"}),
        display_summary: Some("b.txt".into()),
        unparsed: None,
    });
    transcript.apply(FrontendEvent::ToolCallDropped {
        id: "b".into(),
        started: false,
    });
    let calls: Vec<&str> = items(&transcript)
        .into_iter()
        .filter_map(|item| match item {
            Item::ToolCall { id, .. } => Some(id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(calls, ["b"]);
}

/// A followup typed while a turn ran is drawn again at the end once it is sent, where the
/// turn it opens begins, as a replay draws it; the copy that waited where it was typed goes.
#[test]
fn a_sent_followup_is_drawn_where_its_turn_begins() {
    let mut transcript = transcript();
    let waiting = transcript.push(Item::Prompt {
        text: "second please".into(),
        class: Some(InboxClass::Followup),
        inbox_id: None,
        delivered: false,
        ran_under: RanUnder::Pending,
    });
    transcript.push(Item::note("Read 2 files"));
    transcript.apply(succeeded());
    transcript.send_followup(waiting, "second please".into());
    let shown = items(&transcript);
    assert!(
        matches!(shown.last(), Some(Item::Prompt { text, class: None, delivered: true, .. })
            if text == "second please"),
        "{shown:?}"
    );
    let prompts = shown
        .iter()
        .filter(|item| matches!(item, Item::Prompt { .. }))
        .count();
    assert_eq!(prompts, 1, "{shown:?}");
}

/// A reset lets go of what was said while a turn ran, whose place the replay cannot give back,
/// and keeps what the host said between turns and the shell's commands.
#[test]
fn a_reset_lets_go_of_what_a_turn_said_and_keeps_what_was_said_between_turns() {
    let mut transcript = transcript();
    transcript.push(Item::note("Connected to 'exa'"));
    transcript.push(Item::Log {
        target: "meka::mcp".into(),
        message: "listed 4 tools".into(),
    });
    transcript.apply(FrontendEvent::TurnStarted {
        turn_id: Uuid::new_v4(),
    });
    transcript.push(Item::Notice {
        level: NoticeLevel::Warn,
        text: "Interrupted".into(),
    });
    transcript.push(Item::Log {
        target: "meka::agent::turn".into(),
        message: "turn started".into(),
    });
    transcript.push(Item::Error("provider error: down".into()));
    transcript.push(Item::Prompt {
        text: "ls".into(),
        class: None,
        inbox_id: None,
        delivered: true,
        ran_under: RanUnder::Shell,
    });
    transcript.apply(succeeded());
    transcript.reset(None);
    let shown = items(&transcript);
    assert!(
        matches!(shown[..], [
            Item::Notice { .. },
            Item::Log { .. },
            Item::Prompt { .. }
        ]),
        "{shown:?}"
    );
    assert!(
        matches!(shown[1], Item::Log { message, .. } if message == "listed 4 tools"),
        "{shown:?}"
    );
    assert!(
        matches!(shown[0], Item::Notice { text, .. } if text == "Connected to 'exa'"),
        "{shown:?}"
    );
}

/// A steer the screen drew that its turn took ends delivered, in the turn's level, when the
/// turn ends before the provider read it, as a replay of the log draws it.
#[test]
fn a_drawn_steer_its_turn_took_is_delivered_when_the_turn_ends() {
    use meka_base::permission::Permission;
    let mine = Uuid::new_v4();
    let mut transcript = transcript();
    transcript.apply(FrontendEvent::TurnOpened {
        permission: Permission::Workspace,
    });
    transcript.push(Item::Prompt {
        text: "mine".into(),
        class: Some(InboxClass::Steer),
        inbox_id: Some(mine),
        delivered: false,
        ran_under: RanUnder::Pending,
    });
    transcript.apply(FrontendEvent::InboxAppended {
        blocks: vec![ContentBlock::Inbox {
            item_id: Some(mine),
            class: Some(InboxClass::Steer),
            source: None,
            body: "mine".into(),
            text: "mine".into(),
        }],
        late: Vec::new(),
    });
    transcript.apply(FrontendEvent::TurnEnded {
        turn_id: Uuid::new_v4(),
        ending: meka_base::turn::TurnEnding::failed(
            &meka_base::error::MekaError::Usage("down".into()),
            meka_base::turn::TurnUsage::default(),
        ),
    });
    assert!(
        matches!(items(&transcript)[0], Item::Prompt {
            delivered: true,
            ran_under: RanUnder::Level(Permission::Workspace),
            ..
        }),
        "{:?}",
        items(&transcript)
    );
}

/// The checklist a resumed session is announced with while its log is still being read waits
/// for the first page, whichever door resumed it, and lands where it was announced, never
/// inside a turn that streams meanwhile; one the page draws last is not drawn again.
#[test]
fn a_resumed_session_s_checklist_waits_for_its_first_page() {
    use meka_base::checklist::{ChecklistItem, ChecklistStatus};
    let list = vec![ChecklistItem {
        id: 1,
        text: "first thing".into(),
        status: ChecklistStatus::Pending,
        reason: None,
        task: None,
    }];
    let mut transcript = transcript();
    transcript.push(Item::note("from the session before"));
    transcript.forget_session();
    transcript.apply(FrontendEvent::ChecklistUpdated {
        items: list.clone(),
    });
    transcript.apply(FrontendEvent::AssistantTextDelta("an answer ".into()));
    assert!(
        !items(&transcript)
            .iter()
            .any(|item| matches!(item, Item::Checklist { .. })),
        "held for the page: {:?}",
        items(&transcript)
    );
    transcript.load_page_above(page(vec![said("before")], 1, false));
    transcript.apply(FrontendEvent::AssistantTextDelta("goes on".into()));
    let shown = items(&transcript);
    assert!(
        matches!(shown[..], [Item::Text { .. }, Item::Checklist { .. }, Item::Text { text, .. }]
            if text == "an answer goes on"),
        "{shown:?}"
    );
}

/// Another notice between a checklist nudge and its stage direction leaves the nudge waiting
/// for it, so the direction is still the one a reload lets go of for the replay's.
#[test]
fn a_notice_between_a_nudge_and_its_direction_leaves_the_nudge_waiting() {
    let mut transcript = transcript();
    transcript.apply(FrontendEvent::Nudged {
        kind: meka_base::conversation::NudgeKind::Checklist,
        text: "items are open".into(),
    });
    transcript.apply(FrontendEvent::Notice(Notice::info("Connected to 'exa'")));
    transcript.apply(FrontendEvent::Notice(Notice::checklist_nudged(1, 1, 3)));
    transcript.reset(None);
    let shown = items(&transcript);
    assert!(
        matches!(shown[..], [Item::Notice { text, .. }] if text == "Connected to 'exa'"),
        "{shown:?}"
    );
}

/// A report riding a prompt of images alone stands ahead of the images, as a replay of the log
/// draws the message.
#[test]
fn a_report_riding_an_image_prompt_stands_ahead_of_it() {
    use meka_base::permission::Permission;
    let mut transcript = transcript();
    transcript.push(Item::Image(crate::render::tui::Picture::unread()));
    transcript.apply(FrontendEvent::TurnStarted {
        turn_id: Uuid::new_v4(),
    });
    transcript.apply(FrontendEvent::TurnOpened {
        permission: Permission::Read,
    });
    transcript.apply(FrontendEvent::MessageAppended {
        message: Message {
            role: Role::User,
            content: vec![
                ContentBlock::BackgroundReport {
                    task_ids: vec!["7f3a1c22".into()],
                    text: "[Background task reporting]".into(),
                },
                ContentBlock::Image {
                    source: meka_base::image::ImageSource::Base64 {
                        media_type: "image/png".into(),
                        data: String::new(),
                    },
                },
            ],
            provider_fields: None,
        },
        outcomes: Vec::new(),
        late: Vec::new(),
    });
    assert!(
        matches!(items(&transcript)[..], [
            Item::Notice { .. },
            Item::Image(_)
        ]),
        "{:?}",
        items(&transcript)
    );
}

/// A transcript whose screen shows thinking open while it streams.
fn streaming_open() -> Transcript {
    let mut transcript = transcript();
    transcript.settings.expand_streaming_thinking = true;
    transcript
}

/// Whether each thinking item on screen is open, in order.
fn thoughts_open(transcript: &Transcript) -> Vec<bool> {
    transcript
        .drawn()
        .filter(|entry| matches!(entry.item, Item::Thinking { .. }))
        .map(|entry| entry.expanded)
        .collect()
}

/// A thought shows open while it streams and folds once it has ended and the screen asks,
/// which it does only while the view follows the bottom; ended by the answer or by its own
/// end, each thought of a turn does the same.
#[test]
fn a_streaming_thought_shows_open_and_folds_once_it_has_ended() {
    let mut transcript = streaming_open();
    transcript.apply(FrontendEvent::ThinkingDelta("weighing the header".into()));
    assert_eq!(thoughts_open(&transcript), [true], "open as it streams");
    transcript.fold_streamed_thinking();
    assert_eq!(thoughts_open(&transcript), [true], "still streaming");
    transcript.apply(FrontendEvent::AssistantTextDelta("The header.".into()));
    assert_eq!(
        thoughts_open(&transcript),
        [true],
        "ended, it waits for the screen to ask"
    );
    transcript.fold_streamed_thinking();
    assert_eq!(thoughts_open(&transcript), [false], "folded once asked");
    transcript.apply(FrontendEvent::ThinkingDelta("and the footer".into()));
    assert_eq!(thoughts_open(&transcript), [false, true]);
    transcript.apply(FrontendEvent::ThinkingBlock {
        content: "and the footer".into(),
    });
    transcript.fold_streamed_thinking();
    assert_eq!(thoughts_open(&transcript), [false, false]);
}

/// A thought flipped by hand, or shown by the thinking toggle, is left as it was set when it
/// ends; once the toggle hides every thought again, the next one shows open as it streams.
#[test]
fn a_streaming_thought_taken_over_is_left_as_it_was_set() {
    let mut transcript = streaming_open();
    transcript.apply(FrontendEvent::ThinkingDelta("first".into()));
    let id = transcript
        .drawn()
        .find(|entry| matches!(entry.item, Item::Thinking { .. }))
        .map(|entry| entry.id)
        .expect("the thought");
    assert!(transcript.toggle_item(id));
    assert!(transcript.toggle_item(id));
    transcript.apply(FrontendEvent::ThinkingEnded);
    transcript.fold_streamed_thinking();
    assert_eq!(thoughts_open(&transcript), [true], "opened again by hand");

    transcript.apply(FrontendEvent::AssistantTextDelta("words".into()));
    transcript.apply(FrontendEvent::ThinkingDelta("second".into()));
    transcript.set_thinking_shown(true);
    transcript.apply(FrontendEvent::ThinkingEnded);
    transcript.fold_streamed_thinking();
    assert_eq!(
        thoughts_open(&transcript),
        [true, true],
        "shown by the toggle"
    );

    transcript.set_thinking_shown(false);
    transcript.apply(FrontendEvent::AssistantTextDelta("more words".into()));
    transcript.apply(FrontendEvent::ThinkingDelta("third".into()));
    assert_eq!(thoughts_open(&transcript), [false, false, true]);
}

/// Only a thought that streams opens: one that arrives whole, and every thought with the
/// setting off, starts as the thinking toggle says.
#[test]
fn only_a_streaming_thought_opens_and_only_with_the_setting_on() {
    let mut whole = streaming_open();
    whole.apply(FrontendEvent::ThinkingBlock {
        content: "arrived whole".into(),
    });
    assert_eq!(thoughts_open(&whole), [false]);
    let mut off = transcript();
    off.apply(FrontendEvent::ThinkingDelta("streaming".into()));
    assert_eq!(thoughts_open(&off), [false]);
}

/// An item is flipped by its id, wherever a page loaded above has moved it since the frame
/// it was picked in.
#[test]
fn an_item_is_toggled_by_its_id_wherever_it_has_moved() {
    let mut transcript = transcript();
    transcript.set_log_end(Some(1));
    transcript.apply(FrontendEvent::ThinkingDelta("a thought".into()));
    transcript.apply(FrontendEvent::AssistantTextDelta("then words".into()));
    let id = transcript
        .drawn()
        .find(|entry| matches!(entry.item, Item::Thinking { .. }))
        .map(|entry| entry.id)
        .expect("the thought");
    let before = transcript
        .drawn()
        .find(|entry| entry.id == id)
        .map(|entry| entry.expanded);
    transcript.load_page_above(page(vec![said("older")], 1, false));
    assert!(transcript.toggle_item(id));
    let after = transcript
        .drawn()
        .find(|entry| entry.id == id)
        .map(|entry| entry.expanded);
    assert_eq!(after, before.map(|expanded| !expanded));
}

/// A call announced without a composing first, as a blocking reply announces it, is a call
/// of its own even where an earlier round's call had the same id.
#[test]
fn a_started_call_never_takes_an_earlier_call_with_its_id() {
    let mut transcript = transcript();
    for command in ["echo alpha", "echo beta"] {
        transcript.apply(FrontendEvent::ToolCallStarted {
            id: "call_0".into(),
            name: "shell_execute".into(),
            input: serde_json::json!({"command": command}),
            display_summary: Some(command.into()),
            unparsed: None,
        });
        transcript.apply(FrontendEvent::ToolCallCompleted {
            id: "call_0".into(),
            name: "shell_execute".into(),
            is_error: false,
            content: Vec::new(),
            metadata: None,
            display: None,
        });
    }
    let calls = items(&transcript)
        .into_iter()
        .filter(|item| matches!(item, Item::ToolCall { .. }))
        .count();
    assert_eq!(calls, 2);
}

/// The screen's transcript, as a frontend: every event applied as the screen applies it.
struct LiveScreen(Arc<std::sync::Mutex<Transcript>>);

#[async_trait::async_trait]
impl meka_base::frontend::Frontend for LiveScreen {
    async fn emit(&self, event: FrontendEvent) {
        self.0.lock().expect("the transcript").apply(event);
    }

    async fn request_permission(
        &self,
        _request: meka_base::frontend::PermissionRequest,
    ) -> meka_base::frontend::PermissionOutcome {
        meka_base::frontend::PermissionOutcome::Allow
    }
}

fn screen_settings() -> crate::host::tui::model::Settings {
    crate::host::tui::model::Settings {
        show_session_id_on_create: false,
        turn_end_summary: meka_base::config::TurnEndFact::DEFAULT_SUMMARY.to_vec(),
        fold_steps: true,
        expand_streaming_thinking: false,
        prompt_padding: meka_base::config::PromptPadding::Full,
    }
}

/// The screen's prompt for words typed while nothing runs, drawn as Enter draws it.
fn typed(text: &str) -> Item {
    Item::Prompt {
        text: text.to_string(),
        class: None,
        inbox_id: None,
        delivered: true,
        ran_under: RanUnder::Pending,
    }
}

/// What a transcript shows, an item to a line, in the terms the live screen and a replay must
/// agree on: what was said and by whom, how each call ended and what it recorded, and what
/// runs under what. Left out is what the host says on its own account, a call's streamed
/// output, a closing row's clock, and the counts a nudge's row carries, which the log does not
/// record and the replay says in the words it can; see [`without_live_news`] for the rest.
fn drawn_shape(transcript: &Transcript) -> Vec<String> {
    transcript
        .drawn()
        .filter_map(|entry| {
            let within = if entry.compaction.is_some() { "  " } else { "" };
            let line = match &entry.item {
                Item::Prompt {
                    text,
                    class,
                    delivered,
                    ran_under,
                    ..
                } => format!("prompt {text:?} {class:?} delivered={delivered} {ran_under:?}"),
                Item::Text { text, .. } => format!("text {text:?}"),
                Item::Thinking { text, ended, .. } => {
                    format!("thinking {text:?} ended={ended}")
                }
                Item::ToolCall {
                    name,
                    input,
                    state,
                    result,
                    result_images,
                    change,
                    exit_code,
                    ..
                } => format!(
                    "call {name} {input:?} {state:?} {result:?} images={result_images} \
                         {change:?} exit={exit_code:?}"
                ),
                Item::Notice { text, .. }
                    if text.starts_with("Checklist: ") && text.contains("continuing") =>
                {
                    "nudge".to_string()
                }
                Item::Notice { level, text } => format!("notice {level:?} {text}"),
                Item::Checklist { items } => format!("checklist {items:?}"),
                Item::Compaction {
                    headline,
                    departures,
                } => format!("compaction {headline} {departures:?}"),
                Item::CompactionSummary { text } => format!("summary {text:?}"),
                Item::TurnEnd(text) => format!(
                    "turn end {}",
                    text.split_whitespace().next().unwrap_or_default()
                ),
                Item::Image(_) => "image".to_string(),
                Item::Banner { .. }
                | Item::SessionId { .. }
                | Item::Log { .. }
                | Item::Error(_)
                | Item::ShellOutput(_) => return None,
            };
            Some(format!("{within}{line}"))
        })
        .collect()
}

/// `shape` without the rows only the live screen says, news as it happens that the log does
/// not record: the cut of an answer an interrupt made.
fn without_live_news(shape: Vec<String>) -> Vec<String> {
    shape
        .into_iter()
        .filter(|line| !line.starts_with("notice Info Interrupted the answer"))
        .collect()
}

/// The session's log read back as the screen reads it when it opens the session: its turns,
/// its tasks, what its rewinds took, then its last page.
async fn replayed(store: &Store, session_id: Uuid) -> Transcript {
    let mut transcript = Transcript::new(screen_settings());
    transcript.set_turn_records(
        store
            .turn_store()
            .load_turns(session_id)
            .await
            .expect("turns"),
    );
    let log_end = store.last_log_row(session_id).await.expect("the log's end");
    transcript.set_log_end(log_end);
    transcript.remember_background_tasks(
        store
            .background_store()
            .list_background_tasks(session_id)
            .await
            .expect("tasks"),
    );
    transcript.set_rewound(store.rewound(session_id).await.expect("rewinds"));
    let page = store
        .log_page_before(
            session_id,
            log_end.map(|end| end + 1),
            crate::host::tui::model::HISTORY_PAGE_ROWS,
        )
        .await
        .expect("the last page");
    transcript.load_page_above(page);
    transcript
}

/// The live screen `agent` draws on, and the step that closes a turn as the host's word that
/// it is done does.
fn watch(agent: &mut Agent) -> Arc<std::sync::Mutex<Transcript>> {
    let live = Arc::new(std::sync::Mutex::new(Transcript::new(screen_settings())));
    agent.set_frontend_for_test(Arc::new(LiveScreen(Arc::clone(&live))));
    live
}

fn done(live: &std::sync::Mutex<Transcript>) {
    let mut screen = live.lock().expect("the transcript");
    screen.flush_turn_end();
    screen.settle_unopened_prompts();
}

/// Run each prompt as a turn the screen sends, typed while nothing runs.
async fn typed_turns(
    agent: &Agent,
    live: &std::sync::Mutex<Transcript>,
    messages: &mut Conversation,
    prompts: &[&str],
) {
    for prompt in prompts {
        live.lock().expect("the transcript").push(typed(prompt));
        agent
            .run_turn(
                messages,
                meka_agent::TurnInput::from_parts(prompt.to_string(), Vec::new())
                    .expect("a prompt"),
                meka_agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn runs");
        done(live);
    }
}

/// Assert that what the live screen drew is what a replay of the log draws, but for the news
/// only the live screen says, and that the live screen reloaded in place, as a rewind or a
/// fork reloads it, draws exactly what a replay does, that news let go.
async fn assert_replays_as_drawn(
    agent: &Agent,
    store: &Store,
    live: &std::sync::Mutex<Transcript>,
) {
    let session_id = agent.session_id().expect("a session");
    let drawn = without_live_news(drawn_shape(&live.lock().expect("the transcript")));
    let replay = drawn_shape(&replayed(store, session_id).await);
    assert!(!drawn.is_empty(), "the run drew nothing");
    assert_eq!(
        drawn, replay,
        "a resumed session reads as the live one did\nlive: {drawn:#?}\nreplay: {replay:#?}"
    );
    let log_end = store.last_log_row(session_id).await.expect("the log's end");
    let turns = store
        .turn_store()
        .load_turns(session_id)
        .await
        .expect("turns");
    let rewound = store.rewound(session_id).await.expect("rewinds");
    let page = store
        .log_page_before(
            session_id,
            log_end.map(|end| end + 1),
            crate::host::tui::model::HISTORY_PAGE_ROWS,
        )
        .await
        .expect("the last page");
    let reloaded = {
        let mut screen = live.lock().expect("the transcript");
        screen.reset(log_end);
        screen.set_turn_records(turns);
        screen.set_rewound(rewound);
        screen.load_page_above(page);
        drawn_shape(&screen)
    };
    assert_eq!(
        reloaded, replay,
        "a reload draws the log once, as a replay does\nreloaded: {reloaded:#?}"
    );
}

/// A tool that returns what it was given, for a round that only has to complete.
struct Echo;

#[async_trait::async_trait]
impl meka_tools::Tool for Echo {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "echo".to_string(),
            description: "test".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {"text": {"type": "string"}}
            }),
            ..Default::default()
        }
    }

    fn required_permission(&self) -> meka_base::permission::Permission {
        meka_base::permission::Permission::Read
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        _context: meka_tools::ToolContext,
    ) -> Result<meka_tools::ToolOutput> {
        Ok(meka_tools::ToolOutput::text(
            format!("echoed {}", input["text"]),
            false,
        ))
    }
}

/// A tool that stands in for the person typing a steer on the screen while it runs: it
/// enqueues the item and draws it as the screen does when it enqueues one.
struct ScreenSteer {
    store: Store,
    live: Arc<std::sync::Mutex<Transcript>>,
}

#[async_trait::async_trait]
impl meka_tools::Tool for ScreenSteer {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "screen_steer".to_string(),
            description: "test".to_string(),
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
    ) -> Result<meka_tools::ToolOutput> {
        let session_id = context.session_id.expect("a tool runs inside a session");
        let enqueued = self
            .store
            .inbox_store()
            .enqueue(NewInboxItem::from_parts(
                session_id,
                InboxClass::Steer,
                None,
                "and the tests",
            )?)
            .await?;
        self.live
            .lock()
            .expect("the transcript")
            .push(Item::Prompt {
                text: "and the tests".to_string(),
                class: Some(InboxClass::Steer),
                inbox_id: Some(enqueued.id),
                delivered: false,
                ran_under: RanUnder::Pending,
            });
        Ok(meka_tools::ToolOutput::text("ran".to_string(), false))
    }
}

/// Thinking, a round of calls, an answer, over two turns: drawn live as a replay draws them.
#[tokio::test]
async fn thinking_calls_and_answers_replay_as_drawn() {
    let mut thinking_round = vec![
        MockEvent::ThinkingDelta {
            text: "Looking first.".to_string(),
        },
        MockEvent::ThinkingComplete { opaque: None },
        MockEvent::Text {
            text: "Let me look.".to_string(),
        },
    ];
    thinking_round.extend(tool_round(vec![
        call("c1", "echo", serde_json::json!({"text": "one"})),
        call("c2", "echo", serde_json::json!({"text": "two"})),
    ]));
    let provider = Arc::new(MockProvider::from_rounds(vec![
        thinking_round,
        text_round("Both said."),
        text_round("Second answer."),
    ]));
    let registry = meka_tools::ToolRegistry::new();
    registry.register(Arc::new(Echo)).expect("register");
    let (mut agent, store) = agent_with_registry_for_test(provider, registry).await;
    let live = watch(&mut agent);
    let mut messages = Conversation::new();
    typed_turns(&agent, &live, &mut messages, &["look at both", "and again"]).await;
    assert_replays_as_drawn(&agent, &store, &live).await;
}

/// What arrives at a round boundary, a background task's report and a steer another client
/// posted, is drawn where it lands and in the order it is stored.
#[tokio::test]
async fn a_report_and_a_steer_at_a_boundary_replay_as_drawn() {
    let gate = Arc::new(tokio::sync::Notify::new());
    let store = Store::for_test().await;
    let registry = meka_tools::ToolRegistry::new();
    registry.enable_background();
    registry
        .register(Arc::new(meka_tools::DetachableForTest(Arc::new(
            GatedFixture(gate.clone()),
        ))))
        .expect("register");
    registry
        .register(Arc::new(AwaitFinished {
            gate,
            store: store.clone(),
        }))
        .expect("register");
    registry
        .register(Arc::new(EnqueueWhileRunning {
            store: store.clone(),
            class: InboxClass::Steer,
            body: "also this",
        }))
        .expect("register");
    let provider = Arc::new(MockProvider::from_rounds(vec![
        background_round("cargo test"),
        tool_round(vec![
            call("c2", "enqueue_while_running", serde_json::json!({})),
            call("c3", "await_finished", serde_json::json!({})),
        ]),
        text_round("Both in."),
    ]));
    let mut agent = build_test_agent(provider, registry, &store);
    agent.enable_background_for_test(2);
    let live = watch(&mut agent);
    let mut messages = Conversation::new();
    typed_turns(&agent, &live, &mut messages, &["run the suite"]).await;
    assert_replays_as_drawn(&agent, &store, &live).await;
}

/// A steer the screen drew when it was typed is the turn's once the turn takes it, and reads
/// as the replay draws it, delivered under the turn's level.
#[tokio::test]
async fn a_steer_typed_on_the_screen_replays_as_drawn() {
    let store = Store::for_test().await;
    let provider = Arc::new(MockProvider::from_rounds(vec![
        tool_round(vec![call("c1", "screen_steer", serde_json::json!({}))]),
        text_round("With the tests."),
    ]));
    let registry = meka_tools::ToolRegistry::new();
    let mut agent = build_test_agent(provider, registry, &store);
    let live = watch(&mut agent);
    agent
        .tool_registry()
        .register(Arc::new(ScreenSteer {
            store: store.clone(),
            live: Arc::clone(&live),
        }))
        .expect("register");
    let mut messages = Conversation::new();
    typed_turns(&agent, &live, &mut messages, &["write it"]).await;
    assert_replays_as_drawn(&agent, &store, &live).await;
}

/// A checklist built, a reply that leaves it open, the nudge, the edit that closes it: the
/// lists and the nudge are drawn where a replay draws them.
#[tokio::test]
async fn a_checklist_and_its_nudge_replay_as_drawn() {
    use meka_provider::mock::MockStopReason;
    let provider = Arc::new(MockProvider::from_rounds(vec![
        checklist_call_round(
            "add-1",
            "checklist_add",
            serde_json::json!({"items": ["write the tests"]}),
        ),
        answer_round("I have planned it.", MockStopReason::EndTurn),
        checklist_call_round(
            "edit-1",
            "checklist_edit",
            serde_json::json!({"id": 1, "status": "completed"}),
        ),
        answer_round("Done.", MockStopReason::EndTurn),
    ]));
    let (mut agent, store) = agent_for_test(provider).await;
    register_checklist_tools(&agent, &store);
    let live = watch(&mut agent);
    let mut messages = Conversation::new();
    typed_turns(&agent, &live, &mut messages, &["plan and do it"]).await;
    assert_replays_as_drawn(&agent, &store, &live).await;
}

/// A followup typed while a turn runs waits on the screen, and once sent opens the next turn
/// where a replay draws that turn's prompt.
#[tokio::test]
async fn a_followup_replays_as_drawn() {
    let provider = Arc::new(MockProvider::from_rounds(vec![
        tool_round(vec![call("c1", "echo", serde_json::json!({"text": "one"}))]),
        text_round("First."),
        text_round("Second."),
    ]));
    let registry = meka_tools::ToolRegistry::new();
    registry.register(Arc::new(Echo)).expect("register");
    let (mut agent, store) = agent_with_registry_for_test(provider, registry).await;
    let live = watch(&mut agent);
    let mut messages = Conversation::new();
    // Typed during the first turn: the screen holds it, drawn waiting where it was typed.
    live.lock().expect("the transcript").push(typed("first"));
    let waiting = live.lock().expect("the transcript").push(Item::Prompt {
        text: "then this".to_string(),
        class: Some(InboxClass::Followup),
        inbox_id: None,
        delivered: false,
        ran_under: RanUnder::Pending,
    });
    agent
        .run_turn(
            &mut messages,
            meka_agent::TurnInput::from_parts("first".to_string(), Vec::new()).expect("a prompt"),
            meka_agent::TurnCancellation::new(),
        )
        .await
        .expect("the first turn runs");
    done(&live);
    live.lock()
        .expect("the transcript")
        .send_followup(waiting, "then this".to_string());
    agent
        .run_turn(
            &mut messages,
            meka_agent::TurnInput::from_parts("then this".to_string(), Vec::new())
                .expect("a prompt"),
            meka_agent::TurnCancellation::new(),
        )
        .await
        .expect("the second turn runs");
    done(&live);
    assert_replays_as_drawn(&agent, &store, &live).await;
}

/// A compaction between turns is drawn where a replay draws its boundary, in the same words,
/// with the turns it replaced still above it.
#[tokio::test]
async fn a_compaction_between_turns_replays_as_drawn() {
    let provider = Arc::new(MockProvider::from_rounds(vec![
        text_round("First answer."),
        text_round("Second answer."),
        text_round("A summary of both."),
        text_round("After it."),
    ]));
    let (mut agent, store) = agent_that_compacts_for_test(provider).await;
    let live = watch(&mut agent);
    let mut messages = Conversation::new();
    typed_turns(&agent, &live, &mut messages, &["one", "two"]).await;
    agent
        .compact_session_for_test(
            &mut messages,
            meka_tools::session::CompactRequest::new(
                meka_base::conversation::CompactionTrigger::Manual,
            ),
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .expect("the compaction");
    done(&live);
    typed_turns(&agent, &live, &mut messages, &["three"]).await;
    assert_replays_as_drawn(&agent, &store, &live).await;
}

/// A scheduled fire and an invocation open turns nobody typed: each is said as the stage
/// direction a replay says, the invocation's words under it.
#[tokio::test]
async fn a_fire_and_an_invocation_replay_as_drawn() {
    let provider = Arc::new(MockProvider::from_rounds(vec![
        text_round("Checked."),
        text_round("Ran the skill."),
    ]));
    let (mut agent, store) = agent_for_test(provider).await;
    let live = watch(&mut agent);
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    agent.cells().session_id.set(session_id);
    let now = chrono::Utc::now();
    store
        .schedule_store()
        .queue_fire_for_test(session_id, "check the build", meka_base::inbox::Fire {
            schedule_id: "7f3a1c22-0000-4000-8000-000000000000".to_string(),
            gate_output: None,
            occurrences: 1,
            due_at: now,
            fired_at: now,
        })
        .await
        .expect("queue the fire");
    let fires = store
        .inbox_store()
        .take_pending(session_id, &[], now)
        .await
        .expect("pending");
    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            meka_agent::TurnInput::inbox(fires).expect("a fire"),
            meka_agent::TurnCancellation::new(),
        )
        .await
        .expect("the fire runs");
    done(&live);
    agent
        .run_turn(
            &mut messages,
            meka_agent::TurnInput::sent(
                vec![ContentBlock::Invocation {
                    kind: meka_base::conversation::InvocationKind::Skill,
                    name: "release".to_string(),
                    directive: "for 0.88".to_string(),
                    text: "[Skill: release]\nsteps\n\nfor 0.88".to_string(),
                }],
                Vec::new(),
            )
            .expect("an invocation"),
            meka_agent::TurnCancellation::new(),
        )
        .await
        .expect("the invocation runs");
    done(&live);
    assert_replays_as_drawn(&agent, &store, &live).await;
}

/// A checklist call and a steer in one batch: the list the batch left is drawn after its
/// results and ahead of the steer that rode them, as a replay draws the message.
#[tokio::test]
async fn a_batch_s_checklist_and_a_steer_behind_it_replay_as_drawn() {
    let store = Store::for_test().await;
    let registry = meka_tools::ToolRegistry::new();
    registry
        .register(Arc::new(EnqueueWhileRunning {
            store: store.clone(),
            class: InboxClass::Steer,
            body: "and the docs",
        }))
        .expect("register");
    let provider = Arc::new(MockProvider::from_rounds(vec![
        tool_round(vec![
            call(
                "add-1",
                "checklist_add",
                serde_json::json!({"items": ["write the tests"]}),
            ),
            call("c2", "enqueue_while_running", serde_json::json!({})),
        ]),
        complete_round("edit-1", 1),
        text_round("Done, docs too."),
    ]));
    let mut agent = build_test_agent(provider, registry, &store);
    register_checklist_tools(&agent, &store);
    let live = watch(&mut agent);
    let mut messages = Conversation::new();
    typed_turns(&agent, &live, &mut messages, &["plan it"]).await;
    assert_replays_as_drawn(&agent, &store, &live).await;
}

/// A steer that arrives while the nudged reply is written rides the nudge: the nudge is said,
/// then the steer, as a replay of the nudge's message draws them.
#[tokio::test]
async fn a_steer_riding_a_nudge_replays_as_drawn() {
    use meka_provider::mock::MockStopReason;
    let (mut agent, _provider, store, session_id, _frontend) = agent_with_session(vec![
        checklist_call_round(
            "add-1",
            "checklist_add",
            serde_json::json!({"items": ["write the tests"]}),
        ),
        vec![
            MockEvent::Sleep { ms: 400 },
            MockEvent::Text {
                text: "I have planned it.".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ],
        complete_round("edit-1", 1),
        answer_round("done", MockStopReason::EndTurn),
    ])
    .await;
    register_checklist_tools(&agent, &store);
    let live = watch(&mut agent);
    let enqueued = enqueue_later(
        &store,
        session_id,
        InboxClass::Steer,
        "and name the file",
        std::time::Duration::from_millis(150),
    );
    let mut messages = Conversation::new();
    typed_turns(&agent, &live, &mut messages, &["work"]).await;
    enqueued.await.expect("enqueued");
    assert_replays_as_drawn(&agent, &store, &live).await;
}

/// An interrupt that cuts an answer mid-stream: what had streamed stays as the answer so far,
/// the message follows it, and the turn answers it, live as on a replay.
#[tokio::test]
async fn an_interrupt_that_cuts_an_answer_replays_as_drawn() {
    let (mut agent, _provider, store, session_id, _frontend) = agent_with_session(vec![
        a_stalled_answer("the first half", " and the rest, never sent"),
        text_round("carrying on with your message"),
    ])
    .await;
    let live = watch(&mut agent);
    let enqueued = enqueue_later(
        &store,
        session_id,
        InboxClass::Interrupt,
        "stop, do this instead",
        std::time::Duration::from_millis(300),
    );
    let mut messages = Conversation::new();
    typed_turns(&agent, &live, &mut messages, &["work"]).await;
    enqueued.await.expect("enqueued");
    assert_replays_as_drawn(&agent, &store, &live).await;
}

/// An interrupt that lands before anything streamed joins the prompt it cut, which the log
/// then holds once, with the message behind it.
#[tokio::test]
async fn an_interrupt_that_joins_its_prompt_replays_as_drawn() {
    let (mut agent, _provider, store, session_id, _frontend) = agent_with_session(vec![
        vec![
            MockEvent::Sleep { ms: 5000 },
            MockEvent::Text {
                text: "late".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: meka_provider::mock::MockStopReason::EndTurn,
            },
        ],
        text_round("carrying on"),
    ])
    .await;
    let live = watch(&mut agent);
    let enqueued = enqueue_later(
        &store,
        session_id,
        InboxClass::Interrupt,
        "actually, this",
        std::time::Duration::from_millis(300),
    );
    let mut messages = Conversation::new();
    typed_turns(&agent, &live, &mut messages, &["work"]).await;
    enqueued.await.expect("enqueued");
    assert_replays_as_drawn(&agent, &store, &live).await;
}

/// A steer typed on the screen while the model still writes the reply before a round of
/// calls lands after the round's results: drawn where it was typed while it waits, then where
/// it landed, as a replay of the log draws it.
#[tokio::test]
async fn a_steer_typed_during_a_reply_replays_where_it_landed() {
    let mut reply = vec![
        MockEvent::Text {
            text: "Let me look.".to_string(),
        },
        MockEvent::Sleep { ms: 400 },
    ];
    reply.extend(tool_round(vec![call(
        "c1",
        "echo",
        serde_json::json!({"text": "one"}),
    )]));
    let (mut agent, _provider, store, session_id, _frontend) =
        agent_with_session(vec![reply, text_round("With the tests.")]).await;
    agent
        .tool_registry()
        .register(Arc::new(Echo))
        .expect("register");
    let live = watch(&mut agent);
    // Typed while the reply streams, before the call is drawn: the screen enqueues it and
    // draws it where the transcript then ends.
    let typed_later = {
        let store = store.clone();
        let live = Arc::clone(&live);
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            let enqueued = store
                .inbox_store()
                .enqueue(
                    NewInboxItem::from_parts(session_id, InboxClass::Steer, None, "and the tests")
                        .expect("item"),
                )
                .await
                .expect("enqueue");
            live.lock().expect("the transcript").push(Item::Prompt {
                text: "and the tests".to_string(),
                class: Some(InboxClass::Steer),
                inbox_id: Some(enqueued.id),
                delivered: false,
                ran_under: RanUnder::Pending,
            });
        })
    };
    let mut messages = Conversation::new();
    typed_turns(&agent, &live, &mut messages, &["write it"]).await;
    typed_later.await.expect("typed");
    assert_replays_as_drawn(&agent, &store, &live).await;
}

/// A background task that runs a worker, a sub-agent spawned or followed up in the background,
/// is counted as the sub-agent it is: the tasks running are the rest.
#[test]
fn a_worker_s_background_run_is_not_counted_as_a_task() {
    use meka_base::task::{BackgroundTask, TaskStatus};
    let running = |id: &str, tool: &str| BackgroundTask {
        id: id.to_string(),
        session_id: Uuid::nil(),
        tool: tool.to_string(),
        label: tool.to_string(),
        status: TaskStatus::Running,
        outcome: None,
        scratchpad_entry: None,
        started_at: Utc::now(),
        finished_at: None,
        announced_at: None,
        delivered_at: None,
        subagent_id: None,
    };
    let mut transcript = transcript();
    transcript.remember_background_tasks(vec![
        running("1", "shell_execute"),
        running("2", "agent_spawn"),
        running("3", "agent_followup"),
    ]);
    assert_eq!(transcript.background_tasks_running(), 1);
}
