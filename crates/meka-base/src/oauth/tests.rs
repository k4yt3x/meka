use super::*;

#[test]
fn generate_pkce_pair_challenge_is_sha256_of_verifier() {
    let (verifier, challenge) = generate_pkce_pair().expect("pkce pair");
    let expected = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    assert_eq!(challenge, expected);
}
/// A token response states its scopes as one space-delimited `scope`, kept in its order; one that
/// leaves the member out, or blank, states none.
#[test]
fn a_token_response_states_its_scopes_or_none() {
    assert_eq!(
        stated_scopes(Some("user:profile user:inference")),
        Some(vec![
            "user:profile".to_string(),
            "user:inference".to_string()
        ])
    );
    assert_eq!(
        stated_scopes(Some(" user:inference  org:create_api_key ")),
        Some(vec![
            "user:inference".to_string(),
            "org:create_api_key".to_string()
        ])
    );
    assert_eq!(stated_scopes(Some("")), None);
    assert_eq!(stated_scopes(Some("  ")), None);
    assert_eq!(stated_scopes(None), None);
}
#[test]
fn two_generated_states_differ() {
    assert_ne!(
        generate_state().expect("state"),
        generate_state().expect("state")
    );
}
