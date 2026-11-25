use base64::Engine as _;
use meka_base::frontend::PermissionOutcome;

use super::*;
use crate::host::{LIVE_OUTPUT_INTERVAL, LIVE_OUTPUT_TAIL_BYTES, LiveOutput, LiveOutputMode};

// `AcpFrontend` itself can't be unit-tested (requires a live `ConnectionTo<Client>`);
// per-session behavior is covered end-to-end in `tests/acp.rs`. The pure helpers below are
// what this unit-test module owns.

/// A prompt's `usage` is what that turn spent, the session's counters after it less before,
/// not the session's running total.
#[test]
fn a_prompt_s_usage_is_the_turn_s_own() {
    let before = meka_base::stats::SessionStatsSnapshot {
        input_tokens: 1_000,
        output_tokens: 200,
        cache_read_input_tokens: 5_000,
        ..Default::default()
    };
    let after = meka_base::stats::SessionStatsSnapshot {
        input_tokens: 1_100,
        output_tokens: 230,
        cache_read_input_tokens: 9_000,
        ..Default::default()
    };
    let usage = turn_usage(&before, &after);
    assert_eq!(usage.input_tokens, 100);
    assert_eq!(usage.output_tokens, 30);
    assert_eq!(usage.cached_read_tokens, Some(4_000));
    assert_eq!(usage.total_tokens, 4_130);
}

/// A request the user has already stopped must not wait on the client's answer.
///
/// Every `fs/read_text_file`, `fs/write_text_file` and elicitation is a round trip to an editor
/// that owes no reply once the turn is canceled, so without the race the stop button left the
/// turn parked on a request nobody was going to answer.
#[tokio::test]
async fn a_canceled_turn_abandons_a_request_the_client_has_not_answered() {
    let cancellation = CancellationToken::new();
    cancellation.cancel();

    // Bounded so a lost race fails the test rather than hanging it: the work below models a
    // client that never answers, so without the race there is nothing to wait for.
    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        race_against_cancellation(
            "fs/read_text_file",
            &cancellation,
            std::future::pending::<()>(),
        ),
    )
    .await
    .expect("a canceled turn must not wait on the client");

    let error = outcome.expect_err("a canceled turn must not wait on the client");
    assert!(
        error.is_canceled(),
        "the caller has to be able to tell a stop from a failure: {error}"
    );
}

/// The other half: an uncanceled turn must still get its answer, or the race would make every
/// client round trip fail.
#[tokio::test]
async fn a_live_turn_receives_the_clients_answer() {
    let cancellation = CancellationToken::new();

    let outcome =
        race_against_cancellation("fs/read_text_file", &cancellation, async { "contents" }).await;

    assert_eq!(
        outcome.expect("a live turn must get its answer"),
        "contents"
    );
}

/// A refusal the editor can act on is `InvalidParams` with Meka's sentence, whichever variant
/// carries it: the kind decides, so one added after this host was written is not reported as
/// an internal error.
#[test]
fn a_refusal_the_editor_can_act_on_is_invalid_params() {
    let reported = acp_error_for(
        &MekaError::ProfileNamesNoModel {
            profile: "work".to_string(),
        },
        false,
    );
    assert_eq!(
        reported.code,
        agent_client_protocol::ErrorCode::INVALID_PARAMS
    );
    let data = serde_json::to_string(&reported.data).unwrap_or_default();
    assert!(data.contains("work"), "{data}");
}

/// What an editor may read of a failed turn, per class.
///
/// "The caller can act on it" and "Meka wrote the sentence" are not the same question: an
/// upstream body names the *operator's* account with the provider, an MCP connector's reason
/// can carry a spawn command line and its path, a `Database` error names the store, and an
/// installation fault names a file in someone else's `config.toml`. The HTTP host answers all
/// four the same way; this is the same policy on the other wire.
///
/// Relaying is asked for throughout, so nothing here passes merely because the switch is off.
#[test]
fn a_failed_turn_tells_an_editor_only_what_it_may_act_on() {
    let leaky = "acct-0f3c-operator-only";
    for error in [
        MekaError::McpConnection {
            server_name: "exa".to_string(),
            message: format!("spawn /opt/{leaky}/bin/exa failed"),
        },
        MekaError::Database(format!("unable to open /var/{leaky}/meka.db")),
        MekaError::Io(std::sync::Arc::new(std::io::Error::other(format!(
            "/srv/{leaky}/skills"
        )))),
        MekaError::Installation(format!("[web].ca_cert_file '/etc/{leaky}/ca.pem'")),
    ] {
        let reported = acp_error_for(&error, true);
        let data = serde_json::to_string(&reported.data).unwrap_or_default();
        assert!(!data.contains(leaky), "{error} reached the client: {data}");
        assert_eq!(
            reported.code,
            agent_client_protocol::ErrorCode::INTERNAL_ERROR,
            "{error}"
        );
    }

    // The gate names its servers, because that is the part an operator acts on, and withholds
    // each server's reason for the same reason the HTTP host does.
    let gated = acp_error_for(
        &MekaError::McpTurnGated {
            servers: vec![("exa".to_string(), format!("spawn /opt/{leaky} failed"))],
        },
        true,
    );
    let data = serde_json::to_string(&gated.data).unwrap_or_default();
    assert!(data.contains("exa") && !data.contains(leaky), "{data}");
}

/// The upstream's own words travel only when the operator asked for them, and are bounded when
/// they do.
///
/// The same switch, the same bound and the same withheld sentence as the HTTP host, because
/// the text is the same text, and a deployment that turns relaying off expects it withheld
/// everywhere.
#[test]
fn the_upstream_body_travels_over_acp_only_when_the_operator_asked_for_it() {
    let leaky = "{\"account_uuid\":\"acct-0f3c\",\"message\":\"quota exceeded\"}";
    for error in [
        MekaError::Provider(leaky.to_string()),
        MekaError::InvalidRequest(leaky.to_string()),
        MekaError::StreamError(leaky.to_string()),
        MekaError::RetryableProvider {
            message: leaky.to_string(),
            retry_after: None,
            server_error_on_completion: false,
        },
        MekaError::ProviderExhausted {
            message: leaky.to_string(),
            resets_after: None,
        },
        MekaError::ContextOverflow(leaky.to_string()),
        MekaError::AccountLoginSpent {
            account: "work".to_string(),
            message: leaky.to_string(),
        },
    ] {
        let withheld = acp_error_for(&error, false);
        let data = serde_json::to_string(&withheld.data).unwrap_or_default();
        assert!(!data.contains("acct-0f3c"), "{error}: {data}");
        assert_eq!(
            withheld.data,
            Some(serde_json::Value::from(error.sentence())),
            "withheld, the client gets Meka's sentence alone"
        );

        let relayed = acp_error_for(&error, true);
        let data = serde_json::to_string(&relayed.data).unwrap_or_default();
        assert!(
            data.contains("acct-0f3c"),
            "{error}: the operator asked for the body and did not get it: {data}"
        );
    }

    // Bounded, because a misconfigured `base_url` can answer with megabytes and this text is
    // copied per failure.
    let huge = MekaError::Provider("x".repeat(64 * meka_base::text::KIB));
    let data = serde_json::to_string(&acp_error_for(&huge, true).data).unwrap_or_default();
    assert!(
        data.len() < 8 * meka_base::text::KIB,
        "an unbounded upstream body reached the client: {} bytes",
        data.len()
    );
}

/// A login that is spent reaches the client as a refusal it can act on, not as an internal
/// error: the code says the remedy is the caller's, and the sentence names it.
#[test]
fn a_spent_login_reaches_the_client_as_a_refusal_naming_its_remedy() {
    let reported = acp_error_for(
        &MekaError::AccountLoginSpent {
            account: "work".to_string(),
            message: "API returned status 401".to_string(),
        },
        false,
    );
    assert_eq!(
        reported.code,
        agent_client_protocol::ErrorCode::INVALID_PARAMS
    );
    let data = serde_json::to_string(&reported.data).unwrap_or_default();
    assert!(data.contains("meka account login work"), "{data}");
}

/// Meka's own request ceiling is the caller's to act on, so it keeps its sentence and its code.
///
/// `InvalidParams` rather than `InternalError` for the reason every other refusal in that list
/// gets it: nothing in Meka failed, and the remedy is in the message.
#[test]
fn the_request_ceiling_reaches_the_client_as_a_refusal_it_can_act_on() {
    let error = MekaError::RequestTooLarge(
        "request body is 31.4 MiB after redacting old tool-result images; this profile's \
             ceiling is 30.0 MiB (`max_request_bytes`)."
            .to_string(),
    );
    let reported = acp_error_for(&error, false);
    assert_eq!(
        reported.code,
        agent_client_protocol::ErrorCode::INVALID_PARAMS
    );
    let data = serde_json::to_string(&reported.data).unwrap_or_default();
    assert!(data.contains("max_request_bytes"), "{data}");
}

/// A sticky permission option must name the tool it actually covers: the option is keyed on
/// the tool name and applies for the rest of the session, while the prompt beside it names one
/// specific command.
#[test]
fn a_sticky_permission_option_names_the_tool_it_covers() {
    assert_eq!(
        sticky_option_label("allow", "shell_execute"),
        "Always allow any shell_execute"
    );
    assert_eq!(
        sticky_option_label("deny", "file_write"),
        "Always deny any file_write"
    );
    for verb in ["allow", "deny"] {
        assert!(
            sticky_option_label(verb, "shell_execute").contains("shell_execute"),
            "dropping the tool name makes the option read as approving the one call on screen"
        );
    }
}

#[test]
fn tool_kind_for_covers_builtins() {
    assert_eq!(tool_kind_for("file_read"), ToolKind::Read);
    assert_eq!(tool_kind_for("file_edit"), ToolKind::Edit);
    assert_eq!(tool_kind_for("file_write"), ToolKind::Edit);
    assert_eq!(tool_kind_for("skill_write"), ToolKind::Edit);
    assert_eq!(tool_kind_for("skill_edit"), ToolKind::Edit);
    assert_eq!(tool_kind_for("skill_delete"), ToolKind::Delete);
    assert_eq!(tool_kind_for("memory_write"), ToolKind::Other);
    assert_eq!(tool_kind_for("file_find"), ToolKind::Search);
    assert_eq!(tool_kind_for("file_search"), ToolKind::Search);
    assert_eq!(tool_kind_for("shell_execute"), ToolKind::Execute);
    assert_eq!(tool_kind_for("web_fetch"), ToolKind::Fetch);
    assert_eq!(tool_kind_for("checklist_read"), ToolKind::Read);
    assert_eq!(tool_kind_for("checklist_add"), ToolKind::Think);
    assert_eq!(tool_kind_for("checklist_edit"), ToolKind::Think);
    assert_eq!(tool_kind_for("agent_spawn"), ToolKind::Think);
    // MCP-loaded tools and anything else fall through.
    assert_eq!(tool_kind_for("mcp__github__create_issue"), ToolKind::Other);
    assert_eq!(tool_kind_for("scratchpad_write"), ToolKind::Other);
    assert_eq!(tool_kind_for("totally_unknown"), ToolKind::Other);
}

/// The nudge's stage direction arrives between two replies in one agent message, so it
/// carries paragraph breaks and stays a chunk whatever the client renders; an advisory is a
/// `notice` at its level's severity for a client that renders one, else its `[Meka]` line.
#[test]
fn a_stage_direction_is_a_paragraph_of_its_own_and_an_advisory_a_notice_where_rendered() {
    let update = |notice: &meka_base::frontend::Notice, renders_notices: bool| {
        serde_json::to_value(crate::host::acp::frontend::notice_update(
            notice,
            renders_notices,
        ))
        .expect("serializes")
    };
    let nudged = update(
        &meka_base::frontend::Notice::checklist_nudged(1, 1, 3),
        true,
    );
    assert_eq!(nudged["sessionUpdate"], "agent_message_chunk", "{nudged}");
    assert_eq!(
        nudged["content"]["text"],
        "\n\n(Checklist: 1 open item, continuing, nudge 1 of 3)\n\n"
    );
    let chunk = update(
        &meka_base::frontend::Notice::info("context is filling up"),
        false,
    );
    assert_eq!(chunk["sessionUpdate"], "agent_message_chunk", "{chunk}");
    assert_eq!(chunk["content"]["text"], "[Meka] context is filling up");
    let warned = update(
        &meka_base::frontend::Notice::warn("the provider retried"),
        false,
    );
    assert_eq!(
        warned["content"]["text"],
        "[Meka warn] the provider retried"
    );
    let notice = update(
        &meka_base::frontend::Notice::info("context is filling up"),
        true,
    );
    assert_eq!(notice["sessionUpdate"], "notice", "{notice}");
    assert_eq!(notice["severity"], "info");
    assert_eq!(notice["title"], "context is filling up");
    assert_eq!(notice.get("description"), None, "{notice}");
    let warning = update(
        &meka_base::frontend::Notice::warn("the provider retried"),
        true,
    );
    assert_eq!(warning["severity"], "warning", "{warning}");
    assert_eq!(warning["title"], "the provider retried");
}

#[test]
fn checklist_to_plan_maps_status_and_priority() {
    let items = vec![
        ChecklistItem {
            id: 1,
            text: "first".to_string(),
            status: ChecklistStatus::Pending,
            reason: None,
            task: None,
        },
        ChecklistItem {
            id: 2,
            text: "second".to_string(),
            status: ChecklistStatus::InProgress,
            reason: None,
            task: None,
        },
        ChecklistItem {
            id: 3,
            text: "third".to_string(),
            status: ChecklistStatus::Deferred,
            reason: Some("waiting on Sam".to_string()),
            task: None,
        },
    ];
    let entries = checklist_to_plan(&items);
    assert_eq!(entries.len(), 3);
    assert_eq!(entries[0].content, "first");
    assert_eq!(entries[0].status, PlanEntryStatus::Pending);
    assert_eq!(entries[1].status, PlanEntryStatus::InProgress);
    assert_eq!(
        entries[2].status,
        PlanEntryStatus::Pending,
        "deferred is still open"
    );
    assert_eq!(entries[2].content, "third (deferred: waiting on Sam)");
    // Meka tracks no per-item priority, so every entry is Medium.
    assert!(
        entries
            .iter()
            .all(|entry| entry.priority == PlanEntryPriority::Medium)
    );
}

/// A real PNG, because the payload has to survive a decode: a client's attachment goes through
/// the same [`meka_base::image::prepare_image_source`] door a tool result does.
fn tiny_png() -> Vec<u8> {
    let mut out = Vec::new();
    image::RgbaImage::from_pixel(2, 2, image::Rgba([1, 2, 3, 255]))
        .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
        .expect("encode");
    out
}

#[tokio::test]
async fn decode_acp_image_passes_through_within_cap() {
    let data = base64::engine::general_purpose::STANDARD.encode(tiny_png());
    let image = ImageContent::new(data, "image/png".to_string());
    let source = decode_acp_image(&image).await.expect("decode");
    assert_eq!(source.media_type(), "image/png");
}

/// A client's attachment is refused for the same reason a `file_read` result is: forwarding
/// bytes that only look like a PNG lands the provider's rejection inside a committed message.
#[tokio::test]
async fn decode_acp_image_rejects_a_payload_that_does_not_decode() {
    let mut truncated = tiny_png();
    truncated.truncate(16);
    let data = base64::engine::general_purpose::STANDARD.encode(&truncated);
    let image = ImageContent::new(data, "image/png".to_string());
    let error = decode_acp_image(&image)
        .await
        .expect_err("should reject undecodable bytes");
    assert!(error.contains("decode"), "got: {error}");
}

#[tokio::test]
async fn decode_acp_image_rejects_oversized() {
    let raw = vec![0u8; meka_base::image::MAX_IMAGE_RAW_BYTES + 1];
    let data = base64::engine::general_purpose::STANDARD.encode(&raw);
    let image = ImageContent::new(data, "image/png".to_string());
    let error = decode_acp_image(&image)
        .await
        .expect_err("should reject oversized");
    assert!(error.contains("too large"), "got: {error}");
}

#[tokio::test]
async fn decode_acp_image_rejects_bad_base64() {
    let image = ImageContent::new("not%%%valid".to_string(), "image/png".to_string());
    assert!(decode_acp_image(&image).await.is_err());
}

#[test]
fn format_embedded_resource_text_inlines_contents() {
    let embedded = EmbeddedResource::new(EmbeddedResourceResource::TextResourceContents(
        agent_client_protocol::v1::schema::TextResourceContents::new(
            "fn main() {}",
            "file:///proj/src/main.rs",
        )
        .mime_type("text/x-rust".to_string()),
    ));
    let tag = format_embedded_resource(&embedded);
    assert_eq!(
        tag,
        "<resource uri=\"file:///proj/src/main.rs\" mime=\"text/x-rust\">fn main() {}</resource>"
    );
}

#[test]
fn format_embedded_resource_blob_emits_marker_without_payload() {
    let embedded = EmbeddedResource::new(EmbeddedResourceResource::BlobResourceContents(
        agent_client_protocol::v1::schema::BlobResourceContents::new(
            "QUJD",
            "file:///proj/logo.png",
        )
        .mime_type("image/png".to_string()),
    ));
    let tag = format_embedded_resource(&embedded);
    // The base64 payload must NOT be inlined; only a self-closing marker.
    assert_eq!(
        tag,
        "<resource uri=\"file:///proj/logo.png\" mime=\"image/png\" encoding=\"base64\"/>"
    );
    assert!(!tag.contains("QUJD"));
}

#[test]
fn embedded_resource_tag_survives_the_turn_message_shape() {
    // A `<resource>` tag is part of the user's prompt body. Stored beside the agent's own
    // context block, the words come back intact.
    let embedded = EmbeddedResource::new(EmbeddedResourceResource::TextResourceContents(
        agent_client_protocol::v1::schema::TextResourceContents::new("hello", "file:///note.txt"),
    ));
    let prompt_body = format!("see this\n{}", format_embedded_resource(&embedded));
    let message = meka_base::conversation::Message::user_turn(
        "<context>\n[Environment context]\n</context>",
        prompt_body.clone(),
        Vec::new(),
    );
    assert_eq!(message.text_content(), prompt_body);
}

#[test]
fn tool_locations_resolves_relative_against_cwd() {
    let cwd = SharedCwd::new(PathBuf::from("/home/agent/proj"));
    let input = serde_json::json!({"path": "src/main.rs"});
    let locations = tool_locations("file_read", &input, &cwd);
    assert_eq!(locations.len(), 1);
    assert_eq!(
        locations[0].path,
        PathBuf::from("/home/agent/proj/src/main.rs")
    );
}

#[test]
fn tool_locations_passes_absolute_paths_through() {
    let cwd = SharedCwd::new(PathBuf::from("/some/other/dir"));
    let input = serde_json::json!({"path": "/etc/hosts"});
    let locations = tool_locations("file_edit", &input, &cwd);
    assert_eq!(locations[0].path, PathBuf::from("/etc/hosts"));
}

#[test]
fn tool_locations_empty_for_non_path_tools() {
    let cwd = SharedCwd::new(PathBuf::from("/"));
    let input = serde_json::json!({"command": "ls"});
    assert!(tool_locations("shell_execute", &input, &cwd).is_empty());
    assert!(tool_locations("checklist_read", &input, &cwd).is_empty());
}

#[test]
fn a_file_read_location_points_at_its_start_line() {
    let cwd = SharedCwd::new(PathBuf::from("/home/agent/proj"));
    // `start` counts from 1, as ACP's `line` does.
    let input = serde_json::json!({"path": "src/main.rs", "start": 42});
    let locations = tool_locations("file_read", &input, &cwd);
    assert_eq!(locations.len(), 1);
    assert_eq!(locations[0].line, Some(42));
    // No start -> no line.
    let no_start = serde_json::json!({"path": "src/main.rs"});
    assert_eq!(tool_locations("file_read", &no_start, &cwd)[0].line, None);
    // Other path tools never set a line, even with a start present.
    let edit = serde_json::json!({"path": "src/main.rs", "start": 42});
    assert_eq!(tool_locations("file_edit", &edit, &cwd)[0].line, None);
}

#[test]
fn build_completion_content_prefers_diff_metadata() {
    let metadata = Some(ToolOutputMetadata::Diff {
        path: Some(PathBuf::from("/tmp/foo.txt")),
        old_text: Some("old".to_string()),
        new_text: Some("new".to_string()),
    });
    let content = vec![ToolResultContent::Text {
        text: "ignored".to_string(),
    }];
    let blocks = build_completion_content("file_edit", &content, metadata, None);
    assert_eq!(blocks.len(), 1);
    assert!(matches!(blocks[0], ToolCallContent::Diff(_)));
}

/// A memory has no file and a delete leaves no text, so neither fits the protocol's diff,
/// which names a file and its text after the call: they ride as a unified diff in a code
/// block, made from the change the result records, which is what a replay has of it.
#[test]
fn a_change_without_a_file_or_an_after_is_a_unified_diff_block() {
    use meka_base::conversation::{Change, ResultDisplay};
    let text_of = |blocks: Vec<ToolCallContent>| -> String {
        assert_eq!(blocks.len(), 1);
        let ToolCallContent::Content(chunk) = &blocks[0] else {
            panic!("expected ToolCallContent::Content; got {:?}", blocks[0]);
        };
        let ContentBlock::Text(text) = &chunk.content else {
            panic!("expected ContentBlock::Text; got {:?}", chunk.content);
        };
        text.text.clone()
    };
    let recorded = |old: Option<&str>, new: Option<&str>| ResultDisplay {
        change: Some(Change::between(old, new)),
        ..ResultDisplay::default()
    };
    let metadata = |path: Option<&str>, old: Option<&str>, new: Option<&str>| {
        Some(ToolOutputMetadata::Diff {
            path: path.map(PathBuf::from),
            old_text: old.map(str::to_string),
            new_text: new.map(str::to_string),
        })
    };
    let (old, new) = (Some("a\nb\n"), Some("a\nB\n"));
    let memory = build_completion_content(
        "memory_write",
        &[],
        metadata(None, old, new),
        Some(&recorded(old, new)),
    );
    assert_eq!(text_of(memory), "```diff\n@@ -1,2 +1,2 @@\n a\n-b\n+B\n```");
    let replayed = build_completion_content("memory_write", &[], None, Some(&recorded(old, new)));
    assert_eq!(
        text_of(replayed),
        "```diff\n@@ -1,2 +1,2 @@\n a\n-b\n+B\n```",
        "a replay shows the change as the live run did"
    );
    let gone = Some("gone\n");
    let deleted = build_completion_content(
        "skill_delete",
        &[],
        metadata(Some("/s/demo/SKILL.md"), gone, None),
        Some(&recorded(gone, None)),
    );
    assert_eq!(text_of(deleted), "```diff\n@@ -1,1 +0,0 @@\n-gone\n```");
    // A fence on an unchanged line, which the diff prints behind a space, would close a
    // three-backtick block early; the block's fence outgrows it. An added or removed fence
    // sits behind its marker and cannot close anything.
    let (old, new) = (
        Some("```python\nprint(1)\n```\n"),
        Some("```python\nprint(2)\n```\n"),
    );
    let fenced = build_completion_content(
        "memory_write",
        &[],
        metadata(None, old, new),
        Some(&recorded(old, new)),
    );
    assert_eq!(
        text_of(fenced),
        "````diff\n@@ -1,3 +1,3 @@\n ```python\n-print(1)\n+print(2)\n ```\n````"
    );
}

/// The title opens with the tool's name, the one the screen's indicator and approval prompt
/// show, so a user reading both surfaces meets one vocabulary; the argument follows it.
#[test]
fn tool_call_title_per_tool() {
    assert_eq!(
        tool_call_title("file_read", Some("src/main.rs")),
        "file_read src/main.rs"
    );
    assert_eq!(
        tool_call_title("file_edit", Some("src/lib.rs")),
        "file_edit src/lib.rs"
    );
    assert_eq!(
        tool_call_title("file_write", Some("out.txt")),
        "file_write out.txt"
    );
    assert_eq!(
        tool_call_title("file_find", Some("**/*.rs")),
        "file_find **/*.rs"
    );
    assert_eq!(
        tool_call_title("file_search", Some("TODO")),
        "file_search TODO"
    );
    assert_eq!(
        tool_call_title("web_fetch", Some("https://example.com")),
        "web_fetch https://example.com"
    );
    // An MCP tool's name is the server's, shown as the server spells it.
    assert_eq!(
        tool_call_title("mcp__exa__web_search_exa", Some("query")),
        "mcp__exa__web_search_exa query"
    );
    // No primary argument resolved -> the name alone.
    assert_eq!(tool_call_title("file_read", None), "file_read");
}

/// An execute call's title is the command and nothing else. A client renders that title as
/// the command (Zed puts it in the terminal card and copies it from there, and shows no
/// `raw_input` for the kind), so a name in front of it would be copied along, and the title
/// is the only copy of the command the user sees.
#[test]
fn an_execute_call_s_title_is_the_command_and_nothing_else() {
    assert_eq!(
        tool_call_title("shell_execute", Some("git status && git diff")),
        "git status && git diff"
    );
    // Neither collapsed to one line nor cut.
    let script = format!(
        "for f in *.rs; do\n  wc -l \"$f\"\ndone # {}",
        "x".repeat(400)
    );
    assert_eq!(tool_call_title("shell_execute", Some(&script)), script);
    // Without a command there is nothing to show but the name.
    assert_eq!(tool_call_title("shell_execute", None), "shell_execute");
}

#[test]
fn tool_call_title_sanitizes_whitespace_and_length() {
    // A multi-line argument collapses to a single line.
    assert_eq!(
        tool_call_title("agent_spawn", Some("audit the\n  parser")),
        "agent_spawn audit the parser"
    );
    // Over-long titles are truncated with an ellipsis.
    let long = "x".repeat(400);
    let title = tool_call_title("agent_spawn", Some(&long));
    assert!(title.chars().count() <= 256);
    assert!(title.ends_with('…'));
}

#[test]
fn build_completion_content_execute_command_wraps_console() {
    let content = vec![ToolResultContent::Text {
        text: "hello\nworld\n".to_string(),
    }];
    let blocks = build_completion_content("shell_execute", &content, None, None);
    assert_eq!(blocks.len(), 1);
    let ToolCallContent::Content(chunk) = &blocks[0] else {
        panic!("expected ToolCallContent::Content; got {:?}", blocks[0]);
    };
    let ContentBlock::Text(text) = &chunk.content else {
        panic!("expected ContentBlock::Text; got {:?}", chunk.content);
    };
    assert_eq!(text.text, "```console\nhello\nworld\n```");
}

/// Output that holds a code fence of its own stays inside the block: a fence the output
/// could close would end the block there and leave the rest for the client to read as
/// Markdown, live and once the command has ended alike.
#[test]
fn a_console_block_outgrows_the_fences_its_output_holds() {
    let output = "# Notes\n```sh\nls\n```\n## After\n";
    let fenced = "````console\n# Notes\n```sh\nls\n```\n## After\n````";
    let text_of = |block: &ToolCallContent| {
        serde_json::to_value(block).expect("json")["content"]["text"].clone()
    };
    let content = vec![ToolResultContent::Text {
        text: output.to_string(),
    }];
    let completed = build_completion_content("shell_execute", &content, None, None);
    assert_eq!(completed.len(), 1);
    assert_eq!(text_of(&completed[0]), fenced);
    assert_eq!(text_of(&console_content_block(output)), fenced);
}

#[test]
fn build_completion_content_execute_command_empty_output_no_block() {
    let content = vec![ToolResultContent::Text {
        text: "   \n".to_string(),
    }];
    assert!(build_completion_content("shell_execute", &content, None, None).is_empty());
}

/// A command whose output was too large to keep inline closes on the window its live text
/// view was showing, which is how the output ends, rather than on the opening its result
/// keeps; with no window to keep, it closes on the opening, as a replay does.
#[test]
fn a_large_output_closes_on_the_window_its_live_text_showed() {
    let text_of = |blocks: Vec<ToolCallContent>| {
        assert_eq!(blocks.len(), 1, "{blocks:?}");
        serde_json::to_value(&blocks[0]).expect("json")["content"]["text"].clone()
    };
    let content = vec![ToolResultContent::LargeOutput {
        scratchpad_entry: "shell_execute_x_1".to_string(),
        size_bytes: 200_000,
        preview: "1\n2\n".to_string(),
    }];
    let closed =
        |shown| completion_content_after_live_text(shown, "shell_execute", &content, None, None);
    assert_eq!(
        text_of(closed(Some("199999\n200000\n"))),
        "```console\n199999\n200000\n```"
    );
    assert_eq!(text_of(closed(None)), "```console\n1\n2\n```");
}

/// The window holds only what the command printed, so a large output that closes on it says
/// how the command ended as the result's text does: why Meka ended it ahead of the output,
/// the code it exited with after.
#[test]
fn a_large_output_s_window_closes_with_how_the_command_ended() {
    let text_of = |blocks: Vec<ToolCallContent>| {
        assert_eq!(blocks.len(), 1, "{blocks:?}");
        serde_json::to_value(&blocks[0]).expect("json")["content"]["text"].clone()
    };
    let content = vec![ToolResultContent::LargeOutput {
        scratchpad_entry: "shell_execute_x_1".to_string(),
        size_bytes: 200_000,
        preview: "1\n2\n".to_string(),
    }];
    assert_eq!(
        text_of(completion_content_after_live_text(
            Some("199999\n200000\n"),
            "shell_execute",
            &content,
            Some(ToolOutputMetadata::CommandExit {
                exit_code: Some(3),
                signal: None,
                reason: None,
                closing: Some("\nExit code: 3".to_string()),
            }),
            None,
        )),
        "```console\n199999\n200000\n\nExit code: 3\n```"
    );
    assert_eq!(
        text_of(completion_content_after_live_text(
            Some("199999\n200000\n"),
            "shell_execute",
            &content,
            Some(ToolOutputMetadata::CommandExit {
                exit_code: None,
                signal: None,
                reason: Some("Command timed out after 1500ms".to_string()),
                closing: None,
            }),
            None,
        )),
        "```console\nCommand timed out after 1500ms\n199999\n200000\n```"
    );
    // A command a signal ended has no code to state beside it, and the text still ends on
    // the line it gives one.
    assert_eq!(
        text_of(completion_content_after_live_text(
            Some("199999\n200000\n"),
            "shell_execute",
            &content,
            Some(ToolOutputMetadata::CommandExit {
                exit_code: None,
                signal: Some("SIGSEGV".to_string()),
                reason: None,
                closing: Some("\nExit code: -1".to_string()),
            }),
            None,
        )),
        "```console\n199999\n200000\n\nExit code: -1\n```"
    );
}

/// A result kept whole closes on itself whatever its live text view showed last, which is only
/// a tail of what the result holds.
#[test]
fn a_result_kept_whole_closes_on_itself_after_a_live_text_view() {
    let content = vec![ToolResultContent::Text {
        text: "hello\nworld\n".to_string(),
    }];
    assert_eq!(
        serde_json::to_value(completion_content_after_live_text(
            Some("world\n"),
            "shell_execute",
            &content,
            None,
            None,
        ))
        .expect("json"),
        serde_json::to_value(build_completion_content(
            "shell_execute",
            &content,
            None,
            None
        ))
        .expect("json")
    );
}

fn empty_live_output() -> LiveOutput {
    LiveOutput::new(LiveOutputMode::Text)
}

/// The first chunk goes out immediately (a command that prints one line and exits must still
/// show it), and chunks inside the interval accumulate silently rather than being dropped.
#[test]
fn live_output_throttles_but_keeps_every_byte() {
    let start = std::time::Instant::now();
    let mut live = empty_live_output();

    assert_eq!(live.push("first\n", start).as_deref(), Some("first\n"));
    assert_eq!(
        live.push("swallowed\n", start + LIVE_OUTPUT_INTERVAL / 2),
        None,
        "a second chunk inside the interval must not produce an update",
    );
    assert_eq!(
        live.push("later\n", start + LIVE_OUTPUT_INTERVAL * 2)
            .as_deref(),
        Some("first\nswallowed\nlater\n"),
        "the throttled chunk must reappear in the next update, not be lost",
    );
}

/// The live view is capped, so a command that dumps far more than the cap doesn't make every
/// subsequent update carry the whole history. Cutting must land on a line boundary and must
/// never split a multi-byte character (slicing off one panics).
#[test]
fn live_output_trims_to_a_tail_on_a_line_boundary() {
    let start = std::time::Instant::now();
    let mut live = empty_live_output();
    // Multi-byte content so a naive byte-offset cut would panic rather than merely look wrong.
    let line = "ünïcödé filler line to push past the cap\n";
    let mut now = start;
    for _ in 0..(LIVE_OUTPUT_TAIL_BYTES / line.len() + 10) {
        now += LIVE_OUTPUT_INTERVAL * 2;
        live.push(line, now);
    }
    let tail = live
        .push("final\n", now + LIVE_OUTPUT_INTERVAL * 2)
        .expect("update");
    assert!(
        tail.len() <= LIVE_OUTPUT_TAIL_BYTES + line.len(),
        "tail should stay near the cap; got {} bytes",
        tail.len(),
    );
    assert!(tail.ends_with("final\n"), "the newest output must survive");
    assert!(
        tail.starts_with(line),
        "the cut must land at a line start; got {:?}",
        &tail[..line.len().min(tail.len())],
    );
}

/// Terminal mode appends into a buffer the client owns, so each send must carry only what has
/// arrived since the last one. Re-sending the running total (which is what text mode does)
/// would make the terminal show every line duplicated more times the longer the command ran.
#[test]
fn live_output_terminal_mode_sends_each_byte_once() {
    let start = std::time::Instant::now();
    let mut live = LiveOutput::new(LiveOutputMode::Terminal);

    assert_eq!(live.push("alpha\n", start).as_deref(), Some("alpha\n"));
    assert_eq!(
        live.push("beta\n", start + LIVE_OUTPUT_INTERVAL * 2)
            .as_deref(),
        Some("beta\n"),
        "the second send must not repeat the first chunk",
    );
    // Throttled chunks coalesce into the next send rather than being dropped or re-sent.
    assert_eq!(live.push("gamma\n", start + LIVE_OUTPUT_INTERVAL * 2), None);
    assert_eq!(
        live.push("delta\n", start + LIVE_OUTPUT_INTERVAL * 4)
            .as_deref(),
        Some("gamma\ndelta\n"),
    );
}

/// The throttle can swallow the final chunk of a command that exits right after printing. In
/// terminal mode the client's scrollback is the only copy of those bytes, so completion has to
/// flush them; in text mode the completion update re-sends everything anyway.
#[test]
fn live_output_terminal_mode_flushes_what_the_throttle_held_back() {
    let start = std::time::Instant::now();
    let mut live = LiveOutput::new(LiveOutputMode::Terminal);
    live.push("first\n", start).expect("first send");
    assert_eq!(live.push("last gasp\n", start), None, "inside the interval");
    assert_eq!(live.take_pending().as_deref(), Some("last gasp\n"));
    assert_eq!(live.take_pending(), None, "flushing twice would duplicate");

    let mut text_mode = LiveOutput::new(LiveOutputMode::Text);
    text_mode.push("buffered\n", start);
    assert_eq!(
        text_mode.take_pending(),
        None,
        "text mode's completion update carries the whole output already",
    );
}

/// The tail cap exists only because text mode re-sends its buffer every tick. Applying it to
/// terminal mode would silently drop output the client can no longer recover.
#[test]
fn live_output_terminal_mode_never_drops_output_to_the_tail_cap() {
    let start = std::time::Instant::now();
    let mut live = LiveOutput::new(LiveOutputMode::Terminal);
    let line = "x".repeat(1024) + "\n";
    let mut now = start;
    let mut delivered = String::new();
    let rounds = (LIVE_OUTPUT_TAIL_BYTES / line.len()) + 8;
    for _ in 0..rounds {
        now += LIVE_OUTPUT_INTERVAL * 2;
        if let Some(chunk) = live.push(&line, now) {
            delivered.push_str(&chunk);
        }
    }
    assert_eq!(
        delivered.len(),
        line.len() * rounds,
        "every byte must reach the client exactly once, past the text-mode cap",
    );
}

/// A live update reports content only. Setting a status would tell the client the call had
/// finished while the command is still running.
#[test]
fn live_output_update_carries_no_status() {
    let mut live = empty_live_output();
    let text = live
        .push("building...\n", std::time::Instant::now())
        .expect("first push always emits");
    let fields = ToolCallUpdateFields::new().content(vec![console_content_block(&text)]);
    let update = ToolCallUpdate::new("call_1", fields);
    let wire = serde_json::to_value(&update).expect("serialize");
    assert!(
        wire["status"].is_null(),
        "live updates must not carry a status; got {wire}",
    );
    assert_eq!(
        wire["content"][0]["content"]["text"], "```console\nbuilding...\n```",
        "the live view must render the same way the completed one does",
    );
}

#[test]
fn translate_permission_outcome_maps_each_option() {
    use agent_client_protocol::v1::schema::SelectedPermissionOutcome;

    // Capture sticky pushes via a `Cell` so each call site borrows it fresh; this sidesteps the
    // closure-vs-direct-read borrow conflict that comes from sharing one `&mut Vec`.
    let sticky: std::cell::RefCell<Vec<&'static str>> = std::cell::RefCell::new(Vec::new());
    let record = |s: StickyDecision| {
        sticky.borrow_mut().push(match s {
            StickyDecision::AllowAlways => "allow",
            StickyDecision::RejectAlways => "deny",
        });
    };

    assert_eq!(
        translate_permission_outcome(
            RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(OPTION_ALLOW_ONCE,)),
            "file_read",
            record,
        ),
        PermissionOutcome::Allow,
    );
    assert!(
        sticky.borrow().is_empty(),
        "allow_once must not record a sticky"
    );

    assert_eq!(
        translate_permission_outcome(
            RequestPermissionOutcome::Selected(
                SelectedPermissionOutcome::new(OPTION_ALLOW_ALWAYS,)
            ),
            "file_read",
            record,
        ),
        PermissionOutcome::Allow,
    );
    assert_eq!(sticky.borrow().last().copied(), Some("allow"));

    assert_eq!(
        translate_permission_outcome(
            RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(OPTION_REJECT_ONCE,)),
            "file_write",
            record,
        ),
        PermissionOutcome::Deny,
    );
    assert_eq!(
        sticky.borrow().last().copied(),
        Some("allow"),
        "reject_once must not push"
    );

    assert_eq!(
        translate_permission_outcome(
            RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(
                OPTION_REJECT_ALWAYS,
            )),
            "file_write",
            record,
        ),
        PermissionOutcome::Deny,
    );
    assert_eq!(sticky.borrow().last().copied(), Some("deny"));

    assert_eq!(
        translate_permission_outcome(RequestPermissionOutcome::Cancelled, "file_read", record,),
        PermissionOutcome::Canceled,
    );
}

#[test]
fn translate_permission_outcome_unknown_option_denies() {
    use agent_client_protocol::v1::schema::SelectedPermissionOutcome;
    let result = translate_permission_outcome(
        RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new("future_option")),
        "file_read",
        &mut |_| {},
    );
    assert_eq!(result, PermissionOutcome::Deny);
}

#[test]
fn build_completion_content_falls_back_to_text() {
    let content = vec![ToolResultContent::Text {
        text: "hello".to_string(),
    }];
    let blocks = build_completion_content("file_read", &content, None, None);
    assert_eq!(blocks.len(), 1);
    assert!(matches!(blocks[0], ToolCallContent::Content(_)));
}

/// Image tool results go out as ACP `image` content blocks rather than a text marker, so the
/// client can render the picture the model was shown. Walks into the block to confirm the
/// payload and MIME type survive the conversion intact.
#[test]
fn build_completion_content_forwards_image_content() {
    use meka_base::image::ImageSource;
    let content = vec![ToolResultContent::Image {
        source: ImageSource::Base64 {
            media_type: "image/png".to_string(),
            data: "aGVsbG8=".to_string(),
        },
    }];
    let blocks = build_completion_content("file_read", &content, None, None);
    assert_eq!(blocks.len(), 1);
    let ToolCallContent::Content(chunk) = &blocks[0] else {
        panic!("expected ToolCallContent::Content; got {:?}", blocks[0]);
    };
    let ContentBlock::Image(image) = &chunk.content else {
        panic!("expected ContentBlock::Image; got {:?}", chunk.content);
    };
    assert_eq!(image.data, "aGVsbG8=");
    assert_eq!(image.mime_type, "image/png");
}

/// A tool whose output interleaves text and an image keeps both blocks, in order: the text
/// marker `file_read` emits alongside an image (`[Image: path]`) is what names the file in the
/// transcript, so dropping either half loses information.
#[test]
fn build_completion_content_preserves_mixed_text_and_image() {
    use meka_base::image::ImageSource;
    let content = vec![
        ToolResultContent::Text {
            text: "[Image: logo.png]".to_string(),
        },
        ToolResultContent::Image {
            source: ImageSource::Base64 {
                media_type: "image/webp".to_string(),
                data: "d2VicA==".to_string(),
            },
        },
    ];
    let blocks = build_completion_content("file_read", &content, None, None);
    assert_eq!(blocks.len(), 2);
    let ToolCallContent::Content(first) = &blocks[0] else {
        panic!("expected ToolCallContent::Content; got {:?}", blocks[0]);
    };
    assert!(matches!(&first.content, ContentBlock::Text(text) if text.text == "[Image: logo.png]"));
    let ToolCallContent::Content(second) = &blocks[1] else {
        panic!("expected ToolCallContent::Content; got {:?}", blocks[1]);
    };
    assert!(
        matches!(&second.content, ContentBlock::Image(image) if image.mime_type == "image/webp")
    );
}

#[test]
fn parse_mode_id_covers_all_levels() {
    assert_eq!(parse_mode_id("none"), Some(Permission::None));
    assert_eq!(parse_mode_id("read"), Some(Permission::Read));
    assert_eq!(parse_mode_id("workspace"), Some(Permission::Workspace));
    assert_eq!(
        parse_mode_id("unrestricted"),
        Some(Permission::Unrestricted)
    );
}

/// An id naming no mode is refused, rather than resolving to some rung the client did not ask
/// for.
#[test]
fn parse_mode_id_rejects_garbage() {
    // One spelling per level, shared with `--permission`: a case variant names no mode either.
    for unknown in ["admin", "write", "elevated", "", "READ"] {
        assert!(
            parse_mode_id(unknown).is_none(),
            "'{unknown}' names no mode and must not resolve"
        );
    }
}

#[test]
fn build_mode_state_lists_only_enabled_modes() {
    use meka_base::permission::{EnabledPermissions, SharedPermission};
    let enabled = EnabledPermissions::from_levels([Permission::Read, Permission::Unrestricted])
        .expect("non-empty");
    let permission = SharedPermission::new(Permission::Read, enabled);

    let state = build_mode_state(&permission);
    let ids: Vec<&str> = state
        .available_modes
        .iter()
        .map(|m| m.id.0.as_ref())
        .collect();
    assert_eq!(ids, vec!["read", "unrestricted"]);
    assert_eq!(state.current_mode_id.0.as_ref(), "read");
    // Descriptions populated.
    assert!(
        state
            .available_modes
            .iter()
            .all(|m| m.description.is_some()),
        "every mode advertised must carry a description"
    );
}

#[test]
fn build_mode_state_reflects_current_after_set() {
    use meka_base::permission::{EnabledPermissions, SharedPermission};
    let permission = SharedPermission::new(Permission::Read, EnabledPermissions::ALL);
    permission
        .try_set(Permission::Unrestricted)
        .expect("unrestricted enabled");
    assert_eq!(
        build_mode_state(&permission).current_mode_id.0.as_ref(),
        "unrestricted"
    );
}

fn select_options(option: &SessionConfigOption) -> Vec<(String, Option<String>)> {
    use agent_client_protocol::v1::schema::{SessionConfigKind, SessionConfigSelectOptions};
    match &option.kind {
        SessionConfigKind::Select(select) => match &select.options {
            SessionConfigSelectOptions::Ungrouped(options) => options
                .iter()
                .map(|option| {
                    (
                        option.value.0.as_ref().to_string(),
                        option.description.clone(),
                    )
                })
                .collect(),
            other => panic!("expected an ungrouped select, got {other:?}"),
        },
        other => panic!("expected a select option, got {other:?}"),
    }
}

fn current_value(option: &SessionConfigOption) -> String {
    use agent_client_protocol::v1::schema::SessionConfigKind;
    match &option.kind {
        SessionConfigKind::Select(select) => select.current_value.0.as_ref().to_string(),
        other => panic!("expected a select option, got {other:?}"),
    }
}

fn profiles_for_test(
    entries: &[(&str, Option<&str>)],
) -> std::collections::BTreeMap<String, meka_base::config::ProfileConfig> {
    entries
        .iter()
        .map(|(name, model)| {
            (name.to_string(), meka_base::config::ProfileConfig {
                account: name.to_string(),
                model: model.map(str::to_string),
                ..Default::default()
            })
        })
        .collect()
}

/// The `configOptions` permission entry must offer exactly what the `modes` picker offers, or a
/// client driving one of the two pickers is looking at a different set of levels from a client
/// driving the other.
#[test]
fn the_permission_config_option_matches_the_mode_picker() {
    use meka_base::permission::{EnabledPermissions, SharedPermission};
    let enabled = EnabledPermissions::from_levels([Permission::Read, Permission::Unrestricted])
        .expect("non-empty");
    let permission = SharedPermission::new(Permission::Read, enabled);

    let option = permission_config_option(&permission);
    let offered: Vec<String> = select_options(&option)
        .into_iter()
        .map(|(value, _description)| value)
        .collect();
    let modes: Vec<String> = build_mode_state(&permission)
        .available_modes
        .iter()
        .map(|mode| mode.id.0.as_ref().to_string())
        .collect();

    assert_eq!(offered, modes);
    assert_eq!(current_value(&option), "read");
    assert_eq!(option.id.0.as_ref(), PERMISSION_CONFIG_ID);
}

/// The switch is advertised as a boolean option reading the same cell the dispatch door reads.
#[test]
fn the_approvals_config_option_reports_the_switch() {
    use agent_client_protocol::v1::schema::SessionConfigKind;
    use meka_base::permission::{EnabledPermissions, SharedPermission};
    fn current(option: &SessionConfigOption) -> bool {
        match &option.kind {
            SessionConfigKind::Boolean(boolean) => boolean.current_value,
            other => panic!("expected a boolean option, got {other:?}"),
        }
    }
    let permission = SharedPermission::new(Permission::Read, EnabledPermissions::ALL);
    assert!(!current(&approvals_config_option(&permission)));
    permission.set_approvals(true);
    let option = approvals_config_option(&permission);
    assert_eq!(option.id.0.as_ref(), APPROVALS_CONFIG_ID);
    assert!(current(&option));
}

/// A profile that states no model must not acquire one here: the description is shown to the
/// user as a fact about the profile, and Meka does not know what an unstated model resolves to.
#[test]
fn a_provider_option_describes_only_a_stated_model() {
    let profiles = profiles_for_test(&[("work", Some("claude-opus-5-5")), ("personal", None)]);

    let option = profile_config_option(&profiles, "personal");

    assert_eq!(option.id.0.as_ref(), PROFILE_CONFIG_ID);
    assert_eq!(current_value(&option), "personal");
    assert_eq!(select_options(&option), vec![
        ("personal".to_string(), None),
        ("work".to_string(), Some("claude-opus-5-5".to_string())),
    ],);
}

/// A session pinned to a profile that has since left `config.toml` selects nothing rather than
/// silently presenting some other profile as the one it runs on.
#[test]
fn a_provider_no_longer_configured_selects_nothing() {
    let profiles = profiles_for_test(&[("work", None)]);

    let option = profile_config_option(&profiles, "retired");

    assert_eq!(current_value(&option), "retired");
    assert!(
        !select_options(&option)
            .iter()
            .any(|(value, _description)| value == "retired"),
        "a profile that is gone must not appear among the choices"
    );
}

/// A replay says the turns before a compaction, then the compaction where it happened,
/// numbered from the generation the page starts at, and never its summary as a user turn.
#[test]
fn a_replay_says_a_compaction_where_it_happened() {
    use meka_base::conversation::{Event, Message};
    let boundary = Event::CompactBoundary {
        summary: Message::user("the summary"),
        replaced_count: 4,
        record: meka_base::conversation::CompactionRecord::for_test(),
        loaded_tools_snapshot: Default::default(),
        checklist_snapshot: Default::default(),
    };
    let rows: Vec<meka_store::LogRow> = [
        Event::Append(Message::user("first")),
        Event::Append(Message::assistant_text("one")),
        boundary,
        Event::Append(Message::user("third")),
    ]
    .into_iter()
    .zip(1..)
    .map(|(event, id)| meka_store::LogRow {
        id,
        turn_id: None,
        created_at: String::new(),
        said: None,
        event,
        reply: None,
    })
    .collect();
    let said: Vec<String> = replay_entries(&rows, &[], 3)
        .iter()
        .map(|entry| match entry {
            Replayed::Message { message, .. } => message.text_content(),
            Replayed::Compaction { generation, .. } => format!("compaction {generation}"),
            Replayed::CompactionFailed { .. } => "compaction failed".to_string(),
        })
        .collect();
    assert_eq!(said, ["first", "one", "compaction 3", "third"]);
}

/// A replay sends a reply's words and reasoning as the live turn sent them: a refusal's words
/// as the model's, nothing for a part with nothing to read, and a thought that follows another
/// starting apart from it.
#[test]
fn a_replay_sends_what_a_reply_holds_as_the_live_turn_did() {
    use meka_base::conversation::{ContentBlock, ReasoningPart};
    let blocks = [
        ContentBlock::Thinking {
            parts: vec![ReasoningPart::reasoning("")],
            opaque: None,
            provider_fields: None,
        },
        ContentBlock::Thinking {
            parts: vec![ReasoningPart::reasoning("Weighing it.")],
            opaque: None,
            provider_fields: None,
        },
        ContentBlock::RedactedThinking {
            data: "SEALED".to_string(),
            provider_fields: None,
        },
        ContentBlock::Text {
            text: "  ".to_string(),
            provider_fields: None,
        },
        ContentBlock::Refusal {
            text: "I can't help with that.".to_string(),
            provider_fields: None,
        },
    ];
    let mut after_thought = false;
    let said: Vec<serde_json::Value> = blocks
        .iter()
        .filter_map(|block| frontend::reply_update(block, &mut after_thought))
        .map(|update| serde_json::to_value(update).expect("serializes"))
        .collect();
    let chunks: Vec<(&str, &str)> = said
        .iter()
        .map(|update| {
            (
                update["sessionUpdate"].as_str().expect("a kind"),
                update["content"]["text"].as_str().expect("text"),
            )
        })
        .collect();
    assert_eq!(chunks, [
        ("agent_thought_chunk", "Weighing it."),
        ("agent_thought_chunk", "\n\n[redacted thinking]"),
        ("agent_message_chunk", "I can't help with that."),
    ]);
}

/// A client that advertised `session.compaction` gets the protocol's entry: no error beside a
/// cancel, which its status says, and no summary when the record has none to open onto.
#[test]
fn a_compaction_entry_says_a_cancel_by_its_status_and_opens_onto_a_summary_only() {
    use meka_base::conversation::{CompactionRecord, CompactionTrigger};
    let state = SharedClientState::default();
    state.record_initialize(
        serde_json::from_value(serde_json::json!({"session": {"compaction": {}}}))
            .expect("capabilities"),
        None,
    );
    let said = |update: SessionUpdate| serde_json::to_value(update).expect("serializes");
    let started = said(frontend::compaction_started_update(
        &state,
        "c1".to_string(),
        CompactionTrigger::Requested,
    ));
    assert_eq!(started["sessionUpdate"], "compaction_update", "{started}");
    assert_eq!(started["status"], "in_progress");
    let canceled = said(frontend::compaction_failed_update(
        &state,
        "c1".to_string(),
        CompactionTrigger::Requested,
        "turn was canceled".to_string(),
        true,
    ));
    assert_eq!(canceled["status"], "cancelled", "{canceled}");
    assert_eq!(canceled.get("error"), None, "{canceled}");
    let failed = said(frontend::compaction_failed_update(
        &state,
        "c1".to_string(),
        CompactionTrigger::Requested,
        "the provider rejected".to_string(),
        false,
    ));
    assert_eq!(failed["status"], "failed", "{failed}");
    assert_eq!(failed["error"], "the provider rejected");
    let record = CompactionRecord {
        written_summary: " ".to_string(),
        ..CompactionRecord::for_test()
    };
    let landed = said(frontend::compacted_update(
        &state,
        "c1".to_string(),
        &record,
        1,
        true,
    ));
    assert_eq!(landed["status"], "completed", "{landed}");
    assert_eq!(landed.get("summary"), None, "{landed}");
}

/// A client without the protocol's entry is never sent one; the compaction is a card under the
/// same id, opened when it begins and titled by the record's headline once it lands, or opened
/// already landed on a replay, which has no record of the start.
#[test]
fn a_client_without_the_compaction_entry_gets_a_card() {
    use meka_base::conversation::{CompactionRecord, CompactionSource, CompactionTrigger};
    let state = SharedClientState::default();
    let said = |update: SessionUpdate| serde_json::to_value(update).expect("serializes");
    let started = said(frontend::compaction_started_update(
        &state,
        "c1".to_string(),
        CompactionTrigger::Requested,
    ));
    assert_eq!(started["sessionUpdate"], "tool_call", "{started}");
    assert_eq!(started["toolCallId"], "c1");
    assert_eq!(started["title"], "Compacting the conversation");
    assert_eq!(started["kind"], "think");
    assert_eq!(started["status"], "in_progress");
    let record = CompactionRecord {
        trigger: CompactionTrigger::Requested,
        source: CompactionSource::Summarizer,
        written_summary: "the summary".to_string(),
        ..CompactionRecord::for_test()
    };
    let landed = said(frontend::compacted_update(
        &state,
        "c1".to_string(),
        &record,
        1,
        true,
    ));
    assert_eq!(landed["sessionUpdate"], "tool_call_update", "{landed}");
    assert_eq!(landed["toolCallId"], "c1");
    assert_eq!(landed["status"], "completed");
    assert_eq!(landed["title"], "The agent compacted the conversation.");
    assert_eq!(
        landed["content"][0]["content"]["text"],
        "Written by the standalone summarizer."
    );
    assert_eq!(landed["content"][1]["content"]["text"], "the summary");
    assert_eq!(landed["rawOutput"]["trigger"], "requested", "{landed}");
    assert_eq!(landed["rawOutput"]["generation"], 1);
    let replayed = said(frontend::compacted_update(
        &state,
        "replayed-1".to_string(),
        &record,
        1,
        false,
    ));
    assert_eq!(replayed["sessionUpdate"], "tool_call", "{replayed}");
    assert_eq!(replayed["kind"], "think");
    assert_eq!(replayed["status"], "completed");
    assert_eq!(replayed["title"], landed["title"]);
    assert_eq!(replayed["content"], landed["content"]);
    let quiet = said(frontend::compacted_update(
        &state,
        "c1".to_string(),
        &CompactionRecord::for_test(),
        1,
        true,
    ));
    assert_eq!(quiet.get("content"), None, "{quiet}");
    let canceled = said(frontend::compaction_failed_update(
        &state,
        "c1".to_string(),
        CompactionTrigger::Requested,
        "turn was canceled".to_string(),
        true,
    ));
    assert_eq!(canceled["sessionUpdate"], "tool_call_update", "{canceled}");
    assert_eq!(canceled["status"], "failed");
    assert_eq!(canceled["content"][0]["content"]["text"], "Interrupted");
    let failed = said(frontend::compaction_failed_update(
        &state,
        "c1".to_string(),
        CompactionTrigger::Requested,
        "the provider rejected".to_string(),
        false,
    ));
    assert_eq!(
        failed["content"][0]["content"]["text"],
        "Compaction failed: the provider rejected"
    );
}

/// A checkpoint's calls follow its compaction in the order it made them, each under the
/// compaction's id and its place, and each with its own result, so a provider that gives one id
/// to every call still gets a card per call; what the checkpoint thought or said is left out.
#[test]
fn a_checkpoint_s_calls_are_cards_of_their_own_in_the_order_made() {
    use meka_base::conversation::{Message, ToolResultContent};
    let call = |name: &str, key: &str| MekaContentBlock::ToolUse {
        id: "call_0".to_string(),
        name: name.to_string(),
        input: serde_json::json!({ key: "notes" }),
        unparsed: None,
        provider_fields: None,
    };
    let result = |text: &str, is_error: bool| MekaContentBlock::ToolResult {
        tool_use_id: "call_0".to_string(),
        content: vec![ToolResultContent::Text {
            text: text.to_string(),
        }],
        is_error,
        display: None,
    };
    let rounds = vec![
        Message {
            role: Role::Assistant,
            content: vec![
                MekaContentBlock::Thinking {
                    parts: vec![meka_base::conversation::ReasoningPart::reasoning("saving")],
                    opaque: None,
                    provider_fields: None,
                },
                MekaContentBlock::Text {
                    text: "noting it".to_string(),
                    provider_fields: None,
                },
                call("memory_read", "name"),
            ],
            provider_fields: None,
        },
        Message {
            role: Role::User,
            content: vec![result("the note", false)],
            provider_fields: None,
        },
        Message {
            role: Role::Assistant,
            content: vec![call("memory_write", "name")],
            provider_fields: None,
        },
        Message {
            role: Role::User,
            content: vec![result("refused", true)],
            provider_fields: None,
        },
        // Two calls of one round under one id, paired with their results by place.
        Message {
            role: Role::Assistant,
            content: vec![call("memory_write", "name"), call("memory_read", "name")],
            provider_fields: None,
        },
        Message {
            role: Role::User,
            content: vec![result("first", false), result("second", false)],
            provider_fields: None,
        },
        Message {
            role: Role::Assistant,
            content: vec![call("memory_write", "name")],
            provider_fields: None,
        },
    ];
    let cwd = SharedCwd::new(PathBuf::from("/"));
    let rounds: Vec<meka_base::conversation::RecordedMessage> = rounds
        .into_iter()
        .map(meka_base::conversation::RecordedMessage::unrecorded)
        .collect();
    let calls: Vec<serde_json::Value> = frontend::checkpoint_calls("c1", &rounds, &cwd)
        .into_iter()
        .map(|call| serde_json::to_value(call).expect("serializes"))
        .collect();
    let said: Vec<(&str, &str, &str)> = calls
        .iter()
        .map(|call| {
            (
                call["toolCallId"].as_str().unwrap_or_default(),
                call["title"].as_str().unwrap_or_default(),
                call["status"].as_str().unwrap_or_default(),
            )
        })
        .collect();
    assert_eq!(
        said,
        [
            ("c1/1", "memory_read notes", "completed"),
            ("c1/2", "memory_write notes", "failed"),
            ("c1/3", "memory_write notes", "completed"),
            ("c1/4", "memory_read notes", "completed"),
            ("c1/5", "memory_write notes", "failed"),
        ],
        "{calls:?}"
    );
    assert_eq!(calls[0]["content"][0]["content"]["text"], "the note");
    assert_eq!(calls[1]["content"][0]["content"]["text"], "refused");
    assert_eq!(calls[2]["content"][0]["content"]["text"], "first");
    assert_eq!(calls[3]["content"][0]["content"]["text"], "second");
    assert_eq!(calls[4].get("content"), None, "{calls:?}");
}

/// A call goes under the provider's id the first time it is seen and under one of its own
/// after, an empty id included; a report goes to the oldest call still running under the id,
/// and once none is, to the newest; a session whose thread the editor already holds never
/// sends a bare provider id, since a card may hold any.
#[test]
fn a_call_is_sent_under_an_id_no_other_card_holds() {
    let mut ids = frontend::CallIds::new(frontend::EditorThread::Empty);
    assert_eq!(ids.open("call_0"), "call_0");
    let second = ids.open("call_0");
    assert!(second.starts_with("call_0#"), "{second}");
    assert_eq!(ids.running("call_0").as_deref(), Some("call_0"));
    assert_eq!(ids.close("call_0"), "call_0");
    assert_eq!(ids.running("call_0").as_deref(), Some(second.as_str()));
    assert_eq!(ids.close("call_0"), second);
    assert_eq!(ids.running("call_0"), None);
    assert_eq!(ids.current("call_0").as_deref(), Some(second.as_str()));
    assert_eq!(ids.close("never_started"), "never_started");

    assert_eq!(ids.open(""), "");
    let blank = ids.open("");
    assert!(!blank.is_empty(), "{blank}");
    assert_eq!(ids.abandon_running(), vec!["".to_string(), blank.clone()]);
    assert_eq!(ids.running(""), None);

    let mut inherited = frontend::CallIds::new(frontend::EditorThread::Inherited);
    let first = inherited.open("toolu_1");
    assert_ne!(
        first, "toolu_1",
        "the editor may hold a card under it already"
    );
    let mut later = frontend::CallIds::new(frontend::EditorThread::Inherited);
    assert_ne!(
        later.open("toolu_1"),
        first,
        "a later frontend mints its own"
    );
}

/// A worker reports on the card of the call that started it, not on one a call under the same
/// provider id left queued: a call refused before its worker started lets go of its card when
/// it ends, one abandoned at the turn's end when the turn ends, and one in the background
/// takes its own while showing its worker on none.
#[test]
fn a_worker_takes_the_card_of_the_call_that_started_it() {
    let mut ids = frontend::CallIds::new(frontend::EditorThread::Empty);
    let refused = ids.open("call_0");
    ids.await_worker("call_0", &refused);
    assert_eq!(ids.close("call_0"), refused);
    let retried = ids.open("call_0");
    assert_ne!(retried, refused);
    ids.await_worker("call_0", &retried);
    assert_eq!(
        ids.worker_card("call_0", true).as_deref(),
        Some(retried.as_str()),
        "not the refused call's card"
    );
    assert_eq!(
        ids.worker_card("call_0", true).as_deref(),
        Some(retried.as_str()),
        "with no card waiting, the call the id names now"
    );

    let abandoned = ids.open("call_1");
    ids.await_worker("call_1", &abandoned);
    ids.abandon_running();
    ids.forget_workers();
    let next = ids.open("call_1");
    ids.await_worker("call_1", &next);
    assert_eq!(
        ids.worker_card("call_1", true).as_deref(),
        Some(next.as_str()),
        "not the abandoned call's card"
    );

    let detached = ids.open("call_2");
    ids.await_worker("call_2", &detached);
    let inline = ids.open("call_2");
    ids.await_worker("call_2", &inline);
    assert_eq!(ids.worker_card("call_2", false), None);
    assert_eq!(
        ids.worker_card("call_2", true).as_deref(),
        Some(inline.as_str()),
        "not the card of the call in the background"
    );
}

/// A recorded change reads as a unified diff whose hunk headers number both sides, the side a
/// line was not numbered on worked out from the hunks before it.
#[test]
fn a_recorded_change_is_a_unified_diff_numbered_on_both_sides() {
    use meka_base::conversation::{Change, ChangeKind, ChangeLine};
    let line = |kind, number, text: &str| ChangeLine {
        kind,
        number,
        text: text.to_string(),
    };
    let change = Change {
        added: 3,
        removed: 1,
        hunks: vec![
            vec![
                line(ChangeKind::Kept, 1, "one"),
                line(ChangeKind::Added, 2, "one and a half"),
                line(ChangeKind::Added, 3, "one and three quarters"),
                line(ChangeKind::Kept, 2, "two"),
            ],
            vec![
                line(ChangeKind::Kept, 9, "nine"),
                line(ChangeKind::Removed, 10, "ten"),
                line(ChangeKind::Added, 12, "ten, again"),
            ],
        ],
    };
    let block = serde_json::to_value(frontend::recorded_change_block(&change)).expect("json");
    assert_eq!(
        block["content"]["text"],
        "```diff\n@@ -1,2 +1,4 @@\n one\n+one and a half\n+one and three quarters\n two\n\
             @@ -9,2 +11,2 @@\n nine\n-ten\n+ten, again\n```"
    );
    let cut = Change {
        added: 5,
        ..change.clone()
    };
    let block = serde_json::to_value(frontend::recorded_change_block(&cut)).expect("json");
    assert!(
        block["content"]["text"]
            .as_str()
            .is_some_and(|text| text.ends_with("```\n… +2 lines")),
        "the lines the record left out are counted, in the screen's words: {block}"
    );
    let created = Change {
        added: 1,
        removed: 0,
        hunks: vec![vec![line(ChangeKind::Added, 1, "new")]],
    };
    let block = serde_json::to_value(frontend::recorded_change_block(&created)).expect("json");
    assert_eq!(
        block["content"]["text"],
        "```diff\n@@ -0,0 +1,1 @@\n+new\n```"
    );
}

/// An ACP prompt of `text` alone, as the slash tests send one.
fn words(text: &str) -> Vec<meka_base::conversation::ContentBlock> {
    vec![meka_base::conversation::ContentBlock::Text {
        text: text.to_string(),
        provider_fields: None,
    }]
}

/// A skill invoked with a file attached among the words takes the whole prompt: the model reads
/// the request with the file where it was attached, then the body, and a history shows the
/// words with the file as its mention.
#[tokio::test]
async fn an_invocation_takes_the_words_and_files_sent_with_it() {
    let temp = tempfile::tempdir().expect("tempdir");
    let skill_dir = temp.path().join("demo");
    std::fs::create_dir_all(&skill_dir).expect("mkdir skill");
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\ndescription: demo skill\n---\nthe method\n",
    )
    .expect("write SKILL.md");
    let cache = SkillCache::for_root(Some(temp.path().to_path_buf()));
    let parts = vec![
        meka_base::conversation::ContentBlock::Text {
            text: "/demo compare ".to_string(),
            provider_fields: None,
        },
        meka_base::conversation::ContentBlock::Resource {
            uri: "file:///a.rs".to_string(),
            name: "a.rs".to_string(),
            text: "<resource uri=\"file:///a.rs\">fn a() {}</resource>".to_string(),
        },
        meka_base::conversation::ContentBlock::Text {
            text: " with the old one".to_string(),
            provider_fields: None,
        },
    ];
    let Some(meka_base::conversation::ContentBlock::Invocation {
        directive, text, ..
    }) = slash_to_invocation(&parts, &cache).await.expect("ok")
    else {
        panic!("a known skill is an invocation");
    };
    assert_eq!(directive, "compare @a.rs with the old one");
    let request = text.find("with the old one").expect("the request");
    assert!(
        text.find("fn a() {}").expect("the file") < request,
        "{text}"
    );
    assert!(
        request < text.find("the method").expect("the body"),
        "{text}"
    );

    // Two text blocks side by side are two lines, as the prompt's joined words read them.
    let split = vec![
        meka_base::conversation::ContentBlock::Text {
            text: "/demo fix".to_string(),
            provider_fields: None,
        },
        meka_base::conversation::ContentBlock::Text {
            text: "this".to_string(),
            provider_fields: None,
        },
    ];
    let Some(meka_base::conversation::ContentBlock::Invocation { directive, .. }) =
        slash_to_invocation(&split, &cache).await.expect("ok")
    else {
        panic!("a known skill is an invocation");
    };
    assert_eq!(directive, "fix\nthis");
}

/// A local command followed by words is prose for the model, not a skill that is missing.
#[tokio::test]
async fn a_local_command_with_words_after_it_reaches_the_model() {
    let cache = SkillCache::for_root(None);
    let out = slash_to_invocation(&words("/usage looks wrong, why?"), &cache)
        .await
        .expect("pass-through");
    assert_eq!(out, None);
}

#[tokio::test]
async fn slash_to_invocation_passes_through_non_slash() {
    let cache = SkillCache::for_root(None);
    let out = slash_to_invocation(&words("just a normal prompt"), &cache)
        .await
        .expect("ok");
    assert_eq!(out, None);
}

#[tokio::test]
async fn slash_to_invocation_passes_through_paste_shaped_input() {
    // A pasted path like `/etc/hosts is a config file` has an invalid skill-name first token
    // (slash inside the name), so the helper must NOT touch it.
    let cache = SkillCache::for_root(None);
    let out = slash_to_invocation(&words("/etc/hosts is the config file"), &cache)
        .await
        .expect("pass-through");
    assert_eq!(out, None);
}

#[tokio::test]
async fn slash_to_invocation_passes_through_double_slash_comment() {
    // `//foo` parses as name="/foo", which is invalid; pass through.
    let cache = SkillCache::for_root(None);
    let out = slash_to_invocation(&words("//comment line"), &cache)
        .await
        .expect("pass-through");
    assert_eq!(out, None);
}

#[tokio::test]
async fn slash_to_invocation_unknown_but_valid_name_errors() {
    // A clean `/<name>` shape with a syntactically valid skill name that isn't installed:
    // error, since the only realistic source of this shape is a typo'd palette pick.
    let cache = SkillCache::for_root(None);
    let err = slash_to_invocation(&words("/nonexistent"), &cache)
        .await
        .expect_err("should error");
    assert!(
        matches!(err, SlashInvocationError::SkillNotFound(ref reason)
            if reason == "no skill named 'nonexistent'"),
        "an absent name reads as absent, not as an unreadable file: {err}"
    );
}

/// `/name` for a skill whose `SKILL.md` will not parse reports the file, not "unknown skill".
///
/// This is a person typing a name they know exists, so answering that it does not sends them
/// looking for something they already have.
#[tokio::test]
async fn slash_to_invocation_reports_a_broken_skill_as_broken() {
    let temp = tempfile::tempdir().expect("tempdir");
    let skill_dir = temp.path().join("wrecked");
    std::fs::create_dir_all(&skill_dir).expect("mkdir skill");
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: wrecked\ndescription: [unclosed\n---\nbody\n",
    )
    .expect("write skill");
    let cache = SkillCache::for_root(Some(temp.path().to_path_buf()));

    let err = slash_to_invocation(&words("/wrecked"), &cache)
        .await
        .expect_err("should error");
    let message = err.to_string();
    assert!(
        message.contains("failed to load"),
        "a file that is right there is not an unknown skill: {message}"
    );
    assert!(message.contains("frontmatter"), "{message}");
}

/// A known skill becomes an invocation: the words typed with it kept apart as its directive,
/// and the text the model reads leading with them, then the body under its header.
#[tokio::test]
async fn slash_to_invocation_known_skill_composes_body() {
    // Drop a SKILL.md under a tempdir, point a fresh cache at it.
    let temp = tempfile::tempdir().expect("tempdir");
    let skill_dir = temp.path().join("demo");
    std::fs::create_dir_all(&skill_dir).expect("mkdir skill");
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\ndescription: demo skill\n---\nrun ls in scripts/\n",
    )
    .expect("write SKILL.md");

    let cache = SkillCache::for_root(Some(temp.path().to_path_buf()));
    let out = slash_to_invocation(&words("/demo only fetch UK news"), &cache)
        .await
        .expect("ok");
    let Some(meka_base::conversation::ContentBlock::Invocation {
        kind,
        name,
        directive,
        text,
    }) = out
    else {
        panic!("a known skill is an invocation: {out:?}");
    };
    assert_eq!(kind, meka_base::conversation::InvocationKind::Skill);
    assert_eq!(name, "demo");
    assert_eq!(directive, "only fetch UK news");
    assert!(
        text.starts_with("only fetch UK news\n\n"),
        "extra context must lead: {text}"
    );
    assert!(
        text.contains("run ls in scripts/"),
        "body must be passed through verbatim: {text}"
    );
    assert!(
        text.contains("Base directory for this skill"),
        "skill_context_header must be present: {text}"
    );
}

#[tokio::test]
async fn slash_to_invocation_known_skill_no_extra() {
    let temp = tempfile::tempdir().expect("tempdir");
    let skill_dir = temp.path().join("ping");
    std::fs::create_dir_all(&skill_dir).expect("mkdir");
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\ndescription: ping\n---\npong\n",
    )
    .expect("write");

    let cache = SkillCache::for_root(Some(temp.path().to_path_buf()));
    let out = slash_to_invocation(&words("/ping"), &cache)
        .await
        .expect("ok");
    let Some(meka_base::conversation::ContentBlock::Invocation {
        directive, text, ..
    }) = out
    else {
        panic!("a known skill is an invocation: {out:?}");
    };
    // No `extra\n\n` prefix when the user passed only the skill name; the body stands alone.
    assert_eq!(directive, "");
    assert!(
        !text.starts_with("\n\n"),
        "bare /skill must not have a leading newline: {text:?}"
    );
    assert!(text.contains("pong"));
}

#[test]
fn shared_client_state_round_trip() {
    let shared = SharedClientState::default();
    // Default snapshot has every capability false and no client identity recorded.
    let initial = shared.capabilities();
    assert!(!initial.fs.read_text_file);
    assert!(!initial.fs.write_text_file);
    assert!(!initial.terminal);
    assert!(shared.client_info().is_none());

    let updated_caps = ClientCapabilities::new()
        .fs(
            agent_client_protocol::v1::schema::FileSystemCapabilities::new()
                .read_text_file(true)
                .write_text_file(true),
        )
        .terminal(true);
    let updated_info = Implementation::new("test-editor", "9.9.9");
    shared.record_initialize(updated_caps, Some(updated_info));

    let after_caps = shared.capabilities();
    assert!(after_caps.fs.read_text_file);
    assert!(after_caps.fs.write_text_file);
    assert!(after_caps.terminal);
    let after_info = shared.client_info().expect("info present");
    assert_eq!(after_info.name, "test-editor");
    assert_eq!(after_info.version, "9.9.9");
}

#[test]
fn describe_client_formats_known_and_unknown() {
    assert_eq!(describe_client(None), "<unknown> <unknown>");
    let info = Implementation::new("zed", "0.999.0");
    assert_eq!(describe_client(Some(&info)), "zed 0.999.0");
}
