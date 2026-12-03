//! A reader of a session's events that falls behind, through the stream the routes serve it by:
//! caught up from the ring by attaching again, or, holding the turn alone, ending as the turn the
//! runtime stopped for it.

use std::sync::Arc;

use futures::{FutureExt as _, StreamExt as _};
use meka_provider::mock::{MockEvent, MockProvider, MockStopReason};
use meka_runtime::{
    event::{Event, ReadFrom, TurnEvent},
    handle::{NewTurn, SettingChange},
    observer::Observer,
    process::Runtime,
};
use uuid::Uuid;

use super::{Gap, Reading, Source, frames, server_frames};
use crate::{
    auth::AuthRegistry,
    config::ResolvedServeConfig,
    frames::{Reader, ReaderTerms},
    idempotency::IdempotencyCache,
    sse::{SseEvent, SseEventType},
    state::{ServeState, Writes},
    tests::{Installation, turn_of},
    webhook::WebhookDispatcher,
};

/// More text deltas than a reader is held unread.
const SAID: usize = 400;

/// One reply of [`SAID`] deltas, which then waits a minute when `waits`, for a stop to cut short.
fn chatty(waits: bool) -> Arc<MockProvider> {
    let mut round: Vec<MockEvent> = (0..SAID)
        .map(|_| MockEvent::Text {
            text: "x".to_string(),
        })
        .collect();
    if waits {
        round.push(MockEvent::Sleep { ms: 60_000 });
    }
    round.push(MockEvent::MessageEnd {
        stop_reason: MockStopReason::EndTurn,
    });
    Arc::new(MockProvider::from_rounds(vec![round]))
}

fn state(runtime: &Runtime) -> ServeState {
    let raw: meka_base::config::ServeConfig =
        toml::from_str("[[tokens]]\ntoken = \"not-a-secret\"\nscopes = [\"sessions:r\"]\n")
            .expect("a [serve] table");
    let config = ResolvedServeConfig::resolve(Some(raw)).expect("resolves");
    ServeState {
        runtime: runtime.clone(),
        auth: AuthRegistry::new(config.tokens.clone()),
        config: Arc::new(config),
        idempotency: IdempotencyCache::standard(),
        writes: Writes::default(),
        webhooks: WebhookDispatcher::new(Vec::new()),
        leaving: tokio_util::sync::CancellationToken::new(),
        clock: meka_base::clock::Clock::system(),
        logins: crate::installation::HttpLogins::default(),
        #[cfg(any(debug_assertions, feature = "mock-provider"))]
        turn_hold: None,
    }
}

fn terms(session: Uuid) -> ReaderTerms {
    ReaderTerms {
        session,
        reads_from: ReadFrom::Now,
        reasoning: false,
        relay_provider_errors: false,
        sub_agent: false,
        ring_holds_nothing: false,
    }
}

/// Read `subscription` until the turn `turn` ends.
async fn until_ended(subscription: &mut meka_runtime::observer::Subscription, turn: Uuid) {
    while let Some(published) = subscription.next().await {
        if let Event::Turn(TurnEvent::Ended(closing)) = &*published.event
            && closing.turn_id == turn
        {
            return;
        }
    }
    panic!("the turn's end was never told");
}

/// `frames` until the end of `turn`.
async fn read_to_the_end(
    frames: impl futures::Stream<Item = SseEvent>,
    turn: Uuid,
) -> Vec<SseEvent> {
    let mut frames = Box::pin(frames);
    let mut read = Vec::new();
    while let Some(frame) = frames.next().await {
        let ends = frame.event_type.is_terminal() && frame.data["turn_id"] == turn.to_string();
        read.push(frame);
        if ends {
            break;
        }
    }
    read
}

fn deltas(frames: &[SseEvent]) -> usize {
    frames
        .iter()
        .filter(|frame| frame.event_type == SseEventType::AssistantTextDelta)
        .count()
}

/// A feed's reader left unread while a turn says more than it is held is caught up from the ring
/// by attaching again: it is handed every delta, and told of no hole.
#[tokio::test]
async fn a_feed_s_reader_that_fell_behind_is_caught_up_from_the_ring() {
    let installation = Installation::open(chatty(false), Vec::new()).await;
    let (session, id) = installation.session(false, false).await;
    let observer = Observer::default();
    let behind = session.attach(observer.clone()).await.expect("attaches");
    let mut keeping_up = session
        .attach(Observer {
            misses_nothing: true,
            ..Observer::default()
        })
        .await
        .expect("attaches");
    let turn = session
        .start(NewTurn {
            held: false,
            ..turn_of("say it all")
        })
        .await
        .expect("admitted")
        .turn_id;
    until_ended(&mut keeping_up, turn).await;
    let reading = Reading {
        source: Source::Handle(session.clone()),
        observer,
        reader: Reader::new(terms(id)),
        ends_with: None,
        holds_the_turn: false,
    };
    let read = read_to_the_end(frames(state(&installation.runtime), reading, behind), turn).await;
    assert_eq!(deltas(&read), SAID, "{read:#?}");
    assert!(
        read.iter()
            .all(|frame| frame.event_type != SseEventType::FeedGap),
        "{read:#?}"
    );
    assert_eq!(
        read.last().map(|frame| frame.event_type),
        Some(SseEventType::TurnFinished)
    );
    installation.shut_down().await;
}

/// A reader that resumed after the last id it was handed, with nothing to replay, and then fell
/// behind before it read anything, is caught up from the ring as any reader that falls behind is:
/// what its queue let go is still in the ring, so it is handed every delta and told of no gap.
#[tokio::test]
async fn a_resumed_feed_s_reader_that_fell_behind_at_once_is_caught_up_from_the_ring() {
    let installation = Installation::open(chatty(false), Vec::new()).await;
    let (session, id) = installation.session(false, false).await;
    // The id the client last received: the latest the session issued, so nothing is replayed.
    let mut probe = session.attach(Observer::default()).await.expect("attaches");
    let latest = match probe.next().await.map(|published| published.event) {
        Some(event) => match &*event {
            Event::Attached(snapshot) => snapshot.event,
            other => panic!("the first event is the snapshot: {other:?}"),
        },
        None => panic!("the probe was handed nothing"),
    };
    drop(probe);
    let observer = Observer {
        reads_from: ReadFrom::After(latest),
        ..Observer::default()
    };
    let behind = session.attach(observer.clone()).await.expect("attaches");
    let mut keeping_up = session
        .attach(Observer {
            misses_nothing: true,
            ..Observer::default()
        })
        .await
        .expect("attaches");
    let turn = session
        .start(NewTurn {
            held: false,
            ..turn_of("say it all")
        })
        .await
        .expect("admitted")
        .turn_id;
    until_ended(&mut keeping_up, turn).await;
    let reading = Reading {
        source: Source::Handle(session.clone()),
        observer,
        reader: Reader::new(ReaderTerms {
            reads_from: ReadFrom::After(latest),
            ..terms(id)
        }),
        ends_with: None,
        holds_the_turn: false,
    };
    let read = read_to_the_end(frames(state(&installation.runtime), reading, behind), turn).await;
    assert!(
        read.iter()
            .all(|frame| frame.event_type != SseEventType::FeedGap),
        "{read:#?}"
    );
    assert_eq!(deltas(&read), SAID, "{read:#?}");
    installation.shut_down().await;
}

/// A reader of the server feed that resumed after the last id it was handed, and then fell behind
/// before it read anything, is caught up from the ring as one that falls behind later is: it is
/// handed every record the changes left, and told of no gap.
#[tokio::test]
async fn a_resumed_server_feed_reader_that_fell_behind_at_once_is_caught_up_from_the_ring() {
    /// More changes than a reader is held unread.
    const CHANGES: usize = 300;
    let installation = Installation::open(chatty(false), Vec::new()).await;
    let (_session, id) = installation.session(false, false).await;
    let runtime = &installation.runtime;
    // The id the client last received: the latest the stream issued, so nothing is replayed.
    let mut probe = runtime.subscribe(ReadFrom::Held);
    let mut latest = None;
    while let Some(Some(published)) = probe.next().now_or_never() {
        latest = published.id.or(latest);
    }
    drop(probe);
    let latest = ReadFrom::After(latest.expect("the session's creation was told"));
    let subscription = runtime.subscribe(latest);
    for change in 0..CHANGES {
        runtime
            .catalog()
            .set_all(id, vec![SettingChange::Title(Some(format!(
                "title {change}"
            )))])
            .await
            .expect("titled");
    }
    // The last thing told, which the reader reads up to.
    let (_last, last) = installation.session(false, false).await;
    let mut frames = Box::pin(server_frames(
        state(&installation.runtime),
        latest,
        subscription,
    ));
    let mut read = Vec::new();
    while let Some(frame) = frames.next().await {
        let done = frame.event_type == SseEventType::SessionCreated
            && frame.data["id"] == last.to_string();
        read.push(frame);
        if done {
            break;
        }
    }
    assert!(
        read.iter()
            .all(|frame| frame.event_type != SseEventType::FeedGap),
        "{read:#?}"
    );
    let updated = read
        .iter()
        .filter(|frame| {
            frame.event_type == SseEventType::SessionUpdated && frame.data["id"] == id.to_string()
        })
        .count();
    assert!(
        updated >= CHANGES,
        "{updated} records for {CHANGES} changes"
    );
    installation.shut_down().await;
}

/// A feed's reader caught up from the ring across a turn's end, the next turn in flight as it
/// attaches again, is handed what it missed as it was said and nothing more: no turn is announced
/// to it as resumed ahead of the end of the turn it is still being replayed.
#[tokio::test]
async fn a_reader_caught_up_across_a_turn_s_end_is_told_the_next_turn_in_order() {
    let mut first: Vec<MockEvent> = (0..SAID)
        .map(|_| MockEvent::Text {
            text: "x".to_string(),
        })
        .collect();
    first.push(MockEvent::MessageEnd {
        stop_reason: MockStopReason::EndTurn,
    });
    let second = vec![MockEvent::Sleep { ms: 60_000 }, MockEvent::MessageEnd {
        stop_reason: MockStopReason::EndTurn,
    }];
    let provider = Arc::new(MockProvider::from_rounds(vec![first, second]));
    let installation = Installation::open(provider, Vec::new()).await;
    let (session, id) = installation.session(false, false).await;
    let observer = Observer::default();
    let behind = session.attach(observer.clone()).await.expect("attaches");
    let mut keeping_up = session
        .attach(Observer {
            misses_nothing: true,
            ..Observer::default()
        })
        .await
        .expect("attaches");
    let one = session
        .start(NewTurn {
            held: false,
            ..turn_of("say it all")
        })
        .await
        .expect("admitted")
        .turn_id;
    until_ended(&mut keeping_up, one).await;
    let two = session
        .start(NewTurn {
            held: false,
            ..turn_of("now wait")
        })
        .await
        .expect("admitted")
        .turn_id;
    let reading = Reading {
        source: Source::Handle(session.clone()),
        observer,
        reader: Reader::new(terms(id)),
        ends_with: None,
        holds_the_turn: false,
    };
    let mut frames = Box::pin(frames(state(&installation.runtime), reading, behind));
    let mut read = Vec::new();
    while let Some(frame) = frames.next().await {
        let done = frame.event_type == SseEventType::TurnStarted
            && frame.data["turn_id"] == two.to_string();
        read.push(frame);
        if done {
            break;
        }
    }
    let started: Vec<&serde_json::Value> = read
        .iter()
        .filter(|frame| frame.event_type == SseEventType::TurnStarted)
        .map(|frame| &frame.data)
        .collect();
    assert_eq!(
        started
            .iter()
            .map(|data| (data["turn_id"].clone(), data.get("resumed").is_some()))
            .collect::<Vec<_>>(),
        [
            (serde_json::json!(one.to_string()), false),
            (serde_json::json!(two.to_string()), false)
        ],
        "each turn's start once, in order: {started:#?}"
    );
    installation.shut_down().await;
}

/// A held turn's own stream, the turn's only reader, that falls behind has the turn stopped for
/// it, and ends as the cataloged failure once the turn has unwound, caught up all the same: a
/// `turn.failed` carrying the position at the turn's end and whether its message was taken back.
#[tokio::test]
async fn a_held_turn_s_lone_stream_that_fell_behind_ends_as_the_lag_failure() {
    let installation = Installation::open(chatty(true), Vec::new()).await;
    let (session, id) = installation.session(false, false).await;
    let observer = Observer::default();
    let behind = session.attach(observer.clone()).await.expect("attaches");
    let mut watching = session
        .attach(Observer {
            misses_nothing: true,
            holds_no_turn: true,
            ..Observer::default()
        })
        .await
        .expect("attaches");
    let turn = session
        .start(turn_of("say it all"))
        .await
        .expect("admitted")
        .turn_id;
    until_ended(&mut watching, turn).await;
    let reading = Reading {
        source: Source::Handle(session.clone()),
        observer,
        reader: Reader::new(terms(id)),
        ends_with: Some(turn),
        holds_the_turn: true,
    };
    let read = read_to_the_end(frames(state(&installation.runtime), reading, behind), turn).await;
    let last = read.last().expect("a frame");
    assert_eq!(last.event_type, SseEventType::TurnFailed, "{read:#?}");
    assert_eq!(
        last.data["error"]["type"],
        crate::errors::ErrorKind::SseLag.type_uri(),
        "{last:?}"
    );
    assert!(last.data["position"].is_i64(), "{last:?}");
    assert_eq!(last.data["message_withdrawn"], false, "{last:?}");
    installation.shut_down().await;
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
