//! The backend against a local endpoint that answers as Cloud Code answered the Antigravity CLI
//! 1.6.1 in the session captured on 2026-12-20, each answer cut to the fields a reader of this wire
//! reads. What names that session and its account is made up: the ids, the signature and the
//! person.

use meka_base::conversation::ContentBlock;

use super::*;
use crate::credential::testing::ScriptedEndpoint;

/// `loadCodeAssist`'s answer (`002`), with the project the capture masks named.
const CODE_ASSIST: &str = r#"{"currentTier":{"id":"free-tier","name":"Antigravity"},"cloudaicompanionProject":"test-project","gcpManaged":false,"paidTier":{"id":"g1-pro-tier","name":"Google AI Pro","description":"Google AI Pro"},"isWorkspaceUser":false}"#;

/// `fetchAvailableModels`' answer (`003`), three of its forty models.
const ROSTER: &str = r#"{"models":{"gemini-4-neon-high":{"displayName":"Gemini Neon (High)","maxTokens":1048576,"maxOutputTokens":262144,"model":"MODEL_PLACEHOLDER_M532","modelProvider":"MODEL_PROVIDER_GOOGLE","thinkingLevel":3},"gemini-4-neon-low":{"displayName":"Gemini Neon (Low)","maxTokens":1048576,"maxOutputTokens":262144,"model":"MODEL_PLACEHOLDER_M534","modelProvider":"MODEL_PROVIDER_GOOGLE","thinkingLevel":1},"tab_flash_lite_preview":{"maxTokens":16384,"maxOutputTokens":4096,"model":"MODEL_PLACEHOLDER_M19"}},"defaultAgentModelId":"gemini-4-neon-high"}"#;

/// `retrieveUserQuotaSummary`'s answer (`004`), its last bucket without the window it states.
const QUOTA: &str = r#"{"groups":[{"buckets":[{"bucketId":"gemini-weekly","displayName":"Weekly Limit Remaining","window":"weekly","resetTime":"2026-12-27T10:21:45Z","remainingFraction":0.9996914},{"bucketId":"gemini-5h","displayName":"Five Hour Limit Remaining","window":"5h","resetTime":"2026-12-20T15:21:45Z","remainingFraction":0.75}],"displayName":"Gemini Models"},{"buckets":[{"bucketId":"3p-weekly","displayName":"Weekly Limit Remaining","remainingFraction":1}],"displayName":"Claude and GPT models"}]}"#;

/// Google's userinfo answer (`011`), with the address the capture masks named.
const USERINFO: &str = r#"{"id":"112918336773833884400","email":"person@example.com","verified_email":true,"name":"A Person"}"#;

/// A reply as the endpoint streams one (`009`): the answer, the frame that ends the reply, and the
/// metadata frame.
const DONE_REPLY: &str = concat!(
    r#"data: {"response": {"candidates": [{"content": {"role": "model","parts": [{"text": "done"}]}}],"usageMetadata": {"promptTokenCount": 18583,"candidatesTokenCount": 2,"totalTokenCount": 18597},"modelVersion": "gemini-4-neon","responseId": "jkztC0HvVpk8uu9PcUp9hnY"},"traceId": "ff4d1ca43511619c","metadata": {}}"#,
    "\n\n",
    r#"data: {"response": {"candidates": [{"content": {"role": "model","parts": [{"thoughtSignature": "EaLPFiOCRFvanJjSrY/ExlUP8NTB3dqEYB","text": ""}]},"finishReason": "STOP"}],"usageMetadata": {"promptTokenCount": 18583,"candidatesTokenCount": 2,"totalTokenCount": 18597},"modelVersion": "gemini-4-neon","responseId": "jkztC0HvVpk8uu9PcUp9hnY"},"traceId": "ff4d1ca43511619c","metadata": {}}"#,
    "\n\n",
    r#"data: {"response": {},"traceId": "ff4d1ca43511619c","metadata": {"safetySignals": {}}}"#,
    "\n\n",
);

/// A credential a day from its expiry, so nothing refreshes it unasked.
fn credential_for_test() -> AuthCredential {
    AuthCredential::OAuthToken {
        access_token: "access-test".to_string(),
        refresh_token: Some("refresh-test".to_string()),
        expires_at: Some(crate::credential::now_epoch_millis() + 86_400_000),
        account_id: None,
        scopes: None,
    }
}

/// A provider for `model` whose every request goes to `endpoint`: Cloud Code's calls and the token
/// call.
fn provider_at(
    endpoint: &ScriptedEndpoint,
    model: &str,
    credential: AuthCredential,
) -> GoogleAiSubscriptionProvider {
    GoogleAiSubscriptionProvider::from_settings(
        crate::ProviderBuilder::new(
            meka_base::config::Backend::GoogleAiSubscription,
            credential,
            model.to_string(),
        )
        .base_url(Some(endpoint.base_url.clone()))
        .client_id(None)
        .oauth_token_url(Some(endpoint.token_url()))
        .token_store(None)
        .credential_key(Some("work".to_string()))
        .max_output_tokens(None)
        .max_request_bytes(None),
    )
    .expect("build test provider")
}

/// A provider for `model` that is asked for bodies alone, and sends nothing.
fn provider_for_test(model: &str) -> GoogleAiSubscriptionProvider {
    GoogleAiSubscriptionProvider::from_settings(
        crate::ProviderBuilder::new(
            meka_base::config::Backend::GoogleAiSubscription,
            credential_for_test(),
            model.to_string(),
        )
        .base_url(None)
        .client_id(None)
        .oauth_token_url(None)
        .token_store(None)
        .credential_key(Some("work".to_string()))
        .max_output_tokens(None)
        .max_request_bytes(None),
    )
    .expect("build test provider")
}

/// A turn's request for the session `session`.
fn request_for<'a>(messages: &'a [Message], session: uuid::Uuid) -> CompletionRequest<'a> {
    let mut request = CompletionRequest::new("You are Meka.", messages, &[]);
    request.attribution = crate::Attribution {
        session_id: Some(session),
        ..Default::default()
    };
    request
}

/// The method and path of every request `endpoint` was sent, in order.
fn lines(endpoint: &ScriptedEndpoint) -> Vec<String> {
    endpoint
        .requests()
        .into_iter()
        .map(|request| request.line)
        .collect()
}

/// The words of a reply.
fn words(completion: &crate::Completion) -> String {
    completion
        .message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

/// A provider asks for the account's project and its roster once, and tells Cloud Code of a
/// conversation once: the second turn of the conversation is its generate request alone, and
/// another conversation is announced for itself.
#[tokio::test]
async fn the_calls_around_a_request_are_made_once() {
    let endpoint = ScriptedEndpoint::answering(&[
        ("200 OK", CODE_ASSIST),
        ("200 OK", ROSTER),
        ("200 OK", "{}"),
        ("200 OK", DONE_REPLY),
        ("200 OK", DONE_REPLY),
        ("200 OK", "{}"),
        ("200 OK", DONE_REPLY),
    ])
    .await;
    let provider = provider_at(&endpoint, "gemini-4-neon-high", credential_for_test());
    let messages = [Message::user("Reply with just the word done.")];
    let session = uuid::Uuid::new_v4();

    for _ in 0..2 {
        let reply = provider
            .complete(request_for(&messages, session), CancellationToken::new())
            .await
            .expect("the turn completes");
        assert_eq!(words(&reply), "done");
        assert_eq!(reply.model.as_deref(), Some("gemini-4-neon"));
    }
    let other = uuid::Uuid::new_v4();
    provider
        .complete(request_for(&messages, other), CancellationToken::new())
        .await
        .expect("the turn completes");

    assert_eq!(lines(&endpoint), [
        "POST /v1internal:loadCodeAssist",
        "POST /v1internal:fetchAvailableModels",
        "POST /v1internal:writeTrajectoryAcls",
        "POST /v1internal:streamGenerateContent?alt=sse",
        "POST /v1internal:streamGenerateContent?alt=sse",
        "POST /v1internal:writeTrajectoryAcls",
        "POST /v1internal:streamGenerateContent?alt=sse",
    ]);
    // The control bodies are the client's, compact and under its gzip threshold.
    let bodies = endpoint.bodies();
    let trajectory_of = |session| envelope::Ids::of(session).trajectory;
    assert_eq!([&bodies[0], &bodies[1], &bodies[2], &bodies[5]], [
        r#"{"metadata":{"ideType":"ANTIGRAVITY"}}"#,
        r#"{"project":"test-project"}"#,
        format!(r#"{{"trajectoryId":"{}"}}"#, trajectory_of(session)).as_str(),
        format!(r#"{{"trajectoryId":"{}"}}"#, trajectory_of(other)).as_str(),
    ]);
    for request in endpoint.requests() {
        assert!(
            request.headers.contains(&(
                "Authorization".to_string(),
                "Bearer access-test".to_string()
            )),
            "{request:?}"
        );
    }
}

/// The roster's entry for `model`, as a provider types it.
fn roster_model(model: &str) -> RosterModel {
    let roster: Roster = serde_json::from_str(ROSTER).expect("a roster");
    RosterModel::deserialize(&roster.models[model]).expect("an entry")
}

/// The body a turn sends names the account's project, the roster's enum and output cap for the
/// profile's model and its thinking level by name; the profile's own cap stands over the roster's.
#[test]
fn the_body_carries_what_the_account_and_its_roster_state() {
    let roster_model = roster_model("gemini-4-neon-low");
    let ids = envelope::Ids::of(uuid::Uuid::new_v4());
    let build = |max_output_tokens: Option<u64>| {
        let mut provider = provider_for_test("gemini-4-neon-low");
        provider.max_output_tokens = max_output_tokens;
        envelope::body(
            &provider.envelope("test-project", &roster_model, &ids, Some(1), None),
            "You are Meka.",
            &[Message::user("Hello.")],
            None,
        )
    };

    let body = build(None);
    assert_eq!(body["project"], "test-project");
    assert_eq!(body["model"], "gemini-4-neon-low");
    assert_eq!(
        body["request"]["labels"]["model_enum"],
        "MODEL_PLACEHOLDER_M534"
    );
    assert_eq!(body["request"]["labels"]["used_non_gemini_model"], "false");
    assert_eq!(
        body["request"]["generationConfig"],
        serde_json::json!({
            "maxOutputTokens": 262_144,
            "thinkingConfig": {"includeThoughts": true, "thinkingLevel": "LOW"},
        })
    );
    assert_eq!(
        build(Some(8192))["request"]["generationConfig"]["maxOutputTokens"],
        8192
    );
}

/// A provider carries the session it is handed, so every provider built for an account on one login
/// knows what the others announced; a provider handed none keeps a session of its own.
#[test]
fn a_provider_carries_the_login_session_it_is_handed() {
    let provider_with = |session: Option<std::sync::Arc<LoginSession>>| {
        GoogleAiSubscriptionProvider::from_settings(
            crate::ProviderBuilder::new(
                meka_base::config::Backend::GoogleAiSubscription,
                credential_for_test(),
                "gemini-4-neon-high".to_string(),
            )
            .token_store(None)
            .credential_key(Some("work".to_string()))
            .login_session(session),
        )
        .expect("build test provider")
    };
    let session = std::sync::Arc::new(LoginSession::new(LoginMark::of(&credential_for_test())));
    let first = provider_with(Some(std::sync::Arc::clone(&session)));
    let rebuilt = provider_with(Some(std::sync::Arc::clone(&session)));
    let trajectory = uuid::Uuid::new_v4();
    meka_base::sync::lock(&first.session.announced).insert(trajectory);
    assert!(meka_base::sync::lock(&rebuilt.session.announced).contains(&trajectory));
    assert!(!meka_base::sync::lock(&provider_with(None).session.announced).contains(&trajectory));
}

/// The body of each generate request `endpoint` was sent, in order.
fn generate_bodies(endpoint: &ScriptedEndpoint) -> Vec<serde_json::Value> {
    endpoint
        .requests()
        .into_iter()
        .filter(|request| request.line.contains("streamGenerateContent"))
        .map(|request| serde_json::from_str(&request.body).expect("a JSON body"))
        .collect()
}

/// A sub-agent's conversation goes as one the client would have begun for itself: it names itself
/// as its root, is announced for itself, carries the session id that follows from its own id, and
/// from its second run on names the execution before, which a request that states no run, as its
/// compaction's, does not. No label says whose sub-agent it is. The worker's id is the one the
/// envelope's tests pin a session id and a first execution for.
#[tokio::test]
async fn a_sub_agent_s_conversation_goes_as_one_of_its_own() {
    let endpoint = ScriptedEndpoint::answering(&[
        ("200 OK", CODE_ASSIST),
        ("200 OK", ROSTER),
        ("200 OK", "{}"),
        ("200 OK", DONE_REPLY),
        ("200 OK", "{}"),
        ("200 OK", DONE_REPLY),
        ("200 OK", DONE_REPLY),
        ("200 OK", DONE_REPLY),
    ])
    .await;
    let provider = provider_at(&endpoint, "gemini-4-neon-high", credential_for_test());
    let parent = uuid::Uuid::new_v4();
    let worker: uuid::Uuid = "9467cf17-67d0-4867-8b41-a04852aa6405"
        .parse()
        .expect("a uuid");
    let task = [Message::user("Look into it.")];
    let followed_up = [
        Message::user("Look into it."),
        Message::assistant_text("Done."),
        Message::user("And the other one?"),
    ];
    let of_the_worker = |messages, worker_run, compaction| {
        let mut request = request_for(messages, worker);
        request.attribution.root_session_id = Some(parent);
        request.attribution.worker = Some(crate::WorkerIdentity {
            agent_id: crate::WorkerIdentity::agent_id_for(worker),
            parent_agent_id: None,
        });
        request.attribution.worker_run = worker_run;
        request.attribution.compaction = compaction;
        request
    };

    for request in [
        request_for(&task, parent),
        of_the_worker(&task, Some(1), None),
        of_the_worker(&followed_up, Some(2), None),
        of_the_worker(&followed_up, None, Some(crate::CompactionKind::Manual)),
    ] {
        provider
            .complete(request, CancellationToken::new())
            .await
            .expect("the request completes");
    }

    assert_eq!(lines(&endpoint), [
        "POST /v1internal:loadCodeAssist",
        "POST /v1internal:fetchAvailableModels",
        "POST /v1internal:writeTrajectoryAcls",
        "POST /v1internal:streamGenerateContent?alt=sse",
        "POST /v1internal:writeTrajectoryAcls",
        "POST /v1internal:streamGenerateContent?alt=sse",
        "POST /v1internal:streamGenerateContent?alt=sse",
        "POST /v1internal:streamGenerateContent?alt=sse",
    ]);
    assert_eq!(
        endpoint.bodies()[4],
        format!(
            r#"{{"trajectoryId":"{}"}}"#,
            envelope::Ids::of(worker).trajectory
        )
    );
    let bodies = generate_bodies(&endpoint);
    let [of_the_parent, first_run, second_run, compaction] = bodies.as_slice() else {
        panic!("four generate requests: {bodies:?}");
    };
    let labels = |body: &serde_json::Value| body["request"]["labels"].clone();
    assert_eq!(labels(of_the_parent)["cascade_id"], parent.to_string());
    for body in [first_run, second_run, compaction] {
        let labels = labels(body);
        assert_eq!(labels["cascade_id"], worker.to_string());
        assert_eq!(labels["root_cascade_id"], labels["cascade_id"]);
        for of_a_child in ["parent_cascade_id", "subagent_type", "inbound_edges"] {
            assert!(labels.get(of_a_child).is_none(), "{of_a_child}: {labels}");
        }
        assert_eq!(body["request"]["sessionId"], "3006968959769326650");
    }
    assert_ne!(
        of_the_parent["request"]["sessionId"],
        first_run["request"]["sessionId"]
    );
    assert!(labels(first_run).get("last_execution_id").is_none());
    assert_eq!(
        labels(second_run)["last_execution_id"],
        "50dcf247-29ea-4e1a-879d-42e8b02cc12f"
    );
    assert!(labels(compaction).get("last_execution_id").is_none());
}

/// A request the profile's ceiling refuses tells Cloud Code nothing of its conversation: the
/// refusal comes ahead of the announcement, so a conversation whose first request is never sent is
/// never announced.
#[tokio::test]
async fn a_request_past_the_ceiling_is_refused_before_anything_is_announced() {
    let endpoint =
        ScriptedEndpoint::answering(&[("200 OK", CODE_ASSIST), ("200 OK", ROSTER)]).await;
    let mut provider = provider_at(&endpoint, "gemini-4-neon-high", credential_for_test());
    provider.max_request_bytes = Some(64);
    let messages = [Message::user("Reply with just the word done.")];

    let refused = provider
        .complete(
            request_for(&messages, uuid::Uuid::new_v4()),
            CancellationToken::new(),
        )
        .await
        .expect_err("a body past the ceiling is refused");

    assert!(
        matches!(refused, MekaError::RequestTooLarge(_)),
        "{refused:?}"
    );
    assert_eq!(lines(&endpoint), [
        "POST /v1internal:loadCodeAssist",
        "POST /v1internal:fetchAvailableModels",
    ]);
}

/// The profile's ceiling is applied here as on the other wires: stated, the oldest images are
/// redacted to fit and the redaction is announced; unstated, the body goes as built.
#[test]
fn a_stated_ceiling_redacts_old_images() {
    let roster_model = roster_model("gemini-4-neon-high");
    let ids = envelope::Ids::of(uuid::Uuid::new_v4());
    let image = "A".repeat(8_000);
    let messages = vec![
        Message {
            role: meka_base::conversation::Role::User,
            content: vec![ContentBlock::Image {
                source: meka_base::image::ImageSource::Base64 {
                    media_type: "image/png".to_string(),
                    data: image.clone(),
                },
            }],
            provider_fields: None,
        },
        Message::user("and now this"),
    ];
    let within = |max_request_bytes: Option<usize>| {
        let mut provider = provider_for_test("gemini-4-neon-high");
        provider.max_request_bytes = max_request_bytes;
        let envelope = provider.envelope("test-project", &roster_model, &ids, None, None);
        provider.body_within_budget(
            |messages| envelope::body(&envelope, "", messages, None),
            &messages,
        )
    };

    let (body, notice) = within(Some(4_000)).expect("fits after redaction");
    assert!(
        body.contains(meka_base::conversation::BUDGET_REDACTION_NOTE),
        "the old image is redacted: {body}"
    );
    assert!(notice.is_some(), "the redaction is announced");

    let (body, notice) = within(None).expect("no ceiling, no refusal");
    assert!(body.contains(&image), "sent as built without a ceiling");
    assert!(notice.is_none());
}

/// One roster entry in a shape Meka does not read fails the profile on that model alone: a profile
/// on another model runs, and the refusal of an unlisted model still names every id.
#[tokio::test]
async fn an_odd_roster_entry_fails_no_other_model() {
    const ODD_ROSTER: &str = r#"{"models":{"gemini-4-neon-high":{"maxOutputTokens":262144,"model":"MODEL_PLACEHOLDER_M532","thinkingLevel":3},"odd-model":{"maxOutputTokens":"many","thinkingLevel":{"level":3}}}}"#;
    let messages = [Message::user("Reply with just the word done.")];
    let outcome_on = |model: &'static str, answers: &'static [(&'static str, &'static str)]| {
        let messages = &messages;
        async move {
            let endpoint = ScriptedEndpoint::answering(answers).await;
            let provider = provider_at(&endpoint, model, credential_for_test());
            provider
                .complete(
                    request_for(messages, uuid::Uuid::new_v4()),
                    CancellationToken::new(),
                )
                .await
        }
    };

    let reply = outcome_on("gemini-4-neon-high", &[
        ("200 OK", CODE_ASSIST),
        ("200 OK", ODD_ROSTER),
        ("200 OK", "{}"),
        ("200 OK", DONE_REPLY),
    ])
    .await
    .expect("a model with a readable entry runs");
    assert_eq!(words(&reply), "done");

    let odd = outcome_on("odd-model", &[
        ("200 OK", CODE_ASSIST),
        ("200 OK", ODD_ROSTER),
    ])
    .await
    .expect_err("the odd entry fails its own model");
    assert!(
        matches!(&odd, MekaError::Provider(message)
            if message.starts_with("invalid Google AI subscription roster entry for 'odd-model': ")),
        "{odd:?}"
    );

    let unlisted = outcome_on("gemini-9", &[
        ("200 OK", CODE_ASSIST),
        ("200 OK", ODD_ROSTER),
    ])
    .await
    .expect_err("an unlisted model is refused");
    assert!(
        matches!(&unlisted, MekaError::Config(message)
            if message.contains("gemini-4-neon-high") && message.contains("odd-model")),
        "{unlisted:?}"
    );
}

/// A model the account's roster does not list is refused before any request for a reply, naming the
/// ids the account does have.
#[tokio::test]
async fn a_model_the_roster_does_not_list_is_refused_with_the_ids_it_does() {
    let endpoint =
        ScriptedEndpoint::answering(&[("200 OK", CODE_ASSIST), ("200 OK", ROSTER)]).await;
    let provider = provider_at(&endpoint, "gemini-4-neon", credential_for_test());
    let messages = [Message::user("Hello.")];

    let error = provider
        .complete(
            request_for(&messages, uuid::Uuid::new_v4()),
            CancellationToken::new(),
        )
        .await
        .expect_err("an unlisted model is refused");
    let MekaError::Config(message) = &error else {
        panic!("a configuration error: {error:?}");
    };
    // The ids are the roster's, which the account lists and nothing configures.
    assert_eq!(
        message,
        "no model named 'gemini-4-neon' (listed: gemini-4-neon-high, gemini-4-neon-low, \
         tab_flash_lite_preview)"
    );
    assert_eq!(lines(&endpoint), [
        "POST /v1internal:loadCodeAssist",
        "POST /v1internal:fetchAvailableModels",
    ]);
}

/// An account the Antigravity CLI never set up has no project, and a request on it is refused with
/// the remedy before anything else is asked.
#[tokio::test]
async fn an_account_with_no_project_is_refused_with_the_remedy() {
    let endpoint = ScriptedEndpoint::answering(&[(
        "200 OK",
        r#"{"currentTier":{"id":"free-tier","name":"Antigravity"}}"#,
    )])
    .await;
    let provider = provider_at(&endpoint, "gemini-4-neon-high", credential_for_test());
    let messages = [Message::user("Hello.")];

    let error = provider
        .complete(
            request_for(&messages, uuid::Uuid::new_v4()),
            CancellationToken::new(),
        )
        .await
        .expect_err("an account with no project is refused");
    assert!(
        matches!(&error, MekaError::Provider(message)
            if message.contains("sign in with the Antigravity CLI once")),
        "{error:?}"
    );
    assert_eq!(lines(&endpoint), ["POST /v1internal:loadCodeAssist"]);
}

/// Cloud Code failing to take the announcement does not fail the turn, and the conversation's first
/// request, sent again, announces it again.
#[tokio::test]
async fn a_failed_announcement_does_not_fail_the_turn() {
    let endpoint = ScriptedEndpoint::answering(&[
        ("200 OK", CODE_ASSIST),
        ("200 OK", ROSTER),
        (
            "403 Forbidden",
            r#"{"error":{"code":403,"status":"PERMISSION_DENIED"}}"#,
        ),
        ("200 OK", DONE_REPLY),
        ("200 OK", "{}"),
        ("200 OK", DONE_REPLY),
    ])
    .await;
    let provider = provider_at(&endpoint, "gemini-4-neon-high", credential_for_test());
    let messages = [Message::user("Reply with just the word done.")];
    let session = uuid::Uuid::new_v4();

    for _ in 0..2 {
        let reply = provider
            .complete(request_for(&messages, session), CancellationToken::new())
            .await
            .expect("the turn completes");
        assert_eq!(words(&reply), "done");
    }
    assert_eq!(
        lines(&endpoint).get(2..),
        Some(
            [
                "POST /v1internal:writeTrajectoryAcls".to_string(),
                "POST /v1internal:streamGenerateContent?alt=sse".to_string(),
                "POST /v1internal:writeTrajectoryAcls".to_string(),
                "POST /v1internal:streamGenerateContent?alt=sse".to_string(),
            ]
            .as_slice()
        )
    );
}

/// A refresh is the form the client posts, in its order, under the headers Go's client writes: the
/// id, the secret, the grant, the token and the six scopes. Google's answer carries no new refresh
/// token, so the one spent stays the grant.
#[tokio::test]
async fn a_refresh_is_the_client_s_form_and_keeps_the_refresh_token() {
    // The answer of `001`, its masked members named.
    let endpoint = ScriptedEndpoint::answering(&[(
        "200 OK",
        r#"{"access_token":"fresh","expires_in":3599,"scope":"https://www.googleapis.com/auth/aicode https://www.googleapis.com/auth/cclog","token_type":"Bearer","id_token":"masked"}"#,
    )])
    .await;
    let provider = provider_at(&endpoint, "gemini-4-neon-high", credential_for_test());

    let before = crate::credential::now_epoch_millis();
    let refreshed = provider
        .refresh_oauth_token(crate::credential::RefreshGrant {
            refresh_token: "1//refresh-test".to_string(),
            after_rejection: false,
            account_id: None,
            scopes: None,
        })
        .await
        .expect("the refresh is granted");
    let AuthCredential::OAuthToken {
        access_token,
        refresh_token,
        expires_at,
        account_id,
        scopes,
    } = refreshed
    else {
        panic!("an OAuth credential");
    };
    assert_eq!(access_token, "fresh");
    assert_eq!(refresh_token.as_deref(), Some("1//refresh-test"));
    assert_eq!(account_id, None);
    let expires_at = expires_at.expect("an expiry");
    assert!(
        (before + 3_599_000..=before + 3_659_000).contains(&expires_at),
        "{expires_at} from {before}"
    );
    assert_eq!(
        scopes,
        Some(vec![
            "https://www.googleapis.com/auth/aicode".to_string(),
            "https://www.googleapis.com/auth/cclog".to_string(),
        ])
    );

    let sent = endpoint.requests();
    let [request] = sent.as_slice() else {
        panic!("one request: {sent:?}");
    };
    assert_eq!(request.line, "POST /token");
    let header = |name: &str, value: &str| (name.to_string(), value.to_string());
    assert_eq!(request.headers, [
        header("User-Agent", "Go-http-client/1.1"),
        header("Content-Type", "application/x-www-form-urlencoded"),
        header("Accept-Encoding", "gzip"),
        // reqwest's own, which the client does not send.
        header("Accept", "*/*"),
    ]);
    // Read back as a form, so the test holds whatever the secret's value is.
    let form: Vec<(String, String)> = url::form_urlencoded::parse(request.body.as_bytes())
        .into_owned()
        .collect();
    let pair = |name: &str, value: &str| (name.to_string(), value.to_string());
    assert_eq!(form, [
        pair("client_id", DEFAULT_GOOGLE_AI_SUBSCRIPTION_CLIENT_ID),
        pair("client_secret", GOOGLE_AI_SUBSCRIPTION_CLIENT_SECRET),
        pair("grant_type", "refresh_token"),
        pair("refresh_token", "1//refresh-test"),
        pair(
            "scope",
            "https://www.googleapis.com/auth/cloud-platform \
             https://www.googleapis.com/auth/userinfo.email \
             https://www.googleapis.com/auth/userinfo.profile \
             https://www.googleapis.com/auth/cclog \
             https://www.googleapis.com/auth/experimentsandconfigs \
             https://www.googleapis.com/auth/aicode",
        ),
    ]);
    assert!(
        request.body.ends_with(
            "&grant_type=refresh_token&refresh_token=1%2F%2Frefresh-test&scope=https%3A%2F%2Fwww.\
             googleapis.com%2Fauth%2Fcloud-platform+https%3A%2F%2Fwww.googleapis.com%2Fauth%\
             2Fuserinfo.email+https%3A%2F%2Fwww.googleapis.com%2Fauth%2Fuserinfo.profile+https%\
             3A%2F%2Fwww.googleapis.com%2Fauth%2Fcclog+https%3A%2F%2Fwww.googleapis.com%2Fauth%\
             2Fexperimentsandconfigs+https%3A%2F%2Fwww.googleapis.com%2Fauth%2Faicode"
        ),
        "{}",
        request.body
    );
}

/// A refresh that states a lifetime is believed: the token expires that long after the refresh,
/// whatever an hour would have made it.
#[tokio::test]
async fn a_refreshed_token_expires_the_lifetime_the_refresh_states() {
    for stated in [120_i64, 86_400] {
        let answer =
            format!(r#"{{"access_token":"fresh","expires_in":{stated},"token_type":"Bearer"}}"#);
        let endpoint = ScriptedEndpoint::answering(&[("200 OK", answer.as_str())]).await;
        let provider = provider_at(&endpoint, "gemini-4-neon-high", credential_for_test());

        let before = crate::credential::now_epoch_millis();
        let refreshed = provider
            .refresh_oauth_token(crate::credential::RefreshGrant {
                refresh_token: "1//refresh-test".to_string(),
                after_rejection: false,
                account_id: None,
                scopes: None,
            })
            .await
            .expect("the refresh is granted");
        let after = crate::credential::now_epoch_millis();

        let AuthCredential::OAuthToken { expires_at, .. } = refreshed else {
            panic!("an OAuth credential");
        };
        let expires_at = expires_at.expect("an expiry");
        assert!(
            (before + stated * 1000..=after + stated * 1000).contains(&expires_at),
            "{expires_at} from {before} to {after}, stated {stated}"
        );
    }
}

/// A token Cloud Code rejects is refreshed once and the call sent again under the new one.
#[tokio::test]
async fn a_rejected_token_is_refreshed_once_and_the_call_sent_again() {
    let endpoint = ScriptedEndpoint::answering(&[
        (
            "401 Unauthorized",
            r#"{"error":{"code":401,"status":"UNAUTHENTICATED"}}"#,
        ),
        ("200 OK", r#"{"access_token":"fresh","expires_in":3599}"#),
        ("200 OK", CODE_ASSIST),
        ("200 OK", QUOTA),
    ])
    .await;
    let provider = provider_at(&endpoint, "gemini-4-neon-high", credential_for_test());

    provider.fetch_usage().await.expect("usage");

    assert_eq!(lines(&endpoint), [
        "POST /v1internal:loadCodeAssist",
        "POST /token",
        "POST /v1internal:loadCodeAssist",
        "POST /v1internal:retrieveUserQuotaSummary",
    ]);
    let authorizations: Vec<Option<String>> = endpoint
        .requests()
        .into_iter()
        .map(|request| {
            request
                .headers
                .into_iter()
                .find(|(name, _)| name == "Authorization")
                .map(|(_, value)| value)
        })
        .collect();
    assert_eq!(authorizations, [
        Some("Bearer access-test".to_string()),
        None,
        Some("Bearer fresh".to_string()),
        Some("Bearer fresh".to_string()),
    ]);
}

/// A token Cloud Code rejects again once it has been refreshed is past what a refresh mends: the
/// request fails naming the login that does.
#[tokio::test]
async fn a_token_rejected_again_after_its_refresh_names_the_login() {
    const REJECTED: (&str, &str) = (
        "401 Unauthorized",
        r#"{"error":{"code":401,"status":"UNAUTHENTICATED"}}"#,
    );
    let endpoint = ScriptedEndpoint::answering(&[
        REJECTED,
        ("200 OK", r#"{"access_token":"fresh","expires_in":3599}"#),
        REJECTED,
    ])
    .await;
    let provider = provider_at(&endpoint, "gemini-4-neon-high", credential_for_test());

    let error = match provider.fetch_usage().await {
        Ok(_) => panic!("a token rejected twice fails the request"),
        Err(error) => error,
    };

    assert!(
        matches!(&error, MekaError::AccountLoginSpent { account, message }
            if account == "work" && message.contains("UNAUTHENTICATED")),
        "{error:?}"
    );
    assert_eq!(lines(&endpoint), [
        "POST /v1internal:loadCodeAssist",
        "POST /token",
        "POST /v1internal:loadCodeAssist",
    ]);
}

/// Another login stored under the account's name while a turn runs ends the turn once the turn's
/// own token is rejected: its token, another person's perhaps, never goes out beside what the first
/// login began, and no refresh writes over it. The next turn's provider is one of the new login,
/// with a session of its own, which announces the conversation again.
#[tokio::test]
async fn another_login_stored_while_a_turn_runs_ends_the_turn() {
    let endpoint = ScriptedEndpoint::answering(&[
        ("200 OK", CODE_ASSIST),
        ("200 OK", ROSTER),
        ("200 OK", "{}"),
        ("200 OK", DONE_REPLY),
        (
            "401 Unauthorized",
            r#"{"error":{"code":401,"status":"UNAUTHENTICATED"}}"#,
        ),
        ("200 OK", CODE_ASSIST),
        ("200 OK", ROSTER),
        ("200 OK", "{}"),
        ("200 OK", DONE_REPLY),
    ])
    .await;
    let store = meka_store::Store::for_test().await;
    let sign_in = async |access: &str, refresh: &str| {
        store
            .token_store()
            .save_account_credential("work", &AuthCredential::OAuthToken {
                access_token: access.to_string(),
                refresh_token: Some(refresh.to_string()),
                expires_at: Some(crate::credential::now_epoch_millis() + 86_400_000),
                account_id: None,
                scopes: None,
            })
            .await
            .expect("store the login");
    };
    let file: meka_base::config::ConfigFile = toml::from_str(&format!(
        "[accounts.work]\nbackend = \"google-ai-subscription\"\nbase_url = \
         \"{}\"\noauth_token_url = \"{}\"\n\n[profiles.p]\naccount = \"work\"\nmodel = \
         \"gemini-4-neon-high\"\n",
        endpoint.base_url,
        endpoint.token_url(),
    ))
    .expect("a config");
    let registry =
        crate::ProviderRegistry::for_test_over(file.accounts, file.profiles, store.token_store());
    let messages = [Message::user("Reply with just the word done.")];
    let session = uuid::Uuid::new_v4();

    sign_in("access-a", "refresh-a").await;
    let (first, _) = registry.resolve("p").await.expect("resolved");
    first
        .complete(request_for(&messages, session), CancellationToken::new())
        .await
        .expect("the turn's first request");
    sign_in("access-b", "refresh-b").await;
    let ended = first
        .complete(request_for(&messages, session), CancellationToken::new())
        .await
        .expect_err("the turn's next request");
    assert_eq!(
        ended.to_string(),
        "account 'work' was signed in to again while in use; try again to use the new login"
    );
    assert_eq!(ended.sentence(), ended.to_string());
    assert!(
        !ended.is_profile_unavailable(),
        "no fallback answers for it: the account serves again at once"
    );

    let (next, _) = registry.resolve("p").await.expect("resolved");
    let reply = next
        .complete(request_for(&messages, session), CancellationToken::new())
        .await
        .expect("the next turn");
    assert_eq!(words(&reply), "done");
    let sent: Vec<(String, Option<String>)> = endpoint
        .requests()
        .into_iter()
        .map(|request| {
            let bearer = request
                .headers
                .into_iter()
                .find(|(name, _)| name == "Authorization")
                .map(|(_, value)| value);
            (request.line, bearer)
        })
        .collect();
    let of = |line: &str, bearer: &str| {
        (
            format!("POST /v1internal:{line}"),
            Some(format!("Bearer {bearer}")),
        )
    };
    assert_eq!(sent, [
        of("loadCodeAssist", "access-a"),
        of("fetchAvailableModels", "access-a"),
        of("writeTrajectoryAcls", "access-a"),
        of("streamGenerateContent?alt=sse", "access-a"),
        of("streamGenerateContent?alt=sse", "access-a"),
        of("loadCodeAssist", "access-b"),
        of("fetchAvailableModels", "access-b"),
        of("writeTrajectoryAcls", "access-b"),
        of("streamGenerateContent?alt=sse", "access-b"),
    ]);
}

/// A refresh Google's token endpoint refuses has spent its grant: it fails naming the login, in the
/// endpoint's words, and is not sent again.
#[tokio::test]
async fn a_refused_refresh_names_the_login() {
    let endpoint = ScriptedEndpoint::answering(&[(
        "400 Bad Request",
        r#"{"error":"invalid_grant","error_description":"Token has been expired or revoked."}"#,
    )])
    .await;
    let provider = provider_at(&endpoint, "gemini-4-neon-high", credential_for_test());

    let error = match provider
        .refresh_oauth_token(crate::credential::RefreshGrant {
            refresh_token: "1//refresh-test".to_string(),
            after_rejection: false,
            account_id: None,
            scopes: None,
        })
        .await
    {
        Ok(_) => panic!("a refused refresh grants nothing"),
        Err(error) => error,
    };

    assert!(
        matches!(&error, MekaError::AccountLoginSpent { account, message }
            if account == "work"
                && message.starts_with("Google AI subscription OAuth token refresh")
                && message.contains("invalid_grant")),
        "{error:?}"
    );
    assert_eq!(lines(&endpoint), ["POST /token"]);
}

/// The usage view is one window per bucket of the account's quota summary, named by the bucket's
/// id and labeled by its group and the window it measures, or by the bucket's own name where it
/// states no window, with what is used out of what remains and the reset the bucket states. The
/// summary rides along whole, as the provider's response.
#[tokio::test]
async fn usage_is_one_window_per_quota_bucket() {
    let endpoint = ScriptedEndpoint::answering(&[("200 OK", CODE_ASSIST), ("200 OK", QUOTA)]).await;
    let provider = provider_at(&endpoint, "gemini-4-neon-high", credential_for_test());

    let usage = provider
        .fetch_usage()
        .await
        .expect("usage")
        .expect("a subscription has usage");

    assert_eq!(lines(&endpoint), [
        "POST /v1internal:loadCodeAssist",
        "POST /v1internal:retrieveUserQuotaSummary",
    ]);
    assert_eq!(endpoint.bodies()[1], r#"{"project":"test-project"}"#);
    let windows: Vec<(&str, f64, Option<i64>)> = usage
        .windows
        .iter()
        .map(|window| {
            (
                window.label.as_str(),
                (window.used_percent * 1000.0).round() / 1000.0,
                window.resets_at,
            )
        })
        .collect();
    assert_eq!(windows, [
        ("Gemini Models: weekly", 0.031, Some(1_798_366_905)),
        ("Gemini Models: 5h", 25.0, Some(1_797_780_105)),
        ("Claude and GPT models: Weekly Limit Remaining", 0.0, None),
    ]);
    let ids: Vec<&str> = usage
        .windows
        .iter()
        .map(|window| window.id.as_str())
        .collect();
    assert_eq!(ids, ["gemini-weekly", "gemini-5h", "3p-weekly"]);
    let sent: serde_json::Value = serde_json::from_str(QUOTA).expect("the summary");
    assert_eq!(usage.provider_response, sent);
    assert_eq!(
        usage.provider_response["groups"][0]["buckets"][1]["displayName"],
        "Five Hour Limit Remaining"
    );
}

/// A bucket that states no remainder has none: the summary is proto3 JSON, which leaves a number
/// out when it is zero, so the window reads as spent and never as untouched.
#[test]
fn a_bucket_that_states_no_remainder_is_spent() {
    let usage = quota_usage(
        r#"{"groups":[{"displayName":"Gemini Models","buckets":[
            {"bucketId":"gemini-5h","window":"5h","resetTime":"2026-12-20T15:21:45Z"},
            {"bucketId":"gemini-weekly","window":"weekly","remainingFraction":1}]}]}"#,
    )
    .expect("a summary");
    let used: Vec<(String, f64)> = usage
        .windows
        .into_iter()
        .map(|window| (window.label, window.used_percent))
        .collect();
    assert_eq!(used, [
        ("Gemini Models: 5h".to_string(), 100.0),
        ("Gemini Models: weekly".to_string(), 0.0),
    ]);
}

/// A bucket that states no id is named by its label, so every window has a name.
#[test]
fn a_bucket_that_states_no_id_is_named_by_its_label() {
    let usage = quota_usage(
        r#"{"groups":[{"displayName":"Gemini Models","buckets":[{"window":"5h","remainingFraction":1}]}]}"#,
    )
    .expect("a summary");
    assert_eq!(usage.windows[0].id, "Gemini Models: 5h");
}

/// An account that names a `base_url` is read there alone: its token is not sent to Google's
/// userinfo, which is another host, and the identity view is the plan without the address. Only an
/// account on the backend's own endpoint, however it spells that, has the address read.
#[tokio::test]
async fn an_account_on_an_endpoint_of_its_own_is_not_asked_of_at_google() {
    let endpoint = ScriptedEndpoint::answering(&[("200 OK", CODE_ASSIST)]).await;
    let provider = provider_at(&endpoint, "gemini-4-neon-high", credential_for_test());
    assert_eq!(provider.userinfo_url, None);

    let identity = provider
        .fetch_identity()
        .await
        .expect("identity")
        .expect("a subscription has an identity");

    assert_eq!(lines(&endpoint), ["POST /v1internal:loadCodeAssist"]);
    assert_eq!(identity.email, None);
    assert_eq!(identity.plan.as_deref(), Some("Google AI Pro"));
    assert_eq!(identity.tier.as_deref(), Some("g1-pro-tier"));

    let on = |base_url: Option<&str>| {
        GoogleAiSubscriptionProvider::from_settings(
            crate::ProviderBuilder::new(
                meka_base::config::Backend::GoogleAiSubscription,
                credential_for_test(),
                "gemini-4-neon-high".to_string(),
            )
            .base_url(base_url.map(str::to_string))
            .token_store(None)
            .credential_key(Some("work".to_string())),
        )
        .expect("build test provider")
        .userinfo_url
    };
    for own in [None, Some("https://daily-cloudcode-pa.googleapis.com/")] {
        assert_eq!(on(own).as_deref(), Some(USERINFO_URL), "{own:?}");
    }
    assert_eq!(on(Some("https://gateway.example")), None);
}

/// The identity view is the address Google's userinfo states and the plan `loadCodeAssist` names as
/// the paid tier.
#[tokio::test]
async fn identity_is_the_address_and_the_paid_tier() {
    let endpoint =
        ScriptedEndpoint::answering(&[("200 OK", USERINFO), ("200 OK", CODE_ASSIST)]).await;
    let mut provider = provider_at(&endpoint, "gemini-4-neon-high", credential_for_test());
    // Stands in for Google's userinfo, which an account on the backend's own endpoint is read at.
    provider.userinfo_url = Some(format!("{}/oauth2/v2/userinfo", endpoint.base_url));

    let identity = provider
        .fetch_identity()
        .await
        .expect("identity")
        .expect("a subscription has an identity");

    assert_eq!(lines(&endpoint), [
        "GET /oauth2/v2/userinfo",
        "POST /v1internal:loadCodeAssist",
    ]);
    assert_eq!(identity.email.as_deref(), Some("person@example.com"));
    assert_eq!(identity.plan.as_deref(), Some("Google AI Pro"));
    assert_eq!(identity.tier.as_deref(), Some("g1-pro-tier"));
    assert_eq!(identity.display_name, None);
}

/// What a login asks before it keeps a credential: `loadCodeAssist` under the token it was given,
/// at the endpoint named, as the backend itself sends it, bounded as an account read is; and the
/// project its reply names, none for an account the Antigravity CLI never set up.
#[tokio::test]
async fn a_login_reads_the_account_s_project() {
    let endpoint = ScriptedEndpoint::answering(&[("200 OK", CODE_ASSIST)]).await;
    let client = transport::http_client().expect("client");

    let reply = project_request(&client, Some(&endpoint.base_url), "exchanged")
        .expect("a request")
        .send()
        .await
        .expect("the read answers")
        .text()
        .await
        .expect("a body");
    assert_eq!(
        project_in(&reply).expect("a reply").as_deref(),
        Some("test-project")
    );
    assert_eq!(
        project_in(r#"{"currentTier":{"id":"free-tier"}}"#).expect("a reply"),
        None
    );
    assert!(project_in("<html>").is_err());

    let sent = endpoint.requests();
    assert_eq!(sent[0].line, "POST /v1internal:loadCodeAssist");
    assert_eq!(sent[0].body, r#"{"metadata":{"ideType":"ANTIGRAVITY"}}"#);
    assert!(
        sent[0]
            .headers
            .contains(&("Authorization".to_string(), "Bearer exchanged".to_string())),
        "{:?}",
        sent[0]
    );
}

/// A control call that an endpoint accepts and never answers ends on its own timeout: a turn's stop
/// reaches one, but an account view's does not, and the client runs no clock on a reply.
#[tokio::test]
async fn a_control_call_nobody_answers_ends_on_its_own_timeout() {
    let endpoint = crate::credential::testing::SilentEndpoint::after(&[]).await;
    let mut provider = provider_for_test("gemini-4-neon-high");
    provider.base_url = endpoint.base_url.clone();

    let error = endpoint
        .outcome_of(provider.fetch_usage())
        .await
        .expect_err("an unanswered call is a failure");
    assert!(
        matches!(error, MekaError::RetryableProvider { .. }),
        "{error}"
    );
}

/// A control call a status rejects is an auxiliary request's failure: a 400 from one is a permanent
/// error, never the invalid request of a turn, which would arm the loop's repair of a conversation
/// the call does not carry.
#[tokio::test]
async fn a_rejected_control_call_is_no_invalid_request() {
    let endpoint = ScriptedEndpoint::answering(&[(
        "400 Bad Request",
        r#"{"error":{"code":400,"message":"Invalid project.","status":"INVALID_ARGUMENT"}}"#,
    )])
    .await;
    let provider = provider_at(&endpoint, "gemini-4-neon-high", credential_for_test());
    let messages = [Message::user("Hello.")];

    let error = provider
        .complete(
            request_for(&messages, uuid::Uuid::new_v4()),
            CancellationToken::new(),
        )
        .await
        .expect_err("a rejected control call fails the turn");
    assert!(
        matches!(&error, MekaError::Provider(message) if message.contains("Invalid project.")),
        "{error:?}"
    );
}

/// The conversation is announced ahead of its first request alone: a request that holds a reply,
/// and one that opens on a compaction's summary, belong to a conversation some process announced
/// already, and go out with no announcement.
#[tokio::test]
async fn a_conversation_under_way_is_not_announced() {
    let endpoint = ScriptedEndpoint::answering(&[
        ("200 OK", CODE_ASSIST),
        ("200 OK", ROSTER),
        ("200 OK", DONE_REPLY),
        ("200 OK", DONE_REPLY),
    ])
    .await;
    let provider = provider_at(&endpoint, "gemini-4-neon-high", credential_for_test());
    let replied = [
        Message::user("Say done."),
        Message {
            role: meka_base::conversation::Role::Assistant,
            content: vec![ContentBlock::Text {
                text: "done".to_string(),
                provider_fields: None,
            }],
            provider_fields: None,
        },
        Message::user("Again."),
    ];
    let summarized = [Message {
        role: meka_base::conversation::Role::User,
        content: vec![ContentBlock::Summary {
            text: "What came before.".to_string(),
        }],
        provider_fields: None,
    }];

    for messages in [&replied[..], &summarized[..]] {
        provider
            .complete(
                request_for(messages, uuid::Uuid::new_v4()),
                CancellationToken::new(),
            )
            .await
            .expect("the turn completes");
    }
    assert_eq!(lines(&endpoint), [
        "POST /v1internal:loadCodeAssist",
        "POST /v1internal:fetchAvailableModels",
        "POST /v1internal:streamGenerateContent?alt=sse",
        "POST /v1internal:streamGenerateContent?alt=sse",
    ]);
}

/// Cloud Code holding the trajectory already, announced by a process that served the conversation
/// before, is no failure: nothing is warned, the turn goes on, and the conversation counts as
/// announced.
#[tokio::test]
async fn a_trajectory_cloud_code_holds_already_is_no_failure() {
    const ALREADY_EXISTS: &str = r#"{"error":{"code":409,"message":"Requested entity already exists","status":"ALREADY_EXISTS"}}"#;
    let endpoint = ScriptedEndpoint::answering(&[
        ("200 OK", CODE_ASSIST),
        ("200 OK", ROSTER),
        ("409 Conflict", ALREADY_EXISTS),
        ("200 OK", DONE_REPLY),
        ("200 OK", DONE_REPLY),
    ])
    .await;
    let provider = provider_at(&endpoint, "gemini-4-neon-high", credential_for_test());
    let messages = [Message::user("Reply with just the word done.")];
    let session = uuid::Uuid::new_v4();
    let logs = meka_base::streams::capture::capture_logs(tracing::Level::WARN);

    for _ in 0..2 {
        let reply = provider
            .complete(request_for(&messages, session), CancellationToken::new())
            .await
            .expect("the turn completes");
        assert_eq!(words(&reply), "done");
    }

    assert_eq!(logs.logged(), "");
    assert_eq!(
        lines(&endpoint).get(2..),
        Some(
            [
                "POST /v1internal:writeTrajectoryAcls".to_string(),
                "POST /v1internal:streamGenerateContent?alt=sse".to_string(),
                "POST /v1internal:streamGenerateContent?alt=sse".to_string(),
            ]
            .as_slice()
        )
    );
}

/// Any other status on the announcement is warned about, as a conflict that names another status
/// is.
#[tokio::test]
async fn a_rejected_announcement_is_warned_about() {
    let endpoint = ScriptedEndpoint::answering(&[
        ("200 OK", CODE_ASSIST),
        ("200 OK", ROSTER),
        (
            "409 Conflict",
            r#"{"error":{"code":409,"status":"ABORTED"}}"#,
        ),
        ("200 OK", DONE_REPLY),
    ])
    .await;
    let provider = provider_at(&endpoint, "gemini-4-neon-high", credential_for_test());
    let messages = [Message::user("Reply with just the word done.")];
    let logs = meka_base::streams::capture::capture_logs(tracing::Level::WARN);

    provider
        .complete(
            request_for(&messages, uuid::Uuid::new_v4()),
            CancellationToken::new(),
        )
        .await
        .expect("the turn completes");

    let logged = logs.logged();
    assert!(
        logged.contains("failed to announce the conversation to Cloud Code"),
        "{logged}"
    );
}

/// A stop that lands while the announcement is unanswered ends the request as an interruption, and
/// is no failed announcement: nothing is logged for the person who stopped. The endpoint answers
/// the project and the roster and holds the announcement; `outcome_of` pauses the clock once it
/// does, so the stop's twenty seconds pass at once, ahead of the call's own bound.
#[tokio::test]
async fn a_stop_during_the_announcement_is_no_failed_announcement() {
    let endpoint = crate::credential::testing::SilentEndpoint::after(&[CODE_ASSIST, ROSTER]).await;
    let mut provider = provider_for_test("gemini-4-neon-high");
    provider.base_url = endpoint.base_url.clone();
    let messages = [Message::user("Reply with just the word done.")];
    let cancellation = CancellationToken::new();
    let logs = meka_base::streams::capture::capture_logs(tracing::Level::DEBUG);
    tokio::spawn({
        let cancellation = cancellation.clone();
        async move {
            tokio::time::sleep(std::time::Duration::from_secs(20)).await;
            cancellation.cancel();
        }
    });

    let error = endpoint
        .outcome_of(provider.complete(
            request_for(&messages, uuid::Uuid::new_v4()),
            cancellation.clone(),
        ))
        .await
        .expect_err("a stopped turn is no reply");

    assert!(matches!(error, MekaError::Interrupted), "{error:?}");
    let logged = logs.logged();
    assert!(!logged.contains("announce"), "{logged}");
    assert!(!logged.contains("WARN"), "{logged}");
}

/// The conversations announced are kept for each account: one that an account announced is
/// announced again under another, which a fallback account taking over a conversation's first
/// request needs.
#[tokio::test]
async fn a_conversation_is_announced_under_each_account_that_opens_it() {
    let endpoint = ScriptedEndpoint::answering(&[
        ("200 OK", CODE_ASSIST),
        ("200 OK", ROSTER),
        ("200 OK", "{}"),
        ("200 OK", DONE_REPLY),
        ("200 OK", CODE_ASSIST),
        ("200 OK", ROSTER),
        ("200 OK", "{}"),
        ("200 OK", DONE_REPLY),
    ])
    .await;
    let provider_of = |account: &str| {
        GoogleAiSubscriptionProvider::from_settings(
            crate::ProviderBuilder::new(
                meka_base::config::Backend::GoogleAiSubscription,
                credential_for_test(),
                "gemini-4-neon-high".to_string(),
            )
            .base_url(Some(endpoint.base_url.clone()))
            .oauth_token_url(Some(endpoint.token_url()))
            .token_store(None)
            .credential_key(Some(account.to_string())),
        )
        .expect("build test provider")
    };
    let messages = [Message::user("Reply with just the word done.")];
    let session = uuid::Uuid::new_v4();

    for account in ["announced-first", "announced-second"] {
        provider_of(account)
            .complete(request_for(&messages, session), CancellationToken::new())
            .await
            .expect("the turn completes");
    }

    let sent = lines(&endpoint);
    let announced = sent
        .iter()
        .filter(|line| line.as_str() == "POST /v1internal:writeTrajectoryAcls")
        .count();
    assert_eq!(announced, 2, "{sent:?}");
}

/// A conversation's first request that is sent again, its generate having been rejected, does not
/// announce the conversation a second time.
#[tokio::test]
async fn a_first_request_sent_again_after_a_rejected_generate_announces_once() {
    let endpoint = ScriptedEndpoint::answering(&[
        ("200 OK", CODE_ASSIST),
        ("200 OK", ROSTER),
        ("200 OK", "{}"),
        (
            "503 Service Unavailable",
            r#"{"error":{"code":503,"status":"UNAVAILABLE"}}"#,
        ),
        ("200 OK", DONE_REPLY),
    ])
    .await;
    let provider = provider_at(&endpoint, "gemini-4-neon-high", credential_for_test());
    let messages = [Message::user("Reply with just the word done.")];
    let session = uuid::Uuid::new_v4();

    provider
        .complete(request_for(&messages, session), CancellationToken::new())
        .await
        .expect_err("the generate is rejected");
    let reply = provider
        .complete(request_for(&messages, session), CancellationToken::new())
        .await
        .expect("the turn completes");

    assert_eq!(words(&reply), "done");
    assert_eq!(
        lines(&endpoint).get(2..),
        Some(
            [
                "POST /v1internal:writeTrajectoryAcls".to_string(),
                "POST /v1internal:streamGenerateContent?alt=sse".to_string(),
                "POST /v1internal:streamGenerateContent?alt=sse".to_string(),
            ]
            .as_slice()
        )
    );
}

/// A signature goes back to the endpoint that issued it and to no other, by the origin of this
/// backend's own `base_url`: one a reply carried under one `base_url` is sent by a provider on the
/// same, and left out by a provider on another.
#[tokio::test]
async fn a_signature_goes_back_only_to_the_base_url_it_was_issued_under() {
    const SIGNATURE: &str = "EaLPFiOCRFvanJjSrY/ExlUP8NTB3dqEYB";
    let endpoint = ScriptedEndpoint::answering(&[
        ("200 OK", CODE_ASSIST),
        ("200 OK", ROSTER),
        ("200 OK", "{}"),
        ("200 OK", DONE_REPLY),
    ])
    .await;
    let issuer = provider_at(&endpoint, "gemini-4-neon-high", credential_for_test());
    let asked = Message::user("Reply with just the word done.");
    let reply = issuer
        .complete(
            request_for(std::slice::from_ref(&asked), uuid::Uuid::new_v4()),
            CancellationToken::new(),
        )
        .await
        .expect("the turn completes");
    let history = [asked, reply.message, Message::user("Again.")];

    let roster_model = roster_model("gemini-4-neon-high");
    let ids = envelope::Ids::of(uuid::Uuid::new_v4());
    let signed = |provider: &GoogleAiSubscriptionProvider| {
        let origin = provider.origin();
        let envelope = provider.envelope(
            "test-project",
            &roster_model,
            &ids,
            Some(2),
            origin.as_deref(),
        );
        let body = envelope::body(&envelope, "You are Meka.", &history, None).to_string();
        assert!(body.contains(r#""text":"done""#), "{body}");
        body.contains(SIGNATURE)
    };
    assert!(signed(&issuer));
    assert!(signed(&provider_at(
        &endpoint,
        "gemini-4-neon-high",
        credential_for_test()
    )));
    assert!(!signed(&provider_for_test("gemini-4-neon-high")));
}
