use super::*;

/// Nothing about *why* a schedule is held escapes to a token that may not see what the gate
/// runs.
///
/// Every refusal sentence carries something the scope withholds elsewhere: a tool name, a
/// session's permission level, or a line of the check's own output. Asserting on the exact
/// wording would be brittle, so this asserts the property -- none of the reason survives --
/// against the three shapes the reasons actually take.
#[test]
fn a_low_scope_reader_learns_that_a_schedule_is_held_and_nothing_else() {
    let reasons = [
        "no gate tool named 'mcp__internal_bridge__unseen'. A gate can call a read-only tool",
        "a gate command runs unattended with no sandbox, so it needs `unrestricted` \
             (currently workspace)",
        "its gate keeps failing and cannot say whether to fire: gate points at `/x` but the \
             probe did not return JSON: sk-live-DO-NOT-DISCLOSE",
    ];
    for reason in reasons {
        let redacted = withheld_for_scope(Some(reason.to_string()), false)
            .expect("the fact that it is held still reaches the client");
        for leaked in [
            "mcp__internal_bridge__unseen",
            "workspace",
            "sk-live-DO-NOT-DISCLOSE",
            "unrestricted",
        ] {
            assert!(
                !redacted.contains(leaked),
                "{leaked:?} reached a reader that cannot see `check`: {redacted:?}"
            );
        }
        assert_eq!(
            withheld_for_scope(Some(reason.to_string()), true).as_deref(),
            Some(reason),
            "and a reader that can see `check` still gets the whole answer"
        );
    }
    assert_eq!(
        withheld_for_scope(None, false),
        None,
        "a schedule that can fire is not reported as held to anyone"
    );
}
