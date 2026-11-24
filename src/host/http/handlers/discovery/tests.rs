use super::*;
use crate::mcp::{NotConnected, ServerState};

fn failed(name: &str, required: bool) -> NotConnected {
    NotConnected {
        name: name.to_string(),
        required,
        state: ServerState::Failed {
            error: "boom".to_string(),
            at: std::time::Instant::now(),
            needs: None,
        },
    }
}

/// The point of `required`: a container without an optional server's binary still serves. If
/// this regressed, a readiness probe would pull the deployment for a capability it was told it
/// could run without.
#[test]
fn optional_failures_do_not_affect_readiness() {
    assert!(!any_required_server_failed(&[]));
    assert!(!any_required_server_failed(&[
        failed("ida", false),
        failed("exa", false)
    ]));
}

#[test]
fn a_failed_required_server_is_unready() {
    assert!(any_required_server_failed(&[
        failed("ida", false),
        failed("bridge", true)
    ]));
}

/// Pending resolves on its own; treating it as unready makes the probe flap during startup.
#[test]
fn a_pending_required_server_is_still_ready() {
    assert!(!any_required_server_failed(&[NotConnected {
        name: "bridge".to_string(),
        required: true,
        state: ServerState::Pending,
    }]));
}
