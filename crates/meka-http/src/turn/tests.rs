use super::*;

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

/// [`decode_turn_images`] over uploads alone, each answered as the source it decoded to.
async fn decoded(
    images: &[ImageInput],
) -> Result<Vec<meka_base::image::ImageSource>, ProblemDetail> {
    decode_turn_images(images).await.map(|pending| {
        pending
            .into_iter()
            .map(|image| match image {
                PendingImage::Decoded(source) => source,
                PendingImage::Stored { hash } => panic!("an upload, not the hash {hash}"),
            })
            .collect()
    })
}

/// The offending index is named so a client sending several attachments knows which one to
/// fix, rather than being told only that "an image" was bad.
#[tokio::test]
async fn decoding_the_images_names_the_one_that_fails() {
    use base64::Engine as _;
    let garbage = ImageInput {
        media_type: Some("application/octet-stream".to_string()),
        data: Some(base64::engine::general_purpose::STANDARD.encode(b"not an image")),
        hash: None,
    };
    let problem = decoded(&[png_input(), garbage])
        .await
        .expect_err("should reject");
    assert_eq!(problem.status, 422);
    let detail = problem.detail.unwrap_or_default();
    assert!(detail.contains("images[1]"), "{}", detail);
}

/// An entry is one of the two forms the API speaks, and a refusal names the entry and what is
/// wrong with it rather than that nothing matched.
#[tokio::test]
async fn an_image_entry_to_decode_is_bytes_with_a_media_type_or_a_hash() {
    let bare_data = ImageInput {
        media_type: None,
        data: Some("AAAA".to_string()),
        hash: None,
    };
    let problem = decoded(&[bare_data])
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
    let problem = decoded(&[png_input(), typed_hash])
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

/// A declared MIME type that names no supported format still decodes when the payload's magic
/// bytes do, so a client that labels its upload `application/octet-stream` isn't stuck.
#[tokio::test]
async fn decoding_an_image_falls_back_to_its_magic_bytes() {
    let mut input = png_input();
    input.media_type = Some("application/octet-stream".to_string());
    let decoded = decoded(&[input])
        .await
        .expect("should decode via magic bytes");
    assert_eq!(decoded[0].media_type(), "image/png");
}

/// An image past the size cap is refused. The payload is a whole image padded past the cap, so
/// the cap is the only reason to refuse it.
#[tokio::test]
async fn decoding_refuses_an_image_past_the_size_cap() {
    use base64::Engine as _;
    let mut raw = Vec::new();
    image::RgbaImage::from_pixel(4, 4, image::Rgba([10, 20, 30, 255]))
        .write_to(&mut std::io::Cursor::new(&mut raw), image::ImageFormat::Png)
        .expect("encode png");
    raw.resize(meka_base::image::MAX_IMAGE_RAW_BYTES + 1, 0);
    let oversized = ImageInput {
        media_type: Some("image/png".to_string()),
        data: Some(base64::engine::general_purpose::STANDARD.encode(&raw)),
        hash: None,
    };
    // Matched rather than `expect_err`, which would print the whole payload it decoded.
    let Err(problem) = decoded(&[oversized]).await else {
        panic!("should reject");
    };
    assert_eq!(problem.status, 422);
}

/// A turn that ended on its account's login is not held against its `Idempotency-Key`: the retry is
/// what goes on with the login replaced or renamed, so it has to run. A refusal of what was sent is
/// held, and a retry reads it again.
#[tokio::test]
async fn a_turn_that_ended_on_its_account_s_login_runs_again_under_its_key() {
    use meka_base::error::MekaError;

    use crate::idempotency::{IdempotencyCache, LookupOutcome, hash_body};

    let account = || "work".to_string();
    for (failure, runs_again) in [
        (
            MekaError::AccountLoginSpent {
                account: account(),
                message: "invalid_grant".to_string(),
            },
            true,
        ),
        (
            MekaError::AccountCredentialGone { account: account() },
            true,
        ),
        (MekaError::AccountSignedInAgain { account: account() }, true),
        (MekaError::EmptyPrompt, false),
    ] {
        let cache = IdempotencyCache::standard();
        let hash = hash_body(b"body");
        let LookupOutcome::Miss(ticket) = cache.lookup_and_mark("token", "s", "k", &hash).await
        else {
            panic!("a first request finds nothing under its key");
        };
        let response = Err(ProblemDetail::for_error(&failure, false));
        commit_idempotency(Some(ticket), Uuid::new_v4(), &response, Some(&failure)).await;
        // The slot of a ticket that was not committed is cleared by a task of its own.
        let retried = loop {
            match cache.lookup_and_mark("token", "s", "k", &hash).await {
                LookupOutcome::InFlight => tokio::task::yield_now().await,
                other => break other,
            }
        };
        assert_eq!(
            matches!(retried, LookupOutcome::Miss(_)),
            runs_again,
            "{failure}: {retried:?}"
        );
    }
}
