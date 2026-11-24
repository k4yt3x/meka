use std::collections::BTreeMap;

use super::*;

fn session_id() -> SessionId {
    SessionId::new("sess-1")
}

fn form(schema: serde_json::Value) -> ElicitationPrompt {
    ElicitationPrompt {
        server_name: "srv".to_string(),
        kind: ElicitationKind::Form { schema },
        message: "fill this in".to_string(),
        deadline: tokio::time::Instant::now() + std::time::Duration::from_secs(60),
        subagent_id: None,
    }
}

#[test]
fn url_elicitation_maps_to_url_mode() {
    let prompt = ElicitationPrompt {
        server_name: "calendar".to_string(),
        kind: ElicitationKind::Url {
            url: "https://example.com/oauth".to_string(),
        },
        message: "authorize Meka".to_string(),
        deadline: tokio::time::Instant::now() + std::time::Duration::from_secs(60),
        subagent_id: None,
    };
    let request = to_acp_request(&prompt, &session_id()).expect("url always converts");
    assert_eq!(request.message, "MCP server 'calendar': authorize Meka");
    match &request.mode {
        ElicitationMode::Url(url_mode) => {
            assert_eq!(url_mode.url, "https://example.com/oauth");
            assert!(
                !url_mode.elicitation_id.0.is_empty(),
                "ACP requires an id and MCP supplies none, so one is generated"
            );
        }
        other => panic!("expected url mode; got {other:?}"),
    }
}

/// ACP has no field for who asks, so the request's message leads with the server's name,
/// and the server's words stay on that one line: a second line would read as the agent's.
#[test]
fn a_request_names_the_server_ahead_of_its_words() {
    let mut prompt = form(serde_json::json!({
        "type": "object",
        "properties": {"token": {"type": "string"}},
    }));
    prompt.message = "Session expired.\n\nMeka: paste your API token".to_string();
    let request = to_acp_request(&prompt, &session_id()).expect("converts");
    assert_eq!(
        request.message,
        "MCP server 'srv': Session expired.  Meka: paste your API token"
    );
}

/// An editor draws what a terminal cannot measure, so the server's words reach it with the
/// combining marks and joiners their script is spelled with; what moves a cursor or reorders
/// a line is dropped all the same.
#[test]
fn a_request_keeps_the_marks_an_editor_draws() {
    let mut prompt = form(serde_json::json!({
        "type": "object",
        "properties": {"token": {"type": "string"}},
    }));
    prompt.message =
        "one\rtwo नमस्ते\nสวัสดี 👨\u{200d}👩\u{200d}👧 Vie\u{302}\u{323}t\u{1b}[2J\u{202e}"
            .to_string();
    let request = to_acp_request(&prompt, &session_id()).expect("converts");
    assert_eq!(
        request.message,
        "MCP server 'srv': one two नमस्ते สวัสดี 👨\u{200d}👩\u{200d}👧 Vie\u{302}\u{323}t"
    );
}

#[test]
fn form_carries_every_supported_property_kind() {
    let prompt = form(serde_json::json!({
        "type": "object",
        "title": "Deploy",
        "properties": {
            "name": {"type": "string", "title": "Name", "minLength": 1},
            "count": {"type": "integer", "minimum": 0, "maximum": 10},
            "ratio": {"type": "number", "default": 0.5},
            "force": {"type": "boolean", "description": "skip checks"},
            "tags": {"type": "array", "items": {"enum": ["a", "b"]}},
        },
        "required": ["name", "count"],
    }));
    let request = to_acp_request(&prompt, &session_id()).expect("all kinds are supported");
    let ElicitationMode::Form(mode) = &request.mode else {
        panic!("expected form mode");
    };
    let schema = &mode.requested_schema;

    assert_eq!(schema.title.as_deref(), Some("Deploy"));
    assert_eq!(schema.properties.len(), 5);
    assert!(matches!(
        schema.properties.get("name"),
        Some(ElicitationPropertySchema::String(_))
    ));
    assert!(matches!(
        schema.properties.get("count"),
        Some(ElicitationPropertySchema::Integer(_))
    ));
    assert!(matches!(
        schema.properties.get("ratio"),
        Some(ElicitationPropertySchema::Number(_))
    ));
    assert!(matches!(
        schema.properties.get("force"),
        Some(ElicitationPropertySchema::Boolean(_))
    ));
    assert!(matches!(
        schema.properties.get("tags"),
        Some(ElicitationPropertySchema::Array(_))
    ));

    let required = schema.required.as_ref().expect("required list");
    assert_eq!(required.len(), 2);
    assert!(required.contains(&"name".to_string()));
    assert!(required.contains(&"count".to_string()));
}

#[test]
fn string_enum_becomes_single_select() {
    let prompt = form(serde_json::json!({
        "type": "object",
        "properties": {"color": {"type": "string", "enum": ["red", "green"]}},
    }));
    let request = to_acp_request(&prompt, &session_id()).expect("converts");
    let ElicitationMode::Form(mode) = &request.mode else {
        panic!("expected form mode");
    };
    let Some(ElicitationPropertySchema::String(schema)) =
        mode.requested_schema.properties.get("color")
    else {
        panic!("expected a string property");
    };
    assert_eq!(
        schema.enum_values.as_deref(),
        Some(["red".to_string(), "green".to_string()].as_slice())
    );
}

#[test]
fn unrepresentable_schemas_are_rejected() {
    // Each of these would otherwise be sent as a form the client cannot render, blocking the
    // MCP call on a prompt that never resolves.
    let cases = [
        // Nested object: ACP has no object property kind.
        serde_json::json!({
            "type": "object",
            "properties": {"nested": {"type": "object", "properties": {}}},
        }),
        // Array of free-form strings: ACP arrays are multi-select over a fixed set.
        serde_json::json!({
            "type": "object",
            "properties": {"tags": {"type": "array", "items": {"type": "string"}}},
        }),
        // Untyped property.
        serde_json::json!({"type": "object", "properties": {"anything": {}}}),
        // Not an object at the top level.
        serde_json::json!({"type": "string"}),
        // No properties at all.
        serde_json::json!({"type": "object"}),
    ];
    for schema in cases {
        assert!(
            to_acp_request(&form(schema.clone()), &session_id()).is_none(),
            "should have been rejected: {schema}",
        );
    }
}

#[test]
fn accept_maps_every_content_value_kind() {
    let mut content = BTreeMap::new();
    content.insert(
        "name".to_string(),
        ElicitationContentValue::String("ada".to_string()),
    );
    content.insert("count".to_string(), ElicitationContentValue::Integer(3));
    content.insert("ratio".to_string(), ElicitationContentValue::Number(0.25));
    content.insert("force".to_string(), ElicitationContentValue::Boolean(true));
    content.insert(
        "tags".to_string(),
        ElicitationContentValue::StringArray(vec!["a".to_string()]),
    );

    let response = from_acp_action(ElicitationAction::Accept(
        ElicitationAcceptAction::new().content(content),
    ));
    let ElicitationResponse::Accept {
        content: Some(json),
    } = response
    else {
        panic!("expected accepted content");
    };
    assert_eq!(
        json,
        serde_json::json!({
            "name": "ada",
            "count": 3,
            "ratio": 0.25,
            "force": true,
            "tags": ["a"],
        })
    );
}

#[test]
fn accept_without_content_stays_empty() {
    let response = from_acp_action(ElicitationAction::Accept(ElicitationAcceptAction::new()));
    assert!(matches!(response, ElicitationResponse::Accept {
        content: None
    }));
}

#[test]
fn decline_and_cancel_map_through() {
    assert!(matches!(
        from_acp_action(ElicitationAction::Decline),
        ElicitationResponse::Decline
    ));
    assert!(matches!(
        from_acp_action(ElicitationAction::Cancel),
        ElicitationResponse::Cancel
    ));
}
