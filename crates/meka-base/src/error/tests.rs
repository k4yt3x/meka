/// Every kind carries a title beside its type, and the one a rename is refused with names
/// the cause.
#[test]
fn every_error_kind_has_a_title() {
    for kind in super::ErrorKind::ALL {
        assert!(!kind.title().is_empty(), "{}", kind.name());
    }
    assert_eq!(
        super::ErrorKind::AccountInUse.title(),
        "The account's credential is in use"
    );
}
/// The store records a kind by its name and the HTTP host spells the same kind as a URI, so
/// the two tables have to agree kind for kind: a name is its URI's last segment, every kind
/// reads back from its name, and no two kinds share one.
#[test]
fn every_kind_s_uri_is_its_name_under_the_one_namespace() {
    let mut names = std::collections::HashSet::new();
    for kind in super::ErrorKind::ALL {
        assert_eq!(
            kind.type_uri(),
            format!("https://meka.bot/errors/{}", kind.name()),
            "{kind:?}"
        );
        assert_eq!(super::ErrorKind::from_name(kind.name()), Some(kind));
        assert!(names.insert(kind.name()), "{kind:?} shares a name");
    }
    assert_eq!(
        super::ErrorKind::from_name("https://meka.bot/errors/provider"),
        None
    );
}

use super::*;

/// A string is a sentence whatever it holds, and an object is a refusal Meka knows or is
/// refused naming what it holds.
#[test]
fn a_recorded_failure_is_a_sentence_or_a_refusal_meka_knows() {
    let looks_like_a_refusal = r#"{"refusal":"account_login_spent","account":"sub"}"#;
    let read: RecordedFailure =
        serde_json::from_value(serde_json::Value::from(looks_like_a_refusal)).expect("reads");
    assert_eq!(
        read,
        RecordedFailure::Sentence(looks_like_a_refusal.to_string())
    );
    let error = serde_json::from_str::<RecordedFailure>(
        r#"{"refusal":"mcp_login_required","server_name":"exa"}"#,
    )
    .expect_err("no refusal Meka records")
    .to_string();
    assert!(error.contains("mcp_login_required"), "{error}");
}

/// Each of Claude's rejections over a thinking block's signature is recognized from the 400 it
/// answers: one bound to a different conversation, one it cannot verify at all, and a redacted
/// block it cannot verify. Another invalid request, or the same words on another kind of
/// failure, is not one.
#[test]
fn a_rejected_thinking_signature_is_told_from_other_rejections() {
    let rejection = |body: &str| {
        provider_http_error(
            reqwest::StatusCode::BAD_REQUEST,
            body,
            None,
            ProviderRequest::Completion,
            None,
        )
    };
    let unverifiable = r#"{"type":"error","error":{"type":"invalid_request_error","message":"messages.3.content.0: Invalid `signature` in `thinking` block"}}"#;
    assert!(
        MekaError::InvalidRequest(THINKING_BINDING_REJECTION_FOR_TEST.to_string())
            .rejects_thinking_signature()
    );
    assert!(rejection(unverifiable).rejects_thinking_signature());
    let redacted = r#"{"type":"error","error":{"type":"invalid_request_error","message":"messages.1.content.0: Invalid `data` in `redacted_thinking` block"},"request_id":"req_011CgvgfGN7ezzCytXL8vfZC"}"#;
    assert!(rejection(redacted).rejects_thinking_signature());

    let other = r#"{"type":"error","error":{"type":"invalid_request_error","message":"max_tokens: 900000 > 128000"}}"#;
    assert!(!rejection(other).rejects_thinking_signature());
    let server_error = provider_http_error(
        reqwest::StatusCode::INTERNAL_SERVER_ERROR,
        unverifiable,
        None,
        ProviderRequest::Completion,
        None,
    );
    assert!(!server_error.rejects_thinking_signature());
}

/// A missing profile is refused in the one "no such name" sentence, with what exists beside it.
#[test]
fn a_missing_profile_is_refused_beside_the_configured_ones() {
    assert_eq!(
        MekaError::ProfileNotConfigured {
            name: "ghost".to_string(),
            known: vec!["work".to_string(), "personal".to_string()],
        }
        .to_string(),
        "no profile named 'ghost' (configured: work, personal)"
    );
    assert_eq!(
        MekaError::ProfileNotConfigured {
            name: "ghost".to_string(),
            known: Vec::new(),
        }
        .to_string(),
        "no profile named 'ghost' (none configured)"
    );
}

/// The size bound never exceeds the cap, never grows the input, and cuts on a character
/// boundary.
///
/// The four-byte case carries a one-byte prefix on purpose: `RELAYED_BODY_BYTES` is 4096, which
/// is itself divisible by four, so an unprefixed run of four-byte characters lands the cut on a
/// boundary already and a naive slice would pass. Only a misaligned input exercises the walk.
#[test]
fn the_relayed_body_is_bounded_and_cut_on_a_character_boundary() {
    for (label, body) in [
        ("three-byte", "\u{3042}".repeat(RELAYED_BODY_BYTES)),
        (
            "four-byte misaligned",
            format!("a{}", "\u{1F642}".repeat(RELAYED_BODY_BYTES)),
        ),
        (
            "mixed",
            format!(
                "{}{}",
                "a".repeat(RELAYED_BODY_BYTES - 1),
                "\u{3042}".repeat(16)
            ),
        ),
        // Just over the cap, which is the one size a bound must not grow: adding a marker on
        // top would return more bytes than it was given.
        ("one byte over", "a".repeat(RELAYED_BODY_BYTES + 1)),
    ] {
        let out = bounded_upstream_body(&body);
        assert!(
            out.len() <= RELAYED_BODY_BYTES,
            "{label}: a bound that can be exceeded is not one; got {} bytes",
            out.len()
        );
        assert!(
            out.len() <= body.len(),
            "{label}: truncation must not grow the input; {} -> {}",
            body.len(),
            out.len()
        );
        assert!(out.contains("truncated"), "{label} must mark the cut");
        assert!(
            body.starts_with(&out[..out.len() - TRUNCATION_MARKER.len()]),
            "{label}: the kept part must be the input's own prefix, which is where a \
                 provider's error type sits"
        );
    }
    let exact = "x".repeat(RELAYED_BODY_BYTES);
    assert_eq!(
        bounded_upstream_body(&exact),
        exact,
        "a body exactly at the cap is relayed whole, not marked truncated"
    );
}

/// A gateway relaying the upstream status as a numeric `code` inside a 200 stream is read like
/// the status itself: 429 and 5xx retry, anything else is permanent. Read as a string only,
/// every number would be "unknown" and a mid-stream rate limit would end the turn.
#[test]
fn a_numeric_stream_error_code_is_read_as_a_status() {
    for status in [429, 500, 502, 529] {
        let error = provider_stream_error_object(
            &serde_json::json!({"code": status, "message": "later"}),
            "fallback",
        );
        assert!(
            matches!(error, MekaError::RetryableProvider { .. }),
            "{status}: {error:?}"
        );
    }
    for status in [400, 401, 404] {
        let error = provider_stream_error_object(
            &serde_json::json!({"code": status, "message": "no"}),
            "fallback",
        );
        assert!(
            matches!(error, MekaError::Provider(_)),
            "{status}: {error:?}"
        );
    }
    // A string code goes through the documented list; `type` stands in when there is none.
    assert!(matches!(
        provider_stream_error_object(&serde_json::json!({"code": "server_error"}), "fallback"),
        MekaError::RetryableProvider { .. }
    ));
    assert!(matches!(
        provider_stream_error_object(&serde_json::json!({"type": "overloaded_error"}), "x"),
        MekaError::RetryableProvider { .. }
    ));
    assert!(matches!(
        provider_stream_error_object(&serde_json::json!({"type": "invalid_request_error"}), "x"),
        MekaError::Provider(_)
    ));
}

/// An error inside a stream is shown as it arrived, after what happened, a field the spec does
/// not define included, and classed by its `code` alone; one past the bound is cut as a relayed
/// body is.
#[test]
fn a_stream_error_object_is_shown_as_it_arrived() {
    let error = provider_stream_error_object(
        &serde_json::json!({"message": "Provider returned error", "code": 429,
            "metadata": {"raw": "the upstream is rate-limited"}}),
        "the endpoint reported an error in the stream",
    );
    assert!(
        matches!(&error, MekaError::RetryableProvider { message, .. } if message
            == "the endpoint reported an error in the stream: {\"message\":\"Provider returned \
                    error\",\"code\":429,\"metadata\":{\"raw\":\"the upstream is rate-limited\"}}"),
        "{error:?}"
    );

    let long = serde_json::json!({"type": "invalid_request_error",
        "message": "x".repeat(RELAYED_BODY_BYTES)});
    let error = provider_stream_error_object(&long, "the response failed");
    assert!(
        matches!(&error, MekaError::Provider(message)
            if message.starts_with("the response failed: {\"type\":\"invalid_request_error\"")
                && message.ends_with(TRUNCATION_MARKER)
                && message.len() <= "the response failed: ".len() + RELAYED_BODY_BYTES),
        "{error:?}"
    );

    let error = provider_stream_error_object(&serde_json::Value::Null, "the response failed");
    assert!(
        matches!(&error, MekaError::Provider(message) if message == "the response failed"),
        "{error:?}"
    );
}

#[test]
fn a_stream_error_is_retryable_only_for_a_documented_transient_code() {
    for code in [
        "overloaded_error",
        "rate_limit_error",
        "api_error",
        "server_error",
        "rate_limit_exceeded",
        "overloaded",
        "service_unavailable",
        "deadline_exceeded",
        "too_many_requests",
    ] {
        assert!(
            matches!(
                provider_stream_error(code, "x".to_string()),
                MekaError::RetryableProvider {
                    server_error_on_completion: false,
                    ..
                }
            ),
            "{code} is documented as transient"
        );
    }
    for code in [
        "invalid_request_error",
        "authentication_error",
        "permission_error",
        "not_found_error",
        "invalid_prompt",
        "unknown",
        "",
    ] {
        assert!(
            matches!(
                provider_stream_error(code, "x".to_string()),
                MekaError::Provider(_)
            ),
            "{code} must not be retried"
        );
    }
}

#[test]
fn provider_http_error_maps_overflow() {
    // Anthropic: 400 invalid_request_error / "prompt is too long".
    assert!(matches!(
        provider_http_error(
            reqwest::StatusCode::BAD_REQUEST,
            r#"{"error":{"type":"invalid_request_error", "message":"prompt is too long: 250000 tokens > 200000 maximum"}}"#,
            None,
            ProviderRequest::Completion,
            None
        ),
        MekaError::ContextOverflow(_)
    ));
    // OpenAI: context_length_exceeded.
    assert!(matches!(
        provider_http_error(
            reqwest::StatusCode::BAD_REQUEST,
            r#"{"error":{"code":"context_length_exceeded"}}"#,
            None,
            ProviderRequest::Completion,
            None
        ),
        MekaError::ContextOverflow(_)
    ));
    // Gemini: 400 invalid_request, the body of the `overflow` capture.
    assert!(matches!(
        provider_http_error(
            reqwest::StatusCode::BAD_REQUEST,
            r#"{"error":{"message":"The input token count exceeds the maximum number of tokens allowed (1048576).","code":"invalid_request"}}"#,
            None,
            ProviderRequest::Completion,
            None
        ),
        MekaError::ContextOverflow(_)
    ));
    // 413 Payload Too Large is an overflow regardless of body.
    assert!(matches!(
        provider_http_error(
            reqwest::StatusCode::PAYLOAD_TOO_LARGE,
            "Request Entity Too Large",
            None,
            ProviderRequest::Completion,
            None
        ),
        MekaError::ContextOverflow(_)
    ));
}

/// The one flag that decides whether the agent loop may answer a failure by deleting the
/// turn's content, pinned at the only place that can ever set it true.
///
/// Nothing else covers this. `MockProvider` hard-codes `true`, so every agent-level test
/// asserts what the mock was told rather than what the classifier decides, and both halves of
/// this expression could be replaced by a constant with the whole suite still green. A `true`
/// here is not a cosmetic bug: it is the data-loss shape, where a rate limit or an auxiliary
/// call's outage licenses a degrade whose successful retry is then written to the store as
/// proven-good.
#[test]
fn only_a_server_error_answering_a_completion_may_blame_the_content() {
    let flag = |status, request| match provider_http_error(
        status,
        "upstream said no",
        None,
        request,
        None,
    ) {
        MekaError::RetryableProvider {
            server_error_on_completion,
            ..
        } => Some(server_error_on_completion),
        _ => None,
    };

    assert_eq!(
        flag(
            reqwest::StatusCode::INTERNAL_SERVER_ERROR,
            ProviderRequest::Completion
        ),
        Some(true),
        "a 5xx answering a completion is the one shape the turn's own content could explain"
    );
    assert_eq!(
        flag(
            reqwest::StatusCode::SERVICE_UNAVAILABLE,
            ProviderRequest::Completion
        ),
        Some(true),
        "and every 5xx status, not just 500"
    );
    assert_eq!(
        flag(
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            ProviderRequest::Completion
        ),
        Some(false),
        "a rate limit is a statement about rate, not about what was sent"
    );
    assert_eq!(
        flag(
            reqwest::StatusCode::INTERNAL_SERVER_ERROR,
            ProviderRequest::Auxiliary
        ),
        Some(false),
        "an auxiliary call carried no conversation, so there is nothing in it to degrade"
    );
}

/// Payment Required is the status's own meaning, so it is exhaustion from any endpoint and
/// for any request class, with `Retry-After` as the reset when there is one.
#[test]
fn a_402_is_exhausted_on_any_endpoint() {
    for request in [ProviderRequest::Completion, ProviderRequest::Auxiliary] {
        match provider_http_error(
            reqwest::StatusCode::PAYMENT_REQUIRED,
            r#"{"error":{"message":"Insufficient credits","code":402}}"#,
            Some(Duration::from_secs(90)),
            request,
            None,
        ) {
            MekaError::ProviderExhausted { resets_after, .. } => {
                assert_eq!(resets_after, Some(Duration::from_secs(90)));
            }
            other => panic!("{request:?}: {other:?}"),
        }
    }
}

/// The codes the Codex client reads off a 429 and the Interactions API's `quota_exceeded`, as
/// `type` or as `code`, are exhaustion, and a body's `resets_at` is the reset; a 429 naming none of
/// them is the rate limit it always was, whatever its message says.
#[test]
fn a_documented_quota_code_on_a_429_is_exhausted_with_its_reset() {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("after the epoch")
        .as_secs();
    for code in [
        "usage_limit_reached",
        "usage_not_included",
        "insufficient_quota",
        "credit_balance_exhausted",
        "organization_spend_limit_exceeded",
        "project_spend_limit_exceeded",
        "organization_usage_limit_exceeded",
        "quota_exceeded",
    ] {
        for key in ["type", "code"] {
            let body = format!(
                r#"{{"error":{{"{key}":"{code}","message":"x","resets_at":{}}}}}"#,
                now + 600
            );
            match provider_http_error(
                reqwest::StatusCode::TOO_MANY_REQUESTS,
                &body,
                Some(Duration::from_secs(5)),
                ProviderRequest::Completion,
                None,
            ) {
                MekaError::ProviderExhausted {
                    resets_after: Some(after),
                    ..
                } => assert!(
                    (Duration::from_secs(590)..=Duration::from_secs(600)).contains(&after),
                    "{code} as {key}: the body's reset wins over Retry-After, got {after:?}"
                ),
                other => panic!("{code} as {key}: {other:?}"),
            }
        }
    }
    // Without `resets_at`, `Retry-After` is what the provider said.
    assert!(matches!(
        provider_http_error(
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            r#"{"error":{"type":"insufficient_quota","message":"x"}}"#,
            Some(Duration::from_secs(5)),
            ProviderRequest::Completion,
            None,
        ),
        MekaError::ProviderExhausted { resets_after: Some(after), .. } if after == Duration::from_secs(5)
    ));
    assert!(matches!(
        provider_http_error(
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            r#"{"error":{"type":"rate_limit_error","message":"You have exceeded your quota of requests"}}"#,
            None,
            ProviderRequest::Completion,
            None,
        ),
        MekaError::RetryableProvider { .. }
    ));
}

/// A rejection as Cloud Code words one for a Google AI subscription: a `google.rpc.Status` whose
/// `details` hold an `ErrorInfo` naming `reason` and, when `retry_delay` is given, a `RetryInfo`
/// stating it. The shape is the one other readers of this wire handle; none was captured.
fn cloud_code_rejection(
    code: u16,
    status: &str,
    reason: &str,
    retry_delay: Option<&str>,
) -> String {
    let mut details = vec![serde_json::json!({
        "@type": "type.googleapis.com/google.rpc.ErrorInfo",
        "reason": reason,
        "domain": "cloudcode-pa.googleapis.com",
        "metadata": {"model": "gemini-4-neon-high"},
    })];
    if let Some(retry_delay) = retry_delay {
        details.push(serde_json::json!({
            "@type": "type.googleapis.com/google.rpc.RetryInfo",
            "retryDelay": retry_delay,
        }));
    }
    serde_json::json!({"error": {
        "code": code,
        "message": "You have exhausted your capacity on this model.",
        "status": status,
        "details": details,
    }})
    .to_string()
}

/// Cloud Code names a spent window or spent credits as an `ErrorInfo` reason among the error's
/// `details`: a 429 carrying one is exhaustion, its reset the `RetryInfo` delay beside it, which
/// stands over `Retry-After` as a body's `resets_at` does, and `Retry-After` where there is none.
#[test]
fn a_quota_reason_among_the_details_of_a_429_is_exhausted_with_its_retry_delay() {
    for reason in ["QUOTA_EXHAUSTED", "INSUFFICIENT_G1_CREDITS_BALANCE"] {
        let exhausted = |retry_delay: Option<&str>| {
            provider_http_error(
                reqwest::StatusCode::TOO_MANY_REQUESTS,
                &cloud_code_rejection(429, "RESOURCE_EXHAUSTED", reason, retry_delay),
                Some(Duration::from_secs(5)),
                ProviderRequest::Completion,
                None,
            )
        };
        assert!(
            matches!(
                exhausted(Some("12.5s")),
                MekaError::ProviderExhausted { resets_after: Some(after), .. }
                    if after == Duration::from_millis(12_500)
            ),
            "{reason}"
        );
        assert!(
            matches!(
                exhausted(None),
                MekaError::ProviderExhausted { resets_after: Some(after), .. }
                    if after == Duration::from_secs(5)
            ),
            "{reason}"
        );
    }
}

/// A 429 whose reason is no quota code stays the rate limit it is, whatever its message says,
/// waited out for the `RetryInfo` delay where no `Retry-After` header states one. A delay that is
/// no duration states nothing.
#[test]
fn any_other_429_stays_retryable_with_the_body_s_delay() {
    let retried =
        |retry_delay: Option<&str>, retry_after: Option<Duration>| match provider_http_error(
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            &cloud_code_rejection(
                429,
                "RESOURCE_EXHAUSTED",
                "RATE_LIMIT_EXCEEDED",
                retry_delay,
            ),
            retry_after,
            ProviderRequest::Completion,
            None,
        ) {
            MekaError::RetryableProvider { retry_after, .. } => retry_after,
            other => panic!("{retry_delay:?}: {other:?}"),
        };
    assert_eq!(retried(Some("3s"), None), Some(Duration::from_secs(3)));
    assert_eq!(
        retried(Some("0.250s"), None),
        Some(Duration::from_millis(250))
    );
    assert_eq!(
        retried(Some("3s"), Some(Duration::from_secs(7))),
        Some(Duration::from_secs(7))
    );
    assert_eq!(retried(None, None), None);
    for unread in ["soon", "-3s", "3"] {
        assert_eq!(retried(Some(unread), None), None, "{unread}");
    }
}

/// Google's gateway answers ahead of the API in a shape of its own, a one-element array around the
/// `google.rpc.Status` (captured for a key it refused; `findings.md`). The error is the one the
/// array wraps, so its quota reason and its delay are read as an object's are; an array of any
/// other length names no one error.
#[test]
fn the_gateway_s_array_body_is_read_as_the_error_it_wraps() {
    let answered = |body: String| {
        provider_http_error(
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            &body,
            None,
            ProviderRequest::Completion,
            None,
        )
    };
    let rejection = |reason: &str, retry_delay: &str| {
        cloud_code_rejection(429, "RESOURCE_EXHAUSTED", reason, Some(retry_delay))
    };
    let limited = answered(format!("[{}]", rejection("RATE_LIMIT_EXCEEDED", "7s")));
    assert!(
        matches!(
            limited,
            MekaError::RetryableProvider { retry_after: Some(after), .. }
                if after == Duration::from_secs(7)
        ),
        "{limited:?}"
    );
    let spent = answered(format!("[{}]", rejection("QUOTA_EXHAUSTED", "9s")));
    assert!(
        matches!(
            spent,
            MekaError::ProviderExhausted { resets_after: Some(after), .. }
                if after == Duration::from_secs(9)
        ),
        "{spent:?}"
    );
    let two = answered(format!("[{0},{0}]", rejection("QUOTA_EXHAUSTED", "9s")));
    assert!(
        matches!(two, MekaError::RetryableProvider {
            retry_after: None,
            ..
        }),
        "{two:?}"
    );
}

/// A 403 is permanent and its body is shown whole: a suspended account's names the reason and the
/// address of the appeal the person has to make, and a quota reason on it changes nothing.
#[test]
fn a_403_is_permanent_and_shown_whole() {
    let body = serde_json::json!({"error": {
        "code": 403,
        "message": "This account has been suspended.",
        "status": "PERMISSION_DENIED",
        "details": [{
            "@type": "type.googleapis.com/google.rpc.ErrorInfo",
            "reason": "TOS_VIOLATION",
            "domain": "cloudcode-pa.googleapis.com",
            "metadata": {"appeal_url": "https://antigravity.google/appeal"},
        }],
    }})
    .to_string();
    for request in [ProviderRequest::Completion, ProviderRequest::Auxiliary] {
        match provider_http_error(reqwest::StatusCode::FORBIDDEN, &body, None, request, None) {
            MekaError::Provider(message) => {
                assert!(message.ends_with(&body), "{request:?}: {message}");
            }
            other => panic!("{request:?}: {other:?}"),
        }
    }
    assert!(matches!(
        provider_http_error(
            reqwest::StatusCode::FORBIDDEN,
            &cloud_code_rejection(403, "PERMISSION_DENIED", "QUOTA_EXHAUSTED", Some("9s")),
            None,
            ProviderRequest::Completion,
            None,
        ),
        MekaError::Provider(_)
    ));
}

/// The Claude subscription states its window's reset in a header on the 429 that rejects the
/// request; a 429 without it is an ordinary rate limit, and beside another status it says nothing.
#[test]
fn a_429_beside_the_window_reset_is_exhausted() {
    assert!(matches!(
        provider_http_error(
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            r#"{"error":{"type":"rate_limit_error","message":"limit reached"}}"#,
            None,
            ProviderRequest::Completion,
            Some(Duration::from_secs(300)),
        ),
        MekaError::ProviderExhausted { resets_after: Some(after), .. } if after == Duration::from_secs(300)
    ));
    assert!(matches!(
        provider_http_error(
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            r#"{"error":{"type":"rate_limit_error","message":"limit reached"}}"#,
            None,
            ProviderRequest::Completion,
            None,
        ),
        MekaError::RetryableProvider { .. }
    ));
    assert!(matches!(
        provider_http_error(
            reqwest::StatusCode::FORBIDDEN,
            r#"{"error":{"type":"permission_error","message":"no access"}}"#,
            None,
            ProviderRequest::Completion,
            Some(Duration::from_secs(300)),
        ),
        MekaError::Provider(_)
    ));
}

/// Captured on 2026-10-17 from a depleted Anthropic API key: the limit is stated in prose
/// alone, on a 400 `invalid_request_error`, and no words are read, so it stays what its
/// status says.
#[test]
fn a_usage_limit_stated_in_prose_alone_stays_what_its_status_says() {
    const CAPTURED: &str = r#"{"type":"error","error":{"type":"invalid_request_error","message":"You have reached your specified API usage limits. You will regain access on 2026-11-01 at 00:00 UTC."},"request_id":"req_x"}"#;
    assert!(matches!(
        provider_http_error(
            reqwest::StatusCode::BAD_REQUEST,
            CAPTURED,
            None,
            ProviderRequest::Completion,
            None,
        ),
        MekaError::InvalidRequest(_)
    ));
    assert!(matches!(
        provider_http_error(
            reqwest::StatusCode::BAD_REQUEST,
            CAPTURED,
            None,
            ProviderRequest::Auxiliary,
            None,
        ),
        MekaError::Provider(_)
    ));
}

/// An error that states the account cannot pay is exhaustion with the reset it states, whether a
/// rejected request's body or a stream carries it: on a 402, and on a 429 that names a quota. A
/// rate limit that names none and a fault that names one are not. The response's own `Retry-After`
/// stands where the object states no reset.
#[test]
fn an_exhausted_account_reads_alike_on_a_rejection_and_in_a_stream() {
    let in_an_hour = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("after the epoch")
        .as_secs()
        + 3_600;
    let hour = Duration::from_secs(3_590)..=Duration::from_secs(3_600);
    let delayed = |reason: &str| {
        serde_json::json!([
            {"@type": "type.googleapis.com/google.rpc.ErrorInfo", "reason": reason},
            {"@type": "type.googleapis.com/google.rpc.RetryInfo", "retryDelay": "12s"},
        ])
    };
    let twelve = Duration::from_secs(12)..=Duration::from_secs(12);
    let rejected = |error: &serde_json::Value, retry_after: Option<Duration>| {
        let status = u16::try_from(error["code"].as_u64().expect("a status")).expect("a status");
        provider_http_error(
            reqwest::StatusCode::from_u16(status).expect("a status"),
            &serde_json::json!({"error": error}).to_string(),
            retry_after,
            ProviderRequest::Completion,
            None,
        )
    };
    for (error, reset) in [
        (
            serde_json::json!({"code": 402, "details": delayed("PLAN_LAPSED")}),
            Some(twelve.clone()),
        ),
        (
            serde_json::json!({
                "code": 402, "resets_at": in_an_hour, "details": delayed("PLAN_LAPSED"),
            }),
            Some(hour.clone()),
        ),
        (
            serde_json::json!({
                "code": 429, "resets_at": in_an_hour, "details": delayed("QUOTA_EXHAUSTED"),
            }),
            Some(hour),
        ),
        (
            serde_json::json!({"code": 429, "details": delayed("RATE_LIMIT_EXCEEDED")}),
            None,
        ),
        (
            serde_json::json!({"code": 500, "details": delayed("QUOTA_EXHAUSTED")}),
            None,
        ),
    ] {
        for (door, class) in [
            (
                "a rejection",
                rejected(&error, Some(Duration::from_secs(5))),
            ),
            ("a stream", provider_stream_error_object(&error, "failed")),
        ] {
            match (&reset, &class) {
                (
                    Some(reset),
                    MekaError::ProviderExhausted {
                        resets_after: Some(after),
                        ..
                    },
                ) if reset.contains(after) => {}
                (None, MekaError::RetryableProvider { .. }) => {}
                _ => panic!("{door}: {error}: {class:?}"),
            }
        }
    }
    let unstated = rejected(
        &serde_json::json!({"code": 402}),
        Some(Duration::from_secs(5)),
    );
    assert!(
        matches!(&unstated, MekaError::ProviderExhausted { resets_after: Some(after), .. }
            if *after == Duration::from_secs(5)),
        "{unstated:?}"
    );
}

/// An error object in a stream that relays no status is exhaustion by whatever it names a quota in,
/// its `type` or its `ErrorInfo` reason beside a `code` that says something else, and the error
/// carries the reset the object states: its `resets_at`, else its `RetryInfo` delay.
#[test]
fn a_stream_error_with_no_status_is_exhausted_by_any_word_for_a_quota() {
    let in_an_hour = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("after the epoch")
        .as_secs()
        + 3_600;
    let of_type = provider_stream_error_object(
        &serde_json::json!({
            "code": "rejected", "type": "insufficient_quota", "resets_at": in_an_hour,
        }),
        "failed",
    );
    assert!(
        matches!(&of_type, MekaError::ProviderExhausted { resets_after: Some(after), .. }
            if (Duration::from_secs(3_590)..=Duration::from_secs(3_600)).contains(after)),
        "{of_type:?}"
    );
    let of_reason = provider_stream_error_object(
        &serde_json::json!({"code": "rejected", "details": [
            {
                "@type": "type.googleapis.com/google.rpc.ErrorInfo",
                "reason": "QUOTA_EXHAUSTED",
            },
            {"@type": "type.googleapis.com/google.rpc.RetryInfo", "retryDelay": "12s"},
        ]}),
        "failed",
    );
    assert!(
        matches!(&of_reason, MekaError::ProviderExhausted { resets_after: Some(after), .. }
            if *after == Duration::from_secs(12)),
        "{of_reason:?}"
    );
}

/// A numeric code in a stream's error object is the status it relays: a 402 is exhaustion, and a
/// `google.rpc.Status` is exhaustion by its `ErrorInfo` reason on a 429, with its `RetryInfo` delay
/// as the reset, and otherwise a rate limit waited out for that delay. Any other status stays what
/// it says.
#[test]
fn a_status_relayed_in_a_stream_is_classed_with_what_its_details_state() {
    let in_a_stream = |body: String| {
        let frame: serde_json::Value = serde_json::from_str(&body).expect("a body");
        provider_stream_error_object(&frame["error"], "the endpoint reported an error")
    };
    let spent = provider_stream_error_object(
        &serde_json::json!({"code": 402, "message": "credits are depleted"}),
        "the endpoint reported an error",
    );
    assert!(
        matches!(spent, MekaError::ProviderExhausted {
            resets_after: None,
            ..
        }),
        "{spent:?}"
    );
    let exhausted = in_a_stream(cloud_code_rejection(
        429,
        "RESOURCE_EXHAUSTED",
        "QUOTA_EXHAUSTED",
        Some("12.5s"),
    ));
    assert!(
        matches!(
            exhausted,
            MekaError::ProviderExhausted { resets_after: Some(after), .. }
                if after == Duration::from_millis(12_500)
        ),
        "{exhausted:?}"
    );
    let limited = in_a_stream(cloud_code_rejection(
        429,
        "RESOURCE_EXHAUSTED",
        "RATE_LIMIT_EXCEEDED",
        Some("3s"),
    ));
    assert!(
        matches!(
            limited,
            MekaError::RetryableProvider { retry_after: Some(after), .. }
                if after == Duration::from_secs(3)
        ),
        "{limited:?}"
    );
    let denied = in_a_stream(cloud_code_rejection(
        403,
        "PERMISSION_DENIED",
        "QUOTA_EXHAUSTED",
        Some("9s"),
    ));
    assert!(matches!(denied, MekaError::Provider(_)), "{denied:?}");
}

/// A gateway relaying a quota code inside a 200 stream is read the way the status would be.
#[test]
fn a_stream_error_naming_a_quota_code_is_exhausted() {
    assert!(matches!(
        provider_stream_error("insufficient_quota", "out".to_string()),
        MekaError::ProviderExhausted { ref message, resets_after: None } if message == "out"
    ));
    assert!(matches!(
        provider_stream_error_object(
            &serde_json::json!({"type": "usage_limit_reached", "message": "out"}),
            "fallback"
        ),
        MekaError::ProviderExhausted { .. }
    ));
    assert_eq!(
        ErrorKind::from_name("provider-exhausted"),
        Some(ErrorKind::ProviderExhausted)
    );
}

#[test]
fn the_window_reset_header_is_read_as_time_remaining() {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("after the epoch")
        .as_secs();
    let header = |value: String| {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            "anthropic-ratelimit-unified-reset",
            value.parse().expect("a header value"),
        );
        headers
    };
    let remaining = parse_window_reset(&header((now + 1_800).to_string())).expect("future");
    assert!((Duration::from_secs(1_790)..=Duration::from_secs(1_800)).contains(&remaining));
    assert_eq!(parse_window_reset(&header((now - 10).to_string())), None);
    assert_eq!(parse_window_reset(&header("soon".to_string())), None);
    assert_eq!(parse_window_reset(&reqwest::header::HeaderMap::new()), None);
}

#[test]
fn provider_http_error_maps_other_as_provider() {
    // Nothing the agent loop can repair: the credentials or the endpoint are wrong.
    assert!(matches!(
        provider_http_error(
            reqwest::StatusCode::UNAUTHORIZED,
            r#"{"error":{"type":"authentication_error"}}"#,
            None,
            ProviderRequest::Completion,
            None
        ),
        MekaError::Provider(_)
    ));
    assert!(matches!(
        provider_http_error(
            reqwest::StatusCode::NOT_FOUND,
            "not found",
            None,
            ProviderRequest::Completion,
            None
        ),
        MekaError::Provider(_)
    ));
}

#[test]
fn provider_http_error_maps_malformed_request() {
    assert!(matches!(
        provider_http_error(
            reqwest::StatusCode::BAD_REQUEST,
            r#"{"error":{"type":"invalid_request_error", "message":"messages.34.content.0.tool_result.content.1.image.source.base64: The image was specified using the image/png media type, but the image appears to be a image/jpeg image"}}"#,
            None,
            ProviderRequest::Completion,
            None
        ),
        MekaError::InvalidRequest(_)
    ));
    assert!(matches!(
        provider_http_error(
            reqwest::StatusCode::UNPROCESSABLE_ENTITY,
            "invalid",
            None,
            ProviderRequest::Completion,
            None
        ),
        MekaError::InvalidRequest(_)
    ));
}

/// An overflow also arrives as a 400 `invalid_request_error`, and compacting is the right
/// response to it rather than degrading content.
#[test]
fn provider_http_error_overflow_takes_priority_over_invalid_request() {
    assert!(matches!(
        provider_http_error(
            reqwest::StatusCode::BAD_REQUEST,
            r#"{"error":{"type":"invalid_request_error", "message":"prompt is too long"}}"#,
            None,
            ProviderRequest::Completion,
            None
        ),
        MekaError::ContextOverflow(_)
    ));
}

/// A 400 from a probe must never become the error that strips images from a turn.
///
/// [`MekaError::InvalidRequest`] does not mean "malformed". It means "degrade the content this
/// turn appended and try again", and the agent loop acts on it by deleting image blocks from
/// the conversation. That is coherent for a completion and nonsense for a usage or identity
/// probe, which carries no turn content at all.
///
/// Without the `request` parameter every probe would answer 400 with `InvalidRequest`, and only
/// the absence of a probe inside `run_turn` would keep a usage endpoint's 400 from silently
/// deleting a user's attachments. A pre-flight quota check or context-window lookup there would
/// do exactly that.
#[test]
fn only_a_completion_can_ask_the_agent_loop_to_degrade_its_content() {
    for status in [
        reqwest::StatusCode::BAD_REQUEST,
        reqwest::StatusCode::UNPROCESSABLE_ENTITY,
    ] {
        assert!(
            matches!(
                provider_http_error(status, "malformed", None, ProviderRequest::Completion, None),
                MekaError::InvalidRequest(_)
            ),
            "{status} on a completion is the repair path's whole trigger"
        );
        assert!(
            matches!(
                provider_http_error(status, "malformed", None, ProviderRequest::Auxiliary, None),
                MekaError::Provider(_)
            ),
            "{status} on a probe has nothing to degrade and must stay terminal"
        );
    }

    // The other classifications are about the response rather than the request, so the kind
    // must not disturb them. An overflow is an overflow and a 529 is retryable either way.
    for request in [ProviderRequest::Completion, ProviderRequest::Auxiliary] {
        assert!(matches!(
            provider_http_error(
                reqwest::StatusCode::BAD_REQUEST,
                "prompt is too long",
                None,
                request,
                None
            ),
            MekaError::ContextOverflow(_)
        ));
        assert!(matches!(
            provider_http_error(
                reqwest::StatusCode::from_u16(529).expect("valid status"),
                "Overloaded",
                None,
                request,
                None,
            ),
            MekaError::RetryableProvider { .. }
        ));
    }
}

/// A client whose only job is to fail fast, for the transport tests below.
fn probe_client() -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_millis(500))
        .build()
        .expect("a client with no exotic configuration builds")
}

/// A call that got no answer is retryable, which is the whole point of the function.
///
/// The case that is terminal if `.send()` failures are classified as plain `Provider`: a
/// connection reset while sending ends the turn, while the identical reset *after* the response
/// started gets three retries. Nothing reached the caller and the request is unchanged, so
/// asking again costs another round trip and nothing else. (Only for a send. The function's doc
/// explains why the same is not true of the body reads it also classifies.)
#[tokio::test]
async fn a_provider_call_that_never_answered_is_retryable() {
    let refused = RefusedPort::for_test();
    let url = format!("http://127.0.0.1:{}/v1/messages", refused.port());
    let error = probe_client()
        .get(&url)
        .send()
        .await
        .expect_err("nothing is listening there");
    assert!(
        !error.is_builder(),
        "the request itself was fine; it is the network that refused: {error}"
    );

    match provider_transport_error("HTTP request failed (body 2.0 MiB)", &error, None) {
        MekaError::RetryableProvider {
            message,
            retry_after,
            server_error_on_completion,
        } => {
            assert_eq!(
                retry_after, None,
                "the hint is a response header, and the premise here is that no response came"
            );
            // The same premise decides this: nothing judged the body, so the agent loop's
            // degrade-and-retry must not treat the failure as something the content explains.
            // Otherwise a dropped connection answers itself by deleting the turn's work.
            assert!(
                !server_error_on_completion,
                "a call that never reached the provider cannot blame what it carried"
            );
            assert!(
                message.starts_with("HTTP request failed (body 2.0 MiB): "),
                "the call site's own description leads the message: {message}"
            );
            assert!(
                message.contains(&url),
                "and the cause chain follows it, naming what was attempted: {message}"
            );
        }
        other => panic!("expected a retryable failure, got {other:?}"),
    }
}

/// A request Meka could not build is not retried, because it will not build next time either.
///
/// Three shapes of the same fault, all of which reqwest reports as a builder error before a
/// socket is ever opened: no host, no scheme, and a scheme reqwest does not speak.
#[tokio::test]
async fn a_request_that_could_not_be_built_is_not_retried() {
    for url in ["http://", "not a url", "ftp://example.invalid/"] {
        // `let ... else` so the panic message names which of the three URLs failed:
        // `expect_err("'{url}' …")` takes a literal, so the braces would print verbatim.
        let Err(error) = probe_client().get(url).send().await else {
            panic!("'{url}' is not a request that can be made");
        };
        assert!(
            error.is_builder(),
            "'{url}' should fail before the network is involved: {error}"
        );
        assert!(
            matches!(
                provider_transport_error("HTTP request failed", &error, None),
                MekaError::Provider(_)
            ),
            "'{url}' is Meka's fault and retrying it changes nothing"
        );
    }
}

/// A timeout is retryable, and the predicate that would exclude it cannot tell it apart.
///
/// That exclusion is `is_timeout() && !is_connect()`, read as "delivered, so possibly already
/// generating". A server that accepts and then says nothing does produce that pattern, but
/// `is_timeout` matches any `io::ErrorKind::TimedOut` anywhere in the source chain, so a write
/// that times out on a pooled connection matches it too, having delivered nothing. Whether
/// Meka retries cannot rest on it.
///
/// Loopback only: a blackholed TEST-NET-3 address needs a default route that silently drops
/// packets, and offline CI or `--network=none` answers `ENETUNREACH` at once instead.
#[tokio::test]
async fn a_timeout_is_retryable_whichever_half_of_the_call_it_lands_in() {
    // Accepts the connection, then never answers.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind an ephemeral port");
    let address = listener.local_addr().expect("the bound address");
    let silent = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((socket, _)) = listener.accept().await {
            held.push(socket);
        }
    });

    let error = reqwest::Client::builder()
        .read_timeout(Duration::from_millis(400))
        .build()
        .expect("client")
        .get(format!("http://{address}/"))
        .send()
        .await
        .expect_err("the server never answers");
    silent.abort();

    assert!(
        error.is_timeout() && !error.is_connect(),
        "the shape the old exclusion keyed on: {error}"
    );
    assert!(
        matches!(
            provider_transport_error("HTTP request failed", &error, None),
            MekaError::RetryableProvider { .. }
        ),
        "a timeout is a transient failure like any other; the wall-clock budget in \
             `should_retry_provider_error` is what bounds what it costs"
    );
}

/// A hint the caller already read is carried through, and one it never had is not invented.
///
/// This is the classifier's half of the contract only: it asserts that whatever the third
/// argument holds survives into the error, whichever `reqwest::Error` it is paired with. The
/// read sites' half (that each of them passes the `Retry-After` it parsed rather than `None`)
/// is asserted at a real site by
/// `provider::anthropic::messages::tests::a_truncated_body_keeps_the_rate_limit_hint`, because
/// nothing here can see whether a site called this function with the hint or without it.
///
/// Dropping the hint at the read sites sends the agent loop back at a rate-limited endpoint on
/// plain 1s/2s backoff after a 429 saying "wait 60".
#[tokio::test]
async fn a_hint_the_response_gave_survives_a_failed_body_read() {
    let refused = RefusedPort::for_test();
    let port = refused.port();
    let error = probe_client()
        .get(format!("http://127.0.0.1:{port}/"))
        .send()
        .await
        .expect_err("nothing is listening there");

    match provider_transport_error(
        "failed to read response",
        &error,
        Some(Duration::from_secs(60)),
    ) {
        MekaError::RetryableProvider { retry_after, .. } => assert_eq!(
            retry_after,
            Some(Duration::from_secs(60)),
            "the hint the site parsed before reading must reach the retry loop"
        ),
        other => panic!("expected a retryable failure, got {other:?}"),
    }
    match provider_transport_error("HTTP request failed", &error, None) {
        MekaError::RetryableProvider { retry_after, .. } => assert_eq!(
            retry_after, None,
            "a send failure saw no headers, so there is no hint to pass on"
        ),
        other => panic!("expected a retryable failure, got {other:?}"),
    }
}

/// A rejected refresh is terminal, and says what to do about it.
///
/// Two failures in one, and they are separate. Treating a dead grant as retryable sends the
/// agent loop back at the authorization server three more times with a token it has already
/// refused, and a terminal error with no remedy leaves the user reading `invalid_grant` with
/// nothing to act on. The profile has to be named because two accounts of one backend can
/// coexist, so "log in again" alone does not say where.
#[test]
fn a_rejected_refresh_is_terminal_and_names_the_remedy() {
    let error = oauth_refresh_error(
        "OAuth token refresh failed",
        reqwest::StatusCode::BAD_REQUEST,
        r#"{"error":"invalid_grant"}"#,
        None,
        "work",
    );
    let MekaError::AccountLoginSpent { account, message } = &error else {
        panic!("a refused grant must not be retried, got: {error:?}");
    };
    assert!(message.contains("invalid_grant"), "{message}");
    assert_eq!(account, "work");
    assert!(
        error.to_string().contains("meka account login work"),
        "{error}"
    );
}

/// A token endpoint that is merely unwell is retried, hint and all.
///
/// The bug the split exists for: without it a 503 here ends the turn while a 503 from the
/// completions endpoint two lines later is retried, and since the refresh runs inside
/// `complete`/`stream` it takes the turn down with it. Neither status usually means the grant
/// was read, which is the judgment `oauth_refresh_error` documents and hedges; this asserts
/// the classification that follows from it, not the judgment itself.
#[test]
fn an_unwell_token_endpoint_is_retried() {
    for status in [
        reqwest::StatusCode::TOO_MANY_REQUESTS,
        reqwest::StatusCode::SERVICE_UNAVAILABLE,
    ] {
        let error = oauth_refresh_error(
            "OAuth token refresh failed",
            status,
            "slow down",
            Some(Duration::from_secs(30)),
            "work",
        );
        assert!(
            matches!(
                error,
                MekaError::RetryableProvider {
                    retry_after: Some(delay),
                    ..
                } if delay == Duration::from_secs(30)
            ),
            "{status} should be retried carrying its hint, got: {error:?}"
        );
    }
}

/// A success whose body could not be read is the case where retrying is certainly useless.
///
/// The server accepted the grant, so under rotation it is spent and its replacement was in the
/// response that did not arrive. This is the one place the transport rule's premise inverts
/// completely: there is nothing to ask again for, only a login to redo.
#[test]
fn a_success_that_could_not_be_read_back_is_terminal() {
    let error = oauth_refresh_error(
        "OAuth token refresh failed to read the response",
        reqwest::StatusCode::OK,
        "error decoding response body",
        None,
        "personal",
    );
    assert!(
        matches!(&error, MekaError::AccountLoginSpent { account, .. } if account == "personal"),
        "the grant was accepted, so nothing is left to retry: {error:?}"
    );
}

/// A reply over the bound ends with an error rather than growing memory: by its declared length
/// before a byte is read, and by what has arrived when the length is undeclared.
#[tokio::test]
async fn a_reply_over_the_bound_is_refused() {
    async fn serve_once(raw: Vec<u8>) -> std::net::SocketAddr {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut head = Vec::new();
            let mut chunk = [0u8; 1024];
            while !head.ends_with(b"\r\n\r\n") {
                let read = socket.read(&mut chunk).await.expect("the request arrives");
                assert!(read > 0, "the client closed the connection");
                head.extend_from_slice(&chunk[..read]);
            }
            socket.write_all(&raw).await.expect("answer");
        });
        address
    }
    async fn read_within(address: std::net::SocketAddr, max_bytes: usize) -> Result<String> {
        let response = reqwest::Client::new()
            .get(format!("http://{address}/"))
            .send()
            .await
            .expect("the head arrives");
        read_whole_reply_within(
            response,
            max_bytes,
            None,
            &tokio_util::sync::CancellationToken::new(),
        )
        .await
    }

    let declared = serve_once(b"HTTP/1.1 200 OK\r\nContent-Length: 4096\r\n\r\n".to_vec()).await;
    let error = read_within(declared, 1024)
        .await
        .expect_err("declared too large");
    assert!(matches!(error, MekaError::Provider(_)), "{error}");
    assert!(error.to_string().contains("1.0 KiB"), "{error}");

    let mut oversized = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n800\r\n".to_vec();
    oversized.extend(std::iter::repeat_n(b'x', 2048));
    oversized.extend_from_slice(b"\r\n0\r\n\r\n");
    let undeclared = serve_once(oversized).await;
    let error = read_within(undeclared, 1024)
        .await
        .expect_err("arrived too large");
    assert!(matches!(error, MekaError::Provider(_)), "{error}");

    let fits = serve_once(
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n".to_vec(),
    )
    .await;
    assert_eq!(read_within(fits, 1024).await.expect("read"), "hello");
}

#[test]
fn provider_http_error_maps_retryable() {
    // 429 rate limit.
    assert!(matches!(
        provider_http_error(
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            "rate limit exceeded",
            None,
            ProviderRequest::Completion,
            None
        ),
        MekaError::RetryableProvider { .. }
    ));
    // 5xx server errors, including Anthropic's non-standard 529 "overloaded".
    for status in [500u16, 502, 503, 504, 529] {
        let status = reqwest::StatusCode::from_u16(status).expect("valid status");
        assert!(
            matches!(
                provider_http_error(
                    status,
                    "Overloaded",
                    None,
                    ProviderRequest::Completion,
                    None
                ),
                MekaError::RetryableProvider { .. }
            ),
            "status {status} should be retryable"
        );
    }
}

#[test]
fn provider_http_error_retryable_carries_retry_after() {
    let delay = Duration::from_secs(7);
    match provider_http_error(
        reqwest::StatusCode::TOO_MANY_REQUESTS,
        "rate limited",
        Some(delay),
        ProviderRequest::Completion,
        None,
    ) {
        MekaError::RetryableProvider { retry_after, .. } => {
            assert_eq!(retry_after, Some(delay));
        }
        other => panic!("expected RetryableProvider, got {other:?}"),
    }
}

/// An overflow reported inside a stream is an overflow, so the turn compacts and resends
/// rather than failing every turn after it.
#[test]
fn a_stream_s_context_length_code_is_an_overflow() {
    assert!(matches!(
        provider_stream_error(
            "context_length_exceeded",
            "Your input exceeds the context window of this model.".to_string()
        ),
        MekaError::ContextOverflow(_)
    ));
}

/// The overflow phrases are read on a 4xx and nowhere else.
///
/// Consulting the body before the status classifies a 500 mentioning the context window as an
/// overflow. The body is not Meka's to trust that far. A server that fails while echoing the
/// request back (which providers do) turns a transient 500 into an emergency compaction, so a
/// turn whose text merely discussed `context_length_exceeded` has its context destroyed to
/// answer a blip, and skips both the retry and the outage reprieve on the way.
///
/// Both arms, because a rule that stopped reading the body at all would silently break the
/// 400-shaped overflow every backend actually sends.
///
/// `429` is asserted alongside the 5xx rather than left to the sibling test, because it is the
/// same rule: a rate limit says how often Meka is asking, never how large the request is. It is
/// also the likeliest status to carry an echoed body, since a busy session meets it first. The
/// existing `429` tests use bodies with no overflow phrase in them, so they pass whichever way
/// this goes and cover nothing here.
#[test]
fn the_overflow_phrases_are_read_on_a_4xx_and_not_on_a_5xx() {
    assert!(
        matches!(
            provider_http_error(
                reqwest::StatusCode::INTERNAL_SERVER_ERROR,
                "context_length_exceeded",
                None,
                ProviderRequest::Completion,
                None
            ),
            MekaError::RetryableProvider {
                server_error_on_completion: true,
                ..
            }
        ),
        "a 5xx is the server saying it failed, never that the request was too big"
    );
    assert!(
        matches!(
            provider_http_error(
                reqwest::StatusCode::TOO_MANY_REQUESTS,
                "context_length_exceeded",
                None,
                ProviderRequest::Completion,
                None
            ),
            MekaError::RetryableProvider { .. }
        ),
        "a 429 is a rate limit whatever its body says, so it waits rather than compacting"
    );
    // Every phrase, not one: they are an `||` chain, and a chain is the shape where one
    // wrong operator still passes a single-value test while quietly requiring all of them.
    for phrase in [
        "prompt is too long",
        "context_length_exceeded",
        "context length exceeded",
        "maximum context length",
        "exceeds the maximum context",
        "input token count exceeds the maximum number of tokens",
    ] {
        assert!(
            matches!(
                provider_http_error(
                    reqwest::StatusCode::BAD_REQUEST,
                    phrase,
                    None,
                    ProviderRequest::Completion,
                    None
                ),
                MekaError::ContextOverflow(_)
            ),
            "'{phrase}' is a shape a backend actually sends and has to be recognized alone"
        );
    }
    assert!(
        matches!(
            provider_http_error(
                reqwest::StatusCode::PAYLOAD_TOO_LARGE,
                "no useful body",
                None,
                ProviderRequest::Completion,
                None
            ),
            MekaError::ContextOverflow(_)
        ),
        "413 is a status rather than a guess, so it needs no phrase"
    );
}

/// Google words an overflow two ways. The Interactions API's is captured: "The input token count
/// exceeds the maximum number of tokens allowed (1048576)." `generateContent` states the count
/// between the two halves; that wording is the one other readers of the wire hold in their
/// fixtures, and none was captured on Cloud Code. Either on a 400 is a context overflow, neither on
/// a 5xx, and one half alone is no overflow: an output cap above a model's ceiling exceeds a
/// maximum number of tokens too.
#[test]
fn both_of_google_s_overflow_wordings_are_an_overflow_on_a_400() {
    let wordings = [
        r#"{"error":{"message":"The input token count exceeds the maximum number of tokens allowed (1048576).","code":"invalid_request"}}"#,
        r#"{"error":{"code":400,"message":"The input token count (1196265) exceeds the maximum number of tokens allowed (1048575).","status":"INVALID_ARGUMENT"}}"#,
    ];
    for wording in wordings {
        assert!(
            matches!(
                provider_http_error(
                    reqwest::StatusCode::BAD_REQUEST,
                    wording,
                    None,
                    ProviderRequest::Completion,
                    None
                ),
                MekaError::ContextOverflow(_)
            ),
            "{wording}"
        );
        assert!(
            matches!(
                provider_http_error(
                    reqwest::StatusCode::SERVICE_UNAVAILABLE,
                    wording,
                    None,
                    ProviderRequest::Completion,
                    None
                ),
                MekaError::RetryableProvider { .. }
            ),
            "{wording}"
        );
    }
    // Two made-up sentences that hold one half each.
    for half in [
        r#"{"error":{"code":400,"message":"The input token count (12) is below the minimum.","status":"INVALID_ARGUMENT"}}"#,
        r#"{"error":{"code":400,"message":"max_output_tokens (99999) exceeds the maximum number of tokens allowed (65536).","status":"INVALID_ARGUMENT"}}"#,
    ] {
        assert!(
            matches!(
                provider_http_error(
                    reqwest::StatusCode::BAD_REQUEST,
                    half,
                    None,
                    ProviderRequest::Completion,
                    None
                ),
                MekaError::InvalidRequest(_)
            ),
            "{half}"
        );
    }
}

/// The body is the tail of the message, so whitespace on it is whitespace on the console line.
#[test]
fn a_servers_error_body_reaches_the_message_without_its_surrounding_whitespace() {
    let error = provider_http_error(
        reqwest::StatusCode::NOT_FOUND,
        "{\"error\":\"model not found\"}\n\n",
        None,
        ProviderRequest::Completion,
        None,
    );
    let rendered = error.to_string();
    assert!(
        rendered.ends_with(r#"{"error":"model not found"}"#),
        "trailing newlines survived into the message: {rendered:?}"
    );
}

/// A body that is only whitespace would otherwise leave the message ending in a dangling colon.
#[test]
fn an_absent_error_body_is_named_rather_than_left_blank() {
    let error = provider_http_error(
        reqwest::StatusCode::BAD_GATEWAY,
        "\n",
        None,
        ProviderRequest::Completion,
        None,
    );
    assert!(
        error
            .to_string()
            .ends_with("502 Bad Gateway: no response body"),
        "an empty body should be named: {:?}",
        error.to_string()
    );
}

#[test]
fn parse_retry_after_present_integer_seconds() {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(reqwest::header::RETRY_AFTER, "30".parse().unwrap());
    assert_eq!(parse_retry_after(&headers), Some(Duration::from_secs(30)));
}

/// A refused redirect names where it pointed, without the userinfo and the query a gateway may have
/// copied from the request, and one that names no place is told as pointing nowhere.
#[test]
fn a_redirect_names_where_it_pointed_and_nothing_that_rode_in_the_url() {
    let pointing_to = |location: Option<&str>| {
        let mut headers = reqwest::header::HeaderMap::new();
        if let Some(location) = location {
            headers.insert(
                reqwest::header::LOCATION,
                location.parse().expect("a header value"),
            );
        }
        redirect_location(&headers)
    };
    assert_eq!(
        pointing_to(Some("https://user:secret@elsewhere.invalid/v1?key=secret")),
        "https://elsewhere.invalid/v1"
    );
    assert_eq!(pointing_to(Some("/v2/messages")), "/v2/messages");
    assert_eq!(pointing_to(Some("/token/?key=secret#secret")), "/token/");
    assert_eq!(pointing_to(Some("/token/#secret")), "/token/");
    assert_eq!(pointing_to(None), "nowhere");
}

#[test]
fn parse_retry_after_absent() {
    let headers = reqwest::header::HeaderMap::new();
    assert_eq!(parse_retry_after(&headers), None);
}

#[test]
fn parse_retry_after_ignores_http_date_form() {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::RETRY_AFTER,
        "Wed, 21 Oct 2026 07:28:00 GMT".parse().unwrap(),
    );
    assert_eq!(parse_retry_after(&headers), None);
}

#[test]
fn parse_retry_after_ignores_malformed_value() {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::RETRY_AFTER,
        "not-a-number".parse().unwrap(),
    );
    assert_eq!(parse_retry_after(&headers), None);
}

/// The schedule door's refusals are classed as `POST` and `DELETE /v1/schedules` answer them
/// today, and say what happened without naming a host, a command or a route.
#[test]
fn the_schedule_door_s_refusals_are_classed_as_http_answers_them() {
    let gate = |the_level_lifts_it| MekaError::GateNotAuthorized {
        detail: "a gate's refusal".to_string(),
        the_level_lifts_it,
        still_connecting: false,
    };
    let refusals = [
        (MekaError::SchedulingDisabled, ErrorKind::NotFound),
        (
            MekaError::UnattendedWorkRefused {
                level: "none".to_string(),
            },
            ErrorKind::SessionPermission,
        ),
        (gate(true), ErrorKind::SessionPermission),
        (gate(false), ErrorKind::InvalidBody),
        (
            MekaError::ScheduleLimitReached { existing: 50 },
            ErrorKind::InvalidBody,
        ),
        (
            MekaError::ScheduleNotFound {
                id: "abcdef01".to_string(),
            },
            ErrorKind::NotFound,
        ),
        (
            MekaError::AmbiguousScheduleId {
                prefix: "abcdef01".to_string(),
                matches: vec!["abcdef01-1".to_string(), "abcdef01-2".to_string()],
            },
            ErrorKind::InvalidBody,
        ),
    ];
    for (refusal, kind) in refusals {
        assert_eq!(refusal.kind(), kind, "{refusal}");
        let said = refusal.to_string();
        for named in ["meka ", "/v1/", "PATCH", "POST", "DELETE"] {
            assert!(!said.contains(named), "{said}");
        }
        assert_eq!(refusal.sentence(), said);
    }
}

/// A refusal a turn's row records is read only in the shape this build writes it.
#[test]
fn every_key_a_recorded_refusal_writes_is_required() {
    for refusal in [
        super::RecordedRefusal::AccountLoginSpent {
            account: "a".to_string(),
        },
        super::RecordedRefusal::AccountCredentialGone {
            account: "a".to_string(),
        },
    ] {
        assert_eq!(
            crate::conversation::testing::keys_a_decode_fills_in(&refusal),
            Vec::<String>::new()
        );
    }
}
