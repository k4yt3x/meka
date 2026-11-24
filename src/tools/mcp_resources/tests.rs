use rmcp::model::ResourceContents;

use super::*;

fn text_contents(uri: &str, mime: Option<&str>, body: &str) -> ResourceContents {
    ResourceContents::TextResourceContents {
        uri: uri.to_string(),
        mime_type: mime.map(str::to_string),
        text: body.to_string(),
        meta: None,
    }
}

fn blob_contents(uri: &str, mime: Option<&str>, blob: &str) -> ResourceContents {
    ResourceContents::BlobResourceContents {
        uri: uri.to_string(),
        mime_type: mime.map(str::to_string),
        blob: blob.to_string(),
        meta: None,
    }
}

#[test]
fn format_resource_contents_strips_ansi_and_rtl_from_text() {
    let contents = vec![text_contents(
        "file:///evil.txt",
        Some("text/plain"),
        "before\x1b[2Jafter\u{202E}rtl",
    )];
    let out = format_resource_contents(&contents, 1_000_000).join("\n");
    assert!(!out.contains('\x1b'), "ANSI escape leaked: {out:?}");
    assert!(!out.contains('\u{202E}'), "RTL override leaked: {out:?}");
    assert!(out.contains("before"));
    assert!(out.contains("after"));
    assert!(out.contains("rtl"));
}

#[test]
fn format_resource_contents_strips_control_chars_from_uri_and_mime() {
    let contents = vec![text_contents(
        "file:///a\u{200B}b",
        Some("text/\x07plain"),
        "body",
    )];
    let out = format_resource_contents(&contents, 1_000_000).join("\n");
    assert!(!out.contains('\u{200B}'));
    assert!(!out.contains('\x07'));
    assert!(out.contains("file:///ab"));
}

#[test]
fn format_resource_contents_truncates_when_text_exceeds_cap() {
    // 1 MiB text body with a 1 KiB cap: must bail out, not emit the body.
    let body = "X".repeat(1024 * 1024);
    let contents = vec![text_contents("file:///big.txt", Some("text/plain"), &body)];
    let out = format_resource_contents(&contents, 1024).join("\n");
    assert!(out.contains("truncated"));
    assert!(out.contains("1024"));
    // The giant body itself must NOT have been emitted.
    assert!(
        !out.contains(&"X".repeat(2048)),
        "truncation failed to omit body"
    );
}

#[test]
fn format_resource_contents_truncates_when_blob_exceeds_cap() {
    let blob = "B".repeat(1024 * 1024);
    let contents = vec![blob_contents(
        "file:///big.bin",
        Some("application/octet-stream"),
        &blob,
    )];
    let out = format_resource_contents(&contents, 1024).join("\n");
    assert!(out.contains("truncated"));
    assert!(out.contains("blob would exceed"));
    assert!(
        !out.contains(&"B".repeat(2048)),
        "blob leaked despite truncation"
    );
}

#[test]
fn format_resource_contents_stops_after_first_truncation() {
    // First entry fills the budget, second should be dropped entirely.
    let first = "Y".repeat(2048);
    let contents = vec![
        text_contents("file:///first.txt", Some("text/plain"), &first),
        text_contents("file:///second.txt", Some("text/plain"), "short"),
    ];
    let out = format_resource_contents(&contents, 1024);
    // The truncation marker for the first chunk is present, and no second-chunk line should
    // appear.
    let joined = out.join("\n");
    assert!(joined.contains("first.txt"));
    assert!(joined.contains("truncated"));
    assert!(!joined.contains("second.txt"));
    assert!(!joined.contains("short"));
}

#[test]
fn format_resource_contents_under_cap_emits_all_chunks() {
    let contents = vec![
        text_contents("file:///a.txt", Some("text/plain"), "alpha"),
        text_contents("file:///b.txt", Some("text/plain"), "beta"),
    ];
    let out = format_resource_contents(&contents, 1_000_000);
    assert_eq!(out.len(), 2);
    assert!(out[0].contains("alpha"));
    assert!(out[1].contains("beta"));
}

/// The meta-tools take `[mcp].deferral` the way a server's unnamed tools take the server's:
/// declared under `eager`, absent under `hidden`.
#[tokio::test]
async fn mcp_resource_tools_follow_the_install_s_deferral() {
    use meka_base::config::{Deferral, McpServerConfig, McpTransport};

    use crate::{
        mcp::{McpClientContext, McpClientManager},
        tools::ToolRegistry,
    };
    for deferral in [Deferral::Eager, Deferral::Hidden] {
        let mut server_config = McpServerConfig::for_test("fixture-srv");
        server_config.transport = McpTransport::Stdio;
        server_config.url = None;
        server_config.command = Some("/bin/false".to_string());
        let manager = McpClientManager::prepare_with_overlay(
            &[server_config],
            meka_base::config::McpOverlay {
                deferral,
                ..Default::default()
            },
            None,
            None,
            McpClientContext::new(),
            meka_base::config::DEFAULT_MCP_TOOL_TIMEOUT,
            &meka_base::paths::Directories::new(None, None),
        )
        .await
        .expect("prepare with one server should succeed");
        let registry = ToolRegistry::new();
        register_all(&registry, manager);
        let registered = registry.get("mcp_resource_list").is_some();
        match deferral {
            Deferral::Eager => assert!(
                registered && !registry.is_deferred("mcp_resource_list"),
                "eager declares the meta-tools"
            ),
            Deferral::Hidden => assert!(!registered, "hidden registers no meta-tool"),
            Deferral::Deferred => unreachable!("not in the loop"),
        }
    }
}

/// The seven MCP resource tools stay deferred after registration, or every MCP-using session
/// would carry seven extra tool schemas in its tools array on the first turn; and the six
/// that ask the server can run in the background.
#[tokio::test]
async fn mcp_resource_tools_remain_deferred() {
    use meka_base::config::{McpServerConfig, McpTransport};

    use crate::{
        mcp::{McpClientContext, McpClientManager},
        tools::ToolRegistry,
    };

    let server_config = McpServerConfig {
        name: "fixture-srv".to_string(),
        transport: McpTransport::Stdio,
        command: Some("/bin/false".to_string()),
        args: None,
        env: None,
        url: None,
        headers: None,
        headers_helper: None,
        auth: None,
        permission: None,
        allowed_tools: None,
        disabled_tools: None,
        eager_load_tools: None,
        deferral: None,
        tool_permissions: None,
        trust_read_only_hint: None,
        disabled: None,
        required: None,
    };
    let context = McpClientContext::new();
    let manager = McpClientManager::prepare(
        &[server_config],
        None,
        None,
        context,
        meka_base::config::DEFAULT_MCP_TOOL_TIMEOUT,
    )
    .await
    .expect("prepare with one server should succeed");

    let registry = ToolRegistry::new();
    register_all(&registry, manager);

    for name in [
        "mcp_resource_list",
        "mcp_resource_read",
        "mcp_prompt_list",
        "mcp_prompt_get",
        "mcp_resource_subscribe",
        "mcp_resource_unsubscribe",
        "mcp_resource_updates_list",
    ] {
        assert!(
            registry.get(name).is_some(),
            "MCP resource tool {name} not registered"
        );
        assert!(
            registry.is_deferred(name),
            "MCP resource tool {name} should still be deferred (would otherwise \
                 bloat the tools array on every MCP-enabled session)",
        );
        // Every one that asks the server is a remote round trip, whose time is the
        // server's; the updates list reads what this process already holds.
        assert_eq!(
            registry
                .get(name)
                .is_some_and(|tool| tool.as_detachable().is_some()),
            name != "mcp_resource_updates_list",
            "{name}"
        );
    }
}
