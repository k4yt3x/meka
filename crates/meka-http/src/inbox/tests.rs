use meka_base::inbox::InboxOrigin;

use super::*;

/// A fire is shown by its schedule and the occurrences it stands for, and names no sender; a
/// message somebody sent is shown by its sender as before, with neither.
#[test]
fn an_inbox_item_shows_a_fire_by_its_schedule_and_a_message_by_its_sender() {
    let now = chrono::Utc::now();
    let view = |origin| {
        serde_json::to_value(InboxItemView::until(
            InboxItem {
                id: Uuid::nil(),
                session_id: Uuid::nil(),
                class: InboxClass::Steer,
                origin,
                body: "words".to_string(),
                created_at: now,
                attempts: 0,
                not_before: None,
                last_error: None,
                appended_at: None,
                delivered_at: None,
                withdrawn_at: None,
                failure: None,
            },
            now + chrono::Duration::hours(1),
        ))
        .expect("json")
    };
    let fire = view(InboxOrigin::Fire(meka_base::inbox::Fire {
        schedule_id: "1a2b3c4d-0000-4000-8000-000000000000".to_string(),
        gate_output: Some("state: failed".to_string()),
        occurrences: 3,
        due_at: now,
        fired_at: now,
    }));
    assert_eq!(
        (
            fire.get("source"),
            &fire["schedule_id"],
            &fire["occurrences"]
        ),
        (
            None,
            &serde_json::json!("1a2b3c4d-0000-4000-8000-000000000000"),
            &serde_json::json!(3)
        )
    );
    let sent = view(InboxOrigin::Sent {
        source: Some("telegram".to_string()),
    });
    assert_eq!(
        (
            &sent["source"],
            sent.get("schedule_id"),
            sent.get("occurrences")
        ),
        (&serde_json::json!("telegram"), None, None)
    );
    let unnamed = view(InboxOrigin::Sent { source: None });
    assert_eq!(unnamed.get("source"), None);
}
