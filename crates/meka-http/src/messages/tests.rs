use super::*;

/// An invocation and a resource keep their kind on the wire, with what a client shows of them
/// beside the text the model read.
#[test]
fn the_view_types_an_invocation_and_a_resource() {
    let message = Message::invoked_with_a_resource_for_test();
    let views: Vec<serde_json::Value> = message
        .content
        .iter()
        .map(|block| serde_json::to_value(view_for_block(block)).expect("json"))
        .collect();
    assert_eq!(
        views[1],
        serde_json::json!({
            "type": "invocation",
            "kind": "skill",
            "name": "review",
            "directive": "the parser",
            "text": "the parser\n\nthe skill's body",
        })
    );
    assert_eq!(
        views[3],
        serde_json::json!({
            "type": "resource",
            "uri": "file:///a.rs",
            "name": "a.rs",
            "text": "<resource uri=\"file:///a.rs\">fn a() {}</resource>",
        })
    );
}

/// What Meka wrote on another's behalf keeps its kind on the wire, with the facts a client
/// labels it by: an inbox item's words beside its class and source, a fire's schedule and
/// words, a report's tasks; and `text` on each is what the model read.
#[test]
fn the_view_types_what_meka_relayed() {
    let views: Vec<serde_json::Value> = [
        ContentBlock::Inbox {
            item_id: None,
            class: Some(meka_base::conversation::InboxClass::Steer),
            source: Some("telegram".to_string()),
            body: "the words".to_string(),
            text: "[Message from telegram, arrived now]\nthe words".to_string(),
        },
        ContentBlock::Scheduled {
            schedule_id: "schedule".to_string(),
            prompt: "stretch".to_string(),
            text: "[Schedule schedule fired now]\n\nstretch".to_string(),
        },
        ContentBlock::BackgroundReport {
            task_ids: vec!["task".to_string()],
            text: "[Background task reporting at now]\nok".to_string(),
        },
    ]
    .iter()
    .map(|block| serde_json::to_value(view_for_block(block)).expect("json"))
    .collect();
    assert_eq!(
        views[0],
        serde_json::json!({
            "type": "inbox",
            "class": "steer",
            "source": "telegram",
            "body": "the words",
            "text": "[Message from telegram, arrived now]\nthe words",
        })
    );
    assert_eq!(views[1]["type"], "scheduled");
    assert_eq!(views[1]["schedule_id"], "schedule");
    assert_eq!(views[1]["prompt"], "stretch");
    assert_eq!(views[2]["type"], "background_report");
    assert_eq!(views[2]["task_ids"], serde_json::json!(["task"]));
}

/// No header is no precondition; the current tag passes; a tag from before a write is refused
/// with the current position; a weak tag never matches a state-changing request; `*` matches
/// any conversation.
#[test]
fn the_precondition_accepts_the_current_tag_and_refuses_a_stale_one() {
    let mut headers = HeaderMap::new();
    assert!(check_if_match(&headers, 42, Uuid::nil()).is_ok());

    headers.insert(header::IF_MATCH, conversation_etag(42));
    assert!(check_if_match(&headers, 42, Uuid::nil()).is_ok());
    let stale = check_if_match(&headers, 43, Uuid::nil()).expect_err("a write since");
    assert_eq!(stale.status, 412);
    assert_eq!(stale.type_uri, ErrorKind::PreconditionFailed.type_uri());
    assert_eq!(stale.extensions["position"], 43);

    headers.insert(header::IF_MATCH, HeaderValue::from_static("W/\"42\""));
    assert!(check_if_match(&headers, 42, Uuid::nil()).is_err());

    headers.insert(header::IF_MATCH, HeaderValue::from_static("*"));
    assert!(check_if_match(&headers, 9, Uuid::nil()).is_ok());
}
