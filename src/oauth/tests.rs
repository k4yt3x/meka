use super::*;

#[test]
fn generate_pkce_pair_challenge_is_sha256_of_verifier() {
    let (verifier, challenge) = generate_pkce_pair().expect("pkce pair");
    let expected = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    assert_eq!(challenge, expected);
}
#[test]
fn two_generated_states_differ() {
    assert_ne!(
        generate_state().expect("state"),
        generate_state().expect("state")
    );
}
