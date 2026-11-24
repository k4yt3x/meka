use meka_base::checklist::{
    ChecklistState, ChecklistStatus, ItemEdit, NewItem, ReportedTask, StatusWord,
};

/// The nudge opens with the prefix the conversation reads back, lists the open items with
/// what reopened a deferred one, keeps the items still waiting for reference, and names the
/// three ways out without promising the user will see a reason.
#[test]
fn the_nudge_lists_what_is_open_and_what_waits_and_the_ways_out() {
    let mut state = ChecklistState::default();
    state.add(
        ["write the tests", "read the build log", "ask Sam"]
            .into_iter()
            .map(|text| NewItem {
                text: text.to_string(),
                status: ChecklistStatus::Pending,
            })
            .collect(),
    );
    state
        .edit(ItemEdit {
            id: 2,
            status: Some(StatusWord::Deferred),
            reason: Some("building".to_string()),
            task: Some("1a2b3c4d".to_string()),
            text: None,
        })
        .expect("deferred on a task");
    state
        .edit(ItemEdit {
            id: 3,
            status: Some(StatusWord::Deferred),
            reason: Some("waiting on Sam".to_string()),
            task: None,
            text: None,
        })
        .expect("deferred");
    let reported = vec![ReportedTask {
        id: "1a2b3c4d-0000-4000-8000-000000000000".to_string(),
        ended: "failed",
    }];
    let nudge = super::render_checklist_nudge(&state, &reported);
    assert!(nudge.starts_with("[Checklist:"), "{nudge}");
    assert!(
        nudge.contains(
            "Open:\n- 1 (pending): write the tests\n- 2 (task 1a2b3c4d failed, so this \
                 item is open again; was deferred: building): read the build log\n"
        ),
        "{nudge}"
    );
    assert!(
        nudge.contains("Deferred, for reference:\n- 3 (deferred: waiting on Sam): ask Sam\n"),
        "{nudge}"
    );
    assert!(
        nudge.contains("completed, canceled with a reason, or deferred with a reason")
            && nudge.ends_with("Reasons are recorded. Then answer."),
        "{nudge}"
    );
    assert!(!nudge.contains("the user will see"), "{nudge}");
}
