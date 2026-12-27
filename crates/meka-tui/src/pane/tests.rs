use base64::Engine as _;

use super::*;

/// A page of the log holds its images as references into the store, and the loader reads and
/// decodes each, so the screen draws a resumed session's images as the live one did.
#[tokio::test]
async fn a_page_s_pictures_are_read_from_the_store() {
    let (_root, runtime) = super::super::model::rows::runtime_for_test(
        "default_profile = \"mock\"\n\n[accounts.mock]\nbackend = \"openai-chat-completions\"\n\
         base_url = \"http://127.0.0.1:9/\"\n\n[profiles.mock]\naccount = \"mock\"\nmodel = \
         \"mock-model\"\n",
        meka_base::clock::Clock::system(),
        meka_runtime::process::Serves::Nothing,
        None,
        Vec::new(),
    )
    .await;
    let store = runtime.store_for_test();
    let session = store
        .create_session(None, "mock".to_string())
        .await
        .expect("session");
    let mut png = Vec::new();
    image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
        4,
        4,
        image::Rgba([9, 9, 9, 255]),
    ))
    .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
    .expect("encode");
    let message = meka_base::conversation::Message::user_with_images("look", vec![
        meka_base::image::ImageSource::Base64 {
            media_type: "image/png".into(),
            data: base64::engine::general_purpose::STANDARD.encode(&png),
        },
    ]);
    store
        .save_event_marking_inbox(
            session,
            &meka_base::conversation::Event::Append(message),
            &[],
            None,
        )
        .await
        .expect("save");
    let page = runtime
        .catalog()
        .history(session, HistoryEdge::Before(None), 10)
        .await
        .expect("page");
    let pictures = page_pictures(&runtime, session, &page).await;
    assert_eq!(pictures.into_values().collect::<Vec<_>>(), vec![
        draw::Picture::from_bytes(&png)
    ]);
}
