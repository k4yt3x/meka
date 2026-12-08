use std::time::Duration;

use futures::FutureExt;
use meka_base::{clock::Clock, ports::NoticeLevel};

use super::*;

fn start() -> DateTime<Utc> {
    "2030-01-01T00:00:00Z".parse().expect("a time")
}

fn clock() -> Clock {
    Clock::following_tokio_for_test(start())
}

fn notice(text: &str) -> Event {
    Event::Notice(Notice {
        level: NoticeLevel::Info,
        text: text.to_string(),
        kind: NoticeKind::Advisory,
    })
}

fn output(text: &str) -> Event {
    Event::Part(PartEvent::Delta {
        part: PartRef {
            turn_id: None,
            message: MessageRef(1),
            index: 0,
        },
        delta: PartDelta::Output(text.to_string()),
    })
}

/// The words a notice or a command's output carries, and what the rest are.
fn said(published: &Published) -> String {
    match &*published.event {
        Event::Notice(notice) => notice.text.clone(),
        Event::Part(PartEvent::Delta {
            delta: PartDelta::Output(text),
            ..
        }) => text.clone(),
        Event::Gap { missed, .. } => format!("gap {missed:?}"),
        Event::Closed => "closed".to_string(),
        other => panic!("not an event these tests publish: {other:?}"),
    }
}

/// What `reader` has ready now, without waiting: `None` when it has nothing yet.
fn ready(reader: &mut Reader) -> Option<String> {
    reader
        .next()
        .now_or_never()
        .map(|next| next.as_ref().map_or_else(|| "ended".to_string(), said))
}

/// Everything `reader` has ready now, through its end when it has ended.
fn drain(reader: &mut Reader) -> Vec<String> {
    let mut said = Vec::new();
    while let Some(next) = ready(reader) {
        let ended = next == "ended";
        said.push(next);
        if ended {
            break;
        }
    }
    said
}

/// `reader` awaiting its next event in a task of its own, answered once the task is waiting.
async fn waiting(mut reader: Reader) -> tokio::task::JoinHandle<Option<String>> {
    let started = Arc::new(AtomicBool::new(false));
    let task = tokio::spawn({
        let started = Arc::clone(&started);
        async move {
            started.store(true, Ordering::SeqCst);
            reader.next().await.as_ref().map(said)
        }
    });
    // On the test's one thread, the task runs from setting the flag until it waits.
    while !started.load(Ordering::SeqCst) {
        tokio::task::yield_now().await;
    }
    task
}

/// What the task `waiting` made was handed, failing rather than hanging when nothing woke it:
/// with the clock paused, the bound passes as soon as every task is idle.
async fn woken(task: tokio::task::JoinHandle<Option<String>>) -> Option<String> {
    tokio::time::timeout(Duration::from_secs(60), task)
        .await
        .expect("the waiting reader was woken")
        .expect("the reader's task")
}

#[tokio::test(start_paused = true)]
async fn every_reader_is_handed_each_event_in_the_order_published() {
    let mut publisher = Publisher::new(&clock(), &HighWaterMark::default(), 16);
    let mut first = publisher.attach(ReadFrom::Now);
    let mut second = publisher.attach(ReadFrom::Now);
    for word in ["one", "two", "three"] {
        publisher.publish_in(notice(word), None);
    }
    for reader in [&mut first, &mut second] {
        assert_eq!(drain(reader), ["one", "two", "three"]);
    }
}

#[tokio::test(start_paused = true)]
async fn each_event_is_numbered_one_above_the_last_and_a_command_s_output_is_not() {
    let mut publisher = Publisher::new(&clock(), &HighWaterMark::default(), 16);
    let before = publisher.last_issued();
    let mut reader = publisher.attach(ReadFrom::Now);
    let first = publisher
        .publish_in(notice("first"), None)
        .id
        .expect("numbered");
    let streamed = publisher.publish_in(output("streamed"), None).id;
    let second = publisher
        .publish_in(notice("second"), None)
        .id
        .expect("numbered");

    assert_eq!(
        first.0,
        u64::try_from(start().timestamp_micros()).expect("after the epoch"),
        "the first id is the clock's microseconds"
    );
    assert_eq!(
        before.0,
        first.0 - 1,
        "before any, the last issued is one below the first"
    );
    assert_eq!(streamed, None);
    assert_eq!(second.0, first.0 + 1);
    assert_eq!(publisher.last_issued(), second);
    let handed: Vec<Option<EventId>> =
        std::iter::from_fn(|| reader.next().now_or_never().flatten())
            .map(|published| published.id)
            .collect();
    assert_eq!(handed, [Some(first), None, Some(second)]);
    // Output is not kept: a reader coming back after the first is replayed the second alone.
    let mut returning = publisher.attach(ReadFrom::After(first));
    assert_eq!(drain(&mut returning), ["second"]);
}

#[tokio::test(start_paused = true)]
async fn a_reader_whose_buffer_is_full_is_told_its_gap_and_goes_on_from_the_newest_event() {
    let mut publisher = Publisher::new(&clock(), &HighWaterMark::default(), 16);
    let mut slow = publisher.attach(ReadFrom::Now);
    let mut keeping_up = publisher.attach(ReadFrom::Now);
    let published = OBSERVER_BUFFER_EVENTS + 5;
    let mut kept_up = Vec::new();
    // Publishing returns at once whoever reads: nothing here reads the slow one.
    for n in 0..published {
        publisher.publish_in(notice(&n.to_string()), None);
        kept_up.extend(drain(&mut keeping_up));
    }

    let expected: Vec<String> = (0..published).map(|n| n.to_string()).collect();
    assert_eq!(kept_up, expected, "one that keeps up loses nothing");
    let mut behind = vec![format!("gap {:?}", Some(OBSERVER_BUFFER_EVENTS as u64))];
    behind.extend((OBSERVER_BUFFER_EVENTS..published).map(|n| n.to_string()));
    assert_eq!(drain(&mut slow), behind);
    publisher.publish_in(notice("live"), None);
    assert_eq!(drain(&mut slow), ["live"], "and it goes on");
}

#[tokio::test(start_paused = true)]
async fn the_owner_is_told_which_reader_fell_behind_and_when() {
    let mut publisher = Publisher::new(&clock(), &HighWaterMark::default(), 16);
    let slow = publisher.attach(ReadFrom::Now);
    let mut keeping_up = publisher.attach(ReadFrom::Now);
    let mut behind = Vec::new();
    for n in 0..=OBSERVER_BUFFER_EVENTS {
        let publication = publisher.publish_in(notice(&n.to_string()), None);
        drain(&mut keeping_up);
        behind.push(publication.behind);
    }
    let (filled, overflowed) = behind.split_at(OBSERVER_BUFFER_EVENTS);
    assert!(
        filled.iter().all(Vec::is_empty),
        "nobody is behind while the buffer holds"
    );
    assert_eq!(
        overflowed,
        [vec![slow.id()]],
        "the slow one, at the event it lost the rest for"
    );
}

#[tokio::test(start_paused = true)]
async fn a_reader_behind_on_a_command_s_output_alone_is_told_of_no_gap() {
    let mut publisher = Publisher::new(&clock(), &HighWaterMark::default(), 16);
    let mut slow = publisher.attach(ReadFrom::Now);
    for n in 0..=OBSERVER_BUFFER_EVENTS {
        publisher.publish_in(output(&n.to_string()), None);
    }
    assert_eq!(drain(&mut slow), [OBSERVER_BUFFER_EVENTS.to_string()]);
}

#[tokio::test(start_paused = true)]
async fn a_reader_attaching_after_an_id_still_held_is_handed_what_followed_it() {
    let mut publisher = Publisher::new(&clock(), &HighWaterMark::default(), 16);
    let ids: Vec<EventId> = (0..5)
        .map(|n| {
            publisher
                .publish_in(notice(&n.to_string()), None)
                .id
                .expect("numbered")
        })
        .collect();
    publisher.publish_in(output("streamed"), None);

    let mut returning = publisher.attach(ReadFrom::After(ids[1]));
    assert_eq!(drain(&mut returning), ["2", "3", "4"]);
    let mut current = publisher.attach(ReadFrom::After(publisher.last_issued()));
    let mut joining = publisher.attach(ReadFrom::Now);
    assert_eq!(drain(&mut current), Vec::<String>::new());
    assert_eq!(drain(&mut joining), Vec::<String>::new());
    publisher.publish_in(notice("live"), None);
    for reader in [&mut returning, &mut current, &mut joining] {
        assert_eq!(drain(reader), ["live"]);
    }
}

#[tokio::test(start_paused = true)]
async fn a_reader_attaching_after_a_snapshot_taken_before_any_event_is_owed_every_event() {
    let mut publisher = Publisher::new(&clock(), &HighWaterMark::default(), 16);
    let snapshot = publisher.last_issued();
    publisher.publish_in(notice("first"), None);
    let mut reader = publisher.attach(ReadFrom::After(snapshot));
    assert_eq!(drain(&mut reader), ["first"]);
}

#[tokio::test(start_paused = true)]
async fn a_reader_attaching_after_an_id_no_longer_held_is_told_of_the_gap_and_then_handed_what_is_held()
 {
    let mut publisher = Publisher::new(&clock(), &HighWaterMark::default(), 3);
    let ids: Vec<EventId> = (0..6)
        .map(|n| {
            publisher
                .publish_in(notice(&n.to_string()), None)
                .id
                .expect("numbered")
        })
        .collect();

    // The ring holds the last three; the two after the first are gone, and only they are missed.
    let mut behind = publisher.attach(ReadFrom::After(ids[0]));
    assert_eq!(drain(&mut behind), [
        format!("gap {:?}", Some(2)),
        "3".to_string(),
        "4".to_string(),
        "5".to_string()
    ]);
    let mut at_the_edge = publisher.attach(ReadFrom::After(ids[2]));
    assert_eq!(drain(&mut at_the_edge), ["3", "4", "5"]);
    // Positions this publisher never issued: none can say how much was missed.
    let mut ahead = publisher.attach(ReadFrom::After(EventId(ids[5].0 + 10)));
    let mut earlier = publisher.attach(ReadFrom::After(EventId(ids[0].0 - 10)));
    for reader in [&mut ahead, &mut earlier] {
        assert_eq!(drain(reader), [
            format!("gap {:?}", None::<u64>),
            "3".to_string(),
            "4".to_string(),
            "5".to_string()
        ]);
    }
}

#[tokio::test(start_paused = true)]
async fn a_reader_attaching_to_everything_held_is_handed_the_ring_and_no_gap() {
    let mut publisher = Publisher::new(&clock(), &HighWaterMark::default(), 3);
    for n in 0..5 {
        publisher.publish_in(notice(&n.to_string()), None);
    }
    publisher.publish_in(output("streamed"), None);

    let mut joining = publisher.attach(ReadFrom::Held);
    assert_eq!(drain(&mut joining), ["2", "3", "4"]);
    publisher.publish_in(notice("live"), None);
    assert_eq!(drain(&mut joining), ["live"]);

    // Missing nothing is beside it, and its own: the ring, then whatever it has not read.
    let mut whole = publisher.attach(ReadFrom::Held).missing_nothing();
    for n in 0..=OBSERVER_BUFFER_EVENTS {
        publisher.publish_in(notice(&format!("more {n}")), None);
    }
    let read = drain(&mut whole);
    assert_eq!(read.len(), 3 + OBSERVER_BUFFER_EVENTS + 1, "{read:?}");
    assert_eq!(&read[..4], ["3", "4", "live", "more 0"]);
}

#[tokio::test(start_paused = true)]
async fn the_ring_lets_its_oldest_events_go_past_its_byte_bound() {
    let event = notice(&"x".repeat(1000));
    let size = size_bytes(&event);
    let mut ring = Ring::new(100, size * 5 / 2);
    let mut ids = EventIds::starting(&clock(), HighWaterMark::default());
    let mut keep = |ring: &mut Ring, event: Event| {
        let id = ids.issue();
        ring.keep(Published {
            id: Some(id),
            turn: None,
            event: Arc::new(event),
        });
        id
    };
    let kept: Vec<EventId> = (0..3).map(|_| keep(&mut ring, event.clone())).collect();

    let held: Vec<Option<EventId>> = ring
        .events
        .iter()
        .map(|(published, _)| published.id)
        .collect();
    assert_eq!(held, [Some(kept[1]), Some(kept[2])], "two fit, the newest");
    // One larger than the whole bound empties the ring, so a reader resuming from before it is
    // told of the hole.
    keep(&mut ring, notice(&"y".repeat(size * 3)));
    assert!(ring.events.is_empty());
    let (gap, replay) = ring.replay(ReadFrom::After(kept[2]), &ids);
    assert_eq!((gap, replay.len()), (Some(Some(1)), 0));
}

#[tokio::test(start_paused = true)]
async fn ids_never_repeat_after_a_restart_on_a_later_clock() {
    let clock = clock();
    let mut before = Publisher::new(&clock, &HighWaterMark::default(), 16);
    let last = (0..3)
        .filter_map(|n| before.publish_in(notice(&n.to_string()), None).id)
        .last()
        .expect("numbered");
    drop(before);

    tokio::time::advance(Duration::from_secs(1)).await;
    // A new process has a new mark: only the clock stands between its ids and the old ones.
    let mut after = Publisher::new(&clock, &HighWaterMark::default(), 16);
    let first = after
        .publish_in(notice("first"), None)
        .id
        .expect("numbered");
    assert!(first > last, "{first:?} after {last:?}");
}

#[tokio::test(start_paused = true)]
async fn ids_never_repeat_for_a_session_opened_again_in_the_same_instant() {
    let clock = clock();
    let mark = HighWaterMark::default();
    let mut before = Publisher::new(&clock, &mark, 16);
    let last = (0..3)
        .filter_map(|n| before.publish_in(notice(&n.to_string()), None).id)
        .last()
        .expect("numbered");
    drop(before);

    // The clock has not moved: only the mark stands between the new ids and the old ones.
    let mut again = Publisher::new(&clock, &mark, 16);
    let first = again
        .publish_in(notice("first"), None)
        .id
        .expect("numbered");
    assert!(first > last, "{first:?} after {last:?}");
}

#[tokio::test(start_paused = true)]
async fn closed_is_the_last_event_a_reader_is_handed() {
    let mut publisher = Publisher::new(&clock(), &HighWaterMark::default(), 16);
    let mut reader = publisher.attach(ReadFrom::Now);
    publisher.publish_in(notice("one"), None);
    publisher.publish_in(notice("two"), None);
    drop(publisher);
    assert_eq!(drain(&mut reader), [
        "one".to_string(),
        "two".to_string(),
        "closed".to_string(),
        "ended".to_string(),
    ]);

    // Also to one that fell behind, after its gap.
    let mut publisher = Publisher::new(&clock(), &HighWaterMark::default(), 16);
    let mut behind = publisher.attach(ReadFrom::Now);
    for n in 0..=OBSERVER_BUFFER_EVENTS {
        publisher.publish_in(notice(&n.to_string()), None);
    }
    drop(publisher);
    assert_eq!(drain(&mut behind), [
        format!("gap {:?}", Some(OBSERVER_BUFFER_EVENTS as u64)),
        OBSERVER_BUFFER_EVENTS.to_string(),
        "closed".to_string(),
        "ended".to_string(),
    ]);
}

#[tokio::test(start_paused = true)]
async fn a_dropped_reader_is_reported_to_the_owner_and_no_longer_counted() {
    let mut publisher = Publisher::new(&clock(), &HighWaterMark::default(), 16);
    let mut staying = publisher.attach(ReadFrom::Now);
    let leaving = publisher.attach(ReadFrom::Now);
    let left = leaving.id();
    assert_ne!(staying.id(), left);
    assert_eq!(publisher.attached_readers().count(), 2);

    drop(leaving);
    assert_eq!(
        publisher.attached_readers().count(),
        1,
        "counted out as it leaves"
    );
    assert_eq!(publisher.next_detached().now_or_never(), Some(left));
    assert_eq!(
        publisher.next_detached().now_or_never(),
        None,
        "nobody else left"
    );
    publisher.publish_in(notice("still here"), None);
    assert_eq!(drain(&mut staying), ["still here"]);
}

#[tokio::test(start_paused = true)]
async fn a_reader_waiting_for_its_next_event_is_woken_when_one_is_published() {
    let mut publisher = Publisher::new(&clock(), &HighWaterMark::default(), 16);
    let task = waiting(publisher.attach(ReadFrom::Now)).await;
    publisher.publish_in(notice("published"), None);
    assert_eq!(woken(task).await.as_deref(), Some("published"));
}

#[tokio::test(start_paused = true)]
async fn a_reader_waiting_for_its_next_event_is_woken_when_its_publisher_is_dropped() {
    let mut publisher = Publisher::new(&clock(), &HighWaterMark::default(), 16);
    let task = waiting(publisher.attach(ReadFrom::Now)).await;
    drop(publisher);
    assert_eq!(woken(task).await.as_deref(), Some("closed"));
}

#[tokio::test(start_paused = true)]
async fn a_command_s_output_pushes_no_numbered_event_out_of_the_ring() {
    let mut publisher = Publisher::new(&clock(), &HighWaterMark::default(), 2);
    let before = publisher.last_issued();
    publisher.publish_in(notice("one"), None);
    publisher.publish_in(notice("two"), None);
    for n in 0..5 {
        publisher.publish_in(output(&n.to_string()), None);
    }
    let mut returning = publisher.attach(ReadFrom::After(before));
    assert_eq!(drain(&mut returning), ["one", "two"]);
}

#[tokio::test(start_paused = true)]
async fn a_reader_replayed_more_than_its_buffer_is_not_behind_and_then_has_its_buffer_again() {
    let replayed = OBSERVER_BUFFER_EVENTS + 10;
    let mut publisher = Publisher::new(&clock(), &HighWaterMark::default(), replayed);
    let before = publisher.last_issued();
    for n in 0..replayed {
        publisher.publish_in(notice(&n.to_string()), None);
    }
    let mut returning = publisher.attach(ReadFrom::After(before));
    publisher.publish_in(notice("live"), None);
    let mut expected: Vec<String> = (0..replayed).map(|n| n.to_string()).collect();
    expected.push("live".to_string());
    assert_eq!(
        drain(&mut returning),
        expected,
        "the whole replay, then live, no gap"
    );

    // Its replay read, a buffer's worth of unread events is no gap, and one more is.
    for n in 0..OBSERVER_BUFFER_EVENTS {
        publisher.publish_in(notice(&n.to_string()), None);
    }
    assert_eq!(drain(&mut returning).len(), OBSERVER_BUFFER_EVENTS);
    for n in 0..=OBSERVER_BUFFER_EVENTS {
        publisher.publish_in(notice(&n.to_string()), None);
    }
    assert_eq!(drain(&mut returning), [
        format!("gap {:?}", Some(OBSERVER_BUFFER_EVENTS as u64)),
        OBSERVER_BUFFER_EVENTS.to_string(),
    ]);
}

#[tokio::test(start_paused = true)]
async fn gaps_before_a_read_add_up_and_one_that_cannot_be_counted_stays_uncounted() {
    let mut publisher = Publisher::new(&clock(), &HighWaterMark::default(), 16);
    let mut twice = publisher.attach(ReadFrom::Now);
    let mut uncounted = publisher.attach(ReadFrom::After(EventId(publisher.last_issued().0 + 10)));
    // Each reader overflows twice before it reads: a buffer's worth is dropped each time.
    for n in 0..2 * OBSERVER_BUFFER_EVENTS + 1 {
        publisher.publish_in(notice(&n.to_string()), None);
    }
    let last = (2 * OBSERVER_BUFFER_EVENTS).to_string();
    assert_eq!(drain(&mut twice), [
        format!("gap {:?}", Some(2 * OBSERVER_BUFFER_EVENTS as u64)),
        last.clone(),
    ]);
    assert_eq!(drain(&mut uncounted), [
        format!("gap {:?}", None::<u64>),
        last
    ]);
}

#[tokio::test(start_paused = true)]
async fn a_ring_that_keeps_nothing_replays_nothing() {
    let mut publisher = Publisher::new(&clock(), &HighWaterMark::default(), 0);
    let first = publisher
        .publish_in(notice("one"), None)
        .id
        .expect("numbered");
    let second = publisher
        .publish_in(notice("two"), None)
        .id
        .expect("numbered");
    let mut behind = publisher.attach(ReadFrom::After(first));
    assert_eq!(drain(&mut behind), [format!("gap {:?}", Some(1))]);
    let mut current = publisher.attach(ReadFrom::After(second));
    assert_eq!(drain(&mut current), Vec::<String>::new());
}

/// Readers attached and dropped are let go of by one call, its own detaches taken with them, and
/// a reader still attached is kept: an owner that never waits for a detach holds neither.
#[tokio::test(start_paused = true)]
async fn readers_dropped_are_let_go_of_by_one_call_and_their_detaches_with_them() {
    let mut publisher = Publisher::new(&clock(), &HighWaterMark::default(), 16);
    let kept: Reader = publisher.attach(ReadFrom::Now);
    let dropped: Vec<Reader> = (0..3).map(|_| publisher.attach(ReadFrom::Now)).collect();
    drop(dropped);
    assert_eq!(publisher.held_for_test(), (4, 3));
    publisher.forget_detached();
    assert_eq!(publisher.held_for_test(), (1, 0));
    assert!(publisher.readers.iter().any(|(id, _)| *id == kept.id()));
}

/// A reader that misses nothing is never behind: it holds whatever it has not read, twice a
/// buffer and more, and is handed all of it in order with no gap.
#[tokio::test(start_paused = true)]
async fn a_reader_that_misses_nothing_holds_whatever_it_has_not_read() {
    let mut publisher = Publisher::new(&clock(), &HighWaterMark::default(), 16);
    let mut whole = publisher.attach(ReadFrom::Now).missing_nothing();
    let published = 2 * OBSERVER_BUFFER_EVENTS + 5;
    for n in 0..published {
        let publication = publisher.publish_in(notice(&n.to_string()), None);
        assert!(publication.behind.is_empty(), "never behind: {n}");
    }
    let expected: Vec<String> = (0..published).map(|n| n.to_string()).collect();
    assert_eq!(drain(&mut whole), expected);
}

/// An inbox item of session 0, waiting, as the store has one.
fn waiting_item() -> InboxItem {
    InboxItem {
        id: Uuid::from_u128(1),
        session_id: Uuid::nil(),
        class: meka_base::conversation::InboxClass::Followup,
        origin: meka_base::inbox::InboxOrigin::Sent { source: None },
        body: "do it".to_string(),
        created_at: start(),
        attempts: 1,
        not_before: Some(start()),
        last_error: None,
        appended_at: None,
        delivered_at: None,
        withdrawn_at: None,
        failure: None,
    }
}

/// An item put off is the one change that leaves an item waiting as it was; an arrival, an item
/// appended, delivered, withdrawn or given up on is none.
#[test]
fn only_an_item_left_waiting_as_it_was_is_put_off() {
    let changed = |was: Option<InboxState>, item: InboxItem| InboxChange {
        item,
        was,
        replaces: None,
        withdrawal: None,
        failure: None,
    };
    let put_off = changed(Some(InboxState::Pending), waiting_item());
    assert!(put_off.is_put_off());

    assert!(!InboxChange::arrived(waiting_item(), None).is_put_off());
    let appended = InboxItem {
        appended_at: Some(start()),
        ..waiting_item()
    };
    assert!(!changed(Some(InboxState::Pending), appended.clone()).is_put_off());
    let delivered = InboxItem {
        delivered_at: Some(start()),
        ..appended
    };
    assert!(!changed(Some(InboxState::Appended), delivered).is_put_off());
    let withdrawn = InboxItem {
        withdrawn_at: Some(start()),
        ..waiting_item()
    };
    assert!(!InboxChange::withdrawn(withdrawn.clone(), Withdrawal::Asked).is_put_off());
    assert!(!InboxChange::withdrawn(withdrawn, Withdrawal::GivenUp).is_put_off());
}

/// A fire this process queued is told as arrived by the one caller that takes its note, while it
/// waits or a turn holds it unread; one taken back or already read is not told as arriving, its
/// note dropped all the same, and an item with no note is nobody's to tell.
#[test]
fn an_untold_fire_is_told_by_whoever_takes_its_note_while_it_is_unread() {
    let memory = meka_base::schedule::SchedulerMemory::default();
    let waiting = waiting_item();
    let replaced = Uuid::from_u128(7);
    assert!(
        InboxChange::untold_fire(&memory, &waiting).is_none(),
        "no note"
    );

    memory.fire_queued(waiting.id, Some(replaced));
    let told = InboxChange::untold_fire(&memory, &waiting).expect("the note is taken");
    assert_eq!((told.was, told.replaces), (None, Some(replaced)));
    assert!(
        InboxChange::untold_fire(&memory, &waiting).is_none(),
        "once"
    );

    let appended = InboxItem {
        appended_at: Some(start()),
        ..waiting_item()
    };
    memory.fire_queued(appended.id, None);
    assert!(InboxChange::untold_fire(&memory, &appended).is_some());

    let delivered = InboxItem {
        delivered_at: Some(start()),
        ..appended
    };
    let withdrawn = InboxItem {
        withdrawn_at: Some(start()),
        ..waiting_item()
    };
    for gone in [delivered, withdrawn] {
        memory.fire_queued(gone.id, None);
        assert!(
            InboxChange::untold_fire(&memory, &gone).is_none(),
            "{gone:?}"
        );
        assert_eq!(
            memory.take_untold_fire(gone.id),
            None,
            "its note is dropped"
        );
    }
}
