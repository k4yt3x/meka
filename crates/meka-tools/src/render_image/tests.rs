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
        parent_session_id: None,
        inherited_names: Vec::new(),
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
            crate::ToolContext::for_test(CancellationToken::new()),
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
            crate::ToolContext::for_test(CancellationToken::new()),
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
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should succeed");

    assert!(!output.is_error);
    assert!(output.text_content().contains("frame"));
}

/// A sub-agent renders an entry its parent lent it, as `scratchpad_list` shows it and
/// `scratchpad_read` reads it, and still cannot reach one the parent did not lend. Reached through
/// the sub-agent's registry, which is what hands the tool its parent.
#[tokio::test]
async fn a_sub_agent_renders_an_entry_its_parent_lent_it() {
    let encoded =
        base64::engine::general_purpose::STANDARD.encode(synthesize_image_bytes(ImageFormat::Png));
    let store = Store::for_test().await;
    let parent = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let child = store
        .create_child_session_for_test(
            parent,
            None,
            Vec::new(),
            None,
            "read".to_string(),
            "test-profile".to_string(),
        )
        .await
        .expect("child")
        .0;
    for name in ["shot", "private"] {
        store
            .save_scratchpad_entry(parent, name, &encoded)
            .await
            .expect("seed the parent");
    }
    let registry = crate::ToolRegistry::build_for_subagent(
        &crate::session::SessionMaterials::for_test(store),
        &crate::session::SessionCells {
            session_id: crate::session::SharedSessionId::new(Some(child)),
            ..crate::session::SessionCells::for_test(
                meka_base::permission::SharedPermission::new(
                    Permission::Read,
                    meka_base::permission::EnabledPermissions::ALL,
                ),
                meka_base::workspace::cwd_for_test(),
                meka_base::workspace::roots_for_test(),
            )
        },
        crate::RegistryScope {
            tool_scope: crate::ToolScope::default(),
            memory_access: meka_base::config::MemoryAccess::None,
            parent_session_id: Some(parent),
            inherited_scratchpad_names: vec!["shot".to_string()],
            context_ceiling_percent: 80,
            auto_compact: false,
        },
    )
    .expect("a sub-agent's registry");
    let tool = registry.get("image_render").expect("image_render");

    let output = tool
        .execute(
            serde_json::json!({ "from_scratchpad": "shot" }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("the lent entry renders");
    assert!(!output.is_error);
    assert!(
        output
            .content
            .iter()
            .any(|item| matches!(item, ToolResultContent::Image { .. })),
        "{:?}",
        output.content
    );

    let unlent = tool
        .execute(
            serde_json::json!({ "from_scratchpad": "private" }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await;
    assert!(
        matches!(unlent, Err(MekaError::ToolExecution { ref message, .. }) if message == "scratchpad entry 'private' not found"),
        "{unlent:?}"
    );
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
            crate::ToolContext::for_test(CancellationToken::new()),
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
            crate::ToolContext::for_test(CancellationToken::new()),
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
            crate::ToolContext::for_test(CancellationToken::new()),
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
            crate::ToolContext::for_test(CancellationToken::new()),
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
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("returns error tool output");
    assert!(output.is_error);
    assert!(output.text_content().contains("unsupported"));
}
