use meka_base::error::RecordedFailure;

use super::*;

#[test]
fn problem_detail_serializes_extensions_at_top_level() {
    let problem = ProblemDetail::new(
        ErrorKind::SessionNotFound,
        StatusCode::NOT_FOUND,
        "session 's_abc' does not exist",
    )
    .instance("/v1/sessions/s_abc/turns")
    .with("session_id", "s_abc");
    let body = serde_json::to_value(&problem).expect("serializable");
    assert_eq!(
        body["type"], "https://meka.bot/errors/session-not-found",
        "type URI must match the catalog entry exactly",
    );
    assert_eq!(body["status"], 404);
    assert_eq!(body["instance"], "/v1/sessions/s_abc/turns");
    assert_eq!(
        body["session_id"], "s_abc",
        "extension members flatten to the top level"
    );
}

#[test]
fn meka_error_provider_maps_to_502() {
    let error = MekaError::Provider("upstream 529".into());
    let problem = ProblemDetail::for_error(&error, false);
    assert_eq!(problem.status, 502);
    assert_eq!(problem.type_uri, "https://meka.bot/errors/provider");
}

/// The operator's switch decides whether a 502 carries the provider's own response text.
///
/// That body can hold an account identifier, a rate-limit posture and a fragment of the
/// request; whoever holds a `sessions:w` token is not necessarily whoever holds the provider
/// account.
#[test]
fn the_upstream_body_travels_only_when_the_operator_asked_for_it() {
    let leaky = "{\"error\":{\"account_uuid\":\"acct-0f3c\",\"type\":\"rate_limit_error\",\
                     \"message\":\"organization has exceeded its quota\"}}";
    for error in [
        MekaError::Provider(leaky.to_string()),
        MekaError::InvalidRequest(leaky.to_string()),
        MekaError::RetryableProvider {
            message: leaky.to_string(),
            retry_after: None,
            server_error_on_completion: false,
        },
        MekaError::StreamError(leaky.to_string()),
        // In the loop, not merely documented. `http-api.md` promises this arm relays like the
        // others, and nothing else in the suite calls it with relaying on: deleting its
        // `attach` left a documented member silently absent with everything green.
        MekaError::ContextOverflow(leaky.to_string()),
    ] {
        let withheld = ProblemDetail::for_error(&error, false);
        // Kept because a deleted arm falls to the catch-all, whose detail is "internal server
        // error; consult server logs" -- it contains neither secret, so the redaction checks
        // alone would pass it.
        assert_eq!(withheld.status, 502, "{error}");
        let body = serde_json::to_string(&withheld).expect("serialize");
        assert!(
            !body.contains("acct-0f3c") && !body.contains("exceeded its quota"),
            "the upstream body reached the caller: {body}",
        );
        let detail = withheld.detail.as_deref().unwrap_or_default().to_string();
        assert!(
            !detail.is_empty(),
            "every arm owes the caller a sentence of Meka's own: {error}",
        );

        // The whole body, not just `detail`: an arm that moved the text into an extension
        // would satisfy a `detail`-only assertion while publishing exactly what the operator
        // turned off. `provider_response` is flattened to the top level like every other
        // extension, so one serialization covers both places it could hide.
        let relayed = ProblemDetail::for_error(&error, true);
        assert_eq!(
            relayed.extensions.get("provider_response"),
            Some(&Value::from(leaky)),
            "with relaying on, the upstream's own words must reach the caller: {error}",
        );
        assert_eq!(
            relayed.detail, withheld.detail,
            "relaying adds a member; it must not rewrite Meka's own sentence, which for a \
                 context overflow is the entire remedy: {error}",
        );
    }
}

/// A rejection the *upstream* issued is an upstream failure (502), not a complaint about the
/// caller's own body (4xx). The name says "invalid request" and the status deliberately does
/// not agree with it: what was invalid is the conversation Meka assembled, which the caller
/// neither sent nor can fix by correcting its own payload. Whether the agent loop tried to
/// repair it first is not part of the mapping: `/compact`'s summarizer has no repair path at
/// all, so an `InvalidRequest` from there arrives having been tried exactly once.
#[test]
fn meka_error_invalid_request_maps_to_502() {
    let error = MekaError::InvalidRequest("400 invalid_request_error".into());
    let problem = ProblemDetail::for_error(&error, false);
    assert_eq!(problem.status, 502);
    assert_eq!(problem.type_uri, "https://meka.bot/errors/provider");
}

/// An upstream failure reaches the caller as one rather than as an internal fault, and says it
/// was the transient kind.
///
/// Falling through to the catch-all makes an exhausted 429 answer 500 and log itself as an
/// unhandled internal fault, sending an operator to look in the wrong process for a failure
/// Meka classified correctly.
///
/// The type URI is asserted alongside the status because the two travel together: one error
/// type answering with two different statuses is what a client keying on the type cannot
/// handle.
///
/// `StreamError` is in here rather than with `Provider` because every producer is
/// transport-shaped -- an idle timeout, an `Err` from the SSE stream, a stream that ended
/// before its terminal event -- and a malformed payload is skipped rather than raised, so
/// nothing here invites a resend into a body the provider rejects identically every time.
#[test]
fn an_exhausted_upstream_failure_maps_to_502_as_unavailable() {
    for error in [
        MekaError::RetryableProvider {
            message: "529 overloaded, four attempts".into(),
            retry_after: None,
            server_error_on_completion: false,
        },
        MekaError::StreamError("connection closed mid-stream".into()),
    ] {
        let problem = ProblemDetail::for_error(&error, false);
        assert_eq!(problem.status, 502, "{error}");
        assert_eq!(
            problem.type_uri, "https://meka.bot/errors/provider-unavailable",
            "{error}"
        );
    }
}

/// A transient failure carrying no `Retry-After` is still distinguishable from a permanent one.
///
/// A relayed `Retry-After` is absent from most transient failures: a transport error has no
/// response to read a header from, a mid-stream `overloaded` event has no headers at all, and
/// `parse_retry_after` understands only delta-seconds. Sharing one `type` would leave a bridge
/// choosing between retrying a dead token forever and discarding turns a second attempt would
/// have completed.
///
/// `retry_after: None` is the load-bearing part of the setup: with a header present the two
/// are distinguishable anyway, so a version of this test that supplied one would pass against
/// the shape it exists to reject.
#[test]
fn a_transient_failure_without_a_retry_after_is_still_distinguishable() {
    let transient = ProblemDetail::for_error(
        &MekaError::RetryableProvider {
            message: "529 overloaded".into(),
            retry_after: None,
            server_error_on_completion: false,
        },
        false,
    );
    let permanent =
        ProblemDetail::for_error(&MekaError::Provider("401 invalid x-api-key".into()), false);

    assert_eq!(
        transient.retry_after_seconds, None,
        "the setup must be the case with no header, or this proves nothing"
    );
    assert_eq!(transient.status, permanent.status, "both are 502");
    assert_ne!(
        transient.type_uri, permanent.type_uri,
        "with no `Retry-After` to tell them apart, `type` is all a client has left"
    );
    assert_eq!(
        transient.type_uri,
        "https://meka.bot/errors/provider-unavailable"
    );
    assert_eq!(permanent.type_uri, "https://meka.bot/errors/provider");

    // The titles too, for the reason `a_context_overflow_is_502_under_its_own_type` asserts
    // its own: `type` is what a client switches on, but `title` is what a UI renders, and
    // nothing else in the suite would notice the two variants being given one string.
    assert_eq!(transient.title, "Provider temporarily unavailable");
    assert_eq!(permanent.title, "Provider call failed");
    assert_ne!(transient.title, permanent.title);
}

/// A required MCP server that never came up answers 503 under its own type, and its reasons
/// stay in the log.
///
/// Both halves matter. Falling through to the `other` arm reports a subprocess that failed to
/// start as `/errors/internal` 500, logged as an unhandled internal fault, which is the one
/// classification that sends an operator looking in the wrong process. And a reason string is
/// the connector's own text: it has carried a spawn failure complete with the command line and
/// its path, which is the same argument that keeps a provider's response body out of the arm
/// above.
#[test]
fn a_required_mcp_server_that_is_down_is_503_under_its_own_type() {
    let error = MekaError::McpTurnGated {
        servers: vec![
            (
                "ida".to_string(),
                "failed to spawn process: /opt/private/ida-mcp: No such file".to_string(),
            ),
            ("exa".to_string(), "handshake timed out".to_string()),
        ],
    };
    // `true`, which is the case that can actually fail. `[serve] relay_provider_errors` governs
    // the *provider's* response and is documented in three places as not reaching this arm, but
    // asserting it with relaying off proved only that the off switch works. Adding `attach()`
    // here would have published a spawn failure's command line and path to every caller with
    // nothing going red.
    let problem = ProblemDetail::for_error(&error, true);

    assert_eq!(problem.status, 503);
    assert_eq!(problem.type_uri, "https://meka.bot/errors/mcp-unavailable");
    let detail = problem.detail.clone().expect("a detail naming the servers");
    assert!(detail.contains("ida") && detail.contains("exa"), "{detail}");
    assert_eq!(
        problem.extensions.get("servers"),
        Some(&serde_json::json!(["ida", "exa"])),
        "a client should branch on the names without parsing the sentence"
    );

    let body = serde_json::to_string(&problem).expect("serialize the problem");
    assert!(!body.contains("/opt/private"), "{body}");
    assert!(!body.contains("handshake timed out"), "{body}");
}

/// The upstream's own `Retry-After` reaches the caller, clamped.
///
/// Both halves, because `ProblemDetail` carries the header and the body extension separately
/// and setting one without the other is a wire-shape bug a client hits silently. The clamp is
/// not cosmetic: `parse_retry_after` relays whatever the header said, `Duration::as_secs` is a
/// `u64`, and the field is a `u32`, so an upstream saying a year would wrap to a small number
/// rather than saturate if the cast were unguarded.
#[test]
fn a_retryable_failure_relays_the_upstream_retry_after() {
    let problem = ProblemDetail::for_error(
        &MekaError::RetryableProvider {
            message: "429 rate limited".into(),
            retry_after: Some(std::time::Duration::from_secs(30)),
            server_error_on_completion: false,
        },
        false,
    );
    assert_eq!(problem.retry_after_seconds, Some(30));
    assert_eq!(
        problem.extensions.get("retry_after"),
        Some(&Value::from(30))
    );

    let absurd = ProblemDetail::for_error(
        &MekaError::RetryableProvider {
            message: "529 overloaded".into(),
            retry_after: Some(std::time::Duration::from_secs(31_536_000)),
            server_error_on_completion: false,
        },
        false,
    );
    assert_eq!(
        absurd.retry_after_seconds,
        u32::try_from(RELAYED_RETRY_AFTER_CAP.as_secs()).ok(),
        "a header saying a year must be clamped, not relayed and not wrapped"
    );

    let silent = ProblemDetail::for_error(
        &MekaError::RetryableProvider {
            message: "connection reset".into(),
            retry_after: None,
            server_error_on_completion: false,
        },
        false,
    );
    assert_eq!(
        silent.retry_after_seconds, None,
        "a transport failure has no header to relay, so Meka must not invent one"
    );
}

/// A quota or billing rejection is 502 under its own type, with the upstream's reset as
/// `Retry-After` when it stated one and no header invented when it did not.
#[test]
fn a_quota_refusal_is_502_under_its_own_type_with_its_reset() {
    let problem = ProblemDetail::for_error(
        &MekaError::ProviderExhausted {
            message: "402 insufficient credits".into(),
            resets_after: Some(std::time::Duration::from_secs(600)),
        },
        false,
    );
    assert_eq!(problem.status, 502);
    assert_eq!(
        problem.type_uri,
        "https://meka.bot/errors/provider-exhausted"
    );
    assert_eq!(problem.retry_after_seconds, Some(600));

    let silent = ProblemDetail::for_error(
        &MekaError::ProviderExhausted {
            message: "402 insufficient credits".into(),
            resets_after: None,
        },
        false,
    );
    assert_eq!(silent.retry_after_seconds, None);
}

/// A conversation that will not fit is 502 like its neighbors but says so under its own type.
///
/// The status is shared because the upstream is what rejected the turn. The type is not,
/// because the remedies are opposites: `/errors/provider` means "the upstream is unwell, send
/// it again", and a client reading this as that retries an oversized conversation until it
/// gives up on wall-clock. Nothing else on the wire distinguishes them, so if this assertion is
/// ever relaxed to make a match arm simpler, that loop comes back.
#[test]
fn a_context_overflow_is_502_under_its_own_type() {
    let problem = ProblemDetail::for_error(
        &MekaError::ContextOverflow(
            "API returned status 400: {\"error\":{\"account_uuid\":\"acct-0f3c\",\"message\":\
             \"prompt is too long: 250000 tokens > 200000 maximum\"}}"
                .into(),
        ),
        false,
    );
    assert_eq!(problem.status, 502);
    assert_eq!(
        problem.type_uri, "https://meka.bot/errors/context-overflow",
        "sharing `/errors/provider` sends a correct client into a retry loop"
    );
    // The title is a wire field too, and RFC 9457 asks it to be stable for a given type, so a
    // client may render it verbatim. Asserting one is also what stops `ErrorKind::title` being
    // gutted wholesale without a test noticing.
    assert_eq!(
        problem.title,
        "Conversation exceeds the model's context window"
    );
    let detail = problem.detail.unwrap_or_default();
    assert!(
        detail.contains("compact it before retrying"),
        "the detail has to name the remedy, since the type alone is opaque: {detail}"
    );
    // Built from a provider response like every other arm, so it carries that body and must not
    // relay it.
    assert!(
        !detail.contains("250000"),
        "the upstream body reached the caller: {detail}"
    );
}

#[test]
fn meka_error_session_locked_carries_session_id() {
    let id = uuid::Uuid::nil();
    let problem = ProblemDetail::for_error(&MekaError::SessionLocked(id), false);
    assert_eq!(problem.status, 409);
    assert_eq!(problem.type_uri, "https://meka.bot/errors/session-locked");
    assert_eq!(
        problem.extensions.get("session_id"),
        Some(&Value::String(id.to_string()))
    );
}

/// An installation fault is the operator's, so the caller gets the sanitized 500 and the
/// sentence goes to the log.
///
/// It is Meka's own sentence, which is what made it look like a `Config` refusal and land in
/// the verbatim 422 arm: a `[web] ca_cert_file` that is not there answered `invalid-body` with
/// the operator's filesystem path in `detail`, to a caller who cannot fix it and should not
/// read it. Relaying is asked for here, so the switch cannot be what is hiding it.
#[test]
fn an_installation_fault_is_sanitized_rather_than_relayed_as_a_refusal() {
    let problem = ProblemDetail::for_error(
        &MekaError::Installation(
            "[web].ca_cert_file '/etc/meka/private/ca.pem': No such file or directory".to_string(),
        ),
        true,
    );
    assert_eq!(problem.status, 500);
    assert_eq!(problem.type_uri, ErrorKind::Internal.type_uri());
    let body = serde_json::to_string(&problem).expect("serialize");
    assert!(
        !body.contains("/etc/meka/private"),
        "the operator's path reached the caller: {body}"
    );
}

/// Meka's own request ceiling is the caller's to act on and has no upstream behind it, so it
/// must not be published as a 502 `provider` pointing at a provider response that never
/// existed. The remedy is in `detail`, so `detail` is asserted rather than merely present.
#[test]
fn the_request_ceiling_is_mekas_own_refusal_rather_than_a_provider_failure() {
    let error = MekaError::RequestTooLarge(
        "request body is 31.4 MiB after redacting old tool-result images; this profile's              ceiling is 30.0 MiB (`max_request_bytes`). Run /compact, remove large attachments              from the most recent turn, or split the work across smaller turns."
            .to_string(),
    );
    let problem = ProblemDetail::for_error(&error, true);
    assert_eq!(problem.status, 422);
    assert_eq!(
        problem.type_uri,
        "https://meka.bot/errors/request-too-large"
    );
    assert_eq!(problem.detail.as_deref(), Some(error.to_string().as_str()));
    assert!(
        !problem.extensions.contains_key("provider_response"),
        "nothing upstream judged this request, so there is no response to relay"
    );
}

/// A refusal whose remedy is a command names this API's route, not the shell's.
#[test]
fn a_login_or_an_import_refusal_names_the_route_that_fixes_it() {
    let login = ProblemDetail::for_error(
        &MekaError::AccountLoginRequired {
            account: "work".to_string(),
        },
        false,
    );
    let detail = login.detail.unwrap_or_default();
    assert!(detail.contains("POST /v1/accounts/work/login"), "{detail}");
    assert!(!detail.contains("meka account"), "{detail}");
    let spent = MekaError::AccountLoginSpent {
        account: "work".to_string(),
        message: "API returned status 401: {\"account_uuid\":\"acct-0f3c\"}".to_string(),
    };
    let withheld = ProblemDetail::for_error(&spent, false);
    assert_eq!(
        withheld.status, 422,
        "a login to redo is the caller's to act on"
    );
    let body = serde_json::to_string(&withheld).expect("serialize");
    assert!(
        body.contains("POST /v1/accounts/work/login")
            && !body.contains("meka account")
            && !body.contains("acct-0f3c"),
        "{body}"
    );
    assert!(
        ProblemDetail::for_error(&spent, true)
            .extensions
            .get("provider_response")
            .and_then(Value::as_str)
            .is_some_and(|relayed| relayed.contains("acct-0f3c")),
        "the upstream's words travel when the operator asked for them"
    );
    let project = ProblemDetail::for_error(
        &MekaError::ImportNamesUnknownProject {
            name: "movie".to_string(),
            known: Vec::new(),
        },
        false,
    );
    let detail = project.detail.unwrap_or_default();
    assert!(detail.contains("POST /v1/projects"), "{detail}");
}

/// A session moved to a profile the server has not read from `config.toml` is refused naming the
/// route that reads the file again, not the restart the shell's sentence asks for.
#[test]
fn a_session_moved_to_a_profile_the_server_has_not_read_names_the_reload_route() {
    let problem = ProblemDetail::for_error(
        &MekaError::ProfileNotServed {
            name: "renamed".to_string(),
        },
        false,
    );
    assert_eq!(problem.status, 422);
    assert_eq!(problem.type_uri, "https://meka.bot/errors/invalid-body");
    let detail = problem.detail.unwrap_or_default();
    assert!(
        detail.contains("'renamed'") && detail.contains("POST /v1/config/reload"),
        "{detail}"
    );
    assert!(!detail.contains("start Meka again"), "{detail}");
}

/// A route refused because the server is leaving says so in this API's words, whatever it was
/// asked: the process's own sentence is about turns.
#[test]
fn a_refusal_while_the_server_leaves_is_worded_for_every_route() {
    let problem = ProblemDetail::for_error(&MekaError::Leaving, false);
    assert_eq!(problem.status, 503);
    assert_eq!(problem.type_uri, "https://meka.bot/errors/shutting-down");
    assert_eq!(
        problem.detail.as_deref(),
        Some("the server is shutting down")
    );
}

/// The refusals every door raises by variant land on the status and `type` the API documents,
/// rather than on the 500 the fallthrough arm gives an error nobody classified.
#[test]
fn the_refusal_variants_map_to_their_documented_types() {
    let id = uuid::Uuid::nil();
    let missing = ProblemDetail::for_error(&MekaError::SessionNotFound(id), false);
    assert_eq!(missing.status, 404);
    assert_eq!(
        missing.type_uri,
        "https://meka.bot/errors/session-not-found"
    );
    assert_eq!(
        missing.extensions.get("session_id"),
        Some(&Value::String(id.to_string()))
    );
    assert_eq!(
        missing.detail.as_deref(),
        Some(MekaError::SessionNotFound(id).to_string().as_str())
    );

    let busy = ProblemDetail::for_error(&MekaError::TurnInFlight { doing: "patch" }, false);
    assert_eq!(busy.status, 409);
    assert_eq!(busy.type_uri, "https://meka.bot/errors/turn-in-flight");
    let detail = busy.detail.clone().unwrap_or_default();
    assert!(detail.contains("cannot patch"), "{detail}");

    for error in [
        MekaError::EmptyPrompt,
        MekaError::DisabledLevel {
            level: "unrestricted".to_string(),
            enabled: vec!["read".to_string()],
        },
        MekaError::ProfileNotConfigured {
            name: "ghost".to_string(),
            known: vec!["work".to_string()],
        },
    ] {
        let problem = ProblemDetail::for_error(&error, false);
        assert_eq!(problem.status, 422, "{error}");
        assert_eq!(
            problem.type_uri, "https://meka.bot/errors/invalid-body",
            "{error}"
        );
        assert_eq!(problem.detail.as_deref(), Some(error.to_string().as_str()));
    }
}

/// A spent login is recorded as its refusal, without the upstream's words, and reads from the
/// one value as the shell's sentence or as the API's; another failure is recorded as its
/// sentence. Both come back from JSON as they went.
#[test]
fn a_spent_login_is_recorded_as_its_refusal_for_each_surface_to_word() {
    let api_wording = crate::errors::api_wording;
    let spent = MekaError::AccountLoginSpent {
        account: "sub".to_string(),
        message: "refresh token expired for acct-0f3c".to_string(),
    };
    let recorded = RecordedFailure::of(&spent);
    let stored = serde_json::to_string(&recorded).expect("serializes");
    assert_eq!(
        stored,
        r#"{"refusal":"account_login_spent","account":"sub"}"#
    );
    let shell = recorded.sentence(MekaError::sentence);
    assert_eq!(shell, spent.sentence());
    assert!(shell.contains("meka account login sub"), "{shell}");
    let api = recorded.sentence(api_wording);
    assert_eq!(api, api_wording(&spent));
    assert!(api.contains("POST /v1/accounts/sub/login"), "{api}");
    let provider = MekaError::Provider("rejected for acct-0f3c".to_string());
    let failed = RecordedFailure::of(&provider);
    assert_eq!(failed, RecordedFailure::Sentence(provider.sentence()));
    for failure in [recorded, failed] {
        let encoded = serde_json::to_string(&failure).expect("serializes");
        assert!(!encoded.contains("acct-0f3c"), "{encoded}");
        let read: RecordedFailure = serde_json::from_str(&encoded).expect("reads");
        assert_eq!(read, failure);
    }
}

/// A reconnect that did not connect is answered with a sentence that sends the operator to the
/// log for the reason, so the reason is in the log at its default level, `warn`, as the answer is
/// made, and not in the answer.
#[test]
fn the_reason_a_failed_reconnect_sends_the_operator_to_is_logged_as_it_is_answered() {
    let logs = meka_base::streams::capture::capture_logs(tracing::Level::WARN);
    for (refusal, reason) in [
        (
            MekaError::McpReconnectFailed {
                name: "remote".to_string(),
                was: "failed",
                cause: Box::new(MekaError::Internal("connection refused".to_string())),
            },
            "connection refused",
        ),
        (
            MekaError::McpServerDisabled {
                name: "remote".to_string(),
            },
            "is disabled in config",
        ),
    ] {
        let problem = ProblemDetail::for_error(&refusal, false);
        let detail = problem.detail.clone().unwrap_or_default();
        assert!(
            detail.ends_with("the reason is in the Meka log"),
            "{detail}"
        );
        assert!(!detail.contains(reason), "{detail}");
        let logged = logs.logged();
        assert!(
            logged.contains(reason),
            "the reason is in the log: {logged}"
        );
    }
}
