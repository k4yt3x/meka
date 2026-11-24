use std::sync::Arc;

use super::*;

fn principal(scopes: &[&str]) -> Principal {
    Principal {
        token_id: "test".to_string(),
        scopes: scopes
            .iter()
            .map(|s| (*s).to_string())
            .collect::<Vec<_>>()
            .into(),
    }
}

#[test]
fn require_admits_the_exact_scope_and_nothing_else() {
    let holder = principal(&["memory:r"]);
    assert!(require(&holder, "memory:r").is_ok());
    assert!(require(&holder, "memory:w").is_err());
    // Read does not imply write and write does not imply read: the catalog is flat.
    let writer = principal(&["memory:w"]);
    assert!(require(&writer, "memory:r").is_err());
}

/// The 403 body has to name the scope, or a client holding the wrong token cannot tell which
/// of several scopes an endpoint wanted.
#[test]
fn rejection_names_the_missing_scope() {
    let problem = require(&principal(&[]), "schedule:w").expect_err("no scopes held");
    assert_eq!(problem.status, 403);
    let detail = problem.detail.expect("detail is always set");
    assert!(detail.contains("schedule:w"), "{detail}");
}

#[test]
fn require_any_admits_a_single_match() {
    assert!(require_any(&principal(&["skills:r"]), ANY_READ_SCOPES).is_ok());
    assert!(require_any(&principal(&["sessions:w"]), ANY_READ_SCOPES).is_err());
}

#[test]
fn require_any_rejection_lists_every_candidate() {
    let problem = require_any(&principal(&[]), &["mcp:r", "mcp:w"]).expect_err("no scopes");
    let detail = problem.detail.expect("detail is always set");
    assert!(detail.contains("'mcp:r'"), "{detail}");
    assert!(detail.contains("'mcp:w'"), "{detail}");
}

/// Every scope a handler can demand must be in the catalog, or config resolution warns about
/// a scope that actually works. `ANY_READ_SCOPES` is the easiest one to forget when a new
/// subsystem lands.
#[test]
fn any_read_scopes_are_all_cataloged() {
    for scope in ANY_READ_SCOPES {
        assert!(
            KNOWN_SCOPES.contains(scope),
            "'{scope}' is demanded by a handler but missing from KNOWN_SCOPES"
        );
    }
}

#[test]
fn known_scopes_are_sorted_and_unique() {
    let mut sorted = KNOWN_SCOPES.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(sorted.as_slice(), KNOWN_SCOPES);
}

/// Pins the classification `unknown_scopes` says so a rename of a real scope cannot silently
/// start flagging every token that uses it.
#[test]
fn typo_scopes_are_not_in_the_catalog() {
    for typo in ["sessions:write", "session:r", "skills", "memory:rw", ""] {
        assert!(!KNOWN_SCOPES.contains(&typo), "'{typo}' must not be known");
    }
}

#[test]
fn principal_scopes_arc_is_cheap_to_clone() {
    // Guards the `Arc<[String]>` representation the middleware depends on for per-request
    // cloning; a switch to `Vec<String>` would silently make every request allocate.
    let holder = principal(&["sessions:r"]);
    let cloned = holder.clone();
    assert!(Arc::ptr_eq(&holder.scopes, &cloned.scopes));
}
