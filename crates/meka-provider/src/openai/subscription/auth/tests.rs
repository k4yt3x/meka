use super::*;

/// Build a synthesized JWT-shape string from a payload JSON object. Header and signature are
/// placeholders; `decode_jwt_payload` only reads the middle segment, so the others just need
/// to be non-empty.
fn make_jwt(payload: serde_json::Value) -> String {
    let header = URL_SAFE_NO_PAD.encode(b"{\"alg\":\"none\"}");
    let payload = URL_SAFE_NO_PAD.encode(payload.to_string().as_bytes());
    let signature = URL_SAFE_NO_PAD.encode(b"signature");
    format!("{header}.{payload}.{signature}")
}

#[test]
fn extract_account_id_namespaced_claim() {
    let jwt = make_jwt(serde_json::json!({
        "sub": "user-1",
        "https://api.openai.com/auth": {
            "chatgpt_account_id": "workspace-abc",
            "chatgpt_user_id": "user-xyz"
        }
    }));
    assert_eq!(
        extract_account_id(&jwt).unwrap().as_deref(),
        Some("workspace-abc")
    );
}

#[test]
fn extract_account_id_missing_claim() {
    let jwt = make_jwt(serde_json::json!({
        "sub": "user-1",
        "https://api.openai.com/auth": {
            "chatgpt_user_id": "user-xyz"
        }
    }));
    assert!(extract_account_id(&jwt).unwrap().is_none());
}

#[test]
fn extract_account_id_no_auth_namespace() {
    let jwt = make_jwt(serde_json::json!({"sub": "user-1"}));
    assert!(extract_account_id(&jwt).unwrap().is_none());
}

#[test]
fn extract_account_id_malformed_jwt_two_parts() {
    let result = extract_account_id("only.two");
    assert!(matches!(result, Err(MekaError::Provider(_))));
}

#[test]
fn extract_account_id_malformed_jwt_empty_parts() {
    let result = extract_account_id("..");
    assert!(matches!(result, Err(MekaError::Provider(_))));
}

#[test]
fn extract_account_id_invalid_base64() {
    let result = extract_account_id("aaa.!!!.bbb");
    assert!(matches!(result, Err(MekaError::Provider(_))));
}

#[test]
fn extract_account_id_invalid_json() {
    let header = URL_SAFE_NO_PAD.encode(b"{}");
    let payload = URL_SAFE_NO_PAD.encode(b"not json");
    let signature = URL_SAFE_NO_PAD.encode(b"sig");
    let jwt = format!("{header}.{payload}.{signature}");
    let result = extract_account_id(&jwt);
    assert!(matches!(result, Err(MekaError::Provider(_))));
}

#[test]
fn extract_expiration_seconds_present() {
    let jwt = make_jwt(serde_json::json!({"exp": 1_700_000_000}));
    assert_eq!(
        extract_expiration_seconds(&jwt).unwrap(),
        Some(1_700_000_000)
    );
}

#[test]
fn extract_expiration_seconds_absent() {
    let jwt = make_jwt(serde_json::json!({"sub": "user"}));
    assert!(extract_expiration_seconds(&jwt).unwrap().is_none());
}

#[test]
fn extract_account_id_alongside_other_claims() {
    let jwt = make_jwt(serde_json::json!({
        "sub": "user-1",
        "iat": 1_700_000_000,
        "exp": 1_700_003_600,
        "https://api.openai.com/profile": {"email": "user@example.com"},
        "https://api.openai.com/auth": {
            "chatgpt_plan_type": "pro",
            "chatgpt_account_id": "ws-deadbeef",
            "chatgpt_user_id": "u-1234",
            "chatgpt_account_is_fedramp": false
        }
    }));
    assert_eq!(
        extract_account_id(&jwt).unwrap().as_deref(),
        Some("ws-deadbeef")
    );
}
