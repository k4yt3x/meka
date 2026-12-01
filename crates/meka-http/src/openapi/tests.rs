use super::*;

/// Every operation says who may call it and admits it can fail. A route is behind the bearer
/// scheme with at least one scope named, or it is a health probe under `/v1/health`; and every
/// route lists 500, because the problem-detail pipeline can produce one anywhere. The scopes a
/// handler takes through `Scoped` are what the document has to say, or the document lies.
#[test]
fn every_operation_names_its_scopes_and_lists_500() {
    let document = ApiDoc::openapi();
    let mut problems = Vec::new();
    for (path, item) in &document.paths.paths {
        let operations = [
            ("get", &item.get),
            ("put", &item.put),
            ("post", &item.post),
            ("delete", &item.delete),
            ("patch", &item.patch),
        ];
        for (method, operation) in operations {
            let Some(operation) = operation else {
                continue;
            };
            let label = format!("{method} {path}");
            // Serialized rather than read through the struct, whose fields are private: a
            // requirement renders as `{"bearerAuth": ["sessions:w"]}`.
            let security = serde_json::to_value(&operation.security).expect("security serializes");
            let scopes: Vec<&serde_json::Value> = security
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|requirement| requirement.as_object())
                .flat_map(|requirement| requirement.values())
                .filter_map(|listed| listed.as_array())
                .flatten()
                .collect();
            if !path.starts_with("/v1/health") && scopes.is_empty() {
                problems.push(format!("{label} names no scope"));
            }
            if !operation.responses.responses.contains_key("500") {
                problems.push(format!("{label} does not list 500"));
            }
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

/// A route any read scope opens lists each scope as a requirement of its own: one requirement
/// naming them all would say a caller needs every one of them.
#[test]
fn a_route_any_read_scope_opens_lists_each_as_an_alternative() {
    let document = ApiDoc::openapi();
    let info = document
        .paths
        .paths
        .get("/v1/info")
        .and_then(|item| item.get.as_ref())
        .expect("GET /v1/info");
    let security = serde_json::to_value(&info.security).expect("security serializes");
    let requirements = security.as_array().expect("requirements");
    assert_eq!(requirements.len(), 6, "{security}");
    assert!(
        requirements
            .iter()
            .all(|requirement| requirement["bearerAuth"]
                .as_array()
                .is_some_and(|scopes| scopes.len() == 1)),
        "{security}"
    );
}

/// Once the server has begun shutting down, a write that reaches a session or the installation,
/// and a read that holds a session while it answers, can be answered `503`: each such operation
/// lists it, and a plain read lists none it cannot give.
#[test]
fn an_operation_that_reaches_the_runtime_lists_the_shutdown_s_503() {
    let document = ApiDoc::openapi();
    let listed = |path: &str, method: &str| {
        let item = document.paths.paths.get(path).expect(path);
        let operation = match method {
            "get" => item.get.as_ref(),
            "post" => item.post.as_ref(),
            "patch" => item.patch.as_ref(),
            "delete" => item.delete.as_ref(),
            _ => item.put.as_ref(),
        };
        operation
            .unwrap_or_else(|| panic!("{method} {path}"))
            .responses
            .responses
            .contains_key("503")
    };
    for (path, method) in [
        ("/v1/sessions", "post"),
        ("/v1/sessions/{id}", "patch"),
        ("/v1/sessions/{id}", "delete"),
        ("/v1/sessions/{id}/fork", "post"),
        ("/v1/sessions/{id}/rewind", "post"),
        ("/v1/sessions/{id}/compact", "post"),
        ("/v1/sessions/{id}/inbox", "post"),
        ("/v1/sessions/{id}/turns", "post"),
        ("/v1/sessions/{id}/export", "get"),
        ("/v1/sessions/{id}/feed", "get"),
        ("/v1/profiles/{name}", "patch"),
        ("/v1/accounts", "post"),
        ("/v1/config/reload", "post"),
    ] {
        assert!(listed(path, method), "{method} {path} lists no 503");
    }
    for (path, method) in [
        ("/v1/sessions", "get"),
        ("/v1/sessions/{id}", "get"),
        ("/v1/sessions/{id}/history", "get"),
        ("/v1/info", "get"),
        ("/v1/skills/{name}", "put"),
    ] {
        assert!(
            !listed(path, method),
            "{method} {path} lists a 503 it cannot give"
        );
    }
}
