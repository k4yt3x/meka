use super::*;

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

/// A thing the caller named that is not there is the caller's to act on, as a session that is not
/// there is: `InvalidParams` with the refusal's own sentence, not an internal error.
#[test]
fn a_thing_the_caller_named_that_is_not_there_is_invalid_params() {
    for (error, sentence) in [
        (
            MekaError::TaskNotFound {
                task: "7f3a1c22".to_string(),
            },
            "no background task '7f3a1c22'",
        ),
        (
            MekaError::ScheduleNotFound {
                id: "1a2b3c4d".to_string(),
            },
            "no schedule matching '1a2b3c4d'",
        ),
    ] {
        let reported = acp_error_for(&error, false);
        assert_eq!(
            reported.code,
            agent_client_protocol::ErrorCode::INVALID_PARAMS,
            "{error}"
        );
        assert_eq!(reported.data, Some(serde_json::json!(sentence)), "{error}");
    }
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

/// A request that reaches a session the editor has closed meanwhile, or a process that is leaving,
/// is refused with its sentence as `InvalidParams`, as a session that is not there is, and not as
/// an internal error pointing at the log.
#[test]
fn a_request_on_a_session_closed_meanwhile_or_a_process_leaving_is_invalid_params() {
    for error in [MekaError::SessionClosed, MekaError::Leaving] {
        let reported = acp_error_for(&error, false);
        assert_eq!(
            reported.code,
            agent_client_protocol::ErrorCode::INVALID_PARAMS,
            "{error}: {reported:?}"
        );
        assert_eq!(
            reported.data,
            Some(serde_json::Value::String(error.to_string())),
            "{error}"
        );
    }
}

/// A reconnect that did not connect is answered with a sentence that sends the operator to the
/// log for the reason, so the reason is in the log at its default level, `warn`, as the answer is
/// made, and the answer carries the sentence alone, whether or not the operator relays upstream
/// text.
#[test]
fn the_reason_a_failed_reconnect_sends_the_operator_to_is_logged_as_it_is_answered() {
    let logs = meka_base::streams::capture::capture_logs(tracing::Level::WARN);
    let refusal = MekaError::McpReconnectFailed {
        name: "remote".to_string(),
        was: "failed",
        cause: Box::new(MekaError::Internal("connection refused".to_string())),
    };
    for relay in [false, true] {
        let reported = acp_error_for(&refusal, relay);
        assert_eq!(
            reported.data,
            Some(serde_json::Value::String(refusal.sentence())),
            "relaying {relay}"
        );
    }
    let logged = logs.logged();
    assert!(
        logged.contains("connection refused"),
        "the reason is in the log: {logged}"
    );
}

/// A failure with nothing from upstream to relay is answered with its sentence as it is, relaying
/// or not: nothing is appended to it.
#[test]
fn a_failure_with_no_upstream_text_is_answered_with_its_sentence_alone_when_relaying() {
    let failed = MekaError::McpToolsFailed {
        name: "remote".to_string(),
        reason: "spawn failed: /opt/servers/remote".to_string(),
    };
    let reported = acp_error_for(&failed, true);
    assert_eq!(
        reported.data,
        Some(serde_json::Value::String(failed.sentence()))
    );
}
