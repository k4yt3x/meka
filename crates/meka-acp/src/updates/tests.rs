//! The translator's rules on events built by hand: the door for what the editor already knows in
//! both orders, the turn's answer after the host's stop, the notices of a failed inbox turn and of
//! a refused opening, cards keyed by the provider's ids, and the replay's own rows.

use std::sync::Arc;

use meka_base::{
    conversation::{
        CompactionRecord, ContentBlock as MekaBlock, InboxClass, Message, ReasoningPart, Role,
        StopReason,
    },
    inbox::{Fire, InboxOrigin, InboxState},
    turn::{TurnEnding, TurnStatus, TurnUsage},
};
use meka_runtime::event::{EventId, Numbered, ProfileFit, RowPosition, TurnInFlight};

use super::{
    super::tests::{lines, message_ids},
    *,
};

fn session_id() -> Uuid {
    Uuid::from_u128(7)
}

fn record(level: Permission, title: &str) -> SessionRecord {
    SessionRecord {
        settings: SessionSettings {
            level,
            approvals: true,
            profile: "mock".to_string(),
            project: None,
            directory: std::path::PathBuf::from("/work"),
            roots: Vec::new(),
            title: None,
            pinned: false,
        },
        row: Some(meka_store::SessionSummary {
            id: session_id(),
            created_at: String::new(),
            updated_at: String::new(),
            title: title.to_string(),
            title_set: false,
            cwd: None,
            permission: Some(level),
            approvals: true,
            profile: "mock".to_string(),
            project: String::new(),
            capabilities_json: None,
            additional_roots: Vec::new(),
            parent_id: None,
            pinned_at: None,
            last_turn: None,
            turn_count: 0,
            usage: TurnUsage::default(),
        }),
        profile: ProfileFit {
            reads_images: Some(true),
        },
    }
}

fn snapshot(record: SessionRecord, turn: Option<TurnOpening>) -> Snapshot {
    Snapshot {
        session: record,
        turn: turn.map(|opening| TurnInFlight {
            opening,
            message: None,
            reply: Vec::new(),
        }),
        last_turn: None::<Numbered<TurnClosing>>,
        prompts: Vec::new(),
        checklist: Vec::new(),
        children_at_work: Vec::new(),
        position: RowPosition(0),
        event: EventId(0),
    }
}

/// The translator of a session at `read`, idle, untitled, in a client that renders nothing of
/// its own.
fn translator() -> Updates {
    Updates::new(
        &snapshot(record(Permission::Read, ""), None),
        EditorThread::Empty,
        SharedClientState::default(),
        false,
    )
}

/// What [`translator`] says of a replay of `entries` in one page, to its end.
fn replayed(entries: &[Recorded], stored: &Stored<'_>) -> Vec<Said> {
    let mut updates = translator();
    let mut said = updates.replay(entries, stored);
    said.extend(updates.replay_ended());
    said
}

fn turn() -> Uuid {
    Uuid::from_u128(1)
}

fn opening(source: TurnSource, opened_on: OpenedOn) -> TurnOpening {
    opening_of(turn(), source, opened_on)
}

fn opening_of(turn: Uuid, source: TurnSource, opened_on: OpenedOn) -> TurnOpening {
    TurnOpening {
        turn_id: turn,
        source,
        started_at: chrono::Utc::now(),
        permission: Permission::Read,
        opened_on,
    }
}

fn started(source: TurnSource, opened_on: OpenedOn) -> Event {
    Event::Turn(TurnEvent::Started(opening(source, opened_on)))
}

/// The end of turn [`turn`]: `status`, stopped for `reason`, failed on `failure`.
fn closing(status: TurnStatus, reason: Option<CancelReason>, failure: Option<MekaError>) -> Event {
    closing_of(turn(), status, reason, failure)
}

/// A turn's end, which every test builds here: `turn`'s, `status`, stopped for `reason`, failed
/// on `failure`.
fn closing_of(
    turn: Uuid,
    status: TurnStatus,
    reason: Option<CancelReason>,
    failure: Option<MekaError>,
) -> Event {
    Event::Turn(TurnEvent::Ended(TurnClosing {
        turn_id: turn,
        source: TurnSource::Client,
        ended_at: chrono::Utc::now(),
        ending: TurnEnding {
            status,
            stop_reason: (status == TurnStatus::Succeeded).then_some(StopReason::EndTurn),
            error: None,
            reason,
            profile: None,
            usage: TurnUsage::default(),
        },
        tree_usage: TurnUsage::default(),
        explanation: None,
        prompt_withdrawn: false,
        position: RowPosition(9),
        failure: failure.map(Arc::new),
    }))
}

fn level(updates: &mut Updates, level: Permission) -> Vec<Said> {
    updates.take(&Event::Session(Box::new(record(level, ""))))
}

fn part(message: u64, index: usize) -> PartRef {
    PartRef {
        turn_id: Some(turn()),
        message: MessageRef(message),
        index,
    }
}

fn completed(part: PartRef, block: MekaBlock) -> Event {
    Event::Part(PartEvent::Completed {
        part,
        block: Box::new(block),
        live: None,
    })
}

fn tool_use(id: &str, name: &str) -> MekaBlock {
    MekaBlock::ToolUse {
        id: id.to_string(),
        name: name.to_string(),
        input: serde_json::json!({}),
        unparsed: None,
        provider_fields: None,
    }
}

fn result(id: &str, text: &str) -> MekaBlock {
    MekaBlock::ToolResult {
        tool_use_id: id.to_string(),
        content: vec![ToolResultContent::Text {
            text: text.to_string(),
        }],
        is_error: false,
        display: None,
    }
}

fn result_started(part: PartRef, call: &str) -> Event {
    Event::Part(PartEvent::Started {
        part,
        kind: PartKind::ToolResult {
            call: call.to_string(),
        },
    })
}

fn row(position: i64, role: Role, content: Vec<MekaBlock>) -> Recorded {
    Recorded {
        position: RowPosition(position),
        turn_id: Some(turn()),
        written_in: Some(turn()),
        at: chrono::Utc::now(),
        row: Row::Message {
            body: Arc::new(Message {
                role,
                content,
                provider_fields: None,
            }),
            reply: None,
        },
        preview: None,
    }
}

fn inbox_block(id: u128, text: &str) -> MekaBlock {
    MekaBlock::Inbox {
        item_id: Some(Uuid::from_u128(id)),
        class: Some(InboxClass::Steer),
        source: None,
        body: text.to_string(),
        text: text.to_string(),
    }
}

fn item(id: u128, fire: Option<&str>) -> InboxItem {
    let at: chrono::DateTime<chrono::Utc> = "2030-01-01T00:00:00Z".parse().expect("a time");
    InboxItem {
        id: Uuid::from_u128(id),
        session_id: session_id(),
        class: InboxClass::Followup,
        origin: match fire {
            Some(schedule) => InboxOrigin::Fire(Fire {
                schedule_id: schedule.to_string(),
                gate_output: None,
                occurrences: 1,
                due_at: at,
                fired_at: at,
            }),
            None => InboxOrigin::Sent { source: None },
        },
        body: "do it".to_string(),
        created_at: at,
        attempts: 1,
        not_before: Some(at + chrono::Duration::seconds(30)),
        last_error: None,
        appended_at: None,
        delivered_at: None,
        withdrawn_at: None,
        failure: None,
    }
}

/// An item put off after a failure, as the session tells it.
fn put_off(item: InboxItem) -> Event {
    Event::Inbox(InboxChange {
        item,
        was: Some(InboxState::Pending),
        replaces: None,
        withdrawal: None,
        failure: Some(Arc::new(MekaError::Internal(
            "the provider broke".to_string(),
        ))),
    })
}

/// An item given up on, as the session tells it.
fn given_up(mut item: InboxItem) -> Event {
    item.withdrawn_at = Some(item.created_at);
    item.failure = Some("waiting would not help".to_string());
    Event::Inbox(InboxChange::withdrawn(item, Withdrawal::GivenUp))
}

/// The change the editor asked for is told by its request alone when the event comes first:
/// `session/set_mode` pushes the mode and then the options, and the next change by another hand
/// is announced.
#[test]
fn an_asked_change_whose_event_comes_first_is_told_by_its_answer_alone() {
    let mut updates = translator();
    let change = SettingChange::Level(Permission::Workspace);
    updates.asking(&change);
    assert!(lines(&level(&mut updates, Permission::Workspace)).is_empty());
    let record = record(Permission::Workspace, "");
    let pushed = updates.answered(AskedBy::SetMode, &change, Ok(&record));
    assert_eq!(lines(&pushed), ["mode workspace", "options workspace"]);
    assert_eq!(lines(&level(&mut updates, Permission::Read)), [
        "mode read",
        "options read"
    ]);
}

/// The change the editor asked for is told by its request alone when the answer comes first: the
/// event that follows draws nothing. `session/set_config_option` on the level pushes the mode
/// alone.
#[test]
fn an_asked_change_whose_answer_comes_first_draws_nothing_when_its_event_follows() {
    let mut updates = translator();
    let change = SettingChange::Level(Permission::Workspace);
    updates.asking(&change);
    let record = record(Permission::Workspace, "");
    let pushed = updates.answered(AskedBy::SetConfigOption, &change, Ok(&record));
    assert_eq!(lines(&pushed), ["mode workspace"]);
    assert!(lines(&level(&mut updates, Permission::Workspace)).is_empty());
    assert_eq!(lines(&level(&mut updates, Permission::Read)), [
        "mode read",
        "options read"
    ]);
}

/// A change the session refused leaves no mark: the next change by another hand to the value it
/// asked for is told.
#[test]
fn a_refused_change_swallows_nothing() {
    let mut updates = translator();
    let change = SettingChange::Level(Permission::Workspace);
    updates.asking(&change);
    let refused = MekaError::TurnInFlight { doing: "change" };
    assert!(
        updates
            .answered(AskedBy::SetMode, &change, Err(&refused))
            .is_empty()
    );
    assert_eq!(lines(&level(&mut updates, Permission::Workspace)), [
        "mode workspace",
        "options workspace"
    ]);
}

/// A change to the value the session holds, which the runtime publishes nothing for, pushes what
/// its request pushes, and leaves no mark for the next change by another hand.
#[test]
fn a_change_to_the_value_held_pushes_its_request_s_updates_and_swallows_nothing() {
    let mut updates = translator();
    let change = SettingChange::Level(Permission::Read);
    updates.asking(&change);
    let record = record(Permission::Read, "");
    let pushed = updates.answered(AskedBy::SetMode, &change, Ok(&record));
    assert_eq!(lines(&pushed), ["mode read", "options read"]);
    assert_eq!(lines(&level(&mut updates, Permission::Workspace)), [
        "mode workspace",
        "options workspace"
    ]);
    assert_eq!(lines(&level(&mut updates, Permission::Read)), [
        "mode read",
        "options read"
    ]);
}

/// A turn the host stopped that then failed answers `cancelled`: the stop is what the editor
/// asked for.
#[test]
fn a_turn_that_failed_after_the_host_s_stop_answers_cancelled() {
    let mut updates = translator();
    updates.take(&started(TurnSource::Client, OpenedOn::Nothing));
    updates.host_stopped(None, HostStop::new());
    let failed = MekaError::Internal("broke while stopping".to_string());
    let said = updates.take(&closing(TurnStatus::Failed, None, Some(failed.clone())));
    assert_eq!(lines(&said), ["ended cancelled"]);

    // The next turn's failure is its own.
    updates.take(&started(TurnSource::Client, OpenedOn::Nothing));
    let said = updates.take(&closing(TurnStatus::Failed, None, Some(failed)));
    assert!(
        lines(&said)[0].starts_with("ended error"),
        "{:?}",
        lines(&said)
    );
}

/// A turn the editor stopped answers `cancelled` with what it spent, though it completed all the
/// same: its cancel, or its close, which the protocol has cancel the session's work as a cancel
/// does; the next turn, which nothing stopped, answers how it ended.
#[test]
fn a_turn_the_editor_canceled_that_completed_answers_cancelled_with_its_spend() {
    let mut updates = translator();
    let completed = || {
        let Event::Turn(TurnEvent::Ended(mut ended)) = closing(TurnStatus::Succeeded, None, None)
        else {
            panic!("a turn's end");
        };
        ended.tree_usage = TurnUsage {
            input_tokens: 42,
            ..Default::default()
        };
        Event::Turn(TurnEvent::Ended(ended))
    };
    updates.take(&started(TurnSource::Client, OpenedOn::Nothing));
    updates.host_stopped(None, HostStop::new());
    let said = updates.take(&completed());
    assert_eq!(lines(&said), ["ended cancelled"]);
    let usage = said
        .iter()
        .find_map(|said| match said {
            Said::Ended(ended) => ended.answer.as_ref().ok()?.usage.clone(),
            _ => None,
        })
        .expect("the prompt's answer carries its usage");
    assert_eq!(usage.input_tokens, 42);

    updates.take(&started(TurnSource::Client, OpenedOn::Nothing));
    assert_eq!(lines(&updates.take(&completed())), ["ended end_turn"]);
}

/// A prompt's answer carries what the turn's tree spent, its sub-agents' spend included, not what
/// the turn spent on its own.
#[test]
fn a_prompt_s_answer_carries_what_its_tree_spent() {
    let mut updates = translator();
    updates.take(&started(TurnSource::Client, OpenedOn::Nothing));
    let Event::Turn(TurnEvent::Ended(mut ended)) = closing(TurnStatus::Succeeded, None, None)
    else {
        panic!("a turn's end");
    };
    ended.ending.usage = TurnUsage {
        input_tokens: 10,
        ..Default::default()
    };
    ended.tree_usage = TurnUsage {
        input_tokens: 1_010,
        ..Default::default()
    };
    let said = updates.take(&Event::Turn(TurnEvent::Ended(ended)));
    let usage = said
        .iter()
        .find_map(|said| match said {
            Said::Ended(ended) => ended.answer.as_ref().ok()?.usage.clone(),
            _ => None,
        })
        .expect("the prompt's answer carries its usage");
    assert_eq!(usage.input_tokens, 1_010);
}

/// A stop sent while the turn is still being opened, before its start is told, is the stop of
/// that turn; one that found no turn to stop is no turn's, and the next turn's failure is its
/// own.
#[test]
fn a_stop_before_the_start_is_the_turn_s_and_one_that_stopped_nothing_is_none_s() {
    let failed = || MekaError::Internal("broke".to_string());
    let mut updates = translator();
    updates.host_stopped(None, HostStop::new());
    updates.take(&started(TurnSource::Client, OpenedOn::Nothing));
    let said = updates.take(&closing(TurnStatus::Failed, None, Some(failed())));
    assert_eq!(lines(&said), ["ended cancelled"]);

    let mut updates = translator();
    let stop = HostStop::new();
    updates.host_stopped(None, stop);
    updates.nothing_stopped(stop);
    updates.take(&started(TurnSource::Client, OpenedOn::Nothing));
    let said = updates.take(&closing(TurnStatus::Failed, None, Some(failed())));
    assert!(
        lines(&said)[0].starts_with("ended error"),
        "{:?}",
        lines(&said)
    );
}

/// The items an opening the session refused put off are said once the reader has read what was
/// published: the failure, then each give-up, then one notice for every item put off, as the
/// session's own opening says them.
#[test]
fn a_refused_opening_s_put_offs_are_said_once_drained_after_its_failure() {
    let mut updates = translator();
    assert!(updates.take(&put_off(item(1, None))).is_empty());
    assert!(updates.take(&given_up(item(2, None))).is_empty());
    assert!(updates.take(&put_off(item(3, None))).is_empty());
    let said = lines(&updates.drained());
    assert_eq!(said.len(), 3, "{said:?}");
    assert!(
        said[0].contains("The inbox turn failed: Meka could not complete this request"),
        "{said:?}"
    );
    assert!(
        said[1].contains("Gave up on a message: waiting would not help"),
        "{said:?}"
    );
    assert!(
        said[2].contains("Trying the 2 messages again at"),
        "{said:?}"
    );
    assert!(updates.drained().is_empty(), "said once");
}

/// While a turn runs, what its failure puts off waits for its end, after the notice of how it
/// ended: a schedule's turn is named by its schedule.
#[test]
fn a_failed_turn_s_put_offs_are_said_at_its_end_after_its_failure() {
    let mut updates = translator();
    updates.take(&started(TurnSource::Schedule, OpenedOn::Schedules {
        items: vec![Uuid::from_u128(1)],
        schedules: vec!["abcdef1234567890".to_string()],
    }));
    updates.take(&put_off(item(1, Some("abcdef1234567890"))));
    assert!(updates.drained().is_empty(), "held for the turn's end");
    let failed = MekaError::Internal("broke".to_string());
    let said = lines(&updates.take(&closing(TurnStatus::Failed, None, Some(failed))));
    assert_eq!(said.len(), 3, "{said:?}");
    assert!(said[0].contains("Schedule 'abcdef12' failed: "), "{said:?}");
    assert!(
        said[1].contains("Trying schedule abcdef12's fire again at"),
        "{said:?}"
    );
    assert!(said[2].starts_with("ended error"), "{said:?}");
}

/// A first title the session derives while a turn runs is said as the turn ends, ahead of its
/// answer, and once.
#[test]
fn a_title_derived_mid_turn_is_said_at_its_end_and_once() {
    let mut updates = translator();
    updates.take(&started(TurnSource::Client, OpenedOn::Nothing));
    let titled = Event::Session(Box::new(record(Permission::Read, "fix the build")));
    assert!(updates.take(&titled).is_empty());
    let said = lines(&updates.take(&closing(TurnStatus::Succeeded, None, None)));
    assert_eq!(said, ["title fix the build", "ended end_turn"]);
    assert!(updates.title_now().is_empty(), "said once");
}

/// A sub-agent's activity lands on its own call's card when the provider used the id again in a
/// later round, the earlier call having finished.
#[test]
fn a_sub_agent_s_activity_lands_on_its_own_card_when_an_id_comes_again() {
    let mut updates = translator();
    for (round, results) in [(1, 2), (3, 4)] {
        updates.take(&completed(part(round, 0), tool_use("s1", "agent_spawn")));
        updates.take(&result_started(part(results, 0), "s1"));
        if round == 1 {
            updates.take(&completed(part(results, 0), result("s1", "done")));
        }
    }
    let said = lines(&updates.take(&Event::Part(PartEvent::Delta {
        part: part(4, 0),
        delta: PartDelta::Activity("file_read: notes.txt".to_string()),
    })));
    let [activity] = said.as_slice() else {
        panic!("{said:?}");
    };
    assert!(
        activity.starts_with("update s1#") && activity.ends_with("file_read: notes.txt"),
        "the second call's card, minted: {activity}"
    );
}

/// A call still running when its turn ends never ran, and its card closes as failed; after the
/// editor's own stop the editor marks it.
#[test]
fn a_call_left_running_at_the_turn_s_end_closes_unless_the_client_stopped_it() {
    let mut updates = translator();
    updates.take(&completed(part(1, 0), tool_use("t1", "build")));
    let said = lines(&updates.take(&closing(TurnStatus::Failed, None, None)));
    assert_eq!(said[0], "update t1 failed: ");

    let mut updates = translator();
    updates.take(&completed(part(1, 0), tool_use("t1", "build")));
    let said = lines(&updates.take(&closing(
        TurnStatus::Canceled,
        Some(CancelReason::Client),
        None,
    )));
    assert_eq!(said, ["ended cancelled"]);
}

/// A call nothing will run closes its card as failed, once its card was shown.
#[test]
fn a_dropped_call_s_shown_card_closes_as_failed() {
    let mut updates = translator();
    updates.take(&completed(part(1, 0), tool_use("t1", "build")));
    updates.take(&result_started(part(2, 0), "t1"));
    let said = lines(&updates.take(&Event::Part(PartEvent::Dropped { part: part(2, 0) })));
    assert_eq!(said, ["update t1 failed: "]);
}

/// A call dropped under the host's stop is left for the turn's end, which leaves the editor's own
/// stop to it to mark and closes it under any other.
#[test]
fn a_call_dropped_under_the_host_s_stop_is_settled_by_the_turn_s_end() {
    for (reason, said) in [
        (Some(CancelReason::Client), vec!["ended cancelled"]),
        (Some(CancelReason::Abandoned), vec![
            "update t1 failed: ",
            "ended cancelled",
        ]),
    ] {
        let mut updates = translator();
        updates.take(&started(TurnSource::Client, OpenedOn::Nothing));
        updates.take(&completed(part(1, 0), tool_use("t1", "build")));
        updates.take(&result_started(part(2, 0), "t1"));
        updates.host_stopped(None, HostStop::new());
        let dropped = lines(&updates.take(&Event::Part(PartEvent::Dropped { part: part(2, 0) })));
        assert!(dropped.is_empty(), "{reason:?}: {dropped:?}");
        let ended = lines(&updates.take(&closing(TurnStatus::Canceled, reason, None)));
        assert_eq!(ended, said, "{reason:?}");
    }
}

/// The row of a message whose parts were drawn says nothing more; one whose parts were not is
/// drawn whole, and a copy a compaction kept draws nothing.
#[test]
fn a_row_is_drawn_once_whether_from_its_parts_or_whole() {
    let mut updates = translator();
    updates.take(&Event::Part(PartEvent::Delta {
        part: part(1, 0),
        delta: PartDelta::Text("Hi.".to_string()),
    }));
    let mut reply = row(5, Role::Assistant, vec![MekaBlock::Text {
        text: "Hi.".to_string(),
        provider_fields: None,
    }]);
    reply.preview = Some(Preview::Message(MessageRef(1)));
    assert!(updates.take(&Event::Recorded(reply.clone())).is_empty());
    reply.preview = None;
    assert_eq!(lines(&updates.take(&Event::Recorded(reply.clone()))), [
        "says Hi."
    ]);
    let mut kept = row(6, Role::User, vec![inbox_block(1, "steer it")]);
    kept.written_in = Some(Uuid::from_u128(99));
    assert!(updates.take(&Event::Recorded(kept)).is_empty());
}

/// A prompt a turn joined is in the editor's thread already: the joined row that follows echoes
/// only what it adds, after the advisory of the interrupt that joined it.
#[test]
fn a_joined_row_echoes_only_what_it_adds() {
    let mut updates = translator();
    let prompt = row(5, Role::User, vec![inbox_block(1, "first")]);
    assert_eq!(lines(&updates.take(&Event::Recorded(prompt))), [
        "user first"
    ]);
    let mut join = row(6, Role::User, Vec::new());
    join.row = Row::Join {
        rows: vec![RowPosition(5)..=RowPosition(5)],
    };
    assert!(updates.take(&Event::Recorded(join)).is_empty());
    let joined = row(7, Role::User, vec![
        inbox_block(1, "first"),
        inbox_block(2, "second"),
    ]);
    assert!(updates.take(&Event::Recorded(joined)).is_empty(), "held");
    assert_eq!(
        lines(&updates.take(&advisory("Interrupted the answer."))),
        ["notice [Meka] Interrupted the answer.", "user second"]
    );
}

/// An approval with no call is asked on a card of its own, closed as the screen says the answer;
/// after the host's stop the editor marks it, and one that expired closes as failed.
#[test]
fn an_approval_s_own_card_opens_with_the_ask_and_closes_with_its_answer() {
    let prompt = |id: u128| Prompt {
        id: PromptId(Uuid::from_u128(id)),
        asked_by: session_id(),
        turn_id: Some(turn()),
        opened_at: chrono::Utc::now(),
        expires_at: None,
        kind: PromptKind::Approval {
            tool_name: "file_write".to_string(),
            input: serde_json::json!({"path": "a.txt"}),
            primary_param: Some("a.txt".to_string()),
            call: None,
        },
    };
    let card = |id: u128| format!("permission-{}", Uuid::from_u128(id));
    let mut updates = translator();
    let said = lines(&updates.take(&Event::Prompt(PromptEvent::Opened(prompt(1)))));
    assert_eq!(said, [
        format!(
            "card {} - file_write a.txt: ```json\n{{\n  \"path\": \"a.txt\"\n}}\n```",
            card(1)
        ),
        format!("ask {}", card(1)),
    ]);
    let answered = PromptOutcome::Answered(Answer::Approval(ApprovalAnswer::AllowForTheSession));
    let said = lines(&updates.take(&Event::Prompt(PromptEvent::Closed {
        id: PromptId(Uuid::from_u128(1)),
        outcome: answered,
        asked: meka_runtime::event::Asked::Approval,
    })));
    assert_eq!(said, [
        format!(
            "update {} completed: file_write allowed for the session",
            card(1)
        ),
        "closed expired=false".to_string(),
    ]);

    updates.take(&Event::Prompt(PromptEvent::Opened(prompt(2))));
    let said = lines(&updates.take(&Event::Prompt(PromptEvent::Closed {
        id: PromptId(Uuid::from_u128(2)),
        outcome: PromptOutcome::Expired,
        asked: meka_runtime::event::Asked::Approval,
    })));
    assert_eq!(said, [
        format!("update {} failed: ", card(2)),
        "closed expired=true".to_string(),
    ]);

    updates.take(&Event::Prompt(PromptEvent::Opened(prompt(3))));
    updates.host_stopped(None, HostStop::new());
    let said = lines(&updates.take(&Event::Prompt(PromptEvent::Closed {
        id: PromptId(Uuid::from_u128(3)),
        outcome: PromptOutcome::Canceled,
        asked: meka_runtime::event::Asked::Approval,
    })));
    assert_eq!(said, ["closed expired=false"]);
}

/// An elicitation the editor cannot show is declined in the port's own words for it.
#[test]
fn an_elicitation_the_editor_cannot_show_is_declined_in_the_port_s_words() {
    let mut updates = translator();
    let said = lines(&updates.take(&Event::Notice(Notice {
        level: NoticeLevel::Warn,
        text: "the runtime's own words".to_string(),
        kind: NoticeKind::NobodyToAsk {
            unasked: Unasked::Url {
                server: "docs".to_string(),
            },
            because: meka_runtime::event::Unanswerable::NobodyAttached,
        },
    })));
    assert_eq!(said, [
        "notice [Meka warn] MCP elicitation from 'docs' declined: the client does not support url \
         elicitation"
    ]);
}

/// A replay says the turns before a compaction, then the compaction where it happened, named by
/// the generation its row holds, and never its summary as a user turn.
#[test]
fn a_replay_of_rows_says_a_compaction_where_it_happened() {
    let mut compaction = row(7, Role::User, Vec::new());
    compaction.row = Row::Compaction {
        record: CompactionRecord::for_test(),
        generation: 3,
    };
    let entries = [
        row(1, Role::User, vec![MekaBlock::Text {
            text: "first".to_string(),
            provider_fields: None,
        }]),
        row(2, Role::Assistant, vec![MekaBlock::Text {
            text: "one".to_string(),
            provider_fields: None,
        }]),
        compaction,
        row(8, Role::User, vec![MekaBlock::Text {
            text: "third".to_string(),
            provider_fields: None,
        }]),
    ];
    let said = lines(&replayed(&entries, &Stored {
        images: &HashMap::new(),
        tasks: &[],
    }));
    assert_eq!(said.len(), 4, "{said:?}");
    assert_eq!(said[..2], [
        "user first".to_string(),
        "says one".to_string()
    ]);
    assert!(
        said[2].starts_with("card replayed-3 completed "),
        "{said:?}"
    );
    assert_eq!(said[3], "user third");
}

/// A replay says a rewind where it was, in the line the `/rewind` that made it said live, a
/// paragraph of its own behind the reply it follows, and a live run says nothing of the row: the
/// command said it.
#[test]
fn a_replay_says_a_rewind_where_it_was_and_the_live_run_says_nothing_of_it() {
    let mut rewind = row(3, Role::User, Vec::new());
    rewind.row = Row::Rewind {
        rows: vec![RowPosition(1)..=RowPosition(2)],
        turns: 2,
    };
    let entries = [
        rewind.clone(),
        row(4, Role::User, vec![MekaBlock::Text {
            text: "again".to_string(),
            provider_fields: None,
        }]),
    ];
    let said = lines(&replayed(&entries, &Stored {
        images: &HashMap::new(),
        tasks: &[],
    }));
    assert_eq!(said, ["says \n\nRewound 2 turns\n\n", "user again"]);
    assert!(translator().take(&Event::Recorded(rewind)).is_empty());
}

/// A replay sends a reply's words and reasoning as the live turn sent them: a refusal's words
/// as the model's, nothing for a part with nothing to read, and a thought that follows another
/// starting apart from it: the blocks of `a_replay_sends_what_a_reply_holds_as_the_live_turn_did`,
/// in a row read back.
#[test]
fn a_replay_of_a_reply_row_sends_what_it_holds_as_the_live_turn_did() {
    let reply = row(1, Role::Assistant, vec![
        MekaBlock::Thinking {
            parts: vec![ReasoningPart::reasoning("")],
            opaque: None,
            provider_fields: None,
        },
        MekaBlock::Thinking {
            parts: vec![ReasoningPart::reasoning("Weighing it.")],
            opaque: None,
            provider_fields: None,
        },
        MekaBlock::RedactedThinking {
            data: "SEALED".to_string(),
            provider_fields: None,
        },
        MekaBlock::Text {
            text: "  ".to_string(),
            provider_fields: None,
        },
        MekaBlock::Refusal {
            text: "I can't help with that.".to_string(),
            provider_fields: None,
        },
    ]);
    let said = lines(&replayed(&[reply], &Stored {
        images: &HashMap::new(),
        tasks: &[],
    }));
    assert_eq!(said, [
        "thinks Weighing it.\n\n[redacted thinking]",
        "says I can't help with that.",
    ]);
}

/// What a provider said of a stop that left a reply unfinished is told under the reply as a
/// warning, by the row a live turn wrote, its parts drawn or not, and by a replay of that row
/// alike; what it said of a reply that ended as an answer is not told.
#[test]
fn a_stop_s_explanation_is_told_live_and_on_a_replay() {
    let stopped = |reason: StopReason, preview: Option<Preview>| {
        let mut declined = row(1, Role::Assistant, vec![MekaBlock::Text {
            text: "Partway".to_string(),
            provider_fields: None,
        }]);
        declined.preview = preview;
        if let Row::Message { reply, .. } = &mut declined.row {
            *reply = Some(meka_base::conversation::ReplyRecord {
                stop: Some(meka_base::conversation::Stop {
                    explanation: Some("Safeguards flagged this message.".to_string()),
                    ..meka_base::conversation::Stop::of(reason)
                }),
                cut: None,
                model: None,
                profile: None,
                usage: None,
                provider_fields: None,
            });
        }
        declined
    };
    let declined = |preview: Option<Preview>| stopped(StopReason::Refusal, preview);
    let told = [
        "says Partway",
        "notice [Meka warn] Safeguards flagged this message.",
    ];
    let replay = lines(&replayed(&[declined(None)], &Stored {
        images: &HashMap::new(),
        tasks: &[],
    }));
    assert_eq!(replay, told);

    let mut updates = translator();
    updates.take(&started(TurnSource::Client, OpenedOn::Nothing));
    assert_eq!(lines(&updates.take(&Event::Recorded(declined(None)))), told);

    // A row whose parts were drawn as they streamed says only what the parts did not.
    let mut updates = translator();
    updates.take(&started(TurnSource::Client, OpenedOn::Nothing));
    updates.take(&Event::Part(PartEvent::Delta {
        part: part(1, 0),
        delta: PartDelta::Text("Partway".to_string()),
    }));
    let row = declined(Some(Preview::Message(MessageRef(1))));
    assert_eq!(lines(&updates.take(&Event::Recorded(row))), told[1..]);

    let answered = [stopped(StopReason::EndTurn, None)];
    let replay = lines(&replayed(&answered, &Stored {
        images: &HashMap::new(),
        tasks: &[],
    }));
    assert_eq!(replay, told[..1]);
}

/// A replay shows an image a prompt or a tool result holds with the bytes the store holds for
/// it, as the live run showed it.
#[test]
fn a_replay_shows_the_images_of_prompts_and_results_from_their_bytes() {
    let source = meka_base::image::ImageSource::Blob {
        hash: "h1".to_string(),
        media_type: "image/png".to_string(),
        size: 3,
    };
    let images = HashMap::from([("h1".to_string(), Blob {
        media_type: "image/png".to_string(),
        bytes: vec![1, 2, 3],
    })]);
    let entries = [
        row(1, Role::User, vec![MekaBlock::Image {
            source: source.clone(),
        }]),
        row(2, Role::Assistant, vec![tool_use("r1", "file_read")]),
        row(3, Role::User, vec![MekaBlock::ToolResult {
            tool_use_id: "r1".to_string(),
            content: vec![ToolResultContent::Image { source }],
            is_error: false,
            display: None,
        }]),
    ];
    let said = lines(&replayed(&entries, &Stored {
        images: &images,
        tasks: &[],
    }));
    assert_eq!(said, [
        "user image image/png",
        "card r1 in_progress file_read: ",
        "update r1 completed: image image/png",
    ]);
}

fn advisory(text: &str) -> Event {
    Event::Notice(Notice {
        level: NoticeLevel::Info,
        text: text.to_string(),
        kind: NoticeKind::Advisory,
    })
}

fn owned_prompt(id: u128, asked_by: Uuid) -> Prompt {
    Prompt {
        id: PromptId(Uuid::from_u128(id)),
        asked_by,
        turn_id: Some(turn()),
        opened_at: chrono::Utc::now(),
        expires_at: None,
        kind: PromptKind::Approval {
            tool_name: "file_write".to_string(),
            input: serde_json::json!({}),
            primary_param: Some("a.txt".to_string()),
            call: None,
        },
    }
}

/// A stop the host made of a turn that has ended marks nothing: the next turn's failure is its
/// own, and a card the host opened in it closes when its prompt does.
#[test]
fn a_named_stop_of_a_turn_that_ended_marks_nothing() {
    let ended = Uuid::from_u128(2);
    let mut updates = translator();
    updates.take(&started(TurnSource::Client, OpenedOn::Nothing));
    updates.host_stopped(Some(ended), HostStop::new());
    updates.take(&Event::Prompt(PromptEvent::Opened(owned_prompt(
        1,
        session_id(),
    ))));
    let said = lines(&updates.take(&Event::Prompt(PromptEvent::Closed {
        id: PromptId(Uuid::from_u128(1)),
        outcome: PromptOutcome::Canceled,
        asked: meka_runtime::event::Asked::Approval,
    })));
    assert_eq!(
        said[0],
        format!("update permission-{} failed: ", Uuid::from_u128(1))
    );
    let said = updates.take(&closing(
        TurnStatus::Failed,
        None,
        Some(MekaError::Internal("broke".to_string())),
    ));
    assert!(
        lines(&said)[0].starts_with("ended error"),
        "{:?}",
        lines(&said)
    );
}

/// An item that arrives beside one put off, one appended and one delivered are not put off: the
/// notice counts the one item put off.
#[test]
fn only_an_item_put_off_is_counted_in_the_notice() {
    let mut updates = translator();
    updates.take(&put_off(item(1, None)));
    updates.take(&Event::Inbox(InboxChange::arrived(item(2, None), None)));
    let mut appended = item(4, None);
    appended.appended_at = Some(appended.created_at);
    updates.take(&Event::Inbox(InboxChange {
        item: appended,
        was: Some(InboxState::Pending),
        replaces: None,
        withdrawal: None,
        failure: None,
    }));
    let mut delivered = item(3, None);
    delivered.appended_at = Some(delivered.created_at);
    delivered.delivered_at = Some(delivered.created_at);
    updates.take(&Event::Inbox(InboxChange {
        item: delivered,
        was: Some(InboxState::Appended),
        replaces: None,
        withdrawal: None,
        failure: None,
    }));
    let said = lines(&updates.drained());
    assert!(said[1].contains("Trying the message again at"), "{said:?}");
}

/// A give-up that carries no failure, with no turn running, is said alone: no turn failed.
#[test]
fn a_give_up_with_no_failure_is_said_alone() {
    let mut updates = translator();
    updates.take(&given_up(item(1, None)));
    let said = lines(&updates.drained());
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(said[0].contains("Gave up on a message"), "{said:?}");
}

/// What waits with no turn running is said ahead of the next event that is not an inbox change.
#[test]
fn what_waits_is_said_ahead_of_the_next_event() {
    let mut updates = translator();
    updates.take(&put_off(item(1, None)));
    let said = lines(&updates.take(&Event::Checklist(Vec::new())));
    assert_eq!(said.len(), 3, "{said:?}");
    assert!(said[1].contains("Trying the message again"), "{said:?}");
    assert_eq!(said[2], "plan 0");
}

/// A value asked for twice before its one event is marked once: both answers push as their
/// requests do, and another hand's moves away and back are both announced.
#[test]
fn a_value_asked_for_twice_is_marked_once() {
    let mut updates = translator();
    let change = SettingChange::Level(Permission::Workspace);
    updates.asking(&change);
    updates.asking(&change);
    assert!(lines(&level(&mut updates, Permission::Workspace)).is_empty());
    let record = record(Permission::Workspace, "");
    for by in [AskedBy::SetMode, AskedBy::SetConfigOption] {
        assert!(!updates.answered(by, &change, Ok(&record)).is_empty());
    }
    assert_eq!(lines(&level(&mut updates, Permission::Read)), [
        "mode read",
        "options read"
    ]);
    assert_eq!(lines(&level(&mut updates, Permission::Workspace)), [
        "mode workspace",
        "options workspace"
    ]);
}

/// An interrupt that cuts an answer is advised of ahead of the item it brought in.
#[test]
fn an_interrupt_s_advisory_is_said_ahead_of_its_item() {
    let mut updates = translator();
    let mut cut = row(5, Role::Assistant, vec![MekaBlock::Text {
        text: "Half".to_string(),
        provider_fields: None,
    }]);
    cut.row = Row::Message {
        body: Arc::new(Message::assistant_text("Half")),
        reply: Some(cut_record(meka_base::conversation::ReplyCut::Interrupted)),
    };
    updates.take(&Event::Recorded(cut));
    let arrived = row(6, Role::User, vec![inbox_block(1, "stop that")]);
    assert!(updates.take(&Event::Recorded(arrived)).is_empty(), "held");
    assert_eq!(
        lines(&updates.take(&advisory("Interrupted the answer."))),
        ["notice [Meka] Interrupted the answer.", "user stop that"]
    );
}

/// An echo held for a notice that does not come is said ahead of the next event, and nothing is
/// held past it.
#[test]
fn a_held_echo_no_notice_follows_is_said_ahead_of_the_next_part() {
    let mut updates = translator();
    let nudge = row(5, Role::User, vec![
        MekaBlock::Nudge {
            kind: meka_base::conversation::NudgeKind::Checklist,
            text: "[Checklist: items are still open.]".to_string(),
        },
        inbox_block(1, "steer it"),
    ]);
    assert!(updates.take(&Event::Recorded(nudge)).is_empty(), "held");
    let said = lines(&updates.take(&Event::Part(PartEvent::Delta {
        part: part(6, 0),
        delta: PartDelta::Text("Next.".to_string()),
    })));
    assert_eq!(said, ["user steer it", "says Next."]);
}

/// A turn nobody prompted that is stopped says so, as it has no `session/prompt` to answer.
#[test]
fn an_inbox_turn_that_is_stopped_says_it_was_interrupted() {
    let mut updates = translator();
    updates.take(&started(TurnSource::Inbox, OpenedOn::Inbox {
        items: vec![Uuid::from_u128(1)],
    }));
    let said = lines(&updates.take(&closing(TurnStatus::Canceled, None, None)));
    assert_eq!(said, [
        "notice [Meka] The inbox turn was interrupted.",
        "ended cancelled"
    ]);
}

/// A checkpoint call a prompt opened a card for is completed by the compaction's call as an
/// update of that card, not opened again.
#[test]
fn a_prompted_checkpoint_call_is_completed_on_the_card_its_prompt_opened() {
    let mut updates = translator();
    let mut prompt = owned_prompt(1, session_id());
    if let PromptKind::Approval { call, .. } = &mut prompt.kind {
        *call = Some(PromptedCall::Unannounced("c1-1".to_string()));
    }
    let said = lines(&updates.take(&Event::Prompt(PromptEvent::Opened(prompt))));
    assert!(said[0].starts_with("card c1-1 "), "{said:?}");
    let said = lines(&updates.take(&Event::Compaction(CompactionEvent::Call {
        call: Box::new(CheckpointCall {
            id: "c1-1".to_string(),
            name: "memory_write".to_string(),
            input: serde_json::json!({}),
            content: Vec::new(),
            is_error: false,
            display: None,
        }),
    })));
    assert!(said[0].starts_with("update c1-1 completed"), "{said:?}");
}

/// An approval a sub-agent asks names the asker in its card's title; the session's own names none.
#[test]
fn an_approval_a_sub_agent_asks_names_it() {
    let child = Uuid::parse_str("abcdef12-0000-0000-0000-000000000000").expect("an id");
    let mut updates = translator();
    let said = lines(&updates.take(&Event::Prompt(PromptEvent::Opened(owned_prompt(1, child)))));
    assert!(
        said[0].contains(" - Sub-agent abcdef12: file_write a.txt"),
        "{said:?}"
    );
    let said = lines(
        &updates.take(&Event::Prompt(PromptEvent::Opened(owned_prompt(
            2,
            session_id(),
        )))),
    );
    assert!(said[0].contains(" - file_write a.txt"), "{said:?}");
}

/// A sub-agent's approval has a card of its own, the call it names being on the sub-agent's stream
/// and never on this editor's, closed with its answer.
#[test]
fn a_sub_agent_s_approval_of_a_call_it_announced_has_a_card_of_its_own() {
    let child = Uuid::parse_str("abcdef12-0000-0000-0000-000000000000").expect("an id");
    let mut prompt = owned_prompt(1, child);
    if let PromptKind::Approval { call, .. } = &mut prompt.kind {
        *call = Some(PromptedCall::Announced("call_write".to_string()));
    }
    let card = format!("permission-{}", Uuid::from_u128(1));
    let mut updates = translator();
    let said = lines(&updates.take(&Event::Prompt(PromptEvent::Opened(prompt))));
    assert_eq!(said.len(), 2, "{said:?}");
    assert!(
        said[0].starts_with(&format!(
            "card {card} - Sub-agent abcdef12: file_write a.txt"
        )),
        "{said:?}"
    );
    assert_eq!(said[1], format!("ask {card}"));
    let said = lines(&updates.take(&Event::Prompt(PromptEvent::Closed {
        id: PromptId(Uuid::from_u128(1)),
        outcome: PromptOutcome::Answered(Answer::Approval(ApprovalAnswer::Allow)),
        asked: meka_runtime::event::Asked::Approval,
    })));
    assert_eq!(
        said[0],
        format!("update {card} completed: file_write allowed")
    );
}

/// A replay says a skill by its command and the words typed with it, an MCP prompt by its stage
/// direction and its words, and a mention as a link to what was mentioned.
#[test]
fn a_replay_says_invocations_by_their_commands_and_mentions_as_links() {
    let invoked = |kind, name: &str| MekaBlock::Invocation {
        kind,
        name: name.to_string(),
        directive: "the tests".to_string(),
        text: "expanded".to_string(),
    };
    let entries = [row(1, Role::User, vec![
        invoked(InvocationKind::Skill, "review"),
        invoked(InvocationKind::McpPrompt, "docs:explain"),
        MekaBlock::Resource {
            uri: "file:///work/a.rs".to_string(),
            name: "a.rs".to_string(),
            text: "<resource>".to_string(),
        },
    ])];
    let said = lines(&replayed(&entries, &Stored {
        images: &HashMap::new(),
        tasks: &[],
    }));
    assert_eq!(said, [
        "user /review the tests",
        "says \n\n(Running prompt 'docs:explain'.)\n\n",
        "user the tests",
        "user link file:///work/a.rs",
    ]);
}

/// A reply cut before it ended replays its reasoning, a withheld thought included, its words, and
/// the call it had written, which never ran and closes as failed where it opened. The call the cut
/// found unfinished was never shown, and is not replayed.
#[test]
fn a_cut_reply_replays_the_call_it_had_written_and_closes_it_as_failed() {
    let mut reply = row(1, Role::Assistant, Vec::new());
    reply.row = Row::Message {
        body: Arc::new(Message {
            role: Role::Assistant,
            content: vec![
                MekaBlock::Thinking {
                    parts: vec![ReasoningPart::reasoning("Weighing it.")],
                    opaque: None,
                    provider_fields: None,
                },
                MekaBlock::Text {
                    text: "Half".to_string(),
                    provider_fields: None,
                },
                MekaBlock::RedactedThinking {
                    data: "SEALED".to_string(),
                    provider_fields: None,
                },
                tool_use("t1", "build"),
                MekaBlock::ToolUse {
                    id: "t2".to_string(),
                    name: "build".to_string(),
                    input: serde_json::json!({}),
                    unparsed: Some(meka_base::conversation::UnparsedArguments {
                        text: Some("{\"target\":".to_string()),
                        error: "the reply ended before the call's arguments did".to_string(),
                    }),
                    provider_fields: None,
                },
            ],
            provider_fields: None,
        }),
        reply: Some(cut_record(meka_base::conversation::ReplyCut::Stopped)),
    };
    let said = lines(&replayed(&[reply], &Stored {
        images: &HashMap::new(),
        tasks: &[],
    }));
    assert_eq!(said, [
        "thinks Weighing it.",
        "says Half",
        "thinks [redacted thinking]",
        "card t1 in_progress build: ",
        "update t1 failed: ",
    ]);
}

/// A reply cut for what came in is written ahead of the results its turn took back to join with
/// that. Its own call closes where it opened, and the call before it still takes its result,
/// though the provider numbered the two alike.
#[test]
fn a_cut_reply_between_a_call_and_its_result_leaves_that_call_to_its_result() {
    let mut cut = row(2, Role::Assistant, vec![tool_use("c0", "build")]);
    let Row::Message { reply, .. } = &mut cut.row else {
        unreachable!("a message row");
    };
    *reply = Some(cut_record(meka_base::conversation::ReplyCut::Interrupted));
    let entries = [
        row(1, Role::Assistant, vec![tool_use("c0", "build")]),
        cut,
        row(3, Role::User, vec![result("c0", "built")]),
    ];
    let said = lines(&replayed(&entries, &Stored {
        images: &HashMap::new(),
        tasks: &[],
    }));
    let [first, opened, closed, answered] = said.as_slice() else {
        panic!("{said:?}");
    };
    assert_eq!(first, "card c0 in_progress build: ");
    let card = opened
        .strip_prefix("card ")
        .and_then(|opened| opened.strip_suffix(" in_progress build: "))
        .expect("the cut reply's card opens");
    assert_ne!(card, "c0", "under an id of its own");
    assert_eq!(closed, &format!("update {card} failed: "));
    assert_eq!(answered, "update c0 completed: built");
}

/// A page of the history that cannot be read leaves the replay short of the history's end: the
/// editor is warned, and the replay ends as any does, the call no result followed closed.
#[test]
fn a_replay_that_cannot_read_on_warns_and_ends() {
    let mut updates = translator();
    let entries = [row(1, Role::Assistant, vec![tool_use("t1", "build")])];
    let mut said = updates.replay(&entries, &Stored {
        images: &HashMap::new(),
        tasks: &[],
    });
    said.extend(updates.replay_failed());
    said.extend(updates.replay_ended());
    let said = lines(&said);
    let [opened, warned, closed] = said.as_slice() else {
        panic!("{said:?}");
    };
    assert_eq!(opened, "card t1 in_progress build: ");
    assert!(
        warned.contains("history could not be read to its end"),
        "{warned}"
    );
    assert_eq!(closed, "update t1 failed: ");
}

/// A thought is said as it streams, a chunk for each run of its words: nothing while it has no
/// word to read, then what it opened with and its first words together, every run after as it
/// came, a blank one included, its first words apart from a thought before it, and nothing more
/// when its block completes, which states the same words whole. A thought with no word to read
/// says nothing.
#[test]
fn a_thought_is_said_as_it_streams_and_once() {
    let mut updates = translator();
    let reasoning = |part: PartRef, text: &str| {
        Event::Part(PartEvent::Delta {
            part,
            delta: PartDelta::Reasoning(text.to_string()),
        })
    };
    let thinking = |text: &str| MekaBlock::Thinking {
        parts: vec![ReasoningPart::reasoning(text)],
        opaque: None,
        provider_fields: None,
    };
    let said: Vec<Vec<String>> = [
        reasoning(part(1, 0), "\n"),
        reasoning(part(1, 0), "Weigh"),
        reasoning(part(1, 0), "ing it."),
        reasoning(part(1, 0), "\n\n"),
        completed(part(1, 0), thinking("Weighing it.\n\n")),
        reasoning(part(1, 1), "Then this."),
        completed(part(1, 1), thinking("Then this.")),
        Event::Part(PartEvent::Delta {
            part: part(1, 2),
            delta: PartDelta::Text("Done.".to_string()),
        }),
        reasoning(part(1, 3), " \n"),
        completed(part(1, 3), thinking(" \n")),
    ]
    .iter()
    .map(|event| lines(&updates.take(event)))
    .collect();
    assert_eq!(said, [
        vec![],
        vec!["thinks \nWeigh".to_string()],
        vec!["thinks ing it.".to_string()],
        vec!["thinks \n\n".to_string()],
        vec![],
        vec!["thinks \n\nThen this.".to_string()],
        vec![],
        vec!["says Done.".to_string()],
        vec![],
        vec![],
    ]);
}

/// A reply drawn from its parts tells its thoughts and its words, streamed or whole, as chunks of
/// one message, under an id that is the reply's alone: the next reply's chunks carry another.
#[test]
fn a_streamed_reply_s_chunks_carry_one_message_id_and_the_next_reply_s_another() {
    let mut updates = translator();
    let delta = |part: PartRef, delta: PartDelta| Event::Part(PartEvent::Delta { part, delta });
    let said: Vec<Said> = [
        delta(part(1, 0), PartDelta::Reasoning("Weighing it.".to_string())),
        delta(part(1, 1), PartDelta::Text("First.".to_string())),
        completed(part(1, 2), MekaBlock::RedactedThinking {
            data: "SEALED".to_string(),
            provider_fields: None,
        }),
        delta(part(2, 0), PartDelta::Text("Second.".to_string())),
    ]
    .iter()
    .flat_map(|event| updates.take(event))
    .collect();
    let chunks = message_ids(&said);
    let [
        ("thinks", Some(streamed)),
        ("says", Some(words)),
        ("thinks", Some(whole)),
        ("says", Some(next)),
    ] = chunks.as_slice()
    else {
        panic!("{chunks:?}");
    };
    assert_eq!(streamed, words);
    assert_eq!(words, whole);
    assert_ne!(words, next);
    assert_eq!(lines(&said), [
        "thinks Weighing it.",
        "says First.",
        "thinks [redacted thinking]",
        "says Second.",
    ]);
}

/// The words a load finds in flight and the words that follow them are chunks of one message: a
/// reply told from the snapshot goes on under the id it was first told under.
#[test]
fn a_reply_in_flight_at_a_load_goes_on_under_one_message_id() {
    let words = |text: &str| PartEvent::Delta {
        part: part(1, 0),
        delta: PartDelta::Text(text.to_string()),
    };
    let mut snapshot = snapshot(
        record(Permission::Read, ""),
        Some(opening(TurnSource::Client, OpenedOn::Nothing)),
    );
    snapshot.turn.as_mut().expect("a turn in flight").reply = vec![words("Half")];
    let mut updates = Updates::new(
        &snapshot,
        EditorThread::Empty,
        SharedClientState::default(),
        false,
    );
    let mut said = updates.in_flight();
    said.extend(updates.take(&Event::Part(words("way."))));
    let chunks = message_ids(&said);
    let [("says", Some(found)), ("says", Some(followed))] = chunks.as_slice() else {
        panic!("{chunks:?}");
    };
    assert_eq!(found, followed);
}

/// A message drawn from its row tells its chunks under the row's position, on a replay as live: a
/// user row's blocks, a reply's thoughts and words, the inbox block a live user row echoes and a
/// live reply no part drew. Two replies with nothing between them are two messages to the editor.
#[test]
fn a_row_s_chunks_carry_its_position_as_their_message_id() {
    let text = |text: &str| MekaBlock::Text {
        text: text.to_string(),
        provider_fields: None,
    };
    let entries = [
        row(3, Role::User, vec![text("Look."), MekaBlock::Resource {
            uri: "file:///work/a.rs".to_string(),
            name: "a.rs".to_string(),
            text: "<resource>".to_string(),
        }]),
        row(4, Role::Assistant, vec![
            MekaBlock::Thinking {
                parts: vec![ReasoningPart::reasoning("Weighing it.")],
                opaque: None,
                provider_fields: None,
            },
            text("Seen."),
        ]),
        row(7, Role::Assistant, vec![text("And more.")]),
    ];
    let said = replayed(&entries, &Stored {
        images: &HashMap::new(),
        tasks: &[],
    });
    let id = |position: &str| Some(position.to_string());
    assert_eq!(message_ids(&said), [
        ("user", id("3")),
        ("user", id("3")),
        ("thinks", id("4")),
        ("says", id("4")),
        ("says", id("7")),
    ]);
    assert_eq!(lines(&said), [
        "user Look.",
        "user link file:///work/a.rs",
        "thinks Weighing it.",
        "says Seen.",
        "says And more.",
    ]);

    let mut updates = translator();
    let echoed = updates.take(&Event::Recorded(row(9, Role::User, vec![inbox_block(
        1, "steer it",
    )])));
    assert_eq!(message_ids(&echoed), [("user", id("9"))]);
    let whole = updates.take(&Event::Recorded(row(10, Role::Assistant, vec![text(
        "Steered.",
    )])));
    assert_eq!(message_ids(&whole), [("says", id("10"))]);
}

/// A call no result followed is closed as failed where the next reply begins, and at the replay's
/// end.
#[test]
fn a_replay_closes_a_call_no_result_followed() {
    let entries = [
        row(1, Role::Assistant, vec![tool_use("t1", "build")]),
        row(2, Role::Assistant, vec![tool_use("t2", "build")]),
    ];
    let said = lines(&replayed(&entries, &Stored {
        images: &HashMap::new(),
        tasks: &[],
    }));
    assert_eq!(said, [
        "card t1 in_progress build: ",
        "update t1 failed: ",
        "card t2 in_progress build: ",
        "update t2 failed: ",
    ]);
}

/// A window of zero is no gauge, measured or seeded.
#[test]
fn a_window_of_zero_is_no_gauge() {
    let mut updates = translator();
    assert!(
        updates
            .take(&Event::Context {
                used: 5,
                window: Some(0)
            })
            .is_empty()
    );
    assert!(Updates::seed(Some(5), Some(0)).is_none());
    assert_eq!(
        lines(&[Updates::seed(Some(5), Some(10)).expect("a gauge")]),
        ["usage 5/10"]
    );
}

/// A card that claimed a terminal and never ran closes with its terminal ended, for a client that
/// renders terminals.
#[test]
fn a_card_that_never_ran_closes_its_terminal() {
    let client = SharedClientState::default();
    client.record_initialize(
        serde_json::from_value(serde_json::json!({"_meta": {"terminal_output": true}}))
            .expect("capabilities"),
        None,
    );
    let mut updates = Updates::new(
        &snapshot(record(Permission::Read, ""), None),
        EditorThread::Empty,
        client,
        false,
    );
    updates.take(&started(TurnSource::Client, OpenedOn::Nothing));
    updates.take(&completed(part(1, 0), tool_use("x1", "shell_execute")));
    let said = updates.take(&closing(TurnStatus::Failed, None, None));
    let Some(Said::Update(update)) = said.first() else {
        panic!("{:?}", lines(&said));
    };
    let value = serde_json::to_value(update).expect("serializes");
    assert_eq!(value["status"], "failed", "{value}");
    assert_eq!(
        value["_meta"]["terminal_exit"]["terminal_id"], "x1",
        "{value}"
    );
}

/// The record of a reply `cut` short.
fn cut_record(cut: meka_base::conversation::ReplyCut) -> meka_base::conversation::ReplyRecord {
    meka_base::conversation::ReplyRecord {
        stop: None,
        cut: Some(cut),
        model: None,
        profile: None,
        usage: None,
        provider_fields: None,
    }
}

/// A stop that found nothing takes back its own mark whatever turn runs by the time it is told:
/// one made with nothing running, told to have found nothing once the next turn has started,
/// leaves that turn's failure its own.
#[test]
fn a_stop_that_found_nothing_takes_back_its_mark_after_the_next_turn_starts() {
    let mut updates = translator();
    let stop = HostStop::new();
    updates.host_stopped(None, stop);
    updates.take(&started(TurnSource::Client, OpenedOn::Nothing));
    updates.nothing_stopped(stop);
    let said = lines(&updates.take(&closing(
        TurnStatus::Failed,
        None,
        Some(MekaError::Internal("broke".to_string())),
    )));
    assert!(said[0].starts_with("ended error"), "{said:?}");
}

/// Of two stops of a running turn, the one told to have found nothing takes back its own mark
/// alone: the turn's failure answers `cancelled`.
#[test]
fn a_second_stop_that_found_nothing_leaves_the_first_s_mark() {
    let mut updates = translator();
    updates.take(&started(TurnSource::Client, OpenedOn::Nothing));
    let (first, second) = (HostStop::new(), HostStop::new());
    updates.host_stopped(None, first);
    updates.host_stopped(None, second);
    updates.nothing_stopped(second);
    let said = lines(&updates.take(&closing(
        TurnStatus::Failed,
        None,
        Some(MekaError::Internal("broke".to_string())),
    )));
    assert_eq!(said, ["ended cancelled"]);
}

/// A stop made with nothing running, told to have found nothing once a second stop has marked the
/// turn started since, leaves the second's mark: the turn's failure answers `cancelled`.
#[test]
fn a_late_answer_that_nothing_was_stopped_leaves_the_running_turn_s_stop() {
    let mut updates = translator();
    let (first, second) = (HostStop::new(), HostStop::new());
    updates.host_stopped(None, first);
    updates.take(&started(TurnSource::Client, OpenedOn::Nothing));
    updates.host_stopped(None, second);
    updates.nothing_stopped(first);
    let said = lines(&updates.take(&closing(
        TurnStatus::Failed,
        None,
        Some(MekaError::Internal("broke".to_string())),
    )));
    assert_eq!(said, ["ended cancelled"]);
}

fn empty_live_output() -> LiveOutput {
    LiveOutput::new(LiveOutputMode::Text)
}

/// The live view is capped, so a command that dumps far more than the cap doesn't make every
/// subsequent update carry the whole history. Cutting must land on a line boundary and must
/// never split a multi-byte character (slicing off one panics).
#[test]
fn live_output_trims_to_a_tail_on_a_line_boundary() {
    let mut live = empty_live_output();
    // Multi-byte content so a naive byte-offset cut would panic rather than merely look wrong.
    let line = "ünïcödé filler line to push past the cap\n";
    for _ in 0..(LIVE_OUTPUT_TAIL_BYTES / line.len() + 10) {
        live.append(line);
    }
    let tail = live.append("final\n").expect("update");
    assert!(
        tail.len() <= LIVE_OUTPUT_TAIL_BYTES + line.len(),
        "tail should stay near the cap; got {} bytes",
        tail.len(),
    );
    assert!(tail.ends_with("final\n"), "the newest output must survive");
    assert!(
        tail.starts_with(line),
        "the cut must land at a line start; got {:?}",
        &tail[..line.len().min(tail.len())],
    );
}

/// The tail cap exists only because text mode re-sends its buffer with every delta. Applying it to
/// terminal mode would silently drop output the client can no longer recover, so a delta larger
/// than the cap, as the sink's coalescing can make one, goes whole.
#[test]
fn live_output_terminal_mode_never_drops_output_to_the_tail_cap() {
    let mut live = LiveOutput::new(LiveOutputMode::Terminal);
    let line = "x".repeat(LIVE_OUTPUT_TAIL_BYTES) + "\n";
    let mut delivered = String::new();
    let rounds = (LIVE_OUTPUT_TAIL_BYTES / line.len()) + 8;
    for _ in 0..rounds {
        if let Some(chunk) = live.append(&line) {
            delivered.push_str(&chunk);
        }
    }
    assert_eq!(
        delivered.len(),
        line.len() * rounds,
        "every byte must reach the client exactly once, past the text-mode cap",
    );
}
