use super::*;

/// A turn a compaction kept is said under its own turn and at its own time once the turn sweep
/// has taken the rows it was said in and left the copy standing alone: not under the turn
/// whose compaction wrote the copy, which a rewind or a branch to that turn would otherwise cut
/// before, taking the kept turn the summary does not hold. Its turn stays on record, and the
/// compacting turn's own messages are its own.
#[tokio::test]
async fn a_kept_turn_keeps_its_turn_and_time_once_retention_takes_its_rows() {
    use meka_base::conversation::{Event, Message};
    let store = crate::store::Store::for_test().await;
    let id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("session");
    let (said, compacting) = (Uuid::new_v4(), Uuid::new_v4());
    let long_ago = (chrono::Utc::now() - chrono::TimeDelta::days(90)).to_rfc3339();
    for turn in [said, compacting] {
        store
            .turn_store()
            .open_turn(
                id,
                turn,
                meka_base::turn::TurnSource::Client,
                meka_base::permission::Permission::Read,
                &long_ago,
            )
            .await
            .expect("the turn's row");
    }
    let kept = [Message::user("kept"), Message::assistant_text("about kept")];
    for message in &kept {
        store
            .save_event(id, &Event::Append(message.clone()), Some(said))
            .await
            .expect("save");
    }
    let said_at: Vec<String> = context_view(&store, id)
        .await
        .expect("the context")
        .messages
        .into_iter()
        .map(|message| message.created_at)
        .collect();
    store
        .turn_store()
        .close_turn(
            said,
            &meka_base::turn::TurnEnding::succeeded(
                meka_base::conversation::StopReason::EndTurn,
                meka_base::turn::TurnUsage::default(),
            ),
        )
        .await
        .expect("close");
    store
        .run_sql_for_test(&format!(
            "UPDATE turns SET ended_at = '{long_ago}' WHERE id = '{said}'"
        ))
        .await;
    // A compaction inside the next turn keeps the first, then the turn goes on.
    let boundary = Event::CompactBoundary {
        summary: Message::user("summary"),
        replaced_count: 2,
        record: meka_base::conversation::CompactionRecord::for_test(),
        loaded_tools_snapshot: Default::default(),
        checklist_snapshot: Default::default(),
    };
    store
        .save_compaction(id, &boundary, &kept, Some(compacting))
        .await
        .expect("compaction");
    for message in [Message::user("next"), Message::assistant_text("Next.")] {
        store
            .save_event(id, &Event::Append(message), Some(compacting))
            .await
            .expect("save");
    }
    store
        .delete_expired_turns(chrono::Utc::now() - chrono::TimeDelta::days(30), None)
        .await
        .expect("sweep");

    let context = context_view(&store, id).await.expect("the context");
    let turns: Vec<Option<Uuid>> = context
        .messages
        .iter()
        .map(|message| message.turn_id)
        .collect();
    assert_eq!(turns, [
        None,
        Some(said),
        Some(said),
        Some(compacting),
        Some(compacting)
    ]);
    let times: Vec<&str> = context
        .messages
        .iter()
        .skip(1)
        .take(2)
        .map(|message| message.created_at.as_str())
        .collect();
    assert_eq!(times, [said_at[0].as_str(), said_at[1].as_str()]);
    assert_eq!(
        messages_from_turn(&store, id, compacting)
            .await
            .expect("the turn"),
        2,
        "the cut falls before the turn's own words"
    );
    assert_eq!(
        messages_from_turn(&store, id, said)
            .await
            .expect("the kept turn"),
        4,
        "the kept turn is a turn to rewind to"
    );
    let wrote: Vec<String> = store
        .turn_entries(id, compacting)
        .await
        .expect("the turn's items")
        .into_iter()
        .filter_map(|entry| match entry.kind {
            crate::store::HistoryKind::Message { message, .. } => Some(message.text_content()),
            _ => None,
        })
        .collect();
    assert_eq!(wrote, ["next", "Next."]);
    assert!(
        store
            .turn_store()
            .get_turn(id, said)
            .await
            .expect("read")
            .is_some(),
        "the kept turn stays on record while its copy says it"
    );
    let history: Vec<Option<Uuid>> = store
        .history_page(id, crate::store::HistoryEdge::After(0), 20)
        .await
        .expect("the history")
        .entries
        .into_iter()
        .filter(|entry| matches!(entry.kind, crate::store::HistoryKind::Message { .. }))
        .map(|entry| entry.turn_id)
        .collect();
    assert_eq!(history, [
        Some(said),
        Some(said),
        Some(compacting),
        Some(compacting)
    ]);
    // A rewind to the kept turn takes it and the turn after it: two turns, as they were said.
    let mut conversation = meka_base::conversation::Conversation::from_events(
        store.load_events(id).await.expect("load"),
    );
    let rewind = conversation.rewind_messages(4).expect("four messages");
    store.save_rewind(id, &rewind).await.expect("rewind");
    let stretches = store.rewound(id).await.expect("stretches");
    assert_eq!(
        stretches
            .iter()
            .map(|stretch| stretch.turns)
            .collect::<Vec<_>>(),
        [2]
    );
}

/// The dormant rewind must hold both locks; see
/// [`crate::host::http::reattach::assert_dormant_fast_path_is_serialized`] for why this is
/// asserted against the source.
///
/// What it defends here is the whole reason a rewind may touch a sub-agent's transcript when
/// every other operation in this module refuses one. That permission rests entirely on
/// `lock_session`: a sub-agent holds its own lock for as long as its parent is running it, so a
/// rewind aimed at a live one answers `session-locked` instead of truncating an event log the
/// parent is still appending to. Nothing else stops it, because a sub-agent is never resident
/// and so never reaches the in-flight guard or the runtime mutex that protect a host's
/// session.
///
/// `tests/serve.rs`'s `a_sub_agent_transcript_can_be_rewound_over_http` covers what is
/// reachable, that the sub-agent's log really shrinks; it cannot see the lock.
#[test]
fn the_dormant_rewind_serializes_against_reconstruction() {
    crate::host::http::reattach::assert_dormant_fast_path_is_serialized(
        include_str!("../conversation.rs"),
        "async fn rewind_dormant_session(",
        "rewound dormant session",
        "save_rewind(id, &event)",
    );
}
