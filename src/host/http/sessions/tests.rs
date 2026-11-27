use super::*;

/// A sub-agent's refusal reaches the client as its own words, not as "consult server logs".
///
/// The refusal names the parent and `agent_followup`, and every sentence of that is Meka's
/// own; sanitizing it would leave a `sessions:w` holder with a 500 and no way to learn that
/// the id it used names a sub-agent. 422 rather than 403 for the reason [`agent_build_problem`]
/// gives generally: no token and no permission level lifts it, so routing it as an auth
/// failure would send a client to re-provision something that cannot help.
///
/// Its own `type`, and not [`ErrorKind::InvalidBody`], for the same reason one step down: that
/// URI reads as "your payload is malformed", and a client acting on it rewrites the payload
/// forever against an id that will never accept one.
#[test]
fn a_worker_refusal_reaches_the_client_verbatim_as_422() {
    let id = Uuid::from_u128(0xb0b);
    let problem = agent_build_problem(
        id,
        "failed to rebuild session agent",
        meka_base::error::MekaError::SessionNotDrivable(
            "session A was spawned by session B; continue it with `agent_followup`".to_string(),
        ),
    );
    assert_eq!(problem.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(problem.type_uri, ErrorKind::SessionNotDrivable.type_uri());
    let detail = problem.detail.as_deref().unwrap_or_default();
    assert!(
        detail.contains("agent_followup"),
        "the one actionable sentence must survive the mapping: {detail}"
    );
}

/// An installation fault is not a refusal the caller can act on, so it does not go back
/// verbatim.
///
/// It arrives here the same way a `Config` refusal does -- from a builder, in Meka's own words
/// -- which is exactly why the rule is by kind rather than by "is this Meka's own sentence". A
/// `[web]` client that cannot be built named the operator's `ca_cert_file` in a 422
/// `invalid-body`, telling a client to correct a payload that was never wrong.
#[test]
fn an_installation_fault_is_sanitized_rather_than_answered_as_a_refusal() {
    let problem = agent_build_problem(
        Uuid::from_u128(0xca),
        "failed to build session agent",
        meka_base::error::MekaError::Installation(
            "[web].proxy: invalid URL 'socks5://10.0.0.1:1080': …".to_string(),
        ),
    );
    assert_eq!(problem.status, StatusCode::INTERNAL_SERVER_ERROR);
    let detail = problem.detail.unwrap_or_default();
    assert!(!detail.contains("10.0.0.1"), "{detail}");
}

/// A profile whose account has no stored credential is refused with the route that logs it in:
/// the refusal a fresh `meka serve` meets on its first `POST /v1/sessions`.
#[test]
fn a_missing_credential_answers_with_the_login_route() {
    let id = Uuid::new_v4();
    let problem = agent_build_problem(
        id,
        "failed to build session agent",
        anyhow::Error::new(meka_base::error::MekaError::AccountLoginRequired {
            account: "work".to_string(),
        }),
    );
    assert_eq!(problem.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(problem.is(ErrorKind::InvalidBody), "{}", problem.type_uri);
    let detail = problem.detail.as_deref().unwrap_or_default();
    assert!(
        detail.contains("`POST /v1/accounts/work/login`"),
        "the refusal must name the login: {detail}"
    );
    assert_eq!(problem.extensions["session_id"], id.to_string());
}

/// A refusal a builder raises answers as its own type says, whether or not anyone thought of
/// this door when the type was written: a profile naming no model is one the registry raises
/// on the way to a session.
#[test]
fn a_typed_refusal_answers_as_its_own_type_says() {
    let problem = agent_build_problem(
        Uuid::new_v4(),
        "failed to build session agent",
        anyhow::Error::new(meka_base::error::MekaError::ProfileNamesNoModel {
            profile: "work".to_string(),
        }),
    );
    assert_eq!(problem.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(problem.is(ErrorKind::InvalidBody), "{}", problem.type_uri);
    let detail = problem.detail.as_deref().unwrap_or_default();
    assert!(
        detail.contains("'work'"),
        "the refusal names the profile: {detail}"
    );
}

/// A configuration refusal is the caller's to fix and its message is Meka's own, so it goes
/// back verbatim with a 422. Sanitizing it to a 500 hides where a fresh `meka serve` lands
/// first: the profile is configured but has no credential, and the one sentence saying so goes
/// to a log file the caller cannot read.
#[test]
fn a_configuration_refusal_reaches_the_caller_instead_of_becoming_a_500() {
    let id = Uuid::new_v4();
    let problem = agent_build_problem(
        id,
        "failed to build session agent",
        anyhow::Error::new(meka_base::error::MekaError::Config(
            "profile 'work' has no stored credential".to_string(),
        )),
    );
    assert_eq!(problem.status, StatusCode::UNPROCESSABLE_ENTITY);
    let detail = problem.detail.unwrap_or_default();
    assert!(
        detail.contains("no stored credential"),
        "the actionable sentence must survive: {detail}"
    );

    // Anything else is a server fault and stays sanitized, so an upstream provider's message
    // cannot reach a client through this door.
    let opaque = agent_build_problem(
        id,
        "failed to build session agent",
        anyhow::anyhow!("upstream said something with a token in it"),
    );
    assert_eq!(opaque.status, StatusCode::INTERNAL_SERVER_ERROR);
    let sanitized = opaque.detail.unwrap_or_default();
    assert!(!sanitized.contains("token in it"), "{sanitized}");
}

/// `meka session import` stores `capabilities_json` verbatim from a user-supplied archive, so
/// a hand-written or third-party one can be missing a flag. An absent flag has to mean parking:
/// silently refusing every gated call in an imported session is a worse failure than a
/// stall the operator can see.
#[test]
fn capabilities_json_missing_a_flag_defaults_to_supporting_prompts() {
    let partial: SessionCapabilities =
        serde_json::from_str(r#"{"supports_reasoning_stream":true}"#).expect("deserialize");
    assert!(partial.supports_reasoning_stream);
    assert!(partial.supports_permission_prompts);
}
