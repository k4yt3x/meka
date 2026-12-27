use super::*;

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

/// Words left in the inbox of a session that is only watched are drawn waiting as they are left,
/// once: nobody at this screen sent them, so nothing else draws them. The transcript of the
/// session the screen holds draws none here, since the screen draws what it leaves itself.
#[test]
fn a_watched_session_s_waiting_words_are_drawn_as_they_are_left() {
    let left = meka_base::inbox::InboxItem {
        id: Uuid::new_v4(),
        session_id: Uuid::new_v4(),
        class: InboxClass::Steer,
        origin: meka_base::inbox::InboxOrigin::Sent {
            source: Some("parent".to_string()),
        },
        body: "STEERED_WORDS".to_string(),
        created_at: chrono::Utc::now(),
        attempts: 0,
        not_before: None,
        last_error: None,
        appended_at: None,
        delivered_at: None,
        withdrawn_at: None,
        failure: None,
    };
    let told = meka_runtime::event::Event::Inbox(meka_runtime::event::InboxChange {
        item: left.clone(),
        was: None,
        replaces: None,
        withdrawal: None,
        failure: None,
    });
    let mut watched = Transcript::watching(transcript().settings().clone());
    watched.take(&told);
    watched.take(&told);
    assert_eq!(items(&watched), [&Item::Prompt {
        text: "STEERED_WORDS".to_string(),
        class: Some(InboxClass::Steer),
        inbox_id: Some(left.id),
        delivered: false,
        ran_under: RanUnder::Pending,
    }]);
    let mut held = transcript();
    held.take(&told);
    assert!(items(&held).is_empty(), "{:?}", items(&held));
    // Only words that still wait are drawn waiting: not what a turn has read already, and not a
    // schedule's fire, which is said where its turn reads it.
    let read = meka_base::inbox::InboxItem {
        id: Uuid::new_v4(),
        appended_at: Some(chrono::Utc::now()),
        ..left.clone()
    };
    let fire = meka_base::inbox::InboxItem {
        id: Uuid::new_v4(),
        origin: meka_base::inbox::InboxOrigin::Fire(meka_base::inbox::Fire {
            schedule_id: "7f3a1c22".to_string(),
            gate_output: None,
            occurrences: 1,
            due_at: chrono::Utc::now(),
            fired_at: chrono::Utc::now(),
        }),
        ..left
    };
    let mut watched = Transcript::watching(transcript().settings().clone());
    watched.show_waiting(&read);
    watched.show_waiting(&fire);
    assert!(items(&watched).is_empty(), "{:?}", items(&watched));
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
            note: "Sent but not declared in this tool's schema: verbose.".into(),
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

/// Switching to another session lets go of everything the screen showed of the last, its
/// notes and its shell's output among them, and of how far its log was handed over.
#[test]
fn switching_sessions_lets_the_last_one_go() {
    let mut transcript = transcript();
    transcript.push(Item::note("Connected to 'exa'"));
    transcript.push(Item::ShellOutput("marker".into()));
    transcript.take(&meka_runtime::event::Event::HistoryChanged {
        position: meka_runtime::event::RowPosition(9),
        because: meka_runtime::event::HistoryChange::Unread,
    });
    assert_eq!(transcript.holds_through(), Some(9));
    transcript.forget_session();
    assert!(items(&transcript).is_empty(), "{:?}", items(&transcript));
    assert_eq!(transcript.holds_through(), None);
}

/// The banner stands only while nothing but notices stand with it: the first prompt takes it
/// down.
#[test]
fn the_banner_goes_when_the_conversation_starts() {
    let banner = || Item::Banner {
        version: "0.1.0".into(),
        revision: None,
        debug: false,
    };
    let mut transcript = transcript();
    transcript.open_on(banner());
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
}

/// A session with nothing in its log opens on the banner ahead of what opening it said, which a
/// switch may have drawn first, so the first prompt takes it down as it does at launch. A switch
/// lets the banner go with the session left: the session moved to opens on its own, or on none.
#[test]
fn a_session_opens_on_its_banner_ahead_of_what_opening_it_said() {
    let banner = || Item::Banner {
        version: "0.1.0".into(),
        revision: None,
        debug: false,
    };
    let mut transcript = transcript();
    transcript.push(Item::note("sandbox: bubblewrap not found"));
    transcript.open_on(banner());
    let shown = items(&transcript);
    assert!(
        matches!(shown[..], [Item::Banner { .. }, Item::Notice { .. }]),
        "{shown:#?}"
    );
    transcript.push(Item::Prompt {
        text: "hi".into(),
        class: None,
        inbox_id: None,
        delivered: true,
        ran_under: RanUnder::Level(meka_base::permission::Permission::Read),
    });
    let shown = items(&transcript);
    assert!(
        matches!(shown[..], [Item::Notice { .. }, Item::Prompt { .. }]),
        "{shown:#?}"
    );

    let mut transcript = self::transcript();
    transcript.open_on(banner());
    transcript.forget_session();
    assert!(items(&transcript).is_empty(), "{:?}", items(&transcript));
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
