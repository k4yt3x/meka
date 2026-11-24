use super::*;

/// A call in the background still names itself to the server, and shows its progress under no
/// call, its own having returned.
#[test]
fn a_call_in_the_background_names_itself_but_shows_no_progress() {
    let mut context = ToolContext::for_test(tokio_util::sync::CancellationToken::new());
    context.tool_call_id = Some("call-1".to_string());
    let inline = call_context(context.clone());
    assert_eq!(
        (
            inline.tool_call_id.as_deref(),
            inline.live_call_id.as_deref()
        ),
        (Some("call-1"), Some("call-1"))
    );
    context.task_id = Some("7f3a1c22".to_string());
    let detached = call_context(context);
    assert_eq!(
        (detached.tool_call_id.as_deref(), detached.live_call_id),
        (Some("call-1"), None)
    );
}

/// A server's structured output reaches callers as data, not only as rendered prose.
///
/// The fenced block is what the model reads and is presentational, so a schedule's gate
/// predicate has to take the field: parsing the block back out would make a format string a
/// wire format between two parts of Meka. Both halves are asserted so neither can quietly
/// stop happening.
#[test]
fn structured_content_is_carried_as_data_and_still_rendered_for_the_model() {
    let structured = serde_json::json!({ "chats": [{ "id": "a" }], "checked_at": "now" });
    let mut result = rmcp::model::CallToolResult::success(vec![rmcp::model::ContentBlock::text(
        "1 unseen chat",
    )]);
    result.structured_content = Some(structured.clone());

    let output = tool_output_from_result(&result, "mcp_bridge_unseen".to_string());

    assert_eq!(
        output.structured.as_ref(),
        Some(&structured),
        "a predicate must reach the value without parsing the rendering"
    );
    let rendered = output
        .content
        .iter()
        .filter_map(|block| match block {
            meka_base::conversation::ToolResultContent::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<String>();
    assert!(
        rendered.contains("**Structured content:**") && rendered.contains("\"chats\""),
        "the model still sees the fenced block: {rendered}"
    );
}

/// The specification asks a server that returns `structuredContent` to return the same JSON
/// in a text block, and the model is sent it once; a structure no text block states is still
/// rendered, as above.
#[test]
fn structured_content_a_text_block_states_is_not_rendered_again() {
    let structured = serde_json::json!({ "chats": [{ "id": "a" }], "checked_at": "now" });
    let mut result = rmcp::model::CallToolResult::success(vec![rmcp::model::ContentBlock::text(
        serde_json::to_string_pretty(&structured).expect("json"),
    )]);
    result.structured_content = Some(structured.clone());

    let output = tool_output_from_result(&result, "mcp_bridge_unseen".to_string());

    let rendered = output
        .content
        .iter()
        .filter_map(|block| match block {
            meka_base::conversation::ToolResultContent::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<String>();
    assert!(!rendered.contains("Structured content"), "{rendered}");
    assert_eq!(rendered.matches("checked_at").count(), 1, "{rendered}");
    assert_eq!(output.structured.as_ref(), Some(&structured));
}

/// The common case: a server that sends only text leaves `structured` empty rather than
/// inventing a value, so a pointer predicate knows to fall back to parsing the text itself.
#[test]
fn a_text_only_result_carries_no_structured_value() {
    let result = rmcp::model::CallToolResult::success(vec![rmcp::model::ContentBlock::text(
        "{\"chats\": []}",
    )]);

    let output = tool_output_from_result(&result, "mcp_bridge_unseen".to_string());

    assert!(output.structured.is_none());
}

/// A remote server sees the model's arguments and nothing of Meka's.
///
/// `scratchpad` and `background` are accepted on every MCP tool and consumed here, so no server
/// declares them and a server validating its schema strictly rejects the call over one. A
/// server that declares either name itself owns it, and the value the model sent must reach
/// the server: `offer_background` leaves the server's parameter in the schema the model reads,
/// so stripping it here would make the call arrive missing a required argument.
#[test]
fn a_parameter_the_server_declares_is_forwarded_not_stripped() {
    let schema = serde_json::json!({
        "type": "object",
        "properties": { "prompt": {}, "background": { "type": "string" } }
    });
    let arguments = forwarded_arguments(
        &serde_json::json!({
            "prompt": "a cat",
            "background": "transparent",
            "scratchpad": "out",
        }),
        &schema,
    )
    .expect("an object of arguments");

    assert_eq!(
        arguments.get("background").and_then(|v| v.as_str()),
        Some("transparent"),
        "the server declared `background`, so it is the server's parameter"
    );
    assert!(
        !arguments.contains_key("scratchpad"),
        "`scratchpad` is still Meka's here, and is still stripped"
    );
}

#[test]
fn meka_only_parameters_are_not_forwarded_to_the_server() {
    let arguments = forwarded_arguments(
        &serde_json::json!({
            "query": "rust",
            "limit": 10,
            "scratchpad": "results",
            "background": true,
        }),
        // A schema declaring neither name: the ordinary case, where both are Meka's.
        &serde_json::json!({"type": "object", "properties": {"query": {}, "limit": {}}}),
    )
    .expect("an object of arguments");

    assert!(!arguments.contains_key("scratchpad"));
    assert!(!arguments.contains_key("background"));
    assert_eq!(arguments.get("query"), Some(&serde_json::json!("rust")));
    assert_eq!(arguments.get("limit"), Some(&serde_json::json!(10)));
}

/// A tool taking no arguments still sends `{}` rather than nothing, and a non-object input is
/// passed through as "no arguments" the way it always was.
#[test]
fn stripping_leaves_an_argumentless_call_intact() {
    assert_eq!(
        forwarded_arguments(&serde_json::json!({}), &serde_json::json!({})),
        Some(serde_json::Map::new()),
    );
    assert_eq!(
        forwarded_arguments(&serde_json::Value::Null, &serde_json::json!({})),
        None
    );
}
