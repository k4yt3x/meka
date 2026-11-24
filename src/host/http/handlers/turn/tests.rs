use meka_base::frontend::{FrontendEvent, Notice};

use super::*;

/// One consumer falling behind must not end the turn for a second one that is keeping up.
/// The lagging receiver is already dropped by the time the decision runs, so the count it
/// sees is of the *other* readers.
#[tokio::test]
async fn a_lagging_consumer_does_not_cancel_a_turn_someone_else_is_reading() {
    let frontend = crate::host::http::http_frontend::HttpFrontend::new();
    let (_turn_consumer, _ids) = frontend.install_stream(
        16,
        16,
        std::time::Duration::from_secs(1),
        Uuid::from_u128(0xfeed),
        Opener {
            holds: true,
            renders: true,
        },
    );
    let _reattached = frontend
        .attach_stream(None, false, false)
        .expect("a live stream accepts a re-attach");

    let cancellation = crate::agent::TurnCancellation::new();
    let canceled = cancel_if_nobody_else_is_reading(&frontend, &cancellation);
    assert!(
        !cancellation.is_canceled(),
        "the turn was canceled out from under a consumer that was keeping up"
    );
    assert!(
        !canceled,
        "and the caller must be told so, or it reports a turn.failed for a turn still running"
    );
}

/// The other half: when the consumer that lagged was the only one, there is nobody left to
/// deliver to, so the turn should stop rather than keep spending provider tokens.
#[tokio::test]
async fn a_lagging_consumer_that_was_the_only_reader_cancels_the_turn() {
    let frontend = crate::host::http::http_frontend::HttpFrontend::new();
    let (_turn_consumer, _ids) = frontend.install_stream(
        16,
        16,
        std::time::Duration::from_secs(1),
        Uuid::from_u128(0xfeed),
        Opener {
            holds: true,
            renders: true,
        },
    );

    let cancellation = crate::agent::TurnCancellation::new();
    let canceled = cancel_if_nobody_else_is_reading(&frontend, &cancellation);
    assert!(
        cancellation.is_canceled(),
        "nobody is reading, so the turn should not keep running"
    );
    assert!(
        canceled,
        "and the caller must be told so, or it withholds the turn.failed the client needs"
    );
}

/// A lagging consumer is told what happened in a shape a client already parses.
///
/// The terminal a lag that canceled the turn ends the stream with is a `turn.failed` whose
/// `error` is the cataloged `sse-lag` problem rather than a hand-written object that can drift
/// from it.
#[test]
fn a_lag_that_cancels_the_turn_ends_the_stream_with_the_cataloged_failure() {
    let turn_id = Uuid::from_u128(1);
    let session_id = Uuid::from_u128(2);

    let (event_type, data) = lag_terminal_parts(7, turn_id, session_id);
    assert_eq!(event_type, crate::host::http::sse::SseEventType::TurnFailed);
    assert_eq!(
        data["error"]["type"],
        crate::host::http::errors::ErrorKind::SseLag.type_uri()
    );
    assert_eq!(
        data["error"]["title"],
        crate::host::http::errors::ErrorKind::SseLag.title()
    );
    assert_eq!(data["error"]["status"], 500);
    assert!(
        data["error"]["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("7 event(s)"),
        "{data}"
    );
    assert_eq!(data["turn_id"], turn_id.to_string());
    assert_eq!(data["session_id"], session_id.to_string());
}

/// The notices Meka said reach the response, and a refusal's words are kept apart from the
/// reply and said only on a refusal.
#[test]
fn a_reply_carries_its_notices_and_only_a_refusal_its_words() {
    let frontend = crate::host::http::http_frontend::HttpFrontend::new();
    frontend.push_event(FrontendEvent::AssistantTextDelta(
        "I cannot help with that.".into(),
    ));
    frontend.push_event(FrontendEvent::Notice(Notice::warn("auto-denied tool")));
    let facts = frontend.drain();
    let refused = TurnOutcome {
        stop_reason: meka_base::conversation::StopReason::Refusal,
        refusal_text: Some("policy violation".into()),
    };
    let (refusal, notices) = reply_parts(&refused, &facts);
    assert_eq!(refusal.as_deref(), Some("policy violation"));
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].level, "warn");
    assert_eq!(notices[0].text, "auto-denied tool");
    let (refusal, _) = reply_parts(
        &TurnOutcome::of(meka_base::conversation::StopReason::EndTurn),
        &facts,
    );
    assert_eq!(refusal, None);
}

/// A turn whose row could not be written answers from what its run said, the opening the feed
/// recorded and the ending the turn emitted, rather than failing a turn that ran, and so does
/// one whose row could not be closed; with nothing to stand in for the row it is the server's
/// error.
#[tokio::test]
async fn a_turn_whose_row_is_missing_answers_from_its_run() {
    use meka_base::turn::{TurnEnding, TurnRecord, TurnSource, TurnStatus, TurnUsage};
    let store = crate::store::Store::for_test().await;
    let (session, turn) = (Uuid::new_v4(), Uuid::new_v4());
    let opened = TurnRecord {
        id: turn,
        source: TurnSource::Client,
        started_at: "2026-11-06T00:00:00Z".to_string(),
        permission: meka_base::permission::Permission::Read,
        ended_at: None,
        status: None,
        stop_reason: None,
        error: None,
        reason: None,
        profile: None,
        usage: TurnUsage::default(),
    };
    let frontend = crate::host::http::http_frontend::HttpFrontend::new();
    frontend.push_event(FrontendEvent::TurnEnded {
        turn_id: turn,
        ending: TurnEnding::succeeded(meka_base::conversation::StopReason::EndTurn, TurnUsage {
            input_tokens: 7,
            ..Default::default()
        }),
    });
    let facts = frontend.drain();
    let answered = turn_response(
        &store,
        session,
        turn,
        Some(opened),
        &TurnOutcome::of(meka_base::conversation::StopReason::EndTurn),
        &facts,
    )
    .await
    .expect("the run stands in for the row");
    assert_eq!(answered.record.status, Some(TurnStatus::Succeeded));
    assert_eq!(answered.record.usage.input_tokens, 7);
    assert!(answered.record.ended_at.is_some());
    assert!(
        turn_response(
            &store,
            session,
            turn,
            None,
            &TurnOutcome::of(meka_base::conversation::StopReason::EndTurn),
            &facts
        )
        .await
        .is_err(),
        "without the opening there is no record to answer with"
    );

    let session = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("session");
    store
        .turn_store()
        .open_turn(
            session,
            turn,
            TurnSource::Client,
            meka_base::permission::Permission::Read,
            "2026-11-06T00:00:00Z",
        )
        .await
        .expect("the row, opened and never closed");
    let answered = turn_response(
        &store,
        session,
        turn,
        None,
        &TurnOutcome::of(meka_base::conversation::StopReason::EndTurn),
        &facts,
    )
    .await
    .expect("the row with the run's ending");
    assert_eq!(answered.record.status, Some(TurnStatus::Succeeded));
    assert_eq!(answered.record.usage.input_tokens, 7);
}

/// [`resolve_turn_images`] over a store with nothing in it, which is all an upload needs.
async fn resolve(
    images: &[ImageInput],
    vision: bool,
) -> Result<Vec<meka_base::image::ImageSource>, ProblemDetail> {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = crate::store::Store::open(
        &dir.path().join("meka.db"),
        &Default::default(),
        meka_base::clock::Clock::system(),
    )
    .await
    .expect("store");
    resolve_turn_images(images, vision, &store, Uuid::from_u128(0x1)).await
}

fn png_input() -> ImageInput {
    use base64::Engine as _;
    let image = image::RgbaImage::from_pixel(4, 4, image::Rgba([10, 20, 30, 255]));
    let mut bytes = Vec::new();
    image
        .write_to(
            &mut std::io::Cursor::new(&mut bytes),
            image::ImageFormat::Png,
        )
        .expect("encode png");
    ImageInput {
        media_type: Some("image/png".to_string()),
        data: Some(base64::engine::general_purpose::STANDARD.encode(&bytes)),
        hash: None,
    }
}

#[tokio::test]
async fn resolve_turn_images_accepts_a_png() {
    let decoded = resolve(&[png_input()], true).await.expect("should decode");
    assert_eq!(decoded.len(), 1);
    assert_eq!(decoded[0].media_type(), "image/png");
    assert!(
        decoded[0]
            .base64_data()
            .is_some_and(|data| !data.is_empty())
    );
}

#[tokio::test]
async fn resolve_turn_images_is_a_noop_without_attachments() {
    // The vision flag is irrelevant when nothing is attached: a text-only profile must still
    // be able to take ordinary turns.
    assert!(resolve(&[], false).await.expect("no images").is_empty());
}

#[tokio::test]
async fn resolve_turn_images_rejects_attachments_when_vision_is_off() {
    let problem = resolve(&[png_input()], false)
        .await
        .expect_err("should reject");
    assert_eq!(problem.status, 422);
    assert!(problem.detail.unwrap_or_default().contains("vision"));
}

#[tokio::test]
async fn resolve_turn_images_rejects_invalid_base64() {
    let bad = ImageInput {
        media_type: Some("image/png".to_string()),
        data: Some("!!!not-base64!!!".to_string()),
        hash: None,
    };
    let problem = resolve(&[bad], true).await.expect_err("should reject");
    assert_eq!(problem.status, 422);
    assert!(problem.detail.unwrap_or_default().contains("images[0]"));
}

/// The offending index is named so a client sending several attachments knows which one to
/// fix, rather than being told only that "an image" was bad.
#[tokio::test]
async fn resolve_turn_images_names_the_failing_index() {
    use base64::Engine as _;
    let garbage = ImageInput {
        media_type: Some("application/octet-stream".to_string()),
        data: Some(base64::engine::general_purpose::STANDARD.encode(b"not an image")),
        hash: None,
    };
    let problem = resolve(&[png_input(), garbage], true)
        .await
        .expect_err("should reject");
    assert_eq!(problem.status, 422);
    let detail = problem.detail.unwrap_or_default();
    assert!(detail.contains("images[1]"), "{}", detail);
}

/// A declared MIME type that names no supported format still decodes when the payload's magic
/// bytes do, so a client that labels its upload `application/octet-stream` isn't stuck.
/// An entry is one of the two forms the API speaks, and a refusal names the entry and what is
/// wrong with it rather than that nothing matched.
#[tokio::test]
async fn an_image_entry_is_bytes_with_a_media_type_or_a_hash() {
    let bare_data = ImageInput {
        media_type: None,
        data: Some("AAAA".to_string()),
        hash: None,
    };
    let problem = resolve(&[bare_data], true)
        .await
        .expect_err("bytes without their media type");
    assert_eq!(problem.status, 422);
    assert!(
        problem.detail.as_deref().is_some_and(
            |detail| detail.contains("`images[0]` is a `media_type` with `data`, or a `hash`")
        ),
        "{problem:?}"
    );

    let typed_hash = ImageInput {
        media_type: Some("image/png".to_string()),
        data: None,
        hash: Some("abc".to_string()),
    };
    let problem = resolve(&[png_input(), typed_hash], true)
        .await
        .expect_err("a hash carries its own media type");
    assert!(
        problem
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("`images[1]` names a `hash`")),
        "{problem:?}"
    );
}

/// A hash the session holds no image for is refused at the same door as a bad upload, naming
/// the entry, before anything reaches the model.
#[tokio::test]
async fn a_hash_the_session_holds_no_image_for_is_refused() {
    let unknown = ImageInput {
        media_type: None,
        data: None,
        hash: Some("0".repeat(64)),
    };
    let problem = resolve(&[png_input(), unknown], true)
        .await
        .expect_err("refused");
    assert_eq!(problem.status, 422);
    assert!(
        problem.detail.as_deref().is_some_and(|detail| {
            detail.contains("`images[1]` names a hash this session holds no image for")
        }),
        "{problem:?}"
    );
}

#[tokio::test]
async fn resolve_turn_images_falls_back_to_magic_bytes() {
    let mut input = png_input();
    input.media_type = Some("application/octet-stream".to_string());
    let decoded = resolve(&[input], true)
        .await
        .expect("should decode via magic bytes");
    assert_eq!(decoded[0].media_type(), "image/png");
}

#[tokio::test]
async fn resolve_turn_images_rejects_oversized_payloads() {
    use base64::Engine as _;
    let raw = vec![0u8; meka_base::image::MAX_IMAGE_RAW_BYTES + 1];
    let oversized = ImageInput {
        media_type: Some("image/png".to_string()),
        data: Some(base64::engine::general_purpose::STANDARD.encode(&raw)),
        hash: None,
    };
    let problem = resolve(&[oversized], true)
        .await
        .expect_err("should reject");
    assert_eq!(problem.status, 422);
}
