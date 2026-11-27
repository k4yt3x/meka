//! A reader of a session's events that falls behind, through the stream the routes serve it by:
//! caught up from the ring by attaching again, or, holding the turn alone, ending as the turn the
//! runtime stopped for it.

use std::sync::Arc;

use futures::StreamExt as _;
use meka_provider::mock::{MockEvent, MockProvider, MockStopReason};
use uuid::Uuid;

use super::{Gap, Reading, Source, frames};
use crate::{
    host::http::{
        auth::AuthRegistry,
        config::ResolvedServeConfig,
        frames::{Reader, ReaderTerms},
        idempotency::IdempotencyCache,
        sse::{SseEvent, SseEventType},
        state::{ServeState, Writes},
        tests::{Installation, turn_of},
        webhook::WebhookDispatcher,
    },
    runtime::{
        event::{Event, ReadFrom, TurnEvent},
        handle::NewTurn,
        observer::Observer,
        process::Runtime,
    },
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
        logins: crate::host::http::installation::HttpLogins::default(),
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
async fn until_ended(subscription: &mut crate::runtime::observer::Subscription, turn: Uuid) {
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

/// A held turn's own stream, the turn's only reader, that falls behind has the turn stopped for
/// it, and ends as the cataloged failure once the turn has unwound, caught up all the same.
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
        crate::host::http::errors::ErrorKind::SseLag.type_uri(),
        "{last:?}"
    );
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
