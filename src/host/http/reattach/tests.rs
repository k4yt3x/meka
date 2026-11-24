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

/// Two requests for the same unloaded session must not reconstruct it concurrently.
///
/// Both would open the session's file lock; the loser gets a 409 whose documented remedy
/// ("retry against the process that holds it") does not apply, because the winner is this very
/// process. Serializing reconstruction per session id makes the loser wait and then find the
/// winner's entry.
#[tokio::test]
async fn reconstructing_one_session_twice_is_serialized() {
    let id = Uuid::from_u128(0x5eed);
    let locks = ReconstructionLocks::default();
    let inside = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let overlapped = Arc::new(std::sync::atomic::AtomicBool::new(false));

    let mut handles = Vec::new();
    for _ in 0..8 {
        let inside = Arc::clone(&inside);
        let overlapped = Arc::clone(&overlapped);
        let locks = locks.clone();
        handles.push(tokio::spawn(async move {
            let _guard = locks.lock(id).await;
            if inside.fetch_add(1, std::sync::atomic::Ordering::SeqCst) != 0 {
                overlapped.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            // Long enough that an unserialized run overlaps essentially every time.
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            inside.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        }));
    }
    for handle in handles {
        handle.await.expect("task");
    }

    assert!(
        !overlapped.load(std::sync::atomic::Ordering::SeqCst),
        "two tasks reconstructed the same session id at once; both would race its file lock"
    );
}

/// The per-id locks must not accumulate forever: one entry per session ever re-attached would
/// be an unbounded map keyed by attacker-suppliable ids. `retain` drops the ones nobody holds.
#[tokio::test]
async fn the_reconstruction_lock_registry_does_not_grow_without_bound() {
    let locks = ReconstructionLocks::default();
    for index in 0..64u128 {
        let guard = locks.lock(Uuid::from_u128(index)).await;
        drop(guard);
    }
    // The next acquisition sweeps the released entries, so the map holds only the live one.
    let _guard = locks.lock(Uuid::from_u128(9999)).await;
    let held = locks.held();
    assert!(
        held <= 2,
        "released reconstruction locks are never swept; the map grows per session id: {held}"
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
