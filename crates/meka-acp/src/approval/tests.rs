use super::*;

/// A sticky permission option must name the tool it actually covers: the option is keyed on
/// the tool name and applies for the rest of the session, while the prompt beside it names one
/// specific command.
#[test]
fn a_sticky_permission_option_names_the_tool_it_covers() {
    assert_eq!(
        sticky_option_label("allow", "shell_execute"),
        "Always allow any shell_execute"
    );
    assert_eq!(
        sticky_option_label("deny", "file_write"),
        "Always deny any file_write"
    );
    for verb in ["allow", "deny"] {
        assert!(
            sticky_option_label(verb, "shell_execute").contains("shell_execute"),
            "dropping the tool name makes the option read as approving the one call on screen"
        );
    }
}

#[test]
fn translate_permission_outcome_maps_each_option() {
    use agent_client_protocol::v1::schema::SelectedPermissionOutcome;

    // Capture sticky pushes via a `Cell` so each call site borrows it fresh; this sidesteps the
    // closure-vs-direct-read borrow conflict that comes from sharing one `&mut Vec`.
    let sticky: std::cell::RefCell<Vec<&'static str>> = std::cell::RefCell::new(Vec::new());
    let record = |s: StickyDecision| {
        sticky.borrow_mut().push(match s {
            StickyDecision::AllowAlways => "allow",
            StickyDecision::RejectAlways => "deny",
        });
    };

    assert_eq!(
        translate_permission_outcome(
            RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(OPTION_ALLOW_ONCE,)),
            "file_read",
            record,
        ),
        PermissionOutcome::Allow,
    );
    assert!(
        sticky.borrow().is_empty(),
        "allow_once must not record a sticky"
    );

    assert_eq!(
        translate_permission_outcome(
            RequestPermissionOutcome::Selected(
                SelectedPermissionOutcome::new(OPTION_ALLOW_ALWAYS,)
            ),
            "file_read",
            record,
        ),
        PermissionOutcome::Allow,
    );
    assert_eq!(sticky.borrow().last().copied(), Some("allow"));

    assert_eq!(
        translate_permission_outcome(
            RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(OPTION_REJECT_ONCE,)),
            "file_write",
            record,
        ),
        PermissionOutcome::Deny,
    );
    assert_eq!(
        sticky.borrow().last().copied(),
        Some("allow"),
        "reject_once must not push"
    );

    assert_eq!(
        translate_permission_outcome(
            RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(
                OPTION_REJECT_ALWAYS,
            )),
            "file_write",
            record,
        ),
        PermissionOutcome::Deny,
    );
    assert_eq!(sticky.borrow().last().copied(), Some("deny"));

    assert_eq!(
        translate_permission_outcome(RequestPermissionOutcome::Cancelled, "file_read", record,),
        PermissionOutcome::Canceled,
    );
}

#[test]
fn translate_permission_outcome_unknown_option_denies() {
    use agent_client_protocol::v1::schema::SelectedPermissionOutcome;
    let result = translate_permission_outcome(
        RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new("future_option")),
        "file_read",
        &mut |_| {},
    );
    assert_eq!(result, PermissionOutcome::Deny);
}
