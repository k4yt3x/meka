use std::sync::Arc;

use meka_base::conversation::{ContentBlock, Role, ToolResultContent};

use super::{attestation::CC_VERSION, *};
use crate::testing::{assert_prefix_stable, provider_for_test};

/// The body's keys in the order they will be serialized, which is the order they go on the
/// wire: `serde_json`'s `preserve_order` feature makes `Map` insertion-ordered, and Claude
/// Code's own order is what Meka reproduces.
fn claude_code_key_order(body: &serde_json::Value) -> Vec<&str> {
    body.as_object()
        .expect("body is an object")
        .keys()
        .map(String::as_str)
        .collect()
}

/// A stream that never started is retryable on this backend.
///
/// An HTTP/2 stream reset while a 2 MiB body uploads is a transport failure, and a bare
/// `MekaError::Provider` is one the agent loop discards, which ends the turn on its first attempt.
///
/// An OAuth token rather than the API key the other tests use, because this backend refuses an
/// API key outright and would never reach the send. Its expiry is a day out so
/// `ensure_valid_credential` takes no refresh round trip of its own first.
#[tokio::test]
async fn a_stream_that_could_not_start_reports_a_retryable_failure() {
    let (provider, _refused) = provider_on_a_dead_port();
    let (sender, _receiver) = mpsc::channel(8);
    let error = provider
        .stream(
            CompletionRequest::new("you are a test", &[Message::user("hello")], &[]),
            sender,
            CancellationToken::new(),
        )
        .await
        .expect_err("nothing is listening there");

    assert!(
        matches!(error, MekaError::RetryableProvider { .. }),
        "a stream that never started must be retryable, got: {error}"
    );
}

/// The account probes classify a dead endpoint the same way the turn path does.
///
/// Three functions in one test because they are one property: each has its own `.send()` and
/// response-read, and each is a place the shared classifier could be bypassed.
///
/// Nothing retries these -- their callers are `meka account usage` / `whoami` / `stats` and the
/// screen's `/usage`, none inside a retry loop -- so classifying them changes only how the
/// failure reads. Still worth pinning: it is the same classifier the turn path depends on, and
/// a probe that stops calling it is a probe that has grown its own private rules.
#[tokio::test]
async fn the_account_probes_report_a_dead_endpoint_as_retryable() {
    let (provider, _refused) = provider_on_a_dead_port();

    let usage = provider.fetch_usage().await.expect_err("nothing is there");
    assert!(
        matches!(usage, MekaError::RetryableProvider { .. }),
        "{usage}"
    );

    let identity = provider
        .fetch_identity()
        .await
        .expect_err("nothing is there");
    assert!(
        matches!(identity, MekaError::RetryableProvider { .. }),
        "{identity}"
    );

    let history = provider
        .fetch_usage_stats()
        .await
        .expect_err("nothing is there");
    assert!(
        matches!(history, MekaError::RetryableProvider { .. }),
        "{history}"
    );
}

/// An account read that an endpoint accepts and never answers ends on its own timeout. No
/// stop reaches one, and the screen's `/usage` and an editor's await it, so without a bound
/// the command would wait for as long as the process lives.
#[tokio::test]
async fn an_account_read_nobody_answers_ends_on_its_own_timeout() {
    let endpoint = crate::credential::testing::SilentEndpoint::after(&[]).await;
    let provider = provider_with_a_live_token(endpoint.base_url.clone());

    let error = endpoint
        .outcome_of(provider.fetch_usage())
        .await
        .expect_err("an unanswered read is a failure");
    assert!(
        matches!(error, MekaError::RetryableProvider { .. }),
        "{error}"
    );
}

/// The role read is bounded the same way, and being best-effort, its silence costs the
/// identity only the role.
#[tokio::test]
async fn a_role_read_nobody_answers_costs_the_identity_only_its_role() {
    let endpoint = crate::credential::testing::SilentEndpoint::after(&[
        r#"{"account":{"email":"user@example.com"}}"#,
    ])
    .await;
    let provider = provider_with_a_live_token(endpoint.base_url.clone());

    let identity = endpoint
        .outcome_of(provider.fetch_identity())
        .await
        .expect("the profile was read")
        .expect("this backend has an identity");
    assert_eq!(identity.email.as_deref(), Some("user@example.com"));
    assert_eq!(identity.role, None);
}

/// The session a request names, in its header and in `metadata.user_id`.
async fn session_named(
    provider: &ClaudeSubscriptionProvider,
    attribution: &crate::Attribution,
) -> String {
    let request = shared::ClaudeBackend::authenticated_request(
        provider,
        provider.client.post("http://127.0.0.1:9/v1/messages"),
        false,
        false,
        true,
        attribution,
    )
    .await
    .expect("builds")
    .build()
    .expect("a request");
    let header = request
        .headers()
        .get("X-Claude-Code-Session-Id")
        .and_then(|value| value.to_str().ok())
        .expect("the session header")
        .to_string();
    let body =
        provider.build_request_body("system", &[Message::user("hello")], &[], true, attribution);
    let user_id: serde_json::Value =
        serde_json::from_str(body["metadata"]["user_id"].as_str().expect("a user id"))
            .expect("JSON");
    assert_eq!(
        user_id["session_id"], header,
        "the body and the header name one session"
    );
    header
}

/// A request names the session of the conversation it belongs to. One provider serves every
/// session on its profile and is rebuilt at each token refresh, so an id of the provider's own
/// would present unrelated conversations as one session and one conversation as several.
#[tokio::test]
async fn a_request_names_the_session_of_its_conversation() {
    let provider = provider_with_a_live_token("http://127.0.0.1:9".to_string());
    let rebuilt = provider_with_a_live_token("http://127.0.0.1:9".to_string());
    let conversation = Uuid::new_v4();
    let of = |session| crate::Attribution {
        root_session_id: Some(session),
        ..Default::default()
    };

    assert_eq!(
        session_named(&provider, &of(conversation)).await,
        conversation.to_string()
    );
    assert_eq!(
        session_named(&rebuilt, &of(conversation)).await,
        conversation.to_string(),
        "a refresh rebuilds the provider and must not move the conversation's session"
    );
    let other = Uuid::new_v4();
    assert_eq!(
        session_named(&provider, &of(other)).await,
        other.to_string(),
        "a second conversation on the profile is a session of its own"
    );
}

/// A provider pointed at a port that refuses, and the port, which refuses for as long as the
/// caller holds it.
fn provider_on_a_dead_port() -> (ClaudeSubscriptionProvider, meka_base::error::RefusedPort) {
    let refused = meka_base::error::RefusedPort::for_test();
    let provider = provider_with_a_live_token(format!("http://127.0.0.1:{}", refused.port()));
    (provider, refused)
}

/// A provider pointed at `base_url`, with a credential that needs no refresh round trip of
/// its own first.
///
/// An OAuth token rather than the API key the other tests use, because this backend refuses an
/// API key outright and would never reach a send.
fn provider_with_a_live_token(base_url: String) -> ClaudeSubscriptionProvider {
    ClaudeSubscriptionProvider::from_settings(
        crate::ProviderBuilder::new(
            meka_base::config::Backend::ClaudeSubscription,
            AuthCredential::OAuthToken {
                access_token: "access-test".to_string(),
                refresh_token: Some("refresh-test".to_string()),
                expires_at: Some(crate::credential::now_epoch_millis() + 86_400_000),
                account_id: Some("workspace-test".to_string()),
                scopes: None,
            },
            "claude-sonnet-4-20250514".to_string(),
        )
        .base_url(Some(base_url))
        .client_id(None)
        .oauth_token_url(None)
        .token_store(None)
        .credential_key(Some("test".to_string()))
        .thinking(ThinkingMode::Off, 10000)
        .device_id("a".repeat(64))
        .effort(Some("high".to_string()))
        .thinking_display(meka_base::config::ThinkingDisplay::Summarized)
        .max_output_tokens(None)
        .max_request_bytes(None),
    )
    .expect("build test provider")
}

#[test]
fn claude_request_body_simple() {
    let provider = provider_for_test();

    let messages = vec![Message::user("hello")];
    let body = provider.build_request_body(
        "system prompt",
        &messages,
        &[],
        false,
        &conversation_attribution(),
    );

    assert_eq!(body["model"], "claude-sonnet-4-20250514");
    assert_eq!(body["stream"], false);

    let system = body["system"].as_array().expect("system should be array");
    assert_eq!(system.len(), 3);

    assert_eq!(system[0]["type"], "text");
    let billing = system[0]["text"].as_str().unwrap();
    let expected_prefix = format!("x-anthropic-billing-header: cc_version={CC_VERSION}.");
    assert!(billing.starts_with(&expected_prefix), "{}", billing);
    assert!(billing.contains("cc_entrypoint=cli"));
    assert!(billing.contains("cch=00000"));
    assert!(system[0].get("cache_control").is_none());

    assert_eq!(system[1]["type"], "text");
    assert_eq!(system[1]["text"], CC_SYSTEM_PROMPT_PREFIX);
    // Identity prefix carries no cache_control, matching the captured Claude Code wire.
    assert!(system[1].get("cache_control").is_none());

    assert_eq!(system[2]["type"], "text");
    // The wire's identity line is named for what it is ahead of Meka's prompt, in the same
    // block, so the array keeps the captured three-block shape.
    assert_eq!(
        system[2]["text"],
        format!("{CC_IDENTITY_NOTE}\n\nsystem prompt")
    );
    // User system prompt carries cache_control with ttl=1h and scope=global (matches the
    // captured Claude Code CLI breakpoint).
    assert_eq!(
        system[2]["cache_control"],
        serde_json::json!({"type": "ephemeral", "ttl": "1h", "scope": "global"})
    );

    assert_eq!(claude_code_key_order(&body), vec![
        "model",
        "messages",
        "system",
        "metadata",
        "max_tokens",
        // No `thinking`: this profile has it off, and Meka omits the key where Claude Code
        // would send `{"type":"disabled"}`. See `insert_thinking_fields`, which is shared
        // with the `anthropic-messages` backend and its arbitrary endpoints.
        "temperature",
        "diagnostics",
        "stream",
    ]);

    let user_id_str = body["metadata"]["user_id"].as_str().unwrap();
    let user_id_parsed: serde_json::Value = serde_json::from_str(user_id_str).unwrap();
    assert!(user_id_parsed.get("device_id").is_some());
    assert!(user_id_parsed.get("session_id").is_some());

    let claude_messages = body["messages"]
        .as_array()
        .expect("messages should be array");
    assert_eq!(claude_messages.len(), 1);
    assert_eq!(claude_messages[0]["role"], "user");

    let content = claude_messages[0]["content"]
        .as_array()
        .expect("content should be array");
    assert_eq!(content[0]["type"], "text");
    assert_eq!(content[0]["text"], "hello");
    assert!(content[0].get("cache_control").is_some());
}

#[test]
fn claude_request_body_with_tools() {
    let provider = provider_for_test();

    let tools = vec![ToolDefinition::new(
        "file_read".to_string(),
        "Read a file".to_string(),
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": { "type": "string" }
            },
            "required": ["path"]
        }),
    )];

    let body = provider.build_request_body("", &[], &tools, false, &crate::Attribution::default());
    let claude_tools = body["tools"].as_array().expect("tools should be array");
    assert_eq!(claude_tools.len(), 1);
    assert_eq!(claude_tools[0]["name"], "file_read");
    assert_eq!(claude_tools[0]["description"], "Read a file");
    assert!(claude_tools[0].get("input_schema").is_some());
    // Tools carry no cache_control (matches the captured CLI wire).
    assert!(claude_tools[0].get("cache_control").is_none());
}

#[test]
fn claude_request_body_with_tool_calls() {
    let provider = provider_for_test();

    let messages = vec![
        Message::user("read /tmp/test.txt"),
        Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: "toolu_1".to_string(),
                name: "file_read".to_string(),
                input: serde_json::json!({"path": "/tmp/test.txt"}),
                unparsed: None,
                provider_fields: None,
            }],
            provider_fields: None,
        },
        Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: "toolu_1".to_string(),
                content: vec![ToolResultContent::Text {
                    text: "file contents here".to_string(),
                }],
                is_error: false,
                display: None,
            }],
            provider_fields: None,
        },
    ];

    let body =
        provider.build_request_body("", &messages, &[], false, &crate::Attribution::default());
    let claude_messages = body["messages"]
        .as_array()
        .expect("messages should be array");

    assert_eq!(claude_messages.len(), 3);
    assert_eq!(claude_messages[0]["role"], "user");

    assert_eq!(claude_messages[1]["role"], "assistant");
    let assistant_content = claude_messages[1]["content"]
        .as_array()
        .expect("content should be array");
    assert_eq!(assistant_content[0]["type"], "tool_use");
    assert_eq!(assistant_content[0]["id"], "toolu_1");
    assert_eq!(assistant_content[0]["name"], "file_read");

    assert_eq!(claude_messages[2]["role"], "user");
    let result_content = claude_messages[2]["content"]
        .as_array()
        .expect("content should be array");
    assert_eq!(result_content[0]["type"], "tool_result");
    assert_eq!(result_content[0]["tool_use_id"], "toolu_1");

    let first_content = claude_messages[0]["content"]
        .as_array()
        .expect("content should be array");
    assert!(first_content[0].get("cache_control").is_none());
    assert!(assistant_content[0].get("cache_control").is_none());
    assert!(result_content[0].get("cache_control").is_some());
}

#[test]
fn patch_request_body_replaces_placeholder() {
    let messages = vec![Message::user("hello")];
    let provider = provider_for_test();
    let body = provider.build_request_body(
        "system prompt",
        &messages,
        &[],
        false,
        &crate::Attribution::default(),
    );
    let body_json = serde_json::to_string(&body).unwrap();

    assert!(body_json.contains("cch=00000"));

    let patched = attestation::patch_request_body(&body_json).unwrap();
    assert!(!patched.contains("cch=00000"));
    let cch_index = patched.find("cch=").expect("cch= must be present");
    let token = &patched[cch_index + 4..cch_index + 9];
    assert_eq!(token.len(), 5);
    assert!(token.chars().all(|c| c.is_ascii_hexdigit()), "{}", token);

    let patched2 = attestation::patch_request_body(&body_json).unwrap();
    assert_eq!(patched, patched2);
}

#[test]
fn patch_request_body_ignores_cch_in_messages() {
    let messages = vec![Message::user(
        "The billing header contains cch=00000 as a placeholder.",
    )];
    let provider = provider_for_test();
    let body = provider.build_request_body(
        "system prompt",
        &messages,
        &[],
        false,
        &crate::Attribution::default(),
    );
    let body_json = serde_json::to_string(&body).unwrap();

    let count = body_json.matches("cch=00000").count();
    assert_eq!(count, 2, "expected 2 occurrences of cch=00000 in body");

    let patched = attestation::patch_request_body(&body_json).unwrap();

    let billing_start = patched.find("x-anthropic-billing-header:").unwrap();
    let billing_region = &patched[billing_start..billing_start + 200];
    assert!(!billing_region.contains("cch=00000"));
    assert!(patched.contains("cch=00000"));
}

#[test]
fn claude_no_system_prompt_when_empty() {
    let provider = provider_for_test();

    let body = provider.build_request_body("", &[], &[], false, &crate::Attribution::default());
    assert!(body.get("system").is_none());
}

#[test]
fn patch_request_body_cch_in_tool_result() {
    let messages = vec![
        Message::user("run the tool"),
        Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: "toolu_1".to_string(),
                name: "bash".to_string(),
                input: serde_json::json!({"command": "echo cch=00000"}),
                unparsed: None,
                provider_fields: None,
            }],
            provider_fields: None,
        },
        Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: "toolu_1".to_string(),
                content: vec![ToolResultContent::Text {
                    text: "output: cch=00000".to_string(),
                }],
                is_error: false,
                display: None,
            }],
            provider_fields: None,
        },
    ];
    let provider = provider_for_test();
    let body = provider.build_request_body(
        "system prompt",
        &messages,
        &[],
        false,
        &crate::Attribution::default(),
    );
    let body_json = serde_json::to_string(&body).unwrap();
    assert!(body_json.matches("cch=00000").count() >= 2);

    let patched = attestation::patch_request_body(&body_json).unwrap();

    let billing_start = patched.find("x-anthropic-billing-header:").unwrap();
    let billing_end = patched[billing_start..].find(';').unwrap() + billing_start;
    let billing_region = &patched[billing_start..billing_end + 30];
    assert!(!billing_region.contains("cch=00000"));
    assert!(patched.contains("output: cch=00000"));
}

#[test]
fn patch_request_body_preserves_length() {
    let provider = provider_for_test();
    let body = provider.build_request_body(
        "prompt",
        &[Message::user("hi")],
        &[],
        false,
        &crate::Attribution::default(),
    );
    let body_json = serde_json::to_string(&body).unwrap();
    let patched = attestation::patch_request_body(&body_json).unwrap();
    assert_eq!(body_json.len(), patched.len());
}

#[test]
fn claude_request_body_stream_true() {
    let provider = provider_for_test();
    let body = provider.build_request_body(
        "prompt",
        &[Message::user("hi")],
        &[],
        true,
        &crate::Attribution::default(),
    );
    assert_eq!(body["stream"], true);
}

#[test]
fn claude_request_body_system_and_tools_together() {
    let provider = provider_for_test();
    let tools = vec![ToolDefinition::new(
        "bash".to_string(),
        "Run a shell command".to_string(),
        serde_json::json!({"type": "object", "properties": {}}),
    )];
    let body = provider.build_request_body(
        "system prompt",
        &[Message::user("hi")],
        &tools,
        true,
        &conversation_attribution(),
    );

    assert!(body.get("system").is_some());
    assert!(body.get("tools").is_some());
    assert_eq!(body["stream"], true);

    assert_eq!(claude_code_key_order(&body), vec![
        "model",
        "messages",
        "system",
        "tools",
        "metadata",
        "max_tokens",
        // No `thinking`: this profile has it off, and Meka omits the key where Claude Code
        // would send `{"type":"disabled"}`. See `insert_thinking_fields`, which is shared
        // with the `anthropic-messages` backend and its arbitrary endpoints.
        "temperature",
        "diagnostics",
        "stream",
    ]);

    let tools_array = body["tools"].as_array().unwrap();
    assert!(tools_array.last().unwrap().get("cache_control").is_none());
}

#[test]
fn claude_request_body_metadata_fields() {
    let provider = provider_for_test();
    let body = provider.build_request_body(
        "prompt",
        &[Message::user("hi")],
        &[],
        false,
        &crate::Attribution::default(),
    );

    let user_id_str = body["metadata"]["user_id"].as_str().unwrap();
    let parsed: serde_json::Value = serde_json::from_str(user_id_str).unwrap();

    assert_eq!(parsed["device_id"], "a".repeat(64));
    assert_eq!(parsed["account_uuid"], "");
    let session_id = parsed["session_id"].as_str().unwrap();
    assert!(Uuid::parse_str(session_id).is_ok(), "{}", session_id);
    // The members and their order as a signed-in Claude Code 2.1.357 sends them.
    assert_eq!(parsed["cc_entrypoint"], "cli");
    assert_eq!(parsed.as_object().unwrap().keys().collect::<Vec<_>>(), [
        "device_id",
        "account_uuid",
        "session_id",
        "cc_entrypoint"
    ]);
}

#[test]
fn oauth_profile_maps_identity() {
    // Trimmed from the live-verified `GET /api/oauth/profile` body.
    let body = r#"{
            "account": {"display_name": "Alice", "email": "a@example.com", "has_claude_max": true},
            "organization": {"name": "Acme", "organization_type": "claude_max",
                             "rate_limit_tier": "default_claude_max_20x",
                             "subscription_status": "active"}
        }"#;
    let identity = serde_json::from_str::<OAuthProfileResponse>(body)
        .expect("parse")
        .into_identity(Some("admin".to_string()));
    assert_eq!(identity.display_name.as_deref(), Some("Alice"));
    assert_eq!(identity.email.as_deref(), Some("a@example.com"));
    assert_eq!(identity.plan.as_deref(), Some("claude_max"));
    assert_eq!(identity.tier.as_deref(), Some("default_claude_max_20x"));
    assert_eq!(identity.subscription_status.as_deref(), Some("active"));
    assert_eq!(identity.organization.as_deref(), Some("Acme"));
    assert_eq!(identity.role.as_deref(), Some("admin"));
}

#[test]
fn oauth_profile_tolerates_missing_fields() {
    let identity = serde_json::from_str::<OAuthProfileResponse>(r#"{"account": {}}"#)
        .unwrap()
        .into_identity(None);
    assert_eq!(identity.display_name, None);
    assert_eq!(identity.plan, None);
    assert_eq!(identity.role, None);
}

/// A `GET /api/oauth/usage` body as a subscription answered it on 2026-12-27, trimmed of most of
/// its null buckets and of the blocks Meka reads nothing of: a session in progress, the week, and
/// the week's share one model is held to.
const OAUTH_USAGE: &str = r#"{
    "five_hour": {"utilization": 12.0, "resets_at": "2026-12-27T21:20:00+00:00"},
    "seven_day": {"utilization": 29.0, "resets_at": "2026-12-29T13:00:00+00:00"},
    "seven_day_opus": null,
    "seven_day_sonnet": null,
    "tangelo": null,
    "extra_usage": {"is_enabled": false, "monthly_limit": null, "used_credits": null, "utilization": null},
    "limits": [
        {"kind": "session", "group": "session", "percent": 12, "severity": "normal", "resets_at": "2026-12-27T21:20:00+00:00", "scope": null, "is_active": false, "percent_precise": 11.8},
        {"kind": "weekly_all", "group": "weekly", "percent": 29, "severity": "normal", "resets_at": "2026-12-29T13:00:00+00:00", "scope": null, "is_active": true, "percent_precise": 29.0},
        {"kind": "weekly_scoped", "group": "weekly", "percent": 9, "severity": "normal", "resets_at": "2026-12-29T13:00:00+00:00", "scope": {"model": {"id": null, "display_name": "Fable"}, "surface": null}, "is_active": false, "percent_precise": 8.8, "scope_key": "fable"}
    ],
    "weekly_scoped_shares": [{"limit_index": 2, "used_percent_of_weekly": 5, "allowance_percent_of_weekly": 50}]
}"#;

/// Each window of `usage` as its id, its label and the share used.
fn windows_of(usage: &AccountUsage) -> Vec<(&str, &str, f64)> {
    usage
        .windows
        .iter()
        .map(|window| {
            (
                window.id.as_str(),
                window.label.as_str(),
                window.used_percent,
            )
        })
        .collect()
}

/// The usage view is one window per row of the body's `limits`, in the server's order: named by
/// the row's kind and its scope's key, labeled by the window it runs over and what the server
/// calls its scope, with the figure to the decimal the server states and its reset in Unix
/// seconds. The flat windows, which state the same figures, add none.
#[test]
fn oauth_usage_is_one_window_per_limit() {
    let usage = oauth_usage(OAUTH_USAGE).expect("usage");
    assert_eq!(windows_of(&usage), [
        ("session", "5-hour (session)", 11.8),
        ("weekly_all", "Weekly", 29.0),
        ("weekly_scoped:fable", "Weekly (Fable)", 8.8),
    ]);
    let reset = |stated: &str| {
        Some(
            chrono::DateTime::parse_from_rfc3339(stated)
                .expect("a time")
                .timestamp(),
        )
    };
    assert_eq!(
        usage.windows[0].resets_at,
        reset("2026-12-27T21:20:00+00:00")
    );
    assert_eq!(
        usage.windows[2].resets_at,
        reset("2026-12-29T13:00:00+00:00")
    );
}

/// The body rides along whole, as the provider's response: what Meka reads nothing of, a member
/// that is null and the order the server wrote its members in.
#[test]
fn oauth_usage_keeps_the_provider_s_response_whole() {
    let usage = oauth_usage(OAUTH_USAGE).expect("usage");
    let sent: serde_json::Value = serde_json::from_str(OAUTH_USAGE).expect("the body");
    assert_eq!(usage.provider_response, sent);
    assert_eq!(
        usage.provider_response["weekly_scoped_shares"][0]["allowance_percent_of_weekly"],
        50
    );
    let members: Vec<&String> = usage
        .provider_response
        .as_object()
        .expect("an object")
        .keys()
        .collect();
    assert_eq!(members[..3], ["five_hour", "seven_day", "seven_day_opus"]);
    assert!(usage.provider_response["tangelo"].is_null());
}

/// A limit of a kind, a window and a scope Meka has no words for is a window all the same, in
/// the server's own; a row that states no figure is none, and one Meka cannot read is left out
/// without the rest.
#[test]
fn oauth_usage_reads_a_limit_it_has_no_words_for() {
    let usage = oauth_usage(
        r#"{"limits": [
            {"kind": "monthly_scoped", "group": "monthly", "percent": 40, "resets_at": null, "scope": {"model": null, "surface": "cowork"}, "scope_key": "cowork"},
            {"kind": "weekly_all", "group": "weekly", "resets_at": null},
            {"kind": 7, "percent": 3},
            {"kind": "session", "percent": 8}
        ]}"#,
    )
    .expect("usage");
    assert_eq!(windows_of(&usage), [
        ("monthly_scoped:cowork", "monthly (cowork)", 40.0),
        ("session", "5-hour (session)", 8.0),
    ]);
    assert_eq!(usage.windows[0].resets_at, None);
}

/// A body with no list of limits, or an empty one, is read by its flat windows, each under the
/// id its row of the list would have.
#[test]
fn oauth_usage_with_no_limits_is_read_by_its_flat_windows() {
    for limits in ["", r#""limits": null,"#, r#""limits": [],"#] {
        let body = format!(
            r#"{{{limits}
                "five_hour": {{"utilization": 10.0, "resets_at": "2026-07-02T02:10:00.621901+00:00"}},
                "seven_day": {{"utilization": 5.0, "resets_at": null}},
                "seven_day_opus": {{"utilization": 42.0, "resets_at": null}},
                "seven_day_sonnet": null
            }}"#
        );
        let usage = oauth_usage(&body).expect("usage");
        assert_eq!(
            windows_of(&usage),
            [
                ("session", "5-hour (session)", 10.0),
                ("weekly_all", "Weekly", 5.0),
                ("weekly_scoped:opus", "Weekly (Opus)", 42.0),
            ],
            "{limits}"
        );
        // RFC 3339 with fractional seconds and an offset parses to Unix seconds.
        assert_eq!(
            usage.windows[0].resets_at,
            Some(
                chrono::DateTime::parse_from_rfc3339("2026-07-02T02:10:00.621901+00:00")
                    .unwrap()
                    .timestamp()
            )
        );
        assert_eq!(usage.windows[1].resets_at, None);
    }
}

#[test]
fn oauth_extra_usage_maps_credits() {
    // Credit dollars are carried inline in `extra_usage`, in cents. The live API sends them as
    // JSON floats (e.g. `1832.0`), so the fields must be `f64`: used_credits=1832.0 -> $18.32
    // spent, monthly_limit=5000.0 -> $50.00 cap, so balance = (5000 - 1832)/100 = $31.68.
    let body = r#"{
            "five_hour": {"utilization": 8.0, "resets_at": null},
            "extra_usage": {"is_enabled": true, "utilization": 35.0, "used_credits": 1832.0, "monthly_limit": 5000.0}
        }"#;
    let extra = oauth_usage(body)
        .expect("usage")
        .extra_usage
        .expect("extra_usage");
    assert!(extra.enabled);
    assert_eq!(extra.utilization, Some(35.0));
    assert_eq!(extra.used, Some(18.32));
    assert_eq!(extra.balance, Some(31.68));
    assert_eq!(extra.currency, None);
}

/// A body that is not JSON, or whose windows are not what Meka reads, is refused by name.
#[test]
fn oauth_usage_that_cannot_be_read_is_refused() {
    for body in ["<html>", r#"{"five_hour": "soon"}"#] {
        let refused = oauth_usage(body).expect_err("refused");
        assert!(
            refused.to_string().contains("invalid usage JSON"),
            "{body}: {refused}"
        );
    }
}

#[test]
fn a_claude_subscription_base_url_keeps_the_root_the_oauth_endpoints_hang_off() {
    let provider = ClaudeSubscriptionProvider::from_settings(
        crate::ProviderBuilder::new(
            meka_base::config::Backend::ClaudeSubscription,
            AuthCredential::OAuthToken {
                access_token: "token".to_string(),
                refresh_token: None,
                expires_at: None,
                account_id: None,
                scopes: None,
            },
            "claude-opus-4-8".to_string(),
        )
        .base_url(Some(
            "https://gateway.example.com/anthropic/v1/".to_string(),
        ))
        .client_id(None)
        .oauth_token_url(None)
        .token_store(None)
        .credential_key(Some("test".to_string()))
        .thinking(ThinkingMode::Off, 10000)
        .device_id("a".repeat(64))
        .effort(None)
        .thinking_display(meka_base::config::ThinkingDisplay::Summarized)
        .max_output_tokens(None)
        .max_request_bytes(None),
    )
    .expect("build test provider");
    // This provider reaches `/v1/messages` *and* `/api/oauth/usage` off the same root, so the
    // base has to stay the root: a stored `.../v1` would put the OAuth endpoints out of reach.
    assert_eq!(provider.base_url, "https://gateway.example.com/anthropic");
}

#[test]
fn account_uuid_sourced_from_oauth_credential() {
    let provider = ClaudeSubscriptionProvider::from_settings(
        crate::ProviderBuilder::new(
            meka_base::config::Backend::ClaudeSubscription,
            AuthCredential::OAuthToken {
                access_token: "token".to_string(),
                refresh_token: None,
                expires_at: None,
                account_id: Some("0f0e7b2c-1d3a-4b5c-8e9f-a1b2c3d4e5f6".to_string()),
                scopes: None,
            },
            "claude-opus-4-8".to_string(),
        )
        .base_url(None)
        .client_id(None)
        .oauth_token_url(None)
        .token_store(None)
        .credential_key(Some("test".to_string()))
        .thinking(ThinkingMode::Off, 10000)
        .device_id("a".repeat(64))
        .effort(Some("high".to_string()))
        .thinking_display(meka_base::config::ThinkingDisplay::Summarized)
        .max_output_tokens(None)
        .max_request_bytes(None),
    )
    .expect("build test provider");
    let body = provider.build_request_body(
        "prompt",
        &[Message::user("hi")],
        &[],
        false,
        &crate::Attribution::default(),
    );
    let user_id_str = body["metadata"]["user_id"].as_str().unwrap();
    let parsed: serde_json::Value = serde_json::from_str(user_id_str).unwrap();
    assert_eq!(
        parsed["account_uuid"],
        "0f0e7b2c-1d3a-4b5c-8e9f-a1b2c3d4e5f6"
    );
}

#[test]
fn claude_request_body_no_tools_key_when_empty() {
    let provider = provider_for_test();
    let body = provider.build_request_body(
        "prompt",
        &[Message::user("hi")],
        &[],
        false,
        &crate::Attribution::default(),
    );
    assert!(body.get("tools").is_none());
}

fn provider_with(model: &str, thinking: bool) -> ClaudeSubscriptionProvider {
    provider_full(
        model,
        thinking,
        "high",
        meka_base::config::ThinkingDisplay::Summarized,
    )
}

fn provider_effort(model: &str, effort: Option<&str>) -> ClaudeSubscriptionProvider {
    ClaudeSubscriptionProvider::from_settings(
        crate::ProviderBuilder::new(
            meka_base::config::Backend::ClaudeSubscription,
            AuthCredential::ApiKey("test-key".to_string()),
            model.to_string(),
        )
        .base_url(None)
        .client_id(None)
        .oauth_token_url(None)
        .token_store(None)
        .credential_key(Some("test".to_string()))
        .thinking(ThinkingMode::Off, 10000)
        .device_id("a".repeat(64))
        .effort(effort.map(str::to_string))
        .thinking_display(meka_base::config::ThinkingDisplay::Summarized)
        .max_output_tokens(None)
        .max_request_bytes(None),
    )
    .expect("build test provider")
}

/// Claude's thinking text is the summary the request asked for only under the `summarized`
/// display with thinking on; the other modes return no text, and thinking off returns none.
#[test]
fn thinking_is_a_summary_only_under_the_summarized_display() {
    use meka_base::config::ThinkingDisplay;
    use shared::ClaudeBackend as _;
    for (thinking, display, summarizes) in [
        (true, ThinkingDisplay::Summarized, true),
        (true, ThinkingDisplay::Updates, false),
        (true, ThinkingDisplay::Redacted, false),
        (false, ThinkingDisplay::Summarized, false),
    ] {
        let provider = provider_full("claude-opus-5-5", thinking, "high", display);
        assert_eq!(
            provider.summarizes_thinking(),
            summarizes,
            "{thinking} {display:?}"
        );
    }
}

/// `thinking` is a bool here because every caller is asserting on a beta or on `temperature`,
/// and those gate on whether thinking is on at all rather than on which encoding it uses.
fn provider_full(
    model: &str,
    thinking: bool,
    effort: &str,
    thinking_display: meka_base::config::ThinkingDisplay,
) -> ClaudeSubscriptionProvider {
    ClaudeSubscriptionProvider::from_settings(
        crate::ProviderBuilder::new(
            meka_base::config::Backend::ClaudeSubscription,
            AuthCredential::ApiKey("test-key".to_string()),
            model.to_string(),
        )
        .base_url(None)
        .client_id(None)
        .oauth_token_url(None)
        .token_store(None)
        .credential_key(Some("test".to_string()))
        .thinking(
            if thinking {
                ThinkingMode::Adaptive
            } else {
                ThinkingMode::Off
            },
            10000,
        )
        .device_id("a".repeat(64))
        .effort(Some(effort.to_string()))
        .thinking_display(thinking_display)
        .max_output_tokens(None)
        .max_request_bytes(None),
    )
    .expect("build test provider")
}

#[test]
fn betas_no_adaptive_thinking_beta() {
    // `adaptive-thinking-2026-01-28` does not exist in Claude Code; adaptive thinking is GA and
    // selected via the body `thinking` param, never a beta header.
    for (model, thinking) in [
        ("claude-opus-4-6-20250514", true),
        ("claude-opus-4-8", true),
        ("claude-opus-4-6-20250514", false),
    ] {
        let betas = provider_with(model, thinking)
            .compute_betas(true, true, false, false)
            .unwrap();
        assert!(
            !betas.contains("adaptive-thinking"),
            "{model} (thinking={thinking}) must not send an adaptive-thinking beta: {betas}"
        );
    }
}

#[test]
fn betas_modern_thinking_model_full_set() {
    // Tools + thinking + display updates. The Claude Code 2.1.334 interactive CLI capture on
    // Opus 5.5, taken with summaries on, is this list without the display beta, which the
    // 2.1.301 capture with updates on showed in this position; both minus
    // `context-1m-2025-08-07`, which this profile's window does not ask for. Display updates
    // replace the redaction beta on a turn with thinking on.
    let betas = provider_full(
        "claude-opus-5-5",
        true,
        "high",
        meka_base::config::ThinkingDisplay::Updates,
    )
    .compute_betas(true, true, false, false)
    .unwrap();
    let parts: Vec<&str> = betas.split(',').collect();
    assert_eq!(
        parts,
        vec![
            "claude-code-20250219",
            "oauth-2025-04-20",
            "interleaved-thinking-2025-05-14",
            "context-management-2025-06-27",
            "prompt-caching-scope-2026-01-05",
            "per-turn-control-2026-07-01",
            "mid-conversation-tool-changes-2026-07-01",
            "tool-provenance-2026-10-26",
            "thinking-token-count-2026-05-13",
            "advanced-tool-use-2025-11-20",
            "effort-2025-11-24",
            "thinking-binding-controls-2026-08-01",
            "thinking-display-updates-2026-08-18",
            "extended-cache-ttl-2025-04-11",
            "cache-diagnosis-2026-04-07",
        ],
        "Claude Code 2.1.334 CLI beta set"
    );
}

#[test]
fn the_two_model_gated_2026_07_betas_follow_the_catalog() {
    // Opus 5's catalog entry carries tool changes but not per-turn control; Sonnet 5's carries
    // neither, while Sonnet 5.5 and Haiku 5.5 carry both.
    let betas = provider_with("claude-opus-5", true)
        .compute_betas(true, true, false, false)
        .unwrap();
    assert!(!betas.contains("per-turn-control-2026-07-01"), "{betas}");
    assert!(
        betas.contains("mid-conversation-tool-changes-2026-07-01"),
        "{betas}"
    );
    for model in ["claude-sonnet-5-5", "claude-haiku-5-5"] {
        let betas = provider_with(model, true)
            .compute_betas(true, true, false, false)
            .unwrap();
        assert!(
            betas.contains("per-turn-control-2026-07-01"),
            "{model}: {betas}"
        );
        assert!(
            betas.contains("mid-conversation-tool-changes-2026-07-01"),
            "{model}: {betas}"
        );
    }
    let betas = provider_with("claude-sonnet-5", true)
        .compute_betas(true, true, false, false)
        .unwrap();
    assert!(!betas.contains("per-turn-control-2026-07-01"), "{betas}");
    assert!(
        !betas.contains("mid-conversation-tool-changes-2026-07-01"),
        "{betas}"
    );
}

#[test]
fn thinking_binding_controls_go_with_thinking_on() {
    let with = provider_with("claude-opus-5-5", true)
        .compute_betas(true, true, false, false)
        .unwrap();
    let without = provider_with("claude-opus-5-5", true)
        .compute_betas(true, false, false, false)
        .unwrap();
    assert!(
        with.contains("thinking-binding-controls-2026-08-01"),
        "{with}"
    );
    assert!(
        !without.contains("thinking-binding-controls-2026-08-01"),
        "{without}"
    );
}

/// The compaction capture of the same build carries every other beta and the API's own cache
/// TTL on every breakpoint, the summary being read once.
#[test]
fn a_compactions_request_takes_the_default_cache_ttl_and_no_ttl_beta() {
    let provider = provider_with("claude-opus-5-5", true);
    let betas = provider.compute_betas(true, true, true, false).unwrap();
    assert!(!betas.contains("extended-cache-ttl-2025-04-11"), "{betas}");
    assert!(betas.contains("cache-diagnosis-2026-04-07"), "{betas}");

    let compaction = crate::Attribution {
        compaction: Some(crate::CompactionKind::Manual),
        ..Default::default()
    };
    let body = provider.build_request_body(
        "system prompt",
        &[Message::user("summarize")],
        &[],
        true,
        &compaction,
    );
    assert_eq!(
        body["system"][2]["cache_control"],
        serde_json::json!({"type": "ephemeral", "scope": "global"})
    );
    assert_eq!(
        body["messages"][0]["content"][0]["cache_control"],
        serde_json::json!({"type": "ephemeral"})
    );
    let turn = provider.build_request_body(
        "system prompt",
        &[Message::user("hello")],
        &[],
        true,
        &crate::Attribution::default(),
    );
    assert_eq!(
        turn["messages"][0]["content"][0]["cache_control"],
        serde_json::json!({"type": "ephemeral", "ttl": "1h"})
    );
}

#[test]
fn betas_thinking_family_independent_of_toggle() {
    // Claude Code gates interleaved-thinking / thinking-token-count on model capability, not
    // the thinking toggle, so they appear whether thinking is on or off.
    for thinking in [true, false] {
        let betas = provider_with("claude-opus-4-6-20250514", thinking)
            .compute_betas(true, true, false, false)
            .unwrap();
        assert!(betas.contains("interleaved-thinking-2025-05-14"), "{betas}");
        assert!(betas.contains("thinking-token-count-2026-05-13"), "{betas}");
    }
}

#[test]
fn the_1m_context_beta_is_not_sent_without_a_1m_window() {
    // Claude Code sends `context-1m-2025-08-07` only for the `[1m]` variant its user picked,
    // and Meka only for a profile whose window is a million or more; these profiles state no
    // window, so the beta is absent across the lineup.
    for model in [
        "claude-opus-4-8",
        "claude-opus-4-6-20250514",
        "claude-sonnet-4-6",
        "claude-fable-5",
        "claude-sonnet-4-20250514",
        "claude-haiku-4-5-20251001",
    ] {
        assert!(
            !provider_with(model, false)
                .compute_betas(true, true, false, false)
                .unwrap()
                .contains("context-1m-2025-08-07"),
            "{model} must not send context-1m"
        );
    }
}

#[test]
fn betas_extended_cache_ttl_always_present() {
    // Meka always sends a 1h cache TTL, so the extended-cache-ttl beta is unconditional.
    for model in [
        "claude-opus-4-6-20250514",
        "claude-sonnet-4-20250514",
        "claude-haiku-4-5-20251001",
    ] {
        assert!(
            provider_with(model, false)
                .compute_betas(true, true, false, false)
                .unwrap()
                .contains("extended-cache-ttl-2025-04-11"),
            "{model} must send extended-cache-ttl"
        );
    }
}

#[test]
fn betas_haiku_skips_claude_code_and_effort() {
    // Effort unset: Haiku (pre-4.6) omits the effort beta by default. (An explicit override is
    // absolute and would send it; see
    // output_config_omitted_when_unset_and_model_lacks_effort.)
    let betas = provider_effort("claude-haiku-4-5-20251001", None)
        .compute_betas(true, true, false, false)
        .unwrap();
    assert!(!betas.contains("claude-code-20250219"), "{betas}");
    assert!(!betas.contains("effort-2025-11-24"), "{betas}");
    // OAuth, prompt-caching-scope, and extended-cache-ttl are unconditional; Haiku still has
    // modern features (interleaved-thinking, context-management).
    assert!(betas.contains("oauth-2025-04-20"), "{betas}");
    assert!(betas.contains("prompt-caching-scope-2026-01-05"), "{betas}");
    assert!(betas.contains("interleaved-thinking-2025-05-14"), "{betas}");
}

#[test]
fn betas_oauth_and_prompt_caching_scope_always_present() {
    for model in [
        "claude-opus-4-6-20250514",
        "claude-sonnet-4-20250514",
        "claude-haiku-4-5-20251001",
    ] {
        let provider = provider_with(model, false);
        let betas = provider.compute_betas(true, true, false, false).unwrap();
        assert!(betas.contains("oauth-2025-04-20"), "{model} → {betas}");
        assert!(
            betas.contains("prompt-caching-scope-2026-01-05"),
            "{model} → {betas}"
        );
    }
}

#[test]
fn context_management_body_when_thinking_enabled() {
    let provider = provider_with("claude-opus-4-6-20250514", true);
    let body = provider.build_request_body(
        "system prompt",
        &[Message::user("hi")],
        &[],
        false,
        &crate::Attribution::default(),
    );
    let cm = body
        .get("context_management")
        .expect("context_management should be present when thinking is on");
    assert_eq!(cm["edits"][0]["type"], "clear_thinking_20251015");
    assert_eq!(cm["edits"][0]["keep"], "all");
}

#[test]
fn output_config_effort_uses_configured_value() {
    for value in ["low", "medium", "high"] {
        let provider = provider_full(
            "claude-opus-4-6-20250514",
            false,
            value,
            meka_base::config::ThinkingDisplay::Summarized,
        );
        let body = provider.build_request_body(
            "system prompt",
            &[Message::user("hi")],
            &[],
            false,
            &crate::Attribution::default(),
        );
        let oc = body
            .get("output_config")
            .unwrap_or_else(|| panic!("output_config missing for effort={value}"));
        assert_eq!(
            oc["effort"], value,
            "effort body field must reflect configured value"
        );
    }
}

#[test]
fn an_unconfigured_profile_sends_claude_codes_default_effort() {
    // Claude Code never leaves `output_config.effort` to the server on a model that takes one:
    // it resolves a default and sends that. Meka sends one value for all of them, and that
    // uniformity is the assertion -- a per-model table would pass a laxer version of this test
    // while adding a fact about Anthropic's data that nothing here would notice going stale.
    for model in [
        "claude-opus-4-8",
        "claude-opus-4-6-20250514",
        "claude-opus-5",
        "claude-opus-5-5",
        "claude-sonnet-5",
        // Claude Code's bundled table happens to give this one `xhigh`. Meka does not carry
        // per-model figures: the server cannot tell Meka's default from a configured value, so
        // a table would only add something to go stale.
        "claude-opus-4-7",
    ] {
        let provider = provider_effort(model, None);
        let body = provider.build_request_body(
            "s",
            &[Message::user("hi")],
            &[],
            false,
            &crate::Attribution::default(),
        );
        assert_eq!(body["output_config"]["effort"], "medium", "{model}");
        assert!(
            provider
                .compute_betas(true, true, false, false)
                .unwrap_or_default()
                .contains("effort-2025-11-24"),
            "{model} takes an effort, so the beta rides with it"
        );
    }

    // A model that takes no effort gets neither the field nor the beta, however the profile is
    // configured -- sending it would be a 400 rather than a stronger request.
    for model in ["claude-haiku-4-5-20251001", "claude-3-5-sonnet-20241022"] {
        for configured in [None, Some("high")] {
            let provider = provider_effort(model, configured);
            let body = provider.build_request_body(
                "s",
                &[Message::user("hi")],
                &[],
                false,
                &crate::Attribution::default(),
            );
            assert!(
                body.get("output_config").is_none(),
                "{model} {configured:?}"
            );
            assert!(
                !provider
                    .compute_betas(true, true, false, false)
                    .unwrap_or_default()
                    .contains("effort-2025-11-24"),
                "{model} {configured:?}"
            );
        }
    }

    // A configured value is absolute: it replaces the default and is never clamped down to what
    // a bundled table thinks the model supports.
    let forced = provider_effort("claude-sonnet-4-6", Some("max"));
    let body = forced.build_request_body(
        "system prompt",
        &[Message::user("hi")],
        &[],
        false,
        &crate::Attribution::default(),
    );
    assert_eq!(body["output_config"]["effort"], "max");
    assert!(
        forced
            .compute_betas(true, true, false, false)
            .unwrap()
            .contains("effort-2025-11-24"),
        "effort beta must accompany an explicit override in the body"
    );
}

#[test]
fn temperature_present_when_model_supports_it() {
    // Opus 4.6 accepts sampling params; with thinking off, `temperature: 1` is sent.
    let provider = provider_with("claude-opus-4-6-20250514", false);
    let body = provider.build_request_body(
        "system prompt",
        &[Message::user("hi")],
        &[],
        false,
        &crate::Attribution::default(),
    );
    assert_eq!(body["temperature"], 1);
}

#[test]
fn temperature_omitted_when_model_rejects_it() {
    // Opus 4.8 rejects `temperature` (400); Meka must omit it even with thinking off.
    let provider = provider_with("claude-opus-4-8", false);
    let body = provider.build_request_body(
        "system prompt",
        &[Message::user("hi")],
        &[],
        false,
        &crate::Attribution::default(),
    );
    assert!(
        body.get("temperature").is_none(),
        "temperature must be omitted for sampling-param-removed models"
    );
}

#[test]
fn betas_advanced_tool_use_gated_on_tools() {
    let provider = provider_with("claude-opus-4-8", true);
    assert!(
        provider
            .compute_betas(true, true, false, false)
            .unwrap()
            .contains("advanced-tool-use-2025-11-20"),
        "advanced-tool-use must be sent when the request carries tools"
    );
    assert!(
        !provider
            .compute_betas(false, true, false, false)
            .unwrap()
            .contains("advanced-tool-use-2025-11-20"),
        "advanced-tool-use must be omitted when there are no tools"
    );
}

#[test]
fn mid_conversation_tool_changes_follow_the_catalog_s_denylist() {
    // The gate is a denylist over Claude Code 2.1.334's catalog: every entry with the
    // capability gets it, the named older ones and Sonnet 5 do not.
    for model in [
        "claude-opus-4-8",
        "claude-opus-5",
        "claude-opus-5-5",
        "claude-sonnet-5-5",
        "claude-haiku-5-5",
        "claude-fable-5-1",
    ] {
        assert!(
            provider_with(model, true)
                .compute_betas(true, true, false, false)
                .unwrap()
                .contains("mid-conversation-tool-changes-2026-07-01"),
            "{model} must send mid-conversation-tool-changes"
        );
    }
    for model in [
        "claude-opus-4-6-20250514",
        "claude-opus-4-7",
        "claude-sonnet-4-6",
        "claude-sonnet-5",
        "claude-haiku-4-5-20251001",
    ] {
        assert!(
            !provider_with(model, true)
                .compute_betas(true, true, false, false)
                .unwrap()
                .contains("mid-conversation-tool-changes-2026-07-01"),
            "{model} must not send mid-conversation-tool-changes"
        );
    }
}

#[test]
fn a_model_newer_than_the_denylist_still_gets_mid_conversation_tool_changes() {
    // The direction of the gate, not a fact about these names: Claude Code sends the beta to
    // a model its catalog does not list, so a model Meka has never heard of has to come out
    // on the sending side. Flipping the gate to an allowlist passes every other test in this
    // file and silently drops the beta the first time Anthropic ships a model.
    for model in [
        "claude-opus-6",
        "claude-sonnet-7-20270101",
        "claude-haiku-9",
    ] {
        assert!(
            provider_with(model, true)
                .compute_betas(true, true, false, false)
                .unwrap()
                .contains("mid-conversation-tool-changes-2026-07-01"),
            "{model} is newer than the denylist and must still send the beta"
        );
    }
}

#[tokio::test]
async fn billing_header_marks_subagent_under_scope() {
    let provider = provider_for_test();
    let messages = vec![Message::user("hi")];

    // Outside any sub-agent scope: no subagent segment.
    let main_body = provider.build_request_body(
        "system prompt",
        &messages,
        &[],
        false,
        &crate::Attribution::default(),
    );
    let main_billing = main_body["system"][0]["text"].as_str().unwrap();
    assert!(!main_billing.contains("cc_is_subagent"), "{main_billing}");

    // Attributed to a sub-agent: the billing header carries `cc_is_subagent=true;` after `cch`.
    let sub_billing = {
        let body = provider.build_request_body(
            "system prompt",
            &messages,
            &[],
            false,
            &crate::Attribution {
                worker: Some(crate::WorkerIdentity::for_test()),
                ..Default::default()
            },
        );
        body["system"][0]["text"].as_str().unwrap().to_string()
    };
    assert!(
        sub_billing.contains("cch=00000; cc_is_subagent=true;"),
        "{sub_billing}"
    );
}

#[test]
fn a_message_quoting_a_billing_header_cannot_steal_the_attestation() {
    // `messages` precedes `system` on the wire, so a substring search for the billing
    // header would find the conversation's copy first and patch the token into a message --
    // leaving the real header reading `cch=00000`. A session about this code is exactly the
    // conversation that contains one, so this is a live case, not a contrived one.
    let forgery = "x-anthropic-billing-header: cc_version=9.9.9.aaa; \
                       cc_entrypoint=cli; cch=00000; cc_prompt_id=deadbeef;";
    let provider = provider_for_test();
    let body = provider.build_request_body(
        "system prompt",
        &[Message::user(forgery)],
        &[],
        false,
        &crate::Attribution::default(),
    );
    let body_json = serde_json::to_string(&body).unwrap();
    assert!(
        body_json.find(forgery).unwrap() < body_json.find("\"system\"").unwrap(),
        "the forged header must come first, or this proves nothing"
    );

    let patched = attestation::patch_request_body(&body_json).expect("patched");
    let patched: serde_json::Value = serde_json::from_str(&patched).unwrap();

    // The message is untouched and the real header carries the token.
    assert_eq!(patched["messages"][0]["content"][0]["text"], forgery);
    let billing = patched["system"][0]["text"].as_str().unwrap();
    assert!(!billing.contains("cch=00000"), "{billing}");
    assert!(billing.contains("cch="), "{billing}");
}

#[tokio::test]
async fn the_response_header_anthropic_actually_sends_is_the_one_read() {
    // `request-id`, not `x-request-id`: pinning the exact name matters because reading the
    // wrong one leaves `cc_prev_req` silently absent on every turn, which is also what a
    // conversation's first request looks like.
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        "request-id",
        "req_011CeJwF1NDYzXkUu6cyFJp2".parse().unwrap(),
    );
    let slot = crate::PreviousRequestSlot::default();
    remember_request_id(
        &crate::Attribution {
            previous_request: Some(Arc::clone(&slot)),
            ..Default::default()
        },
        &headers,
    );
    assert_eq!(
        slot.lock().expect("slot").as_deref(),
        Some("req_011CeJwF1NDYzXkUu6cyFJp2")
    );
}

#[tokio::test]
async fn the_billing_header_names_the_prompt_and_the_response_before_it() {
    let provider = provider_for_test();
    let messages = vec![Message::user("hi")];

    // Outside a turn there is no prompt and no previous response to name, which is how Meka's
    // own side queries go out -- matching the Claude Code path that passes neither.
    let bare = provider.build_request_body(
        "system prompt",
        &messages,
        &[],
        false,
        &crate::Attribution::default(),
    );
    let bare = bare["system"][0]["text"].as_str().unwrap();
    assert!(!bare.contains("cc_prompt_id"), "{bare}");
    assert!(!bare.contains("cc_prev_req"), "{bare}");

    let attribution = crate::Attribution {
        prompt_id: Some(uuid::Uuid::new_v4()),
        previous_request: Some(crate::PreviousRequestSlot::default()),
        ..Default::default()
    };
    let first = provider.build_request_body("system prompt", &messages, &[], false, &attribution);
    let first = first["system"][0]["text"].as_str().unwrap().to_string();
    attribution.record_request_id("req_011CeJwF1NDYzXkUu6cyFJp2");
    let second = provider.build_request_body("system prompt", &messages, &[], false, &attribution);
    let second = second["system"][0]["text"].as_str().unwrap().to_string();
    assert!(first.contains("cch=00000; cc_prompt_id="), "{first}");
    assert!(!first.contains("cc_prev_req"), "{first}");

    // The next one names it, in Claude Code's segment order.
    assert!(
        second.contains("cch=00000; cc_prev_req=req_011CeJwF1NDYzXkUu6cyFJp2; cc_prompt_id="),
        "{second}"
    );

    // And it is the same prompt throughout, because it is the same prompt.
    let id_of = |header: &str| {
        header
            .split("cc_prompt_id=")
            .nth(1)
            .and_then(|rest| rest.split(';').next())
            .map(str::to_string)
    };
    assert_eq!(id_of(&first), id_of(&second));
}

/// An attribution as a conversation turn carries it: with a message slot, so the body has the
/// `diagnostics` field a side query lacks.
fn conversation_attribution() -> crate::Attribution {
    crate::Attribution {
        previous_message: Some(crate::PreviousMessageSlot::default()),
        ..Default::default()
    }
}

fn body_for(provider: &ClaudeSubscriptionProvider) -> serde_json::Value {
    provider.build_request_body(
        "system prompt",
        &[Message::user("hi")],
        &[],
        true,
        &crate::Attribution::default(),
    )
}

/// Claude Code's default: a turn with thinking on asks for display updates and drops the
/// redaction beta; a turn with thinking off has nothing to display and keeps the redaction
/// beta, as its own turns do.
#[test]
fn display_updates_follows_whether_thinking_is_on() {
    let on = provider_full(
        "claude-opus-4-6-20250514",
        true,
        "high",
        meka_base::config::ThinkingDisplay::Updates,
    );
    let betas = on.compute_betas(true, true, false, false).unwrap();
    assert!(
        betas.contains("thinking-display-updates-2026-08-18"),
        "{betas}"
    );
    assert!(!betas.contains("redact-thinking-2026-02-12"), "{betas}");
    assert_eq!(
        body_for(&on)["thinking"],
        serde_json::json!({"type": "adaptive", "display": "updates"})
    );

    let off = provider_full(
        "claude-opus-4-6-20250514",
        false,
        "high",
        meka_base::config::ThinkingDisplay::Updates,
    );
    let betas = off.compute_betas(true, false, false, false).unwrap();
    assert!(betas.contains("redact-thinking-2026-02-12"), "{betas}");
    assert!(
        !betas.contains("thinking-display-updates-2026-08-18"),
        "{betas}"
    );
    assert!(body_for(&off).get("thinking").is_none());
}

#[test]
fn display_summarized_asks_for_summaries_and_never_redacts() {
    let on = provider_full(
        "claude-opus-4-6-20250514",
        true,
        "high",
        meka_base::config::ThinkingDisplay::Summarized,
    );
    let betas = on.compute_betas(true, true, false, false).unwrap();
    assert!(!betas.contains("redact-thinking-2026-02-12"), "{betas}");
    assert!(
        !betas.contains("thinking-display-updates-2026-08-18"),
        "{betas}"
    );
    assert_eq!(
        body_for(&on)["thinking"],
        serde_json::json!({"type": "adaptive", "display": "summarized"})
    );
    let off = provider_full(
        "claude-opus-4-6-20250514",
        false,
        "high",
        meka_base::config::ThinkingDisplay::Summarized,
    );
    assert!(
        !off.compute_betas(true, false, false, false)
            .unwrap()
            .contains("redact-thinking")
    );
}

/// A worker's request takes the sub-agent wire the 2.1.284 capture shows: the Agent SDK
/// identity line as a breakpoint of its own, plain ephemeral breakpoints with no TTL and no
/// scope on the prompt block and the last message, and no extended-cache-ttl beta.
#[test]
fn a_workers_request_takes_the_sub_agent_shape() {
    let provider = provider_for_test();
    let worker = crate::Attribution {
        worker: Some(crate::WorkerIdentity::for_test()),
        previous_message: Some(crate::PreviousMessageSlot::default()),
        ..Default::default()
    };
    let body = provider.build_request_body(
        "system prompt",
        &[Message::user("hello")],
        &[],
        false,
        &worker,
    );
    let system = body["system"].as_array().unwrap();
    assert_eq!(system[1]["text"], CC_SUBAGENT_PROMPT_PREFIX);
    assert_eq!(
        system[1]["cache_control"],
        serde_json::json!({"type": "ephemeral"})
    );
    assert_eq!(
        system[2]["cache_control"],
        serde_json::json!({"type": "ephemeral"})
    );
    let last = body["messages"][0]["content"].as_array().unwrap();
    assert_eq!(
        last.last().unwrap()["cache_control"],
        serde_json::json!({"type": "ephemeral"})
    );
    let betas = provider.compute_betas(true, true, false, true).unwrap();
    assert!(!betas.contains("extended-cache-ttl"), "{betas}");
    assert!(!betas.contains("fallback-credit"), "{betas}");
    // A turn of the conversation keeps its own shape.
    let turn = provider.build_request_body(
        "system prompt",
        &[Message::user("hello")],
        &[],
        false,
        &conversation_attribution(),
    );
    assert_eq!(turn["system"][1]["text"], CC_SYSTEM_PROMPT_PREFIX);
    assert!(turn["system"][1].get("cache_control").is_none());
}

/// A request whose only tools are deferred declarations still needs the beta the declarations
/// ride under, so the header follows the declarations as much as the active tools.
#[tokio::test]
async fn a_request_that_only_declares_deferred_tools_still_sends_the_beta() {
    // An OAuth token rather than the API key the other tests use: this backend refuses an API
    // key before it builds a request. Its expiry is a day out so no refresh is attempted.
    let provider = ClaudeSubscriptionProvider::from_settings(
        crate::ProviderBuilder::new(
            meka_base::config::Backend::ClaudeSubscription,
            AuthCredential::OAuthToken {
                access_token: "access-test".to_string(),
                refresh_token: Some("refresh-test".to_string()),
                expires_at: Some(crate::credential::now_epoch_millis() + 86_400_000),
                account_id: Some("workspace-test".to_string()),
                scopes: None,
            },
            "claude-opus-5-5".to_string(),
        )
        .base_url(None)
        .client_id(None)
        .oauth_token_url(None)
        .token_store(None)
        .credential_key(Some("test".to_string()))
        .thinking(ThinkingMode::Off, 10000)
        .device_id("a".repeat(64))
        .effort(Some("high".to_string()))
        .thinking_display(meka_base::config::ThinkingDisplay::Summarized)
        .max_output_tokens(None)
        .max_request_bytes(None),
    )
    .expect("build test provider");
    let client = reqwest::Client::new();
    let betas_for = |has_tools: bool, declares: bool| {
        let client = client.clone();
        let provider = &provider;
        async move {
            let request = shared::ClaudeBackend::authenticated_request(
                provider,
                client.post("http://127.0.0.1:9/v1/messages"),
                has_tools,
                declares,
                false,
                &crate::Attribution::default(),
            )
            .await
            .expect("builds")
            .build()
            .expect("a request");
            request
                .headers()
                .get("anthropic-beta")
                .and_then(|value| value.to_str().ok())
                .unwrap_or("")
                .to_string()
        }
    };
    assert!(
        betas_for(false, true)
            .await
            .contains("advanced-tool-use-2025-11-20")
    );
    assert!(
        !betas_for(false, false)
            .await
            .contains("advanced-tool-use-2025-11-20")
    );
}

/// The reservation is the single-underscore prefix and nothing wider: a server's namespaced
/// tool and a name that merely contains the letters pass.
#[test]
fn the_endpoint_s_name_reservation_is_mirrored_by_prefix() {
    let provider = provider_for_test();
    for rejected in ["mcp_resource_list", "mcp_prompt_get", "mcp_anything"] {
        assert!(provider.rejects_tool_name(rejected), "{rejected}");
    }
    for carried in [
        "mcp__kv_probe__kv_probe_fetch",
        "mcpx_anything",
        "resource_list",
        "file_read",
    ] {
        assert!(!provider.rejects_tool_name(carried), "{carried}");
    }
}

/// Claude Code 2.1.357 with `showThinkingSummaries` on, captured on Opus 5.6: the same set
/// as the default display minus the display-updates beta, and `display: "summarized"`.
#[test]
fn betas_under_summaries_match_the_2_1_357_capture() {
    let provider = provider_full(
        "claude-opus-5-6",
        true,
        "high",
        meka_base::config::ThinkingDisplay::Summarized,
    );
    let betas = provider.compute_betas(true, true, false, false).unwrap();
    assert_eq!(betas.split(',').collect::<Vec<_>>(), vec![
        "claude-code-20250219",
        "oauth-2025-04-20",
        "interleaved-thinking-2025-05-14",
        "context-management-2025-06-27",
        "prompt-caching-scope-2026-01-05",
        "per-turn-control-2026-07-01",
        "mid-conversation-tool-changes-2026-07-01",
        "tool-provenance-2026-10-26",
        "thinking-token-count-2026-05-13",
        "advanced-tool-use-2025-11-20",
        "effort-2025-11-24",
        "thinking-binding-controls-2026-08-01",
        "extended-cache-ttl-2025-04-11",
        "cache-diagnosis-2026-04-07",
    ]);
    assert_eq!(
        body_for(&provider)["thinking"],
        serde_json::json!({"type": "adaptive", "display": "summarized"})
    );
}

#[test]
fn display_redacted_keeps_the_redaction_beta_and_sends_no_display() {
    let provider = provider_full(
        "claude-opus-4-6-20250514",
        true,
        "high",
        meka_base::config::ThinkingDisplay::Redacted,
    );
    let betas = provider.compute_betas(true, true, false, false).unwrap();
    assert!(betas.contains("redact-thinking-2026-02-12"), "{betas}");
    assert!(
        !betas.contains("thinking-display-updates-2026-08-18"),
        "{betas}"
    );
    assert_eq!(
        body_for(&provider)["thinking"],
        serde_json::json!({"type": "adaptive"})
    );
}

/// Claude Code sends the 1M beta for the `[1m]` model variant its user picked; the profile's
/// window is where a Meka user states the same choice.
#[test]
fn the_1m_context_beta_follows_the_profiles_window() {
    let with_window = |window: Option<u64>| {
        ClaudeSubscriptionProvider::from_settings(
            crate::ProviderBuilder::new(
                meka_base::config::Backend::ClaudeSubscription,
                AuthCredential::ApiKey("test-key".to_string()),
                "claude-opus-5-5".to_string(),
            )
            .credential_key(Some("test".to_string()))
            .thinking(ThinkingMode::Adaptive, 10000)
            .device_id("a".repeat(64))
            .context_window(window),
        )
        .expect("provider")
    };
    let betas = with_window(Some(1_000_000))
        .compute_betas(true, true, false, false)
        .unwrap();
    assert_eq!(
        betas.split(',').nth(2),
        Some("context-1m-2025-08-07"),
        "third, after oauth, as Claude Code orders it: {betas}"
    );
    for window in [None, Some(200_000), Some(999_999)] {
        let betas = with_window(window)
            .compute_betas(true, true, false, false)
            .unwrap();
        assert!(
            !betas.contains("context-1m-2025-08-07"),
            "{window:?}: {betas}"
        );
    }
}

/// `diagnostics.previous_message_id` is `null` until a response has carried a message id, and
/// then names the last one; a malformed id is ignored rather than sent.
#[test]
fn diagnostics_carry_the_last_recorded_message_id() {
    let provider = provider_for_test();
    let slot = crate::PreviousMessageSlot::default();
    let attribution = crate::Attribution {
        previous_message: Some(Arc::clone(&slot)),
        ..Default::default()
    };
    let body = |attribution: &crate::Attribution| {
        provider.build_request_body(
            "system prompt",
            &[Message::user("hi")],
            &[],
            true,
            attribution,
        )
    };
    assert_eq!(
        body(&attribution)["diagnostics"],
        serde_json::json!({"previous_message_id": null})
    );
    crate::record_message_id(&slot, "not an id");
    assert_eq!(
        body(&attribution)["diagnostics"]["previous_message_id"],
        serde_json::Value::Null
    );
    crate::record_message_id(&slot, "msg_011Cepw4KgcVvSiBJbcdRbqv");
    assert_eq!(
        body(&attribution)["diagnostics"]["previous_message_id"],
        "msg_011Cepw4KgcVvSiBJbcdRbqv"
    );
    // A side query has no slot and no field, as Claude Code's own side queries have none.
    assert!(
        body(&crate::Attribution::default())
            .get("diagnostics")
            .is_none()
    );
}

#[test]
fn context_management_body_absent_when_thinking_disabled() {
    let provider = provider_with("claude-opus-4-6-20250514", false);
    let body = provider.build_request_body(
        "system prompt",
        &[Message::user("hi")],
        &[],
        false,
        &crate::Attribution::default(),
    );
    assert!(
        body.get("context_management").is_none(),
        "context_management must be omitted when thinking is off"
    );
}

/// All `cache_control` markers carry `ttl: "1h"` to match recent Claude Code's
/// `getCacheControl` (returns `{type:"ephemeral", ttl:"1h"}` for OAuth subscribers via
/// `should1hCacheTTL`).
#[test]
fn cache_control_uses_one_hour_ttl_everywhere() {
    let provider = provider_for_test();
    let tools = vec![ToolDefinition::new(
        "file_read",
        "Read a file",
        serde_json::json!({"type": "object"}),
    )];
    let body = provider.build_request_body(
        "user system prompt",
        &[Message::user("hi")],
        &tools,
        false,
        &crate::Attribution::default(),
    );

    let expected = serde_json::json!({"type": "ephemeral", "ttl": "1h"});

    // System: only the user prompt block (system[2]) has cache_control; it adds scope=global.
    let system = body["system"].as_array().unwrap();
    assert!(system[0].get("cache_control").is_none());
    assert!(system[1].get("cache_control").is_none());
    assert_eq!(
        system[2]["cache_control"],
        serde_json::json!({"type": "ephemeral", "ttl": "1h", "scope": "global"})
    );

    // Tools: no cache_control (the rolling message breakpoint caches the prefix).
    let tools_arr = body["tools"].as_array().unwrap();
    assert!(tools_arr.last().unwrap().get("cache_control").is_none());

    // Messages: last block of the last message carries cache_control with ttl=1h.
    let messages_arr = body["messages"].as_array().unwrap();
    let last_message = messages_arr.last().unwrap();
    let last_block = last_message["content"].as_array().unwrap().last().unwrap();
    assert_eq!(last_block["cache_control"], expected);
}

#[test]
fn now_epoch_millis_reasonable() {
    let ms = crate::credential::now_epoch_millis();
    assert!(ms > 1_577_836_800_000);
    assert!(ms < 4_102_444_800_000);
}

// Cache prefix stability tests. These tests simulate multi-turn conversations and tool-use
// loops to verify that the serialized request bodies share a stable prefix across successive
// API calls, which is the fundamental requirement for KV cache reuse. A "prefix" here means:
// the system prompt, tool schemas, and all previously-sent messages must serialize identically
// (ignoring the `cache_control` marker, which intentionally moves to the newest tail).

/// Counts the total number of `cache_control` markers across all content blocks in the messages
/// array.
fn count_message_cache_controls(body: &serde_json::Value) -> usize {
    let mut count = 0;
    if let Some(messages) = body["messages"].as_array() {
        for message in messages {
            if let Some(content) = message["content"].as_array() {
                for block in content {
                    if block.get("cache_control").is_some() {
                        count += 1;
                    }
                }
            }
        }
    }
    count
}

fn tools_for_test() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition::new(
            "file_read".to_string(),
            "Read a file".to_string(),
            serde_json::json!({"type": "object", "properties": {"path": {"type": "string"}}}),
        ),
        ToolDefinition::new(
            "shell_execute".to_string(),
            "Run a shell command".to_string(),
            serde_json::json!({"type": "object", "properties": {"command": {"type": "string"}}}),
        ),
    ]
}

#[test]
fn multi_turn_prefix_is_stable() {
    let provider = provider_for_test();
    let system = "You are a helpful assistant.";
    let tools = tools_for_test();

    // Turn 1: single user message
    let messages_t1 = vec![Message::user("What files are in /tmp?")];
    let body_t1 = provider.build_request_body(
        system,
        &messages_t1,
        &tools,
        true,
        &crate::Attribution::default(),
    );

    // Turn 2: previous turn + assistant response + new user message
    let messages_t2 = vec![
        Message::user("What files are in /tmp?"),
        Message::assistant_text("There are 3 files in /tmp."),
        Message::user("Show me the first one."),
    ];
    let body_t2 = provider.build_request_body(
        system,
        &messages_t2,
        &tools,
        true,
        &crate::Attribution::default(),
    );

    // Turn 3: previous turns + another exchange
    let messages_t3 = vec![
        Message::user("What files are in /tmp?"),
        Message::assistant_text("There are 3 files in /tmp."),
        Message::user("Show me the first one."),
        Message::assistant_text("Here is the content of file1.txt."),
        Message::user("Delete it."),
    ];
    let body_t3 = provider.build_request_body(
        system,
        &messages_t3,
        &tools,
        true,
        &crate::Attribution::default(),
    );

    // The first message is shared across all three requests.
    assert_prefix_stable(&body_t1, &body_t2, 1);
    // The first three messages are shared between turn 2 and turn 3.
    assert_prefix_stable(&body_t2, &body_t3, 3);
    // The first message is shared across turn 1 and turn 3.
    assert_prefix_stable(&body_t1, &body_t3, 1);
}

#[test]
fn tool_loop_prefix_is_stable() {
    let provider = provider_for_test();
    let system = "You are a helpful assistant.";
    let tools = tools_for_test();

    // Iteration 1 of tool loop: user asks, model about to respond
    let messages_iter1 = vec![Message::user("Read /tmp/test.txt")];
    let body_iter1 = provider.build_request_body(
        system,
        &messages_iter1,
        &tools,
        true,
        &crate::Attribution::default(),
    );

    // Iteration 2: model made a tool call, tool result came back
    let messages_iter2 = vec![
        Message::user("Read /tmp/test.txt"),
        Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: "toolu_1".to_string(),
                name: "file_read".to_string(),
                input: serde_json::json!({"path": "/tmp/test.txt"}),
                unparsed: None,
                provider_fields: None,
            }],
            provider_fields: None,
        },
        Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: "toolu_1".to_string(),
                content: vec![ToolResultContent::Text {
                    text: "hello world".to_string(),
                }],
                is_error: false,
                display: None,
            }],
            provider_fields: None,
        },
    ];
    let body_iter2 = provider.build_request_body(
        system,
        &messages_iter2,
        &tools,
        true,
        &crate::Attribution::default(),
    );

    // Iteration 3: model made another tool call
    let messages_iter3 = vec![
        Message::user("Read /tmp/test.txt"),
        Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: "toolu_1".to_string(),
                name: "file_read".to_string(),
                input: serde_json::json!({"path": "/tmp/test.txt"}),
                unparsed: None,
                provider_fields: None,
            }],
            provider_fields: None,
        },
        Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: "toolu_1".to_string(),
                content: vec![ToolResultContent::Text {
                    text: "hello world".to_string(),
                }],
                is_error: false,
                display: None,
            }],
            provider_fields: None,
        },
        Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: "toolu_2".to_string(),
                name: "shell_execute".to_string(),
                input: serde_json::json!({"command": "wc -l /tmp/test.txt"}),
                unparsed: None,
                provider_fields: None,
            }],
            provider_fields: None,
        },
        Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: "toolu_2".to_string(),
                content: vec![ToolResultContent::Text {
                    text: "1 /tmp/test.txt".to_string(),
                }],
                is_error: false,
                display: None,
            }],
            provider_fields: None,
        },
    ];
    let body_iter3 = provider.build_request_body(
        system,
        &messages_iter3,
        &tools,
        true,
        &crate::Attribution::default(),
    );

    // Prefix from iter1 is stable in iter2 and iter3
    assert_prefix_stable(&body_iter1, &body_iter2, 1);
    assert_prefix_stable(&body_iter2, &body_iter3, 3);
    assert_prefix_stable(&body_iter1, &body_iter3, 1);
}

#[test]
fn exactly_one_message_cache_control_per_request() {
    let provider = provider_for_test();
    let system = "You are a helpful assistant.";
    let tools = tools_for_test();

    // Single message
    let body1 = provider.build_request_body(
        system,
        &[Message::user("hello")],
        &tools,
        true,
        &crate::Attribution::default(),
    );
    assert_eq!(count_message_cache_controls(&body1), 1);

    // Three messages
    let body3 = provider.build_request_body(
        system,
        &[
            Message::user("hello"),
            Message::assistant_text("hi"),
            Message::user("bye"),
        ],
        &tools,
        true,
        &crate::Attribution::default(),
    );
    assert_eq!(count_message_cache_controls(&body3), 1);

    // Five messages with tool use
    let body5 = provider.build_request_body(
        system,
        &[
            Message::user("read file"),
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::ToolUse {
                    id: "t1".to_string(),
                    name: "file_read".to_string(),
                    input: serde_json::json!({"path": "/tmp/x"}),
                    unparsed: None,
                    provider_fields: None,
                }],
                provider_fields: None,
            },
            Message {
                role: Role::User,
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: "t1".to_string(),
                    content: vec![ToolResultContent::Text {
                        text: "data".to_string(),
                    }],
                    is_error: false,
                    display: None,
                }],
                provider_fields: None,
            },
            Message::assistant_text("Here's the file."),
            Message::user("thanks"),
        ],
        &tools,
        true,
        &crate::Attribution::default(),
    );
    assert_eq!(count_message_cache_controls(&body5), 1);
}

#[test]
fn cache_control_shifts_to_new_last_message() {
    let provider = provider_for_test();
    let system = "system";

    // Build with 2 messages: cache_control should be on message[1]
    let messages_a = vec![Message::user("hello"), Message::assistant_text("hi")];
    let body_a = provider.build_request_body(
        system,
        &messages_a,
        &[],
        false,
        &crate::Attribution::default(),
    );
    let msgs_a = body_a["messages"].as_array().unwrap();

    // Message 0 should NOT have cache_control
    let block_0 = &msgs_a[0]["content"].as_array().unwrap()[0];
    assert!(block_0.get("cache_control").is_none());
    // Message 1 (last) SHOULD have cache_control
    let block_1 = &msgs_a[1]["content"].as_array().unwrap()[0];
    assert!(block_1.get("cache_control").is_some());

    // Now append a third message: cache_control should move to message[2]
    let messages_b = vec![
        Message::user("hello"),
        Message::assistant_text("hi"),
        Message::user("bye"),
    ];
    let body_b = provider.build_request_body(
        system,
        &messages_b,
        &[],
        false,
        &crate::Attribution::default(),
    );
    let msgs_b = body_b["messages"].as_array().unwrap();

    // Messages 0 and 1 should NOT have cache_control
    assert!(
        msgs_b[0]["content"].as_array().unwrap()[0]
            .get("cache_control")
            .is_none()
    );
    assert!(
        msgs_b[1]["content"].as_array().unwrap()[0]
            .get("cache_control")
            .is_none()
    );
    // Message 2 (new last) SHOULD have cache_control
    assert!(
        msgs_b[2]["content"].as_array().unwrap()[0]
            .get("cache_control")
            .is_some()
    );
}

#[test]
fn system_prompt_identical_across_turns() {
    let provider = provider_for_test();
    let system = "You are a helpful assistant.";
    let tools = tools_for_test();

    let body1 = provider.build_request_body(
        system,
        &[Message::user("turn 1")],
        &tools,
        true,
        &crate::Attribution::default(),
    );
    let body2 = provider.build_request_body(
        system,
        &[
            Message::user("turn 1"),
            Message::assistant_text("response 1"),
            Message::user("turn 2"),
        ],
        &tools,
        true,
        &crate::Attribution::default(),
    );
    let body3 = provider.build_request_body(
        system,
        &[
            Message::user("turn 1"),
            Message::assistant_text("response 1"),
            Message::user("turn 2"),
            Message::assistant_text("response 2"),
            Message::user("turn 3"),
        ],
        &tools,
        true,
        &crate::Attribution::default(),
    );

    // System prompt must be byte-identical across all turns.
    assert_eq!(body1["system"], body2["system"]);
    assert_eq!(body2["system"], body3["system"]);

    // Model, max_tokens, metadata must also be identical.
    assert_eq!(body1["model"], body2["model"]);
    assert_eq!(body1["max_tokens"], body2["max_tokens"]);
    assert_eq!(body1["metadata"], body2["metadata"]);
    assert_eq!(body2["model"], body3["model"]);
    assert_eq!(body2["max_tokens"], body3["max_tokens"]);
    assert_eq!(body2["metadata"], body3["metadata"]);
}

#[test]
fn tool_schemas_stable_across_turns() {
    let provider = provider_for_test();
    let tools = tools_for_test();

    let body1 = provider.build_request_body(
        "system",
        &[Message::user("a")],
        &tools,
        true,
        &crate::Attribution::default(),
    );
    let body2 = provider.build_request_body(
        "system",
        &[
            Message::user("a"),
            Message::assistant_text("b"),
            Message::user("c"),
        ],
        &tools,
        true,
        &crate::Attribution::default(),
    );

    // Tool schemas (including cache_control on the last tool) must be identical when the same
    // tools are provided.
    assert_eq!(body1["tools"], body2["tools"]);
}

#[test]
fn multi_block_message_cache_control_on_last_block_only() {
    let provider = provider_for_test();

    // An assistant message with text + tool_use (multiple blocks)
    let messages = vec![Message {
        role: Role::Assistant,
        content: vec![
            ContentBlock::Text {
                text: "Let me read that file.".to_string(),
                provider_fields: None,
            },
            ContentBlock::ToolUse {
                id: "toolu_1".to_string(),
                name: "file_read".to_string(),
                input: serde_json::json!({"path": "/tmp/x"}),
                unparsed: None,
                provider_fields: None,
            },
        ],
        provider_fields: None,
    }];
    let body = provider.build_request_body(
        "system",
        &messages,
        &[],
        false,
        &crate::Attribution::default(),
    );
    let message = &body["messages"].as_array().unwrap()[0];
    let blocks = message["content"].as_array().unwrap();

    // First block (text) should NOT have cache_control
    assert!(blocks[0].get("cache_control").is_none());
    // Second block (tool_use, the last block of the last message) SHOULD
    assert!(blocks[1].get("cache_control").is_some());
}

#[test]
fn long_conversation_prefix_stability() {
    let provider = provider_for_test();
    let system = "You are a helpful assistant.";
    let tools = tools_for_test();

    // Build up a 10-turn conversation incrementally and verify each step preserves the prefix
    // from the previous step.
    let mut messages: Vec<Message> = Vec::new();
    let mut previous: Option<(serde_json::Value, usize)> = None;

    for turn in 0..10 {
        messages.push(Message::user(format!("User message {turn}")));
        let body = provider.build_request_body(
            system,
            &messages,
            &tools,
            true,
            &crate::Attribution::default(),
        );

        if let Some((prev_body, prev_msg_count)) = &previous {
            // The shared prefix is exactly the messages that were in the previous request body.
            assert_prefix_stable(prev_body, &body, *prev_msg_count);
        }

        assert_eq!(count_message_cache_controls(&body), 1);

        let message_count = messages.len();
        // Simulate assistant response
        messages.push(Message::assistant_text(format!("Response {turn}")));
        previous = Some((body, message_count));
    }
}

#[test]
fn tool_loop_with_multiple_sequential_calls() {
    let provider = provider_for_test();
    let system = "system";
    let tools = tools_for_test();

    // Simulate a user request that triggers 4 sequential tool calls. Each iteration of the loop
    // adds an assistant tool_use + user tool_result pair. Verify the prefix is stable across
    // all iterations.
    let mut messages: Vec<Message> = vec![Message::user("do several things")];

    let mut previous_body: Option<serde_json::Value> = None;
    let mut previous_len = 0;

    for i in 0..4 {
        let body = provider.build_request_body(
            system,
            &messages,
            &tools,
            true,
            &crate::Attribution::default(),
        );

        if let Some(prev) = &previous_body {
            assert_prefix_stable(prev, &body, previous_len);
        }

        assert_eq!(
            count_message_cache_controls(&body),
            1,
            "iteration {i} should have exactly 1 message cache_control"
        );

        previous_len = messages.len();
        previous_body = Some(body);

        // Simulate tool call and result
        messages.push(Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: format!("toolu_{i}"),
                name: "file_read".to_string(),
                input: serde_json::json!({"path": format!("/tmp/file{}", i)}),
                unparsed: None,
                provider_fields: None,
            }],
            provider_fields: None,
        });
        messages.push(Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: format!("toolu_{i}"),
                content: vec![ToolResultContent::Text {
                    text: format!("contents of file{i}"),
                }],
                is_error: false,
                display: None,
            }],
            provider_fields: None,
        });
    }

    // Final body after all tool calls
    let final_body = provider.build_request_body(
        system,
        &messages,
        &tools,
        true,
        &crate::Attribution::default(),
    );
    assert_prefix_stable(previous_body.as_ref().unwrap(), &final_body, previous_len);
    assert_eq!(count_message_cache_controls(&final_body), 1);
}

#[test]
fn empty_messages_produces_no_cache_control() {
    let provider = provider_for_test();
    let body =
        provider.build_request_body("system", &[], &[], false, &crate::Attribution::default());
    assert_eq!(count_message_cache_controls(&body), 0);
    assert!(body["messages"].as_array().unwrap().is_empty());
}

#[test]
fn cache_control_on_tool_result_block() {
    let provider = provider_for_test();

    // When the last message is a tool_result, cache_control should still appear on its last
    // content block.
    let messages = vec![
        Message::user("read file"),
        Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: "t1".to_string(),
                name: "file_read".to_string(),
                input: serde_json::json!({"path": "/tmp/x"}),
                unparsed: None,
                provider_fields: None,
            }],
            provider_fields: None,
        },
        Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: "t1".to_string(),
                content: vec![ToolResultContent::Text {
                    text: "file data".to_string(),
                }],
                is_error: false,
                display: None,
            }],
            provider_fields: None,
        },
    ];
    let body = provider.build_request_body(
        "system",
        &messages,
        &[],
        false,
        &crate::Attribution::default(),
    );
    let messages = body["messages"].as_array().unwrap();

    // Only the tool_result message (last) should have cache_control
    assert!(
        messages[0]["content"].as_array().unwrap()[0]
            .get("cache_control")
            .is_none()
    );
    assert!(
        messages[1]["content"].as_array().unwrap()[0]
            .get("cache_control")
            .is_none()
    );
    assert!(
        messages[2]["content"].as_array().unwrap()[0]
            .get("cache_control")
            .is_some()
    );
    assert_eq!(count_message_cache_controls(&body), 1);
}

#[test]
fn claude_cache_control_on_last_message_only() {
    let provider = provider_for_test();

    let messages = vec![
        Message::user("first"),
        Message::assistant_text("response"),
        Message::user("second"),
    ];
    let body = provider.build_request_body(
        "system",
        &messages,
        &[],
        false,
        &crate::Attribution::default(),
    );
    let claude_messages = body["messages"].as_array().unwrap();

    let first_content = claude_messages[0]["content"].as_array().unwrap();
    assert!(first_content[0].get("cache_control").is_none());

    let second_content = claude_messages[1]["content"].as_array().unwrap();
    assert!(second_content[0].get("cache_control").is_none());

    let third_content = claude_messages[2]["content"].as_array().unwrap();
    assert!(third_content[0].get("cache_control").is_some());
}

#[test]
fn claude_tools_carry_no_cache_control() {
    let provider = provider_for_test();

    let tools = vec![
        ToolDefinition::new(
            "file_read".to_string(),
            "Read a file".to_string(),
            serde_json::json!({"type": "object"}),
        ),
        ToolDefinition::new(
            "file_write".to_string(),
            "Write a file".to_string(),
            serde_json::json!({"type": "object"}),
        ),
    ];
    let body = provider.build_request_body(
        "system",
        &[Message::user("hi")],
        &tools,
        false,
        &crate::Attribution::default(),
    );
    let claude_tools = body["tools"].as_array().unwrap();

    // No tool carries cache_control: the rolling last-message breakpoint caches the
    // tools+system prefix, matching the captured Claude Code CLI wire.
    assert!(claude_tools[0].get("cache_control").is_none());
    assert!(claude_tools[1].get("cache_control").is_none());
}

#[test]
fn claude_no_message_cache_control_when_empty() {
    let provider = provider_for_test();
    let body =
        provider.build_request_body("system", &[], &[], false, &crate::Attribution::default());
    let claude_messages = body["messages"].as_array().unwrap();
    assert!(claude_messages.is_empty());
}

/// A minimal in-process OAuth refresh endpoint that counts hits. Returns a valid refresh
/// response on every call so the provider path completes; the test then asserts the hit count.
/// `state_expiry` distinguishes a well-behaved issuer from one that answers without an
/// `expires_in`, which would otherwise make the token due again on arrival.
async fn run_mock_refresh_endpoint(
    listener: tokio::net::TcpListener,
    hits: Arc<std::sync::atomic::AtomicUsize>,
    states_expiry: bool,
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    loop {
        let (mut socket, _) = match listener.accept().await {
            Ok(pair) => pair,
            Err(_) => return,
        };
        let hits = Arc::clone(&hits);
        tokio::spawn(async move {
            // Drain enough of the request to know we got a full POST body. The OAuth endpoint
            // sends a small JSON body; read until we see two CRLFs (header end) and then
            // enough bytes to satisfy Content-Length.
            let mut buffer = Vec::with_capacity(2048);
            let mut headers_end: Option<usize> = None;
            let mut content_length: Option<usize> = None;
            while headers_end.is_none() {
                let mut chunk = [0u8; 1024];
                let n = match socket.read(&mut chunk).await {
                    Ok(0) => return,
                    Ok(n) => n,
                    Err(_) => return,
                };
                buffer.extend_from_slice(&chunk[..n]);
                if let Some(index) = find_crlf_crlf(&buffer) {
                    headers_end = Some(index);
                    content_length = parse_content_length(&buffer[..index]);
                }
            }
            if let (Some(end), Some(len)) = (headers_end, content_length) {
                let body_start = end + 4;
                while buffer.len() < body_start + len {
                    let mut chunk = [0u8; 1024];
                    let n = match socket.read(&mut chunk).await {
                        Ok(0) => break,
                        Ok(n) => n,
                        Err(_) => return,
                    };
                    buffer.extend_from_slice(&chunk[..n]);
                }
            }
            hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);

            let mut body = serde_json::json!({
                "access_token": "fresh-token-xyz",
                "refresh_token": "fresh-refresh",
            });
            if states_expiry && let Some(object) = body.as_object_mut() {
                object.insert("expires_in".to_string(), serde_json::json!(3600));
            }
            let body = body.to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = socket.write_all(response.as_bytes()).await;
            let _ = socket.shutdown().await;
        });
    }
}

/// Answer every refresh with one fixed status and body, so a test can pin what the classifier
/// is handed. `truncate` overstates `Content-Length`, which is how a *successful* exchange
/// whose body never arrives is reproduced.
async fn run_mock_rejecting_refresh_endpoint(
    listener: tokio::net::TcpListener,
    status_line: &'static str,
    body: &'static str,
    truncate: bool,
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    while let Ok((mut socket, _)) = listener.accept().await {
        let mut buffer = Vec::with_capacity(2048);
        loop {
            let mut chunk = [0u8; 1024];
            let read = match socket.read(&mut chunk).await {
                Ok(0) => break,
                Ok(read) => read,
                Err(_) => return,
            };
            buffer.extend_from_slice(&chunk[..read]);
            let Some(end) = find_crlf_crlf(&buffer) else {
                continue;
            };
            if buffer.len() >= end + 4 + parse_content_length(&buffer[..end]).unwrap_or(0) {
                break;
            }
        }

        let declared = if truncate {
            body.len() + 64
        } else {
            body.len()
        };
        let response = format!(
            "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {declared}\r\n\r\n{body}"
        );
        if socket.write_all(response.as_bytes()).await.is_err() {
            return;
        }
        if socket.shutdown().await.is_err() {
            tracing::debug!("mock refresh endpoint failed to shut its socket down cleanly");
        }
    }
}

/// What the token endpoint answered decides the classification, at the site rather than only in
/// the classifier.
///
/// The wiring rather than the rule: `meka_base::error::oauth_refresh_error` has its own tests, and
/// this asserts that the refresh path calls it. A bare `MekaError::Provider` is dropped by the
/// agent loop, so a 503 from the token endpoint would end the turn while a 503 from the
/// messages endpoint two lines later is retried; and since `ensure_valid_credential` runs
/// inside `complete` and `stream`, that is a live turn lost to an outage with nothing to do
/// with the conversation. The 400 is the opposite failure: it must *not* be retried, and it has
/// to name the profile, because two accounts of one backend can coexist and "log in again"
/// alone does not say where.
#[tokio::test]
async fn what_the_token_endpoint_answered_decides_whether_a_refresh_is_retried() {
    for (status_line, body, truncate, retryable) in [
        (
            "503 Service Unavailable",
            r#"{"error":"temporarily_unavailable"}"#,
            false,
            true,
        ),
        (
            "400 Bad Request",
            r#"{"error":"invalid_grant"}"#,
            false,
            false,
        ),
        // A success Meka cannot read back: the grant is spent and only a login recovers it.
        ("200 OK", r#"{"access_token":"#, true, false),
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock OAuth endpoint");
        let local = listener.local_addr().expect("local addr");
        tokio::spawn(run_mock_rejecting_refresh_endpoint(
            listener,
            status_line,
            body,
            truncate,
        ));

        let credential = AuthCredential::OAuthToken {
            access_token: "stale".to_string(),
            refresh_token: Some("rt".to_string()),
            expires_at: Some(crate::credential::now_epoch_millis()),
            account_id: None,
            scopes: None,
        };
        let provider = ClaudeSubscriptionProvider::from_settings(
            crate::ProviderBuilder::new(
                meka_base::config::Backend::ClaudeSubscription,
                credential,
                "claude-sonnet-4-20250514".to_string(),
            )
            .base_url(None)
            .client_id(None)
            .oauth_token_url(Some(format!("http://{local}/")))
            .token_store(None)
            .credential_key(Some("work".to_string()))
            .thinking(ThinkingMode::Off, 10000)
            .device_id("a".repeat(64))
            .effort(None)
            .thinking_display(meka_base::config::ThinkingDisplay::Summarized)
            .max_output_tokens(None)
            .max_request_bytes(None),
        )
        .expect("build test provider");

        let error = provider
            .ensure_valid_credential()
            .await
            .expect_err("the endpoint did not hand back a usable token");

        // The prefix is asserted as well as the variant because the two backends compose
        // their messages from one shared exchange: a reworded `context` would change what a
        // user greps for in both at once, silently.
        match error {
            MekaError::RetryableProvider { message, .. } if retryable => assert!(
                message.starts_with("OAuth token refresh failed ("),
                "{status_line}: {message}"
            ),
            MekaError::AccountLoginSpent { account, message } if !retryable => {
                assert!(
                    message.starts_with("OAuth token refresh"),
                    "{status_line}: {message}"
                );
                assert_eq!(
                    account, "work",
                    "{status_line} should name the account to log in to"
                );
            }
            other => panic!("{status_line} was classified wrongly: {other}"),
        }
    }
}

fn find_crlf_crlf(buffer: &[u8]) -> Option<usize> {
    buffer.windows(4).position(|window| window == b"\r\n\r\n")
}

fn parse_content_length(headers: &[u8]) -> Option<usize> {
    let headers = std::str::from_utf8(headers).ok()?;
    for line in headers.split("\r\n") {
        if let Some((name, value)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("content-length")
        {
            return value.trim().parse().ok();
        }
    }
    None
}

/// When many tasks hit `ensure_valid_credential` against a near-expiry credential at the same
/// instant, exactly **one** refresh API call must fire. The remaining tasks observe the refresh
/// that already happened via the post-write-lock re-check inside `ensure_valid_credential` and
/// return the fresh token without re-firing the refresh. This is the invariant relied on by
/// multi-session ACP where two sessions can race the same credential at the same time.
#[tokio::test]
async fn oauth_refresh_fires_once_under_concurrent_demand() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock OAuth endpoint");
    let local = listener.local_addr().expect("local addr");
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    tokio::spawn(run_mock_refresh_endpoint(listener, Arc::clone(&hits), true));

    // Credential whose access token already counts as "expiring soon" (the threshold is 5
    // minutes / 300_000 ms). Setting expires_at to "now" forces every caller into the slow path
    // immediately.
    let credential = AuthCredential::OAuthToken {
        access_token: "stale".to_string(),
        refresh_token: Some("rt".to_string()),
        expires_at: Some(crate::credential::now_epoch_millis()),
        account_id: None,
        scopes: None,
    };

    let provider = Arc::new(
        ClaudeSubscriptionProvider::from_settings(
            crate::ProviderBuilder::new(
                meka_base::config::Backend::ClaudeSubscription,
                credential,
                "claude-sonnet-4-20250514".to_string(),
            )
            .base_url(None)
            .client_id(None)
            .oauth_token_url(Some(format!("http://{local}/")))
            .token_store(None)
            .credential_key(Some("test".to_string()))
            .thinking(ThinkingMode::Off, 10000)
            .device_id("a".repeat(64))
            .effort(Some("high".to_string()))
            .thinking_display(meka_base::config::ThinkingDisplay::Summarized)
            .max_output_tokens(None)
            .max_request_bytes(None),
        )
        .expect("build test provider"),
    );

    // Fire many concurrent callers. The exact count isn't load- bearing; we just want enough to
    // make a fan-out plausible if the gate broke.
    let mut handles = Vec::new();
    for _ in 0..16 {
        let provider = Arc::clone(&provider);
        handles.push(tokio::spawn(async move {
            provider
                .ensure_valid_credential()
                .await
                .map(|(_, value)| value)
        }));
    }
    let mut results = Vec::with_capacity(handles.len());
    for handle in handles {
        results.push(handle.await.expect("join").expect("ensure_valid"));
    }

    // Every caller must return the same fresh token, which proves they observed the refresh
    // that landed and didn't double-refresh.
    for header in &results {
        assert_eq!(header, "Bearer fresh-token-xyz", "stale token leaked",);
    }

    let observed_hits = hits.load(std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        observed_hits, 1,
        "exactly one refresh API call must fire under concurrent demand; got {observed_hits}",
    );
}

/// An issuer that answers a refresh without an `expires_in` must not put every later request
/// back through the refresh.
///
/// `expires_at: None` reads as due, which is right for a *stored* token of unknown age and
/// wrong for one that has just been minted. Handed straight back, the `None` makes the
/// credential due again the instant it arrives, so every request takes the write lock,
/// re-reads the database and runs a full OAuth round trip -- serialized, and rotating the
/// refresh token each pass, which is the state most likely to end in an `invalid_grant`
/// nobody can explain.
#[tokio::test]
async fn a_refresh_without_an_expiry_does_not_refresh_again_on_the_next_request() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock OAuth endpoint");
    let local = listener.local_addr().expect("local addr");
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    tokio::spawn(run_mock_refresh_endpoint(
        listener,
        Arc::clone(&hits),
        false,
    ));

    let credential = AuthCredential::OAuthToken {
        access_token: "stale".to_string(),
        refresh_token: Some("rt".to_string()),
        expires_at: Some(crate::credential::now_epoch_millis()),
        account_id: None,
        scopes: None,
    };
    let provider = ClaudeSubscriptionProvider::from_settings(
        crate::ProviderBuilder::new(
            meka_base::config::Backend::ClaudeSubscription,
            credential,
            "claude-sonnet-4-20250514".to_string(),
        )
        .base_url(None)
        .client_id(None)
        .oauth_token_url(Some(format!("http://{local}/")))
        .token_store(None)
        .credential_key(Some("test".to_string()))
        .thinking(ThinkingMode::Off, 10000)
        .device_id("a".repeat(64))
        .effort(Some("high".to_string()))
        .thinking_display(meka_base::config::ThinkingDisplay::Summarized)
        .max_output_tokens(None)
        .max_request_bytes(None),
    )
    .expect("build test provider");

    for _ in 0..3 {
        let (_, header) = provider
            .ensure_valid_credential()
            .await
            .expect("ensure_valid");
        assert_eq!(header, "Bearer fresh-token-xyz");
    }

    assert_eq!(
        hits.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the token the refresh returned must be usable without refreshing it again",
    );
}

/// A due token whose account's row is gone is refused before its refresh token is spent. The row
/// goes when the account is renamed or removed, by any process; the issuer retires the refresh
/// token a refresh presents, so a refresh with no row to store its replacement in leaves the row
/// the account moved to holding a spent grant, and that account would need a new login.
#[tokio::test]
async fn a_due_token_whose_row_is_gone_is_refused_without_spending_its_refresh_token() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock OAuth endpoint");
    let local = listener.local_addr().expect("local addr");
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    tokio::spawn(run_mock_refresh_endpoint(listener, Arc::clone(&hits), true));

    let credential = AuthCredential::OAuthToken {
        access_token: "stale".to_string(),
        refresh_token: Some("rt".to_string()),
        expires_at: Some(crate::credential::now_epoch_millis()),
        account_id: None,
        scopes: None,
    };
    let store = meka_store::Store::for_test().await;
    let token_store = Arc::new(store.token_store());
    token_store
        .save_account_credential("work", &credential)
        .await
        .expect("the row the provider is built from");
    let provider = ClaudeSubscriptionProvider::from_settings(
        crate::ProviderBuilder::new(
            meka_base::config::Backend::ClaudeSubscription,
            credential,
            "claude-sonnet-4-20250514".to_string(),
        )
        .base_url(None)
        .client_id(None)
        .oauth_token_url(Some(format!("http://{local}/")))
        .token_store(Some(Arc::clone(&token_store)))
        .credential_key(Some("work".to_string()))
        .thinking(ThinkingMode::Off, 10000)
        .device_id("a".repeat(64))
        .effort(None)
        .thinking_display(meka_base::config::ThinkingDisplay::Summarized)
        .max_output_tokens(None)
        .max_request_bytes(None),
    )
    .expect("build test provider");
    token_store
        .delete_account_credential("work")
        .await
        .expect("the row goes, as a rename or a removal takes it");

    let outcome = provider.ensure_valid_credential().await;
    assert!(
        matches!(&outcome, Err(MekaError::AccountCredentialGone { account }) if account == "work"),
        "a refresh with no row to store its result is refused, naming the account: {:?}",
        outcome.map(|(_, header)| header)
    );
    assert_eq!(
        hits.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "the refresh token is not presented to the issuer"
    );
}

/// The scopes a login as Meka asks for it is granted, in the issuer's order.
const LOGIN_SCOPES: &str = "org:create_api_key user:profile user:inference \
                            user:sessions:claude_code user:mcp_servers user:file_upload \
                            user:plugins user:privacy_consents:write org:desktop_config";

/// The client's six scopes, as its refresh names them.
const CLIENT_SCOPES: &str = "user:profile user:inference user:sessions:claude_code \
                             user:mcp_servers user:file_upload user:plugins";

/// The scope each request of a refresh names, read from Claude Code 2.1.334 and seen in its
/// requests. Under the client's own id the first is the client's six, then the project and
/// consent scopes the token carries, in its order, whatever else it carries or whether anything
/// is recorded of it; the next is what the token is recorded as carrying, or no scope when
/// nothing is, and there is none when that would be the same scopes in any order. Under an
/// account's own client id the only request names what the token carries, or nothing.
#[test]
fn a_refresh_names_the_scopes_claude_code_names_and_then_the_tokens_own() {
    let named = |held: Option<&str>, issued_to_claude_code: bool| {
        let held = held.map(|held| meka_base::oauth::stated_scopes(Some(held)).expect("scopes"));
        refresh_scopes(held.as_deref(), issued_to_claude_code)
    };
    let scope = |scope: &str| Some(scope.to_string());

    assert_eq!(named(Some(LOGIN_SCOPES), true), [
        scope(&format!("{CLIENT_SCOPES} user:privacy_consents:write")),
        scope(LOGIN_SCOPES)
    ]);
    assert_eq!(named(None, true), [scope(CLIENT_SCOPES), None]);
    assert_eq!(named(Some("user:profile org:desktop_config"), true), [
        scope(CLIENT_SCOPES),
        scope("user:profile org:desktop_config")
    ]);
    let twice = "user:projects:write user:inference user:projects:read user:projects:write";
    assert_eq!(named(Some(twice), true), [
        scope(&format!(
            "{CLIENT_SCOPES} user:projects:write user:projects:read"
        )),
        scope(twice)
    ]);
    assert_eq!(named(Some(CLIENT_SCOPES), true), [scope(CLIENT_SCOPES)]);
    let as_the_issuer_states_them = "user:file_upload user:inference user:mcp_servers \
                                     user:plugins user:profile user:sessions:claude_code";
    assert_eq!(named(Some(as_the_issuer_states_them), true), [scope(
        CLIENT_SCOPES
    )]);
    assert_eq!(named(Some(LOGIN_SCOPES), false), [scope(LOGIN_SCOPES)]);
    assert_eq!(named(None, false), [None]);
}

/// A Claude provider whose token is due, built from `scopes` as its row records them and issued
/// to `client_id`, the client's own when `None`, with the row and the token endpoint that
/// answers `answers`.
async fn provider_due_a_refresh(
    scopes: Option<&str>,
    client_id: Option<&str>,
    answers: &[(&str, &str)],
) -> (
    ClaudeSubscriptionProvider,
    Arc<meka_store::TokenStore>,
    crate::credential::testing::ScriptedEndpoint,
) {
    let endpoint = crate::credential::testing::ScriptedEndpoint::answering(answers).await;
    let credential = AuthCredential::OAuthToken {
        access_token: "stale".to_string(),
        refresh_token: Some("rt".to_string()),
        expires_at: Some(crate::credential::now_epoch_millis()),
        account_id: None,
        scopes: meka_base::oauth::stated_scopes(scopes),
    };
    let token_store = Arc::new(meka_store::Store::for_test().await.token_store());
    token_store
        .save_account_credential("work", &credential)
        .await
        .expect("the row the provider is built from");
    let provider = ClaudeSubscriptionProvider::from_settings(
        crate::ProviderBuilder::new(
            meka_base::config::Backend::ClaudeSubscription,
            credential,
            "claude-sonnet-4-20250514".to_string(),
        )
        .base_url(None)
        .client_id(client_id.map(str::to_string))
        .oauth_token_url(Some(endpoint.token_url()))
        .token_store(Some(Arc::clone(&token_store)))
        .credential_key(Some("work".to_string()))
        .thinking(ThinkingMode::Off, 10000)
        .device_id("a".repeat(64))
        .effort(None)
        .thinking_display(meka_base::config::ThinkingDisplay::Summarized)
        .max_output_tokens(None)
        .max_request_bytes(None),
    )
    .expect("build test provider");
    (provider, token_store, endpoint)
}

/// The scopes the row of `work` records.
async fn recorded_scopes(token_store: &meka_store::TokenStore) -> Option<Vec<String>> {
    match token_store
        .load_account_credential("work")
        .await
        .expect("read the row")
        .expect("the row")
    {
        AuthCredential::OAuthToken { scopes, .. } => scopes,
        AuthCredential::ApiKey(_) => panic!("an OAuth row"),
    }
}

/// A refresh is the request Claude Code 2.1.357 sends its token endpoint, as its capture shows
/// it: the body's members in the client's order, and the four headers of the HTTP library the
/// client reaches that endpoint with, none of a completion's among them. The encodings are the
/// library's less `compress`, which Meka does not decode.
#[tokio::test]
async fn a_refresh_is_worded_as_claude_code_words_it() {
    let (provider, _token_store, endpoint) =
        provider_due_a_refresh(Some(CLIENT_SCOPES), None, &[(
            "200 OK",
            r#"{"access_token":"fresh","refresh_token":"rt-2","expires_in":3600}"#,
        )])
        .await;

    provider
        .ensure_valid_credential()
        .await
        .expect("the refresh is granted");

    let header = |name: &str, value: &str| (name.to_string(), value.to_string());
    assert_eq!(endpoint.requests(), [
        crate::credential::testing::ReceivedRequest {
            line: "POST /token".to_string(),
            headers: vec![
                header("accept", "application/json, text/plain, */*"),
                header("content-type", "application/json"),
                header("user-agent", "axios/1.15.2"),
                header("accept-encoding", "gzip, deflate, br"),
            ],
            body: format!(
                r#"{{"grant_type":"refresh_token","refresh_token":"rt","client_id":"{DEFAULT_CLAUDE_SUBSCRIPTION_CLIENT_ID}","scope":"{CLIENT_SCOPES}"}}"#
            ),
        }
    ]);
}

/// A refresh names the scope the official client names for the token it holds, and the row
/// records the scopes the answer states, which the next refresh is built from. A token nothing
/// is recorded of asks for the client's six all the same, as the client does; one issued to an
/// account's own client names the scopes it carries, and none until they are recorded. An answer
/// whose `scope` is not a string states none, as the client reads it, and its token is taken.
#[tokio::test]
async fn a_refresh_names_its_scopes_and_records_what_the_issuer_states() {
    const NARROWED: &str = "user:profile user:inference user:sessions:claude_code \
                            user:mcp_servers user:file_upload user:plugins \
                            user:privacy_consents:write";
    const OWN_CLIENT: Option<&str> = Some("an-own-client");
    let stating = format!(
        r#"{{"access_token":"fresh","refresh_token":"rt-2","expires_in":3600,"scope":"{NARROWED}"}}"#
    );
    let stating = stating.as_str();
    let silent = r#"{"access_token":"fresh","refresh_token":"rt-2","expires_in":3600}"#;
    let listing = r#"{"access_token":"fresh","refresh_token":"rt-2","expires_in":3600,"scope":["user:profile","user:inference"]}"#;
    let login = Some(LOGIN_SCOPES);
    let narrowed = Some(NARROWED);
    let six = Some(CLIENT_SCOPES);
    for (recorded, client_id, answer, named, then_recorded) in [
        (login, None, stating, narrowed, narrowed),
        (None, None, stating, six, narrowed),
        (None, None, silent, six, None),
        (None, None, listing, six, None),
        (login, None, silent, narrowed, None),
        (login, OWN_CLIENT, silent, login, None),
        (None, OWN_CLIENT, stating, None, narrowed),
    ] {
        let (provider, token_store, endpoint) =
            provider_due_a_refresh(recorded, client_id, &[("200 OK", answer)]).await;

        provider
            .ensure_valid_credential()
            .await
            .expect("the refresh is granted");

        assert_eq!(
            endpoint.scopes(),
            [named.map(str::to_string)],
            "a row recording {recorded:?} under {client_id:?}"
        );
        assert_eq!(
            recorded_scopes(&token_store).await,
            meka_base::oauth::stated_scopes(then_recorded),
            "a row recording {recorded:?}, answered {answer}"
        );
    }
}

/// An issuer that refuses the client's scopes is asked for the token's own, as the official
/// client asks, and for the grant as it stands when nothing is recorded of the token. A token
/// that named its own scopes to begin with has nothing else to ask for, and the refusal is the
/// login to redo.
#[tokio::test]
async fn a_refused_refresh_scope_falls_back_to_the_tokens_own() {
    let refused = ("400 Bad Request", r#"{"error":"invalid_scope"}"#);
    let granted = (
        "200 OK",
        r#"{"access_token":"fresh","refresh_token":"rt-2","expires_in":3600}"#,
    );

    for (recorded, then) in [
        (
            Some("user:inference user:profile"),
            Some("user:inference user:profile"),
        ),
        (
            Some("user:profile org:desktop_config"),
            Some("user:profile org:desktop_config"),
        ),
        (None, None),
    ] {
        let (provider, _token_store, endpoint) =
            provider_due_a_refresh(recorded, None, &[refused, granted]).await;
        let (_, header) = provider
            .ensure_valid_credential()
            .await
            .expect("the second request is granted");
        assert_eq!(header, "Bearer fresh", "{recorded:?}");
        assert_eq!(
            endpoint.scopes(),
            [Some(CLIENT_SCOPES.to_string()), then.map(str::to_string)],
            "{recorded:?}"
        );
        assert_eq!(
            endpoint
                .bodies()
                .get(1)
                .is_some_and(|body| body.contains("scope")),
            then.is_some(),
            "a request that names no scope has no such member: {:?}",
            endpoint.bodies()
        );
    }

    for (own, client_id) in [(CLIENT_SCOPES, None), (LOGIN_SCOPES, Some("an-own-client"))] {
        let (provider, _token_store, endpoint) =
            provider_due_a_refresh(Some(own), client_id, &[refused, granted]).await;
        let error = provider
            .ensure_valid_credential()
            .await
            .expect_err("nothing else to ask for");
        assert!(
            matches!(&error, MekaError::AccountLoginSpent { account, .. } if account == "work"),
            "{own}: {error}"
        );
        assert_eq!(endpoint.scopes(), [Some(own.to_string())], "{own}");
    }
}

/// Every encoding a request of this backend offers is one its client decodes: an answer in an
/// encoding the request named and the client cannot read is a reply lost, a granted token among
/// them. Each name the completion's header and the HTTP library's carry is answered in, with
/// `{"ok":true}` as that encoding's own tool writes it, and read back as those words.
#[tokio::test]
async fn every_encoding_a_request_offers_is_decoded() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const WORDS: &str = r#"{"ok":true}"#;
    let written_as = |encoding: &str| -> &'static [u8] {
        match encoding {
            "gzip" => &[
                0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0xff, 0xab, 0x56, 0xca, 0xcf,
                0x56, 0xb2, 0x2a, 0x29, 0x2a, 0x4d, 0xad, 0x05, 0x00, 0x90, 0x5f, 0xd4, 0xa7, 0x0b,
                0x00, 0x00, 0x00,
            ],
            "deflate" => &[
                0x78, 0xda, 0xab, 0x56, 0xca, 0xcf, 0x56, 0xb2, 0x2a, 0x29, 0x2a, 0x4d, 0xad, 0x05,
                0x00, 0x16, 0xe3, 0x04, 0x11,
            ],
            "br" => &[
                0x0f, 0x05, 0x80, 0x7b, 0x22, 0x6f, 0x6b, 0x22, 0x3a, 0x74, 0x72, 0x75, 0x65, 0x7d,
                0x03,
            ],
            "zstd" => &[
                0x28, 0xb5, 0x2f, 0xfd, 0x04, 0x58, 0x59, 0x00, 0x00, 0x7b, 0x22, 0x6f, 0x6b, 0x22,
                0x3a, 0x74, 0x72, 0x75, 0x65, 0x7d, 0x6a, 0xbe, 0x13, 0xc7,
            ],
            other => panic!("the requests offer `{other}`, which this test has no answer in"),
        }
    };
    let client =
        crate::build_http_client("claude-subscription", |builder| builder).expect("client");
    for offered in [
        attestation::SDK_ACCEPT_ENCODING,
        attestation::HTTP_LIBRARY_ACCEPT_ENCODING,
    ] {
        for encoding in offered.split(", ") {
            let body = written_as(encoding);
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind");
            let address = listener.local_addr().expect("address");
            let peer = tokio::spawn({
                let encoding = encoding.to_string();
                async move {
                    let (mut socket, _) = listener.accept().await.expect("accept");
                    let mut head = Vec::new();
                    let mut chunk = [0u8; 1024];
                    while !head.ends_with(b"\r\n\r\n") {
                        let read = socket.read(&mut chunk).await.expect("the request arrives");
                        assert!(read > 0, "the client closed the connection");
                        head.extend_from_slice(&chunk[..read]);
                    }
                    let answer = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-encoding: \
                         {encoding}\r\ncontent-length: {}\r\n\r\n",
                        body.len()
                    );
                    socket.write_all(answer.as_bytes()).await.expect("the head");
                    socket.write_all(body).await.expect("the body");
                    String::from_utf8_lossy(&head).to_ascii_lowercase()
                }
            });
            let read = client
                .get(format!("http://{address}/"))
                .header("Accept-Encoding", offered)
                .send()
                .await
                .expect("answered")
                .text()
                .await
                .expect("the body reads");
            assert_eq!(
                read, WORDS,
                "an answer in `{encoding}`, which `{offered}` offers"
            );
            let head = peer.await.expect("the peer");
            assert!(
                head.contains(&format!("accept-encoding: {offered}")),
                "{head}"
            );
        }
    }
}

/// Each account read goes out as Claude Code 2.1.357 words that read, which is none of the ways
/// it words a completion: to its own path, under the user agent the client gives it, with the
/// OAuth beta only where the client sends it.
#[tokio::test]
async fn each_account_read_is_worded_as_claude_code_words_it() {
    let endpoint = crate::credential::testing::ScriptedEndpoint::answering(&[
        ("200 OK", "{}"),
        ("200 OK", r#"{"account":{"email":"user@example.com"}}"#),
        ("200 OK", r#"{"organization_role":"admin"}"#),
        ("200 OK", r#"{"first_token_date":"2026-01-01"}"#),
    ])
    .await;
    let provider = provider_with_a_live_token(endpoint.base_url.clone());

    provider.fetch_usage().await.expect("usage");
    let identity = provider
        .fetch_identity()
        .await
        .expect("identity")
        .expect("this backend has one");
    assert_eq!(identity.role.as_deref(), Some("admin"));
    provider.fetch_usage_stats().await.expect("stats");

    const ACCEPT: (&str, &str) = ("accept", "application/json, text/plain, */*");
    const JSON: (&str, &str) = ("content-type", "application/json");
    const CLI: (&str, &str) = ("user-agent", "claude-cli/2.1.357 (external, cli)");
    const PRODUCT: (&str, &str) = ("user-agent", "claude-code/2.1.357");
    const BEARER: (&str, &str) = ("authorization", "Bearer access-test");
    const BETA: (&str, &str) = ("anthropic-beta", "oauth-2025-04-20");
    const ENCODINGS: (&str, &str) = ("accept-encoding", "gzip, deflate, br");
    let expected: [(&str, &[(&str, &str)]); 4] = [
        ("GET /api/oauth/usage", &[
            ACCEPT, JSON, CLI, BEARER, BETA, ENCODINGS,
        ]),
        ("GET /api/oauth/profile", &[
            ACCEPT,
            JSON,
            PRODUCT,
            BEARER,
            ("cache-control", "no-cache"),
            ENCODINGS,
        ]),
        ("GET /api/oauth/claude_cli/roles", &[
            ACCEPT, PRODUCT, BEARER, ENCODINGS,
        ]),
        ("GET /api/organization/claude_code_first_token_date", &[
            ACCEPT, CLI, BEARER, BETA, ENCODINGS,
        ]),
    ];
    let seen = endpoint.requests();
    assert_eq!(seen.len(), expected.len(), "{seen:?}");
    for (request, (line, headers)) in seen.iter().zip(expected) {
        assert_eq!(request.line, line);
        let sent: Vec<(&str, &str)> = request
            .headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect();
        assert_eq!(sent, headers, "{line}");
    }
}

/// One listener standing in for both the API and the token endpoint, so a request that is
/// rejected, refreshed and sent again can be watched end to end.
struct RejectingApi {
    /// How many `/v1/messages` calls to answer 401 before answering 200.
    reject_first: usize,
    messages_hits: std::sync::atomic::AtomicUsize,
    token_hits: std::sync::atomic::AtomicUsize,
    /// The `Authorization` header of each `/v1/messages` call, in order.
    authorizations: std::sync::Mutex<Vec<String>>,
}

async fn run_rejecting_api(listener: tokio::net::TcpListener, api: Arc<RejectingApi>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    loop {
        let (mut socket, _) = match listener.accept().await {
            Ok(pair) => pair,
            Err(_) => return,
        };
        let api = Arc::clone(&api);
        tokio::spawn(async move {
            let mut buffer = Vec::with_capacity(4096);
            loop {
                let mut chunk = [0u8; 2048];
                let read = match socket.read(&mut chunk).await {
                    Ok(0) => return,
                    Ok(read) => read,
                    Err(_) => return,
                };
                buffer.extend_from_slice(&chunk[..read]);
                if let Some(end) = find_crlf_crlf(&buffer)
                    && buffer.len() >= end + 4 + parse_content_length(&buffer[..end]).unwrap_or(0)
                {
                    break;
                }
            }
            let head = String::from_utf8_lossy(&buffer).to_string();
            let path = head
                .split_whitespace()
                .nth(1)
                .unwrap_or_default()
                .to_string();
            let authorization = head
                .lines()
                .find(|line| line.to_ascii_lowercase().starts_with("authorization:"))
                .and_then(|line| line.split_once(':'))
                .map(|(_, value)| value.trim().to_string())
                .unwrap_or_default();
            let (status, reason, body) = if path.starts_with("/v1/oauth/token") {
                api.token_hits
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                (
                    200,
                    "OK",
                    r#"{"access_token":"fresh-token-xyz","refresh_token":"fresh-refresh","expires_in":3600}"#,
                )
            } else {
                let hit = api
                    .messages_hits
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                api.authorizations.lock().expect("lock").push(authorization);
                if hit < api.reject_first {
                    (
                        401,
                        "Unauthorized",
                        r#"{"type":"error","error":{"type":"authentication_error","message":"invalid token"}}"#,
                    )
                } else {
                    // A completion is the stream folded, so the mock answers as the wire
                    // does: frames, not a message document.
                    (
                        200,
                        "OK",
                        concat!(
                            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"m\",\"content\":[],\"stop_reason\":null,\"usage\":{\"input_tokens\":1,\"output_tokens\":0}}}\n\n",
                            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n",
                            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}\n\n",
                            "data: {\"type\":\"message_stop\"}\n\n",
                        ),
                    )
                }
            };
            let content_type = if status == 200 {
                "text/event-stream"
            } else {
                "application/json"
            };
            let response = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(response.as_bytes()).await;
            let _ = socket.shutdown().await;
        });
    }
}

/// A provider against the listener at `local`, holding a token the store believes is good for
/// another hour. Only the backend's word says otherwise.
fn provider_against(local: std::net::SocketAddr) -> ClaudeSubscriptionProvider {
    ClaudeSubscriptionProvider::from_settings(
        crate::ProviderBuilder::new(
            meka_base::config::Backend::ClaudeSubscription,
            AuthCredential::OAuthToken {
                access_token: "stale-token".to_string(),
                refresh_token: Some("rt".to_string()),
                expires_at: Some(crate::credential::now_epoch_millis() + 3_600_000),
                account_id: None,
                scopes: None,
            },
            "claude-sonnet-4-20250514".to_string(),
        )
        .base_url(Some(format!("http://{local}")))
        .client_id(None)
        .oauth_token_url(Some(format!("http://{local}/v1/oauth/token")))
        .token_store(None)
        .credential_key(Some("work".to_string()))
        .thinking(ThinkingMode::Off, 10000)
        .device_id("a".repeat(64))
        .effort(None)
        .thinking_display(meka_base::config::ThinkingDisplay::Summarized)
        .max_output_tokens(None)
        .max_request_bytes(None),
    )
    .expect("build test provider")
}

/// A 401 is the backend saying the stored expiry is wrong. The token is refreshed once and the
/// same call sent again on the new one, so a revoked or shortened token costs one round trip
/// rather than every turn until the expiry Meka believed in has passed.
#[tokio::test]
async fn a_rejected_token_is_refreshed_once_and_the_call_sent_again() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock API");
    let local = listener.local_addr().expect("local addr");
    let api = Arc::new(RejectingApi {
        reject_first: 1,
        messages_hits: std::sync::atomic::AtomicUsize::new(0),
        token_hits: std::sync::atomic::AtomicUsize::new(0),
        authorizations: std::sync::Mutex::new(Vec::new()),
    });
    tokio::spawn(run_rejecting_api(listener, Arc::clone(&api)));

    let provider = provider_against(local);
    let message = provider
        .complete(
            CompletionRequest::new("", &[Message::user("hi")], &[]),
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .expect("the call sent again on the refreshed token succeeds")
        .message;
    assert_eq!(message.text_content(), "hi");
    assert_eq!(
        api.messages_hits.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "one rejected call, one retried"
    );
    assert_eq!(
        api.token_hits.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "exactly one refresh"
    );
    assert_eq!(
        *api.authorizations.lock().expect("lock"),
        vec![
            "Bearer stale-token".to_string(),
            "Bearer fresh-token-xyz".to_string()
        ],
        "the retry carries the refreshed token, not the rejected one"
    );
}

/// A second rejection is the account, not the token: the grant behind the refresh is gone and
/// only signing in again produces one the backend will take, so the error says so rather than
/// refreshing forever.
#[tokio::test]
async fn a_token_rejected_twice_names_the_login_remedy() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock API");
    let local = listener.local_addr().expect("local addr");
    let api = Arc::new(RejectingApi {
        reject_first: usize::MAX,
        messages_hits: std::sync::atomic::AtomicUsize::new(0),
        token_hits: std::sync::atomic::AtomicUsize::new(0),
        authorizations: std::sync::Mutex::new(Vec::new()),
    });
    tokio::spawn(run_rejecting_api(listener, Arc::clone(&api)));

    let provider = provider_against(local);
    let error = provider
        .complete(
            CompletionRequest::new("", &[Message::user("hi")], &[]),
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .expect_err("a token rejected after its refresh is a failure");
    assert!(
        matches!(&error, MekaError::AccountLoginSpent { account, .. } if account == "work"),
        "expected the login to be named as spent, got {error:?}"
    );
    assert_eq!(
        api.messages_hits.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "rejected, refreshed, rejected again, and no third attempt"
    );
    assert_eq!(api.token_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
}

/// A long-lived token has nothing to refresh it with, so its rejection is the backend's own
/// words, which is where a revoked, an expired and a mistyped token are told apart, under the
/// login as the remedy; and the request that met it does not send the rejected bearer a second
/// time. The rejection is told once: whether the token is still dead is the backend's to say,
/// so the next request presents it again.
#[tokio::test]
async fn a_rejected_token_with_nothing_to_refresh_it_is_told_in_the_backend_s_words() {
    let endpoint = crate::credential::testing::ScriptedEndpoint::answering(&[
        (
            "401 Unauthorized",
            r#"{"type":"error","error":{"type":"authentication_error","message":"OAuth access token is invalid."}}"#,
        ),
        ("200 OK", "{}"),
    ])
    .await;
    let provider = ClaudeSubscriptionProvider::from_settings(
        crate::ProviderBuilder::new(
            meka_base::config::Backend::ClaudeSubscription,
            AuthCredential::OAuthToken {
                access_token: "long-lived".to_string(),
                refresh_token: None,
                expires_at: None,
                account_id: None,
                scopes: None,
            },
            "claude-sonnet-4-20250514".to_string(),
        )
        .base_url(Some(endpoint.base_url.clone()))
        .client_id(None)
        .oauth_token_url(None)
        .token_store(None)
        .credential_key(Some("work".to_string()))
        .thinking(ThinkingMode::Off, 10000)
        .device_id("a".repeat(64))
        .effort(None)
        .thinking_display(meka_base::config::ThinkingDisplay::Summarized)
        .max_output_tokens(None)
        .max_request_bytes(None),
    )
    .expect("build test provider");

    let error = provider
        .complete(
            CompletionRequest::new("", &[Message::user("hi")], &[]),
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .expect_err("a rejected token nothing refreshes is a failure");

    let MekaError::AccountLoginSpent { account, message } = &error else {
        panic!("expected the login to be named as spent, got {error:?}");
    };
    assert_eq!(account, "work");
    assert!(
        message.contains("OAuth access token is invalid."),
        "{message}"
    );
    assert_eq!(
        endpoint.requests().len(),
        1,
        "the rejected bearer is not sent again"
    );

    provider
        .fetch_usage()
        .await
        .expect("the backend answers the token for itself");
    let bearers: Vec<Option<String>> = endpoint
        .requests()
        .iter()
        .map(|request| {
            request
                .headers
                .iter()
                .find(|(name, _)| name == "authorization")
                .map(|(_, value)| value.clone())
        })
        .collect();
    assert_eq!(bearers, vec![Some("Bearer long-lived".to_string()); 2]);
}
