//! Conversion between MCP's elicitation payloads and ACP's typed elicitation surface.
//!
//! MCP hands us a server-authored JSON Schema as a raw [`serde_json::Value`]; ACP wants a typed
//! [`ElicitationSchema`] built from a closed set of property kinds. The two line up well because
//! MCP restricts elicitation schemas to flat objects of primitives, which is very nearly ACP's
//! property set -- but the mapping is partial by construction, so [`to_acp_request`] returns
//! `None` for anything it cannot express rather than sending a form the client can't render.
//!
//! Both functions here are pure, which is the point of the module: the risk in this feature is the
//! schema translation, and it is testable without a live connection.

use agent_client_protocol::v1::schema::{
    BooleanPropertySchema, CreateElicitationRequest, ElicitationAcceptAction, ElicitationAction,
    ElicitationContentValue, ElicitationFormMode, ElicitationId, ElicitationMode,
    ElicitationPropertySchema, ElicitationSchema, ElicitationSessionScope, ElicitationUrlMode,
    IntegerPropertySchema, MultiSelectPropertySchema, NumberPropertySchema, SessionId,
    StringPropertySchema,
};
use meka_base::frontend::{ElicitationKind, ElicitationPrompt, ElicitationResponse};

/// Build the ACP request for an MCP elicitation, or `None` when the server's schema uses something
/// ACP has no property kind for (a nested object, a tuple array, an untyped field).
///
/// Failing closed matters here: a form the client cannot render is a prompt that never resolves,
/// and the MCP call is blocked on the answer. The caller declines instead, which the server can act
/// on.
pub(super) fn to_acp_request(
    prompt: &ElicitationPrompt,
    session_id: &SessionId,
) -> Option<CreateElicitationRequest> {
    let scope = ElicitationSessionScope::new(session_id.clone());
    let mode: ElicitationMode = match &prompt.kind {
        ElicitationKind::Url { url } => {
            // The id correlates the request with a later resolution; ACP requires one and MCP has
            // no equivalent to carry through, so it is generated per request.
            ElicitationUrlMode::new(
                scope,
                ElicitationId::new(uuid::Uuid::new_v4().to_string()),
                url,
            )
            .into()
        }
        ElicitationKind::Form { schema } => {
            ElicitationFormMode::new(scope, to_acp_schema(schema)?).into()
        }
    };
    // ACP has no field for who asks, and an editor shows the message as the agent's own.
    Some(CreateElicitationRequest::new(
        mode,
        prompt.attributed_message(),
    ))
}

/// Translate the user's answer back into the shape the MCP handler returns to the server.
pub(super) fn from_acp_action(action: ElicitationAction) -> ElicitationResponse {
    match action {
        ElicitationAction::Accept(accept) => ElicitationResponse::Accept {
            content: accept_content(accept),
        },
        ElicitationAction::Decline => ElicitationResponse::Decline,
        ElicitationAction::Cancel => ElicitationResponse::Cancel,
        // `ElicitationAction` is explicitly future-compatible, so an unknown action is one this
        // build has never heard of. Declining is the only answer that can't be wrong.
        _ => ElicitationResponse::Decline,
    }
}

fn accept_content(accept: ElicitationAcceptAction) -> Option<serde_json::Value> {
    let content = accept.content?;
    let fields: serde_json::Map<String, serde_json::Value> = content
        .into_iter()
        .map(|(name, value)| (name, content_value_to_json(value)))
        .collect();
    Some(serde_json::Value::Object(fields))
}

fn content_value_to_json(value: ElicitationContentValue) -> serde_json::Value {
    match value {
        ElicitationContentValue::String(text) => serde_json::Value::String(text),
        ElicitationContentValue::Integer(number) => serde_json::Value::from(number),
        ElicitationContentValue::Number(number) => serde_json::Value::from(number),
        ElicitationContentValue::Boolean(flag) => serde_json::Value::Bool(flag),
        ElicitationContentValue::StringArray(items) => {
            serde_json::Value::Array(items.into_iter().map(serde_json::Value::String).collect())
        }
        // Same reasoning as `from_acp_action`: an unknown value kind can't be faithfully
        // represented, and guessing would hand the server a wrong answer. Null at least lets the
        // server's own validation reject the field rather than acting on a fabricated value; the
        // warning is what makes the omission diagnosable when a client starts sending one.
        other => {
            tracing::warn!(
                "elicitation reply contained a value kind this build cannot represent, sending \
                 null for that field: {other:?}"
            );
            serde_json::Value::Null
        }
    }
}

/// Convert a server's JSON Schema into ACP's typed form schema. `None` when the schema is not a
/// flat object, or when any property uses a kind ACP has no equivalent for.
fn to_acp_schema(schema: &serde_json::Value) -> Option<ElicitationSchema> {
    if schema.get("type").and_then(|t| t.as_str()) != Some("object") {
        return None;
    }
    let properties = schema.get("properties")?.as_object()?;
    let required: Vec<&str> = schema
        .get("required")
        .and_then(|r| r.as_array())
        .map(|values| values.iter().filter_map(|v| v.as_str()).collect())
        .unwrap_or_default();

    let mut acp_schema = ElicitationSchema::new();
    if let Some(title) = schema.get("title").and_then(|t| t.as_str()) {
        acp_schema = acp_schema.title(title.to_string());
    }
    if let Some(description) = schema.get("description").and_then(|d| d.as_str()) {
        acp_schema = acp_schema.description(description.to_string());
    }
    for (name, property) in properties {
        // `property` sets the map entry and the required list together, so the two can't drift.
        acp_schema = acp_schema.property(
            name.clone(),
            to_acp_property(property)?,
            required.contains(&name.as_str()),
        );
    }
    Some(acp_schema)
}

fn to_acp_property(property: &serde_json::Value) -> Option<ElicitationPropertySchema> {
    let title = property.get("title").and_then(|t| t.as_str());
    let description = property.get("description").and_then(|d| d.as_str());

    // Only the constraints that are unambiguously 1:1 are carried. `format` is a typed ACP enum
    // whose members don't map cleanly onto arbitrary JSON Schema format strings, so it is dropped
    // rather than guessed at; the field is still collected, just without that hint.
    match property.get("type").and_then(|t| t.as_str())? {
        "string" => {
            let mut schema = StringPropertySchema::new();
            schema.title = title.map(str::to_string);
            schema.description = description.map(str::to_string);
            schema.default = property
                .get("default")
                .and_then(|d| d.as_str())
                .map(str::to_string);
            schema.min_length = property.get("minLength").and_then(json_u32);
            schema.max_length = property.get("maxLength").and_then(json_u32);
            schema.pattern = property
                .get("pattern")
                .and_then(|p| p.as_str())
                .map(str::to_string);
            schema.enum_values = property.get("enum").and_then(string_array);
            Some(schema.into())
        }
        "integer" => {
            let mut schema = IntegerPropertySchema::new();
            schema.title = title.map(str::to_string);
            schema.description = description.map(str::to_string);
            schema.default = property.get("default").and_then(|d| d.as_i64());
            schema.minimum = property.get("minimum").and_then(|m| m.as_i64());
            schema.maximum = property.get("maximum").and_then(|m| m.as_i64());
            Some(schema.into())
        }
        "number" => {
            let mut schema = NumberPropertySchema::new();
            schema.title = title.map(str::to_string);
            schema.description = description.map(str::to_string);
            schema.default = property.get("default").and_then(|d| d.as_f64());
            schema.minimum = property.get("minimum").and_then(|m| m.as_f64());
            schema.maximum = property.get("maximum").and_then(|m| m.as_f64());
            Some(schema.into())
        }
        "boolean" => {
            let mut schema = BooleanPropertySchema::new();
            schema.title = title.map(str::to_string);
            schema.description = description.map(str::to_string);
            schema.default = property.get("default").and_then(|d| d.as_bool());
            Some(schema.into())
        }
        // ACP's only array shape is a multi-select over a fixed set of strings, so an array without
        // `items.enum` has no representation.
        "array" => {
            let values = property.get("items")?.get("enum").and_then(string_array)?;
            let mut schema = MultiSelectPropertySchema::new(values);
            schema.title = title.map(str::to_string);
            schema.description = description.map(str::to_string);
            schema.min_items = property.get("minItems").and_then(|m| m.as_u64());
            schema.max_items = property.get("maxItems").and_then(|m| m.as_u64());
            schema.default = property.get("default").and_then(string_array);
            Some(schema.into())
        }
        _ => None,
    }
}

fn json_u32(value: &serde_json::Value) -> Option<u32> {
    u32::try_from(value.as_u64()?).ok()
}

fn string_array(value: &serde_json::Value) -> Option<Vec<String>> {
    let values = value.as_array()?;
    // A partially-string array would silently lose members, which for an enum means offering the
    // user fewer choices than the server allows.
    values
        .iter()
        .map(|v| v.as_str().map(str::to_string))
        .collect()
}

#[cfg(test)]
mod tests;
