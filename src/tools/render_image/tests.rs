use std::io::Cursor;

use image::{ImageFormat, RgbaImage};
use meka_base::conversation::ToolResultContent;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::*;

fn synthesize_image_bytes(format: ImageFormat) -> Vec<u8> {
    let img = RgbaImage::from_pixel(4, 4, image::Rgba([10, 20, 30, 255]));
    let mut out = Vec::new();
    img.write_to(&mut Cursor::new(&mut out), format)
        .expect("encode");
    out
}

fn build_tool(store: Store, session_id: Option<Uuid>) -> RenderImageTool {
    RenderImageTool {
        site: crate::session::ToolSite::for_test()
            .with_session_id(crate::session::SharedSessionId::new(session_id)),
        store,
    }
}

#[tokio::test]
async fn render_image_base64_input_png() {
    let png = synthesize_image_bytes(ImageFormat::Png);
    let encoded = base64::engine::general_purpose::STANDARD.encode(&png);
    let tool = build_tool(Store::for_test().await, None);
    let output = tool
        .execute(
            serde_json::json!({ "base64": encoded }),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should succeed");

    assert!(!output.is_error);
    assert_eq!(output.content.len(), 2);
    match &output.content[1] {
        ToolResultContent::Image { source } => {
            assert_eq!(source.media_type(), "image/png");
        }
        _ => panic!("expected Image block"),
    }
}

#[tokio::test]
async fn render_image_base64_input_converts_tiff() {
    let tiff = synthesize_image_bytes(ImageFormat::Tiff);
    let encoded = base64::engine::general_purpose::STANDARD.encode(&tiff);
    let tool = build_tool(Store::for_test().await, None);
    let output = tool
        .execute(
            serde_json::json!({ "base64": encoded }),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should succeed");

    assert!(!output.is_error);
    match &output.content[1] {
        ToolResultContent::Image { source } => {
            assert_eq!(source.media_type(), "image/png");
        }
        _ => panic!("expected Image block"),
    }
}

#[tokio::test]
async fn render_image_scratchpad_input() {
    let png = synthesize_image_bytes(ImageFormat::Png);
    let encoded = base64::engine::general_purpose::STANDARD.encode(&png);

    let manager = Store::for_test().await;
    let session_id = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    // Trailing newline mimics how command-pipe output typically lands in the scratchpad.
    manager
        .save_scratchpad_entry(session_id, "frame", &format!("{encoded}\n"))
        .await
        .expect("save");

    let tool = build_tool(manager, Some(session_id));
    let output = tool
        .execute(
            serde_json::json!({ "from_scratchpad": "frame" }),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should succeed");

    assert!(!output.is_error);
    assert!(output.text_content().contains("frame"));
}

#[tokio::test]
async fn render_image_missing_scratchpad_entry() {
    let manager = Store::for_test().await;
    let session_id = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    let tool = build_tool(manager, Some(session_id));

    let result = tool
        .execute(
            serde_json::json!({ "from_scratchpad": "nonexistent" }),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await;
    assert!(result.is_err());
}

#[tokio::test]
async fn render_image_missing_both_inputs_errors() {
    let tool = build_tool(Store::for_test().await, None);
    let result = tool
        .execute(
            serde_json::json!({}),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await;
    assert!(result.is_err());
}

#[tokio::test]
async fn render_image_both_inputs_errors() {
    let tool = build_tool(Store::for_test().await, None);
    let output = tool
        .execute(
            serde_json::json!({ "from_scratchpad": "a", "base64": "aGVsbG8=" }),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("returns error tool output");
    assert!(output.is_error);
    assert!(output.text_content().contains("exactly one"));
}

#[tokio::test]
async fn render_image_invalid_base64() {
    let tool = build_tool(Store::for_test().await, None);
    let output = tool
        .execute(
            serde_json::json!({ "base64": "!!!not-base64!!!" }),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("returns error tool output");
    assert!(output.is_error);
    assert!(output.text_content().contains("invalid base64"));
}

#[tokio::test]
async fn render_image_unsupported_bytes() {
    let garbage = b"not actually an image in any format";
    let encoded = base64::engine::general_purpose::STANDARD.encode(garbage);
    let tool = build_tool(Store::for_test().await, None);
    let output = tool
        .execute(
            serde_json::json!({ "base64": encoded }),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("returns error tool output");
    assert!(output.is_error);
    assert!(output.text_content().contains("unsupported"));
}
