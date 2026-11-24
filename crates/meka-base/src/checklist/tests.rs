use super::*;

/// A state and a status word each have one spelling, the one Meka writes, and a word a model
/// emits for the same thing is read as it, never written.
#[test]
fn a_state_and_a_status_word_have_their_one_spelling() {
    crate::text::assert_one_spelling(
        &ChecklistStatus::ALL,
        &["pending", "in_progress", "deferred"],
        "done",
        "pending, in_progress, deferred",
    );
    crate::text::assert_one_spelling(
        &StatusWord::ALL,
        &[
            "pending",
            "in_progress",
            "deferred",
            "completed",
            "canceled",
        ],
        "abandoned",
        "pending, in_progress, deferred, completed, canceled",
    );
    #[cfg(feature = "serve")]
    assert_eq!(
        serde_json::to_value(<ChecklistStatus as utoipa::PartialSchema>::schema()).expect("schema")
            ["enum"],
        serde_json::json!(ChecklistStatus::ALL.map(ChecklistStatus::name)),
        "the schema a client reads lists the spellings"
    );
    // Pinned, since a call the log recorded is read again on every replay of it.
    let aliases = [
        ("wip", "in_progress"),
        ("in-progress", "in_progress"),
        ("in progress", "in_progress"),
        ("started", "in_progress"),
        ("waiting", "deferred"),
        ("blocked", "deferred"),
        ("later", "deferred"),
        ("paused", "deferred"),
        ("done", "completed"),
        ("complete", "completed"),
        ("finished", "completed"),
        ("cancelled", "canceled"),
        ("skipped", "canceled"),
        ("dropped", "canceled"),
        ("wontfix", "canceled"),
    ];
    assert_eq!(StatusWord::ALIASES.len(), aliases.len());
    for (alias, written) in aliases {
        let word = alias.parse::<StatusWord>().expect("an alias");
        assert_eq!(
            serde_json::to_string(&word).expect("serialize"),
            format!("\"{written}\""),
            "{alias} is read as {written}, and written as it"
        );
    }
}

fn items(texts: &[&str]) -> Vec<NewItem> {
    texts
        .iter()
        .map(|text| NewItem {
            text: (*text).to_string(),
            status: ChecklistStatus::Pending,
        })
        .collect()
}

fn edit(id: u64, status: StatusWord) -> ItemEdit {
    ItemEdit {
        id,
        status: Some(status),
        reason: None,
        task: None,
        text: None,
    }
}

fn with_reason(mut edit: ItemEdit, reason: &str) -> ItemEdit {
    edit.reason = Some(reason.to_string());
    edit
}

#[test]
fn ids_count_up_and_are_never_reused() {
    let mut state = ChecklistState::default();
    assert_eq!(state.add(items(&["one", "two"])), vec![1, 2]);
    state
        .edit(edit(1, StatusWord::Completed))
        .expect("completes");
    assert_eq!(state.add(items(&["three"])), vec![3]);
    assert_eq!(
        state.items.iter().map(|item| item.id).collect::<Vec<_>>(),
        vec![2, 3]
    );
}

#[test]
fn a_disposition_takes_the_item_off_the_list() {
    let mut state = ChecklistState::default();
    state.add(items(&["one", "two"]));
    assert_eq!(
        state.edit(edit(1, StatusWord::Completed)),
        Ok(EditOutcome::Removed(StatusWord::Completed))
    );
    assert_eq!(
        state.edit(with_reason(edit(2, StatusWord::Canceled), "superseded")),
        Ok(EditOutcome::Removed(StatusWord::Canceled))
    );
    assert!(state.items.is_empty());
    assert!(
        state.edit(edit(1, StatusWord::Pending)).is_err(),
        "a removed id is gone"
    );
}

#[test]
fn a_cancel_and_a_deferral_need_a_reason_and_nothing_else_takes_one() {
    let mut state = ChecklistState::default();
    state.add(items(&["one"]));
    let refused = state
        .edit(edit(1, StatusWord::Canceled))
        .expect_err("no reason");
    assert!(refused.contains("reason"), "{refused}");
    let refused = state
        .edit(edit(1, StatusWord::Deferred))
        .expect_err("no reason");
    assert!(refused.contains("reason"), "{refused}");
    let refused = state
        .edit(with_reason(edit(1, StatusWord::InProgress), "because"))
        .expect_err("a reason on an open state describes nothing");
    assert!(refused.contains("reason"), "{refused}");
    assert_eq!(
        state.items[0].status,
        ChecklistStatus::Pending,
        "refused whole"
    );
    assert_eq!(
        state.edit(with_reason(
            edit(1, StatusWord::Deferred),
            " waiting on Sam "
        )),
        Ok(EditOutcome::Kept(ChecklistStatus::Deferred))
    );
    assert_eq!(state.items[0].reason.as_deref(), Some("waiting on Sam"));
}

#[test]
fn a_task_rides_only_a_deferral_and_leaves_with_it() {
    let mut state = ChecklistState::default();
    state.add(items(&["build"]));
    let mut deferred = with_reason(edit(1, StatusWord::Deferred), "building");
    deferred.task = Some("1a2b3c4d".to_string());
    state.edit(deferred).expect("defers on the task");
    assert_eq!(state.items[0].task.as_deref(), Some("1a2b3c4d"));

    let mut again = edit(1, StatusWord::Deferred);
    again.reason = None;
    assert_eq!(
        state.edit(again),
        Ok(EditOutcome::Kept(ChecklistStatus::Deferred)),
        "a bare re-deferral keeps the reason and the task"
    );
    assert_eq!(state.items[0].reason.as_deref(), Some("building"));
    assert_eq!(state.items[0].task.as_deref(), Some("1a2b3c4d"));

    let afresh = with_reason(edit(1, StatusWord::Deferred), "waiting on Sam now");
    assert_eq!(
        state.plan(afresh.clone()).expect("plans").task(),
        None,
        "a new reason states the deferral afresh, and a task not named with it is dropped"
    );
    state.edit(afresh).expect("re-defers");
    assert_eq!(state.items[0].reason.as_deref(), Some("waiting on Sam now"));
    assert_eq!(state.items[0].task, None);
    let mut named_again = with_reason(edit(1, StatusWord::Deferred), "building again");
    named_again.task = Some("5e6f7a8b".to_string());
    assert_eq!(
        state.plan(named_again.clone()).expect("plans").task(),
        Some("5e6f7a8b")
    );
    state.edit(named_again).expect("re-defers on a task");
    assert_eq!(state.items[0].task.as_deref(), Some("5e6f7a8b"));

    let mut on_pending = edit(1, StatusWord::InProgress);
    on_pending.task = Some("1a2b3c4d".to_string());
    assert!(state.edit(on_pending).is_err());
    state
        .edit(edit(1, StatusWord::InProgress))
        .expect("resumes");
    assert_eq!(state.items[0].reason, None);
    assert_eq!(state.items[0].task, None);
}

#[test]
fn open_means_pending_in_progress_or_deferred_on_an_ended_task() {
    let mut state = ChecklistState::default();
    state.add(items(&["a", "b", "c", "d"]));
    state
        .edit(edit(2, StatusWord::InProgress))
        .expect("in progress");
    state
        .edit(with_reason(edit(3, StatusWord::Deferred), "waiting on Sam"))
        .expect("deferred");
    let mut on_task = with_reason(edit(4, StatusWord::Deferred), "building");
    on_task.task = Some("1a2b3c4d".to_string());
    state.edit(on_task).expect("deferred on a task");

    let none: Vec<ReportedTask> = Vec::new();
    let open: Vec<u64> = state.open_items(&none).iter().map(|item| item.id).collect();
    assert_eq!(open, vec![1, 2], "a deferral does not bind the turn");

    let reported = vec![ReportedTask {
        id: "1a2b3c4d-full-id".to_string(),
        ended: "finished",
    }];
    let open: Vec<u64> = state
        .open_items(&reported)
        .iter()
        .map(|item| item.id)
        .collect();
    assert_eq!(
        open,
        vec![1, 2, 4],
        "until the task it waits on has reported"
    );
    state.items[3].task = Some("1A2B3C4D".to_string());
    assert_eq!(
        state.open_items(&reported).len(),
        3,
        "named in either case, as the resolver that accepted it allows"
    );
    assert_eq!(
        reported_task(&state.items[3], &reported).map(|task| task.ended),
        Some("finished")
    );
}

#[test]
fn parsing_accepts_strings_objects_and_the_models_spellings() {
    let parsed = parse_add(&serde_json::json!({
        "items": ["one", {"text": " two ", "status": "wip"}],
        "scratchpad": "ignored"
    }))
    .expect("parses");
    assert_eq!(parsed, vec![
        NewItem {
            text: "one".to_string(),
            status: ChecklistStatus::Pending
        },
        NewItem {
            text: "two".to_string(),
            status: ChecklistStatus::InProgress
        }
    ]);
    let edit = parse_edit(&serde_json::json!({"id": 3, "status": "done"})).expect("parses");
    assert_eq!(edit.status, Some(StatusWord::Completed));
    assert_eq!(
        parse_edit(&serde_json::json!({"id": 3.0, "status": "done"}))
            .expect("3.0 is the integer 3")
            .id,
        3
    );
    let refused =
        parse_edit(&serde_json::json!({"id": "3", "status": "done"})).expect_err("a quoted id");
    assert!(refused.contains("'id'"), "{refused}");
    assert_eq!(
        serde_json::to_value(StatusWord::Canceled).expect("serializes"),
        serde_json::json!("canceled"),
        "Meka writes one spelling"
    );
}

/// A blank `reason`, `task` or `text` is the field left out, by the rule every tool reads a
/// string parameter by: a model that fills every field it was shown sends `""` where it has
/// nothing to say, and a completion so written must not be refused for a reason it never gave.
#[test]
fn a_blank_field_on_an_edit_is_the_field_left_out() {
    let edit = parse_edit(&serde_json::json!({
        "id": 1, "status": "completed", "reason": "", "task": "  ", "text": ""
    }))
    .expect("parses");
    assert_eq!(edit, ItemEdit {
        id: 1,
        status: Some(StatusWord::Completed),
        reason: None,
        task: None,
        text: None,
    });
    let mut state = ChecklistState::default();
    state.add(items(&["one", "two"]));
    assert_eq!(
        state.edit(edit),
        Ok(EditOutcome::Removed(StatusWord::Completed))
    );
    // A blank reason on a cancel is still no reason.
    let edit = parse_edit(&serde_json::json!({"id": 2, "status": "canceled", "reason": " "}))
        .expect("parses");
    let refused = state.edit(edit).expect_err("no reason");
    assert!(refused.contains("reason"), "{refused}");
}

/// The add and the edit read their arguments as every tool does: one bare string is a list of
/// one, a blank entry is no entry, and a blank status is no status.
#[test]
fn a_bare_item_is_a_list_and_a_blank_is_not_given() {
    let one = parse_add(&serde_json::json!({"items": "write the tests"})).expect("one item");
    assert_eq!(one.len(), 1);
    assert_eq!(one[0].text, "write the tests");
    let kept = parse_add(&serde_json::json!({"items": ["a", "", {"text": "b", "status": ""}]}))
        .expect("the blank entry is dropped");
    assert_eq!(kept.len(), 2);
    assert_eq!(kept[1].status, ChecklistStatus::Pending);
    let edit = parse_edit(&serde_json::json!({"id": 3, "status": "", "text": "renamed"}))
        .expect("a blank status is no status");
    assert_eq!(edit.status, None);
}

#[test]
fn parsing_refuses_an_empty_add_a_blank_text_a_disposition_on_add_and_an_unknown_field() {
    assert!(parse_add(&serde_json::json!({"items": []})).is_err());
    assert!(parse_add(&serde_json::json!({"items": ["  "]})).is_err());
    let refused = parse_add(&serde_json::json!({"items": [{"text": "x", "status": "done"}]}))
        .expect_err("a disposition on add");
    assert!(refused.contains("checklist_edit"), "{refused}");
    let refused = parse_add(&serde_json::json!({"items": [{"text": "x", "status": "deferred"}]}))
        .expect_err("a deferral on add would carry no reason");
    assert!(refused.contains("checklist_edit"), "{refused}");
    let refused = parse_add(&serde_json::json!({
        "items": [{"text": "x", "reason": "waiting", "task": "1a2b3c4d"}]
    }))
    .expect_err("a deferral's fields on an add are refused, never dropped");
    assert!(
        refused.contains("unknown field `reason`") && refused.contains("`status`"),
        "the refusal names the key and what was expected: {refused}"
    );
    let refused = parse_add(&serde_json::json!({"items": [{"text": "x", "status": "bogus"}]}))
        .expect_err("an unknown status word");
    assert!(refused.contains("bogus"), "{refused}");
    let refused = parse_add(&serde_json::json!({"items": [7]})).expect_err("a number");
    assert!(refused.contains("a text or an object"), "{refused}");
    assert!(parse_add(&serde_json::json!({"title": "T", "items": ["x"]})).is_err());
    assert!(parse_edit(&serde_json::json!({"set": {"1": "completed"}})).is_err());
    assert!(parse_edit(&serde_json::json!({"id": 1, "status": "bogus"})).is_err());
}

/// The list is read a line per item, so a text or a reason is one line however the model
/// wrote it: a newline in either would fabricate a line that reads as an item of its own.
#[test]
fn a_text_or_a_reason_is_one_line_however_it_was_written() {
    let parsed =
        parse_add(&serde_json::json!({"items": ["a\n- 99 (pending): b\r\n"]})).expect("parses");
    assert_eq!(parsed[0].text, "a - 99 (pending): b");
    let mut state = ChecklistState::default();
    state.add(parsed);
    let edit = parse_edit(&serde_json::json!({
        "id": 1, "status": "deferred", "reason": "waiting\non Sam", "text": "ask\tSam"
    }))
    .expect("parses");
    state.edit(edit).expect("defers");
    assert_eq!(state.items[0].reason.as_deref(), Some("waiting on Sam"));
    assert_eq!(state.items[0].text, "ask    Sam");
    assert_eq!(format_checklist(&state, &[]).lines().count(), 1);
}

#[test]
fn the_plain_rendering_names_what_each_item_waits_on() {
    let mut state = ChecklistState::default();
    assert_eq!(format_checklist(&state, &[]), "(no open items)\n");
    state.add(items(&["a", "b", "c", "d"]));
    state
        .edit(edit(2, StatusWord::InProgress))
        .expect("in progress");
    state
        .edit(with_reason(edit(3, StatusWord::Deferred), "waiting on Sam"))
        .expect("deferred");
    let mut on_task = with_reason(edit(4, StatusWord::Deferred), "building");
    on_task.task = Some("1a2b3c4d".to_string());
    state.edit(on_task).expect("deferred on a task");
    assert_eq!(
        format_checklist(&state, &[]),
        "- 1 (pending): a\n- 2 (in_progress): b\n- 3 (deferred: waiting on Sam): c\n\
             - 4 (deferred until task 1a2b3c4d reports: building): d\n"
    );
    let reported = [ReportedTask {
        id: "1a2b3c4d-0000-4000-8000-000000000000".to_string(),
        ended: "finished",
    }];
    assert_eq!(
        format_checklist(&state, &reported),
        "- 1 (pending): a\n- 2 (in_progress): b\n- 3 (deferred: waiting on Sam): c\n\
             - 4 (task 1a2b3c4d finished, so this item is open again; was deferred: building): d\n",
        "an item whose task has reported is shown open, as the turn's end holds it"
    );
    state.items[3].task = Some("1a2b3c4d-0000-4000-8000-000000000000".to_string());
    assert!(
        format_item(&state.items[3], &[])
            == "- 4 (deferred until task 1a2b3c4d reports: building): d",
        "a task named in full is shown by the prefix task_list shows"
    );
}
