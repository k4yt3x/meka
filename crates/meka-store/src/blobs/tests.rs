use super::*;

fn image(data: &str) -> ImageSource {
    ImageSource::Base64 {
        media_type: "image/png".to_string(),
        data: data.to_string(),
    }
}

/// The same bytes are one row however many messages carry them, every reference is recorded,
/// and hydration puts the bytes back exactly.
#[tokio::test]
async fn an_image_is_stored_once_and_comes_back_whole() {
    let store = Store::for_test().await;
    let session = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("session");
    let first = Event::Append(Message::user_with_images("look", vec![image("aGVsbG8=")]));
    let second = Event::Append(Message {
        role: meka_base::conversation::Role::User,
        content: vec![ContentBlock::ToolResult {
            tool_use_id: "u1".to_string(),
            content: vec![ToolResultContent::Image {
                source: image("aGVsbG8="),
            }],
            is_error: false,
            display: None,
        }],
        provider_fields: None,
    });
    store.save_event(session, &first, None).await.expect("save");
    store
        .save_events_atomic_marking_inbox(session, vec![second.clone()], &[], None)
        .await
        .expect("save batch");

    assert_eq!(store.blob_count().await.expect("count"), 1);
    let hash = content_hash(b"hello");
    let blob = store
        .load_session_blob(session, &hash)
        .await
        .expect("load")
        .expect("referenced by this session");
    assert_eq!(blob.bytes, b"hello");
    assert_eq!(blob.media_type, "image/png");

    let mut events = store.load_events(session).await.expect("load events");
    assert_eq!(blob_references(&events[0]), vec![hash.clone()]);
    assert_eq!(blob_references(&events[1]), vec![hash.clone()]);
    store.inline_blobs(&mut events).await.expect("inline");
    let as_json = |event: &Event| serde_json::to_string(event).expect("serialize");
    assert_eq!(as_json(&events[0]), as_json(&first));
    assert_eq!(as_json(&events[1]), as_json(&second));
}

/// The scope: a session that never referenced a blob cannot read it, and deleting the last
/// session that did takes the blob with it.
#[tokio::test]
async fn a_blob_is_scoped_to_its_sessions_and_swept_with_the_last() {
    let store = Store::for_test().await;
    let owner = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("session");
    let stranger = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("session");
    store
        .save_event(
            owner,
            &Event::Append(Message::user_with_images("look", vec![image("aGk=")])),
            None,
        )
        .await
        .expect("save");
    let hash = content_hash(b"hi");
    assert!(
        store
            .load_session_blob(stranger, &hash)
            .await
            .expect("load")
            .is_none(),
        "another session must not reach it"
    );
    assert!(store.delete_session(owner).await.expect("delete"));
    assert_eq!(
        store.blob_count().await.expect("count"),
        0,
        "nothing references it any more"
    );
}

/// A block comes back declared as it was written. Two blocks can name the same bytes under
/// different types and the row keeps only the first writer's, so hydrating from the row would
/// hand the second block a type it never declared.
#[tokio::test]
async fn a_block_keeps_its_own_media_type_when_its_bytes_are_shared() {
    let store = Store::for_test().await;
    let session = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("session");
    let as_png = Event::Append(Message::user_with_images("first", vec![image("aGVsbG8=")]));
    let as_jpeg = Event::Append(Message::user_with_images("second", vec![
        ImageSource::Base64 {
            media_type: "image/jpeg".to_string(),
            data: "aGVsbG8=".to_string(),
        },
    ]));
    store
        .save_event(session, &as_png, None)
        .await
        .expect("save");
    store
        .save_event(session, &as_jpeg, None)
        .await
        .expect("save");
    assert_eq!(
        store.blob_count().await.expect("count"),
        1,
        "one row for the bytes"
    );

    let mut events = store.load_events(session).await.expect("load");
    store.inline_blobs(&mut events).await.expect("inline");
    let declared = |event: &Event| match event {
        Event::Append(message) => match &message.content[1] {
            ContentBlock::Image { source } => source.media_type().to_string(),
            other => panic!("expected the image block, got {other:?}"),
        },
        other => panic!("expected an append, got {other:?}"),
    };
    assert_eq!(declared(&events[0]), "image/png");
    assert_eq!(declared(&events[1]), "image/jpeg");
}

/// A payload that is not base64 is left inline rather than stored under a hash of nothing.
#[test]
fn a_payload_that_is_not_base64_stays_inline() {
    let event = Event::Append(Message::user_with_images("look", vec![image(
        "!!not base64!!",
    )]));
    let (externalized, blobs) = externalize_images(&event);
    assert!(blobs.is_empty());
    assert_eq!(
        serde_json::to_string(&externalized).expect("serialize"),
        serde_json::to_string(&event).expect("serialize")
    );
}
