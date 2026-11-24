use super::*;

/// A schedule may be planted on a root session and on nothing else.
///
/// The refusal is a diagnosis rather than a boundary: `crate::host::refuse_a_spawned_session`
/// is what stops a sub-agent being driven unrestricted, in the builders every door shares.
/// This keeps the failure at creation time, where it can name the session to schedule on
/// instead, rather than letting a schedule be accepted and fail on every fire.
///
/// All three arms are asserted. A guard that refused everything would pass a refusal-only test
/// while breaking every ordinary schedule, and one that read only the parent admits an imported
/// sub-agent.
#[test]
fn a_schedule_is_refused_on_a_sub_agent_session_and_admitted_on_a_top_level_one() {
    let sub_agent = Uuid::new_v4();
    let parent = Uuid::new_v4();

    assert!(
        refuse_subagent_session(sub_agent, None).is_none(),
        "a session with no spawn terms is the ordinary case and must be admitted"
    );

    let refusal = refuse_subagent_session(
        sub_agent,
        Some(crate::store::SpawnTerms {
            parent: Some(parent),
        }),
    )
    .expect("a session with a parent cannot own a schedule");
    assert_eq!(refusal.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(refusal.type_uri, ErrorKind::SessionNotDrivable.type_uri());
    // Both ids, because the remedy is to re-issue the request against the parent and a client
    // that was handed the sub-agent's id may not know what spawned it.
    let detail = refusal.detail.as_deref().unwrap_or_default();
    assert!(
        detail.contains(&sub_agent.to_string()) && detail.contains(&parent.to_string()),
        "the refusal must name the sub-agent and the session to use instead: {detail}"
    );

    let orphaned =
        refuse_subagent_session(sub_agent, Some(crate::store::SpawnTerms { parent: None }))
            .expect("spawn terms with no parent are still a sub-agent's conversation");
    assert_eq!(orphaned.type_uri, ErrorKind::SessionNotDrivable.type_uri());
    let detail = orphaned.detail.as_deref().unwrap_or_default();
    assert!(
        detail.contains(&sub_agent.to_string()) && !detail.contains("create the schedule on"),
        "with no parent in the store there is no session to redirect to: {detail}"
    );
}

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
