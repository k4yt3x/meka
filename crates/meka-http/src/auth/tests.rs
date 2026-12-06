use super::*;
use crate::config::TokenSource;

fn entry(token: &str, scopes: &[&str]) -> ResolvedServeToken {
    ResolvedServeToken {
        position: 1,
        token: token.to_string(),
        description: None,
        scopes: scopes.iter().map(|s| (*s).to_string()).collect(),
        source: TokenSource::Inline,
    }
}

#[test]
fn lookup_matches_exact_token() {
    let registry = AuthRegistry::new(vec![entry("sk_test_a", &["sessions:r", "sessions:w"])]);
    let principal = registry.lookup("sk_test_a").expect("match");
    assert!(principal.has_scope("sessions:r"));
    assert!(principal.has_scope("sessions:w"));
    // Token_id is the fingerprint, not the raw token. Never log the raw value.
    assert_ne!(principal.token_id, "sk_test_a");
    assert_eq!(principal.token_id.len(), 16);
}

#[test]
fn lookup_rejects_unknown_token() {
    let registry = AuthRegistry::new(vec![entry("sk_test_a", &["sessions:r"])]);
    assert!(registry.lookup("sk_test_b").is_none());
}

#[test]
fn lookup_rejects_prefix_attack() {
    // Constant-time compare must reject a presented token that's a prefix of a configured
    // one (and vice versa); the length-mismatch branch in `lookup` handles this.
    let registry = AuthRegistry::new(vec![entry("sk_test_secret", &["sessions:r"])]);
    assert!(registry.lookup("sk_test_").is_none());
    assert!(registry.lookup("sk_test_secrets").is_none());
}

/// A token dropped between the request's check and the stream's subscription is revoked at
/// once, and a stream that needs two scopes ends when either goes.
#[tokio::test(start_paused = true)]
async fn a_revocation_reads_the_table_it_subscribes_to() {
    let registry = AuthRegistry::new(vec![entry("sk_writer", &["sessions:r", "sessions:w"])]);
    let principal = registry.lookup("sk_writer").expect("match");
    registry.replace(Vec::new());
    tokio::time::timeout(
        std::time::Duration::from_secs(1),
        registry.revoked(&principal, &["sessions:r"]),
    )
    .await
    .expect("revoked before the subscription");

    registry.replace(vec![entry("sk_writer", &["sessions:r", "sessions:w"])]);
    let principal = registry.lookup("sk_writer").expect("match");
    let revoked = registry.revoked(&principal, &["sessions:r", "sessions:w"]);
    tokio::pin!(revoked);
    registry.replace(vec![entry("sk_writer", &["sessions:r"])]);
    tokio::time::timeout(std::time::Duration::from_secs(1), &mut revoked)
        .await
        .expect("revoked when `sessions:w` goes");
}

/// A replaced table applies to the next lookup, and a stream's revocation resolves once its
/// token loses the scope it needs, and not while a change leaves that scope in place.
#[tokio::test(start_paused = true)]
async fn a_replaced_table_applies_at_once_and_revokes_what_it_drops() {
    let registry = AuthRegistry::new(vec![entry("sk_reader", &["sessions:r", "mcp:r"])]);
    let principal = registry.lookup("sk_reader").expect("match");
    let revoked = registry.revoked(&principal, &["sessions:r"]);
    tokio::pin!(revoked);

    registry.replace(vec![entry("sk_reader", &["sessions:r"])]);
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(1), &mut revoked)
            .await
            .is_err(),
        "the scope it needs is still granted"
    );

    registry.replace(vec![entry("sk_other", &["sessions:r"])]);
    assert!(registry.lookup("sk_reader").is_none());
    assert!(registry.lookup("sk_other").is_some());
    tokio::time::timeout(std::time::Duration::from_secs(1), &mut revoked)
        .await
        .expect("the token is gone, so the stream ends");
}

#[test]
fn has_scope_exact_match() {
    let p = Principal {
        token_id: "abc".into(),
        scopes: vec!["sessions:r".into(), "mcp:r".into()].into(),
    };
    assert!(p.has_scope("sessions:r"));
    assert!(p.has_scope("mcp:r"));
    assert!(!p.has_scope("sessions:w"));
}

#[test]
fn fingerprint_is_stable_and_truncated() {
    let a = token_fingerprint("sk_test");
    let b = token_fingerprint("sk_test");
    assert_eq!(a, b);
    assert_eq!(a.len(), 16);
    let c = token_fingerprint("sk_test_other");
    assert_ne!(a, c);
}
