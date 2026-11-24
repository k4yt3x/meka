/// The server feed carries the events that change a session's record and none of the words
/// streamed inside a turn.
#[test]
fn the_server_feed_mirrors_the_record_changing_events_alone() {
    assert!(ServerFeed::mirrors(SseEventType::TurnStarted));
    assert!(ServerFeed::mirrors(SseEventType::ElicitationResolved));
    assert!(!ServerFeed::mirrors(SseEventType::AssistantTextDelta));
}
use super::*;

fn server_feed_with(published: u64, ring: usize) -> ServerFeed {
    let mut feed = ServerFeed::new(16, ring);
    for index in 0..published {
        feed.publish(
            SseEventType::SessionUpdated,
            serde_json::json!({ "index": index }),
        );
    }
    feed
}

/// A reader's position decides what it is handed: everything after it while the ring reaches,
/// the hole counted when it does not, nothing said to one that is joining rather than
/// resuming, and a position this feed never issued discarded with its hole unmeasured.
#[test]
fn a_ring_replays_after_a_position_and_counts_the_hole_it_cannot_cover() {
    // Ten ids were issued; the ring holds the last four.
    let feed = server_feed_with(10, 4);
    let first = feed.ids.origin();
    let resumed = feed.attach(Some(first + 2));
    let ids: Vec<u64> = resumed
        .backlog
        .iter()
        .filter_map(|event| event.id)
        .map(|id| id - first)
        .collect();
    assert_eq!(ids, vec![6, 7, 8, 9]);
    assert_eq!(
        resumed.gap.and_then(|gap| gap.dropped),
        Some(3),
        "the fourth, fifth and sixth are gone"
    );
    assert_eq!(
        resumed.joined_after,
        Some(first + 9),
        "the live subscription begins after the tenth"
    );
    assert!(
        feed.attach(Some(first + 6)).gap.is_none(),
        "a position the ring still holds is contiguous"
    );
    let joining = feed.attach(None);
    assert!(joining.gap.is_none(), "joining is not resuming");
    assert_eq!(joining.backlog.len(), 4);
    for foreign in [first + 42, first - 1, 3] {
        let resumed = feed.attach(Some(foreign));
        assert_eq!(
            resumed.gap,
            Some(Gap { dropped: None }),
            "{foreign} was never issued here, or in an earlier incarnation"
        );
        assert_eq!(
            resumed.backlog.len(),
            4,
            "a discarded position is handed everything the ring holds"
        );
    }
}

/// With replay switched off the ring holds nothing, so a resuming reader's hole runs to the
/// present, and a reader already at the present has lost nothing.
#[test]
fn a_ring_of_nothing_counts_everything_since_the_position() {
    let feed = server_feed_with(5, 0);
    let first = feed.ids.origin();
    assert_eq!(
        feed.attach(Some(first + 1)).gap.and_then(|gap| gap.dropped),
        Some(3),
        "the third, fourth and fifth"
    );
    assert!(feed.attach(Some(first + 4)).gap.is_none());
}

/// A ring holds what fits its byte budget, the oldest going first, and an event larger than
/// the whole budget empties it, so a reader resuming from before that event is told of the
/// hole rather than handed the events around it as if it were whole.
#[test]
fn a_ring_holds_what_fits_its_bytes_and_says_the_hole_a_huge_event_leaves() {
    let ids = EventIdGenerator::default();
    let event = |size: usize| SseEvent {
        id: Some(ids.next()),
        event_type: SseEventType::ToolCallCompleted,
        data: serde_json::json!({ "content": "x".repeat(size) }),
    };
    let mut ring = Ring::new(256);
    for _ in 0..3 {
        ring.record(event(6 * meka_base::text::MIB));
    }
    assert_eq!(
        ring.replay(None, &ids).backlog.len(),
        2,
        "two fit, three do not"
    );

    let before = ids.peek() - 1;
    ring.record(event(REPLAY_RING_BYTES + 1));
    let resumed = ring.replay(Some(before), &ids);
    assert!(resumed.backlog.is_empty());
    assert_eq!(resumed.gap, Some(Gap { dropped: Some(1) }));
}

/// The event says the hole and whose feed it is on, and is nothing of the session's: no id.
#[test]
fn a_gap_event_names_its_session_and_counts_when_it_can() {
    let session = uuid::Uuid::from_u128(0x5);
    let counted = Gap { dropped: Some(3) }.event(Some(session));
    assert_eq!(counted.id, None);
    assert_eq!(counted.event_type, SseEventType::FeedGap);
    assert_eq!(
        counted.data,
        serde_json::json!({ "session_id": session.to_string(), "dropped": 3 })
    );
    assert_eq!(
        Gap { dropped: None }.event(None).data,
        serde_json::json!({}),
        "an unmeasured hole on the server feed says only that it is one"
    );
}
