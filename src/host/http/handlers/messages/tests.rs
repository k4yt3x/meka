use super::*;

/// A session compacted twice numbers its summary 2: one past the compactions the log holds
/// below its boundary, as the history numbers its item.
#[tokio::test]
async fn a_summary_is_numbered_by_the_compactions_below_it() {
    use meka_base::conversation::Event;
    let store = crate::store::Store::for_test().await;
    let id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    for words in ["one?", "two?"] {
        store
            .save_event(id, &Event::Append(Message::user(words)), None)
            .await
            .expect("save");
        let boundary = Event::CompactBoundary {
            summary: Message::user("the summary"),
            replaced_count: 1,
            record: meka_base::conversation::CompactionRecord::for_test(),
            loaded_tools_snapshot: Default::default(),
            checklist_snapshot: Default::default(),
        };
        store
            .save_compaction(id, &boundary, &[], None)
            .await
            .expect("compact");
    }
    let view = context_view(&store, id).await.expect("the context");
    let numbered: Vec<u64> = view
        .messages
        .iter()
        .filter_map(|message| {
            message
                .compaction
                .as_ref()
                .map(|compaction| compaction.generation)
        })
        .collect();
    assert_eq!(numbered, [2]);
}

/// A message a compaction kept is shown in the context as the history item it copies: at that
/// item's position, under the turn that said it and when, not under the compaction's. The
/// summary points at the compaction and names no turn.
#[tokio::test]
async fn a_kept_message_shows_the_turn_and_time_it_was_said() {
    use meka_base::conversation::Event;
    let store = crate::store::Store::for_test().await;
    let id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    let said_in = Uuid::new_v4();
    store
        .turn_store()
        .open_turn(
            id,
            said_in,
            meka_base::turn::TurnSource::Client,
            meka_base::permission::Permission::Read,
            "2026-10-29T00:00:00+00:00",
        )
        .await
        .expect("open");
    let kept = vec![Message::user("one?"), Message::assistant_text("One.")];
    for message in &kept {
        store
            .save_event(id, &Event::Append(message.clone()), Some(said_in))
            .await
            .expect("save");
    }
    let history = store
        .history_page(id, crate::store::HistoryEdge::Before(None), 10)
        .await
        .expect("history");
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    let boundary = Event::CompactBoundary {
        summary: Message::user("the summary"),
        replaced_count: 2,
        record: meka_base::conversation::CompactionRecord::for_test(),
        loaded_tools_snapshot: Default::default(),
        checklist_snapshot: Default::default(),
    };
    // Inside a later turn, as an automatic compaction writes it: its rows name that turn.
    let compacting = Uuid::new_v4();
    store
        .turn_store()
        .open_turn(
            id,
            compacting,
            meka_base::turn::TurnSource::Client,
            meka_base::permission::Permission::Read,
            "2026-10-29T00:01:00+00:00",
        )
        .await
        .expect("open");
    store
        .save_compaction(id, &boundary, &kept, Some(compacting))
        .await
        .expect("compact");

    let context = context_view(&store, id).await.expect("context");
    assert_eq!(context.messages.len(), 3);
    let summary = &context.messages[0];
    assert!(summary.compaction.is_some());
    assert_eq!(summary.turn_id, None);
    for (shown, said) in context.messages[1..].iter().zip(&history.entries) {
        assert_eq!(shown.position, said.position);
        assert_eq!(shown.turn_id, Some(said_in));
        assert_eq!(shown.created_at, said.created_at);
    }
    assert!(summary.position > history.entries[1].position);
    assert_eq!(
        context.position,
        store.last_log_row(id).await.expect("end").expect("rows")
    );
}

/// A message a retry rewrote in place, an earlier turn's answer among them, is shown as the
/// history item it rewrote, under the turn that said it, so a rewind to the retrying turn
/// leaves the earlier turn whole.
#[tokio::test]
async fn a_message_a_retry_rewrote_shows_the_turn_that_said_it() {
    use meka_base::conversation::Event;
    let store = crate::store::Store::for_test().await;
    let id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    let (said, retrying) = (Uuid::new_v4(), Uuid::new_v4());
    for turn in [said, retrying] {
        store
            .turn_store()
            .open_turn(
                id,
                turn,
                meka_base::turn::TurnSource::Client,
                meka_base::permission::Permission::Read,
                "2026-10-29T00:00:00+00:00",
            )
            .await
            .expect("open");
    }
    for (message, turn) in [
        (Message::user("one?"), said),
        (Message::assistant_text("One."), said),
        (Message::user("two?"), retrying),
    ] {
        store
            .save_event(id, &Event::Append(message), Some(turn))
            .await
            .expect("save");
    }
    let history = store
        .history_page(id, crate::store::HistoryEdge::Before(None), 10)
        .await
        .expect("history");
    store
        .save_event(
            id,
            &Event::Repair {
                replaced_count: 2,
                messages: vec![
                    Message::assistant_text("One, degraded."),
                    Message::user("two, degraded?"),
                ],
            },
            Some(retrying),
        )
        .await
        .expect("repair");

    let context = context_view(&store, id).await.expect("context");
    let shown: Vec<(i64, Option<Uuid>, &str)> = context
        .messages
        .iter()
        .map(|message| {
            (
                message.position,
                message.turn_id,
                message.created_at.as_str(),
            )
        })
        .collect();
    let said_as: Vec<(i64, Option<Uuid>, &str)> = history
        .entries
        .iter()
        .map(|entry| (entry.position, entry.turn_id, entry.created_at.as_str()))
        .collect();
    assert_eq!(shown, said_as);
    assert_eq!(
        crate::host::http::handlers::conversation::messages_from_turn(&store, id, retrying)
            .await
            .expect("in context"),
        1
    );
}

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
