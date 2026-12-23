use meka_base::conversation::Role;

use super::*;

fn message(text: &str) -> Message {
    Message {
        role: Role::User,
        content: vec![ContentBlock::Text {
            text: text.to_string(),
            provider_fields: None,
        }],
        provider_fields: None,
    }
}

/// A body that will not fit is Meka's own refusal, not a provider failure.
///
/// The distinction is the whole point of the variant: nothing was sent, so a host publishing
/// this as a provider error sends its caller to a server log for an upstream response that
/// does not exist. The sentence carries the ceiling and the remedy, so it is the answer rather
/// than a pointer to one.
#[test]
fn a_body_over_the_ceiling_is_refused_as_meka_s_own() {
    let messages = vec![message("first"), message(&"x".repeat(4096))];
    let error = fit_body_to_budget(&messages, Some(64), None, |messages| {
        Ok(serde_json::to_string(&serde_json::json!(
            messages.iter().map(|_| "x".repeat(64)).collect::<Vec<_>>()
        ))
        .unwrap_or_default())
    })
    .expect_err("a body over the ceiling must be refused");
    assert!(
        matches!(error, MekaError::RequestTooLarge(_)),
        "Meka's own ceiling is not a provider failure: {error:?}"
    );
    let sentence = error.to_string();
    assert!(
        sentence.contains("max_request_bytes") && sentence.contains("/compact"),
        "the refusal must name the ceiling and the remedy: {sentence}"
    );
}

/// The happy path still returns the body, so the refusal above is not simply "always refuse".
#[test]
fn a_body_that_fits_is_returned_unchanged() {
    let messages = vec![message("first")];
    let (body, notice) =
        fit_body_to_budget(&messages, Some(4096), None, |_| Ok("{}".to_string())).expect("fits");
    assert_eq!(body, "{}");
    assert!(notice.is_none(), "nothing was redacted");
    // A profile that states no ceiling has none: a body of any size goes as built.
    let large = "x".repeat(1 << 20);
    let (body, notice) =
        fit_body_to_budget(&messages, None, None, |_| Ok(large.clone())).expect("no ceiling");
    assert_eq!(body.len(), large.len());
    assert!(notice.is_none());
}

fn image_message() -> Message {
    Message {
        role: Role::User,
        content: vec![ContentBlock::Image {
            source: meka_base::image::ImageSource::Base64 {
                media_type: "image/png".to_string(),
                data: "aGk=".to_string(),
            },
        }],
        provider_fields: None,
    }
}

/// What `fit_body_to_budget` sends for `messages` under an image cap, and its notice.
fn fit_to_image_count(
    messages: &[Message],
    max_images: usize,
) -> (Vec<Message>, Option<meka_base::ports::Notice>) {
    let mut sent = Vec::new();
    let (_, notice) = fit_body_to_budget(messages, Some(1 << 20), Some(max_images), |messages| {
        sent = messages.to_vec();
        Ok("{}".to_string())
    })
    .expect("fits");
    (sent, notice)
}

/// A request over the API's image count loses its oldest images, however small its body, and
/// says so; the message being answered keeps its own, and a request at the count loses none.
#[test]
fn a_request_over_the_image_count_loses_its_oldest_images() {
    let at_the_count: Vec<Message> = (0..10).map(|_| image_message()).collect();
    let (sent, notice) = fit_to_image_count(&at_the_count, 10);
    assert_eq!(
        image_count(&sent),
        10,
        "a request at the count is sent whole"
    );
    assert!(notice.is_none(), "nothing was redacted");

    let mut over = at_the_count;
    over.push(image_message());
    let (sent, notice) = fit_to_image_count(&over, 10);
    assert!(image_count(&sent) < 10, "{sent:?}");
    assert!(
        matches!(sent[0].content[0], ContentBlock::HarnessNote { .. }),
        "the oldest image goes first: {sent:?}"
    );
    assert!(
        matches!(sent[10].content[0], ContentBlock::Image { .. }),
        "the message being answered keeps its image: {sent:?}"
    );
    let redacted = 11 - image_count(&sent);
    let notice = notice.expect("a redaction is reported");
    assert!(
        notice
            .text
            .starts_with(&format!("Redacted {redacted} old images ")),
        "{}",
        notice.text
    );
}

/// A redaction by count stops below the count, so the rounds after it that each add an image
/// send the earlier messages as the redaction left them: redacting one more early image per
/// round would change the request's prefix on every one of them.
#[test]
fn a_redaction_by_count_leaves_room_for_the_next_images() {
    let over: Vec<Message> = (0..11).map(|_| image_message()).collect();
    let (mut view, notice) = fit_to_image_count(&over, 10);
    assert!(notice.is_some(), "the first request over the count redacts");

    view.push(image_message());
    let (sent, notice) = fit_to_image_count(&view, 10);
    assert!(
        notice.is_none(),
        "the next image must not redact another: {} images",
        image_count(&sent)
    );
}
