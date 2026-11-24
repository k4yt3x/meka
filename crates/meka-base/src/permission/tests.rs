use super::*;

/// Every level in the canonical order, for the exhaustive matrices below.
const EVERY: [Permission; 4] = [
    Permission::None,
    Permission::Read,
    Permission::Workspace,
    Permission::Unrestricted,
];

#[test]
fn a_level_allows_itself_and_every_level_below() {
    assert!(Permission::Unrestricted.allows(Permission::None));
    assert!(Permission::Unrestricted.allows(Permission::Read));
    assert!(Permission::Unrestricted.allows(Permission::Workspace));
    assert!(Permission::Unrestricted.allows(Permission::Unrestricted));

    assert!(Permission::Read.allows(Permission::None));
    assert!(Permission::Read.allows(Permission::Read));
    assert!(!Permission::Read.allows(Permission::Workspace));
    assert!(!Permission::Read.allows(Permission::Unrestricted));

    assert!(Permission::None.allows(Permission::None));
    assert!(!Permission::None.allows(Permission::Read));
    assert!(!Permission::None.allows(Permission::Workspace));
    assert!(!Permission::None.allows(Permission::Unrestricted));
}

/// `workspace` must dispatch every tool, including the ones that declare the rung above it.
///
/// Scope is enforced at the write door, not by withholding the tool, and this is also what
/// keeps the API tools array byte-identical across mid-session toggles. A `workspace` that
/// filtered the array would silently break the Claude prompt-cache prefix on every switch.
#[test]
fn workspace_dispatches_every_tool_and_read_still_does_not() {
    for required in EVERY {
        assert!(
            Permission::Workspace.allows(required),
            "workspace must dispatch a tool requiring {required}"
        );
    }
    assert!(Permission::Read.allows(Permission::Read));
    assert!(!Permission::Read.allows(Permission::Workspace));
}

#[test]
fn levels_order_from_none_up_to_unrestricted() {
    assert!(Permission::None < Permission::Read);
    assert!(Permission::Read < Permission::Workspace);
    assert!(Permission::Workspace < Permission::Unrestricted);
}

/// Containment, the sub-agent's authority bound, is the ladder's own order for any of the 16
/// pairs.
#[test]
fn containment_is_the_ladders_order_for_any_pair() {
    for child in EVERY {
        for parent in EVERY {
            assert_eq!(
                child.is_within(parent),
                child <= parent,
                "{child}.is_within({parent}) disagrees with the ladder"
            );
        }
    }
}

/// A replayed grant is bounded by the spawn call as well as by the parent, and it is the
/// greatest level under both: a sub-agent must not be crippled beyond what either bound
/// requires.
#[test]
fn a_replayed_grant_is_never_wider_than_the_spawn_call_asked_for() {
    for recorded in EVERY {
        for parent in EVERY {
            let replayed = recorded.greatest_within_both(parent);
            assert!(
                replayed.is_within(recorded),
                "{recorded} replayed under {parent} gave {replayed}, wider than what was \
                     recorded"
            );
            assert!(
                replayed.is_within(parent),
                "{recorded} replayed under {parent} gave {replayed}, outside the parent"
            );
            for candidate in EVERY {
                if candidate.is_within(recorded) && candidate.is_within(parent) {
                    assert!(
                        candidate.is_within(replayed),
                        "{candidate} is within both {recorded} and {parent}, so {replayed} is \
                             not the greatest"
                    );
                }
            }
        }
    }
    assert_eq!(
        Permission::Workspace.greatest_within_both(Permission::Unrestricted),
        Permission::Workspace
    );
    assert_eq!(
        Permission::Read.greatest_within_both(Permission::Read),
        Permission::Read
    );
}

fn capture_logs() -> crate::streams::capture::CapturedLogs {
    crate::streams::capture::capture_logs(tracing::Level::INFO)
}

/// Absent and unreadable are different answers, and the second one says so.
///
/// The warn arm is reached by any row holding a value this build does not resolve: without the
/// warning the level silently becomes the configured default and the only later clue is a
/// message naming a level the row was never created at. Collapsing the two into a bare `None`
/// is a one-character edit that nothing caught.
#[test]
fn an_unreadable_recorded_permission_warns_where_an_absent_one_is_silent() {
    let captured = capture_logs();

    assert_eq!(
        parse_recorded_permission(Some("unrestricted"), &"session x"),
        Some(Permission::Unrestricted)
    );
    assert_eq!(parse_recorded_permission(None, &"session x"), None);
    assert!(
        captured.logged().is_empty(),
        "neither a good value nor an absent one is worth a warning"
    );

    assert_eq!(parse_recorded_permission(Some("ask"), &"session x"), None);
    let logged = captured.logged();
    assert!(
        logged.contains("session x") && logged.contains("'ask'"),
        "an unreadable value is named, with its subject: {logged}"
    );
}

/// The live half of the rule `SubagentSpec::effective_permission` enforces at replay: a
/// sub-agent spawned at `workspace` drops with its parent and never exceeds it.
#[test]
fn tightening_a_parent_bounds_a_running_worker() {
    let parent = SharedPermission::new(Permission::Unrestricted, EnabledPermissions::ALL);
    let sub_agent =
        SharedPermission::with_ceiling(Permission::Workspace, EnabledPermissions::ALL, &parent);
    assert_eq!(sub_agent.get(), Permission::Workspace, "the control");

    parent.set_unchecked(Permission::Read);
    assert_eq!(
        sub_agent.get(),
        Permission::Read,
        "a `workspace` sub-agent under a `read` parent falls to `read`"
    );
    parent.set_unchecked(Permission::Unrestricted);
    assert_eq!(
        sub_agent.get(),
        Permission::Workspace,
        "and never rises above what it was spawned with"
    );
}

/// The approvals switch is one cell down the tree: a sub-agent asks exactly when its parent
/// would, because the parent's frontend is where the answer comes from.
#[test]
fn a_worker_shares_its_parents_approvals_switch() {
    let parent = SharedPermission::new(Permission::Read, EnabledPermissions::ALL);
    let sub_agent =
        SharedPermission::with_ceiling(Permission::Read, EnabledPermissions::ALL, &parent);
    assert!(!sub_agent.approvals(), "off by default");
    parent.set_approvals(true);
    assert!(
        sub_agent.approvals(),
        "the parent's switch reaches a running sub-agent"
    );
    sub_agent.set_approvals(false);
    assert!(
        !parent.approvals(),
        "and it is the same cell in both directions"
    );
    let seeded =
        SharedPermission::new(Permission::Read, EnabledPermissions::ALL).with_approvals(true);
    assert!(seeded.approvals());
}

/// Only `unrestricted` may authorize a *shell* gate.
///
/// A gate whose probe is a tool call is authorized by
/// [`crate::schedule::gate_probe_is_authorized`] instead, at the tool's own resolved level;
/// this predicate answers only for the bare `sh -c` case, which is why it is the strict one.
/// `workspace` is out because a shell gate is spawned with no sandbox at all, so a level whose
/// whole meaning is a write boundary cannot honestly authorize one: `schedule_create` with a
/// `gate` would run arbitrary unconfined commands from inside the confined level.
#[test]
fn only_unrestricted_may_authorize_a_gate() {
    assert!(Permission::Unrestricted.allows_unattended_shell());
    assert!(
        !Permission::Workspace.allows_unattended_shell(),
        "a gate runs unsandboxed, so the confined level must not authorize one"
    );
    assert!(!Permission::Read.allows_unattended_shell());
    assert!(!Permission::None.allows_unattended_shell());
}

#[test]
fn the_cycle_walks_the_ladder_and_wraps() {
    assert_eq!(Permission::None.cycle_next(), Permission::Read);
    assert_eq!(Permission::Read.cycle_next(), Permission::Workspace);
    assert_eq!(Permission::Workspace.cycle_next(), Permission::Unrestricted);
    assert_eq!(Permission::Unrestricted.cycle_next(), Permission::None);
}

#[test]
fn every_level_parses_from_its_name_and_nothing_else_does() {
    assert_eq!(Permission::from_str("none"), Ok(Permission::None));
    assert_eq!(Permission::from_str("read"), Ok(Permission::Read));
    assert_eq!(Permission::from_str("workspace"), Ok(Permission::Workspace));
    assert_eq!(
        Permission::from_str("unrestricted"),
        Ok(Permission::Unrestricted)
    );
    assert!(Permission::from_str("invalid").is_err());
    assert!(
        Permission::from_str("ask").is_err(),
        "the retired level resolves to nothing; approvals are a switch, not a rung"
    );
}

/// One spelling per level on every surface: `name()` round-trips through `FromStr`, `Display`
/// and serde, and a case variant is refused rather than folded, so a file, a flag and a row
/// cannot disagree about what they wrote.
#[test]
fn every_level_round_trips_through_its_one_spelling_and_no_other() {
    for level in Permission::ALL {
        assert_eq!(level.name().parse::<Permission>(), Ok(level));
        assert_eq!(level.to_string(), level.name());
        let json = serde_json::to_string(&level).expect("serialize");
        assert_eq!(json, format!("\"{}\"", level.name()));
        assert_eq!(
            serde_json::from_str::<Permission>(&json).expect("deserialize"),
            level
        );
        assert!(
            level.name().to_uppercase().parse::<Permission>().is_err(),
            "{} must be the only spelling of {level}",
            level.name()
        );
        let capitalized = {
            let mut chars = level.name().chars();
            let first = chars.next().expect("non-empty").to_uppercase();
            format!("{first}{}", chars.as_str())
        };
        assert!(
            serde_json::from_str::<Permission>(&format!("\"{capitalized}\"")).is_err(),
            "serde must refuse '{capitalized}'"
        );
    }
}

/// The refusal names every level, so a user typing a level Meka does not have learns what it
/// does have without a second lookup.
#[test]
fn an_unknown_level_is_refused_and_the_refusal_names_the_four() {
    let error = Permission::from_str("elevated").expect_err("not a level");
    for level in EVERY {
        assert!(
            error.contains(&level.to_string()),
            "the refusal must list {level}: {error}"
        );
    }
    assert!(
        !error.contains("ask"),
        "the retired level is not offered: {error}"
    );
}

#[test]
fn every_level_displays_as_its_name() {
    assert_eq!(Permission::None.to_string(), "none");
    assert_eq!(Permission::Read.to_string(), "read");
    assert_eq!(Permission::Workspace.to_string(), "workspace");
    assert_eq!(Permission::Unrestricted.to_string(), "unrestricted");
}

#[test]
fn the_default_set_enables_every_level() {
    let default = EnabledPermissions::DEFAULT;
    for level in EVERY {
        assert!(default.is_enabled(level), "{level} is enabled by default");
    }
}

#[test]
fn the_all_set_enables_every_level() {
    let all = EnabledPermissions::ALL;
    for level in EVERY {
        assert!(all.is_enabled(level));
    }
}

#[test]
fn enabled_permissions_from_levels() {
    let set = EnabledPermissions::from_levels([Permission::Read, Permission::Unrestricted])
        .expect("non-empty");
    assert!(set.is_enabled(Permission::Read));
    assert!(set.is_enabled(Permission::Unrestricted));
    assert!(!set.is_enabled(Permission::None));
    assert!(!set.is_enabled(Permission::Workspace));
    assert!(
        EnabledPermissions::from_levels(std::iter::empty()).is_none(),
        "an empty set is refused"
    );
}

#[test]
fn enabled_permissions_iter_order() {
    let levels: Vec<Permission> = EnabledPermissions::ALL.iter().collect();
    assert_eq!(levels, EVERY.to_vec());
}

#[test]
fn the_lowest_enabled_level_is_the_first_in_the_set() {
    assert_eq!(EnabledPermissions::DEFAULT.lowest(), Permission::None);
    assert_eq!(
        EnabledPermissions::from_levels([Permission::Workspace, Permission::Unrestricted])
            .unwrap()
            .lowest(),
        Permission::Workspace
    );
    assert_eq!(
        EnabledPermissions::from_levels([Permission::Unrestricted])
            .unwrap()
            .lowest(),
        Permission::Unrestricted
    );
}

#[test]
fn a_shared_permission_reads_back_what_was_set() {
    let shared = SharedPermission::new(Permission::Read, EnabledPermissions::ALL);
    assert_eq!(shared.get(), Permission::Read);

    shared.try_set(Permission::Unrestricted).unwrap();
    assert_eq!(shared.get(), Permission::Unrestricted);
}

#[test]
fn a_clone_shares_the_level_and_the_approvals_switch() {
    let shared = SharedPermission::new(Permission::Read, EnabledPermissions::ALL);
    let cloned = shared.clone();

    shared.try_set(Permission::Unrestricted).unwrap();
    assert_eq!(cloned.get(), Permission::Unrestricted);
    cloned.set_approvals(true);
    assert!(shared.approvals(), "the switch is shared with the level");
}

#[test]
fn shared_permission_try_set_disabled() {
    let only_read = EnabledPermissions::from_levels([Permission::Read]).unwrap();
    let shared = SharedPermission::new(Permission::Read, only_read);
    let error = shared.try_set(Permission::Unrestricted).unwrap_err();
    assert!(
        matches!(
            &error,
            MekaError::DisabledLevel { level, enabled }
                if level == "unrestricted" && enabled == &["read".to_string()]
        ),
        "the refusal names the level and the set that excludes it: {error}"
    );
    // Current level unchanged.
    assert_eq!(shared.get(), Permission::Read);
}

/// A recorded level the enabled set excludes is read as no level at all, and said so once.
///
/// Every host reads a session's row through this. Before there was one definition the screen
/// warned, ACP logged at `debug!` and the HTTP re-attach said nothing, so the same row was
/// loud on one surface and silent on the other two.
#[test]
fn a_recorded_level_the_enabled_set_excludes_is_admitted_as_none_with_one_warning() {
    let captured = capture_logs();
    let only_read = EnabledPermissions::from_levels([Permission::Read]).unwrap();

    assert_eq!(
        only_read.admit_recorded(Some(Permission::Read), "session x"),
        Some(Permission::Read)
    );
    assert_eq!(only_read.admit_recorded(None, "session x"), None);
    assert!(
        captured.logged().is_empty(),
        "neither an admitted level nor an absent one is worth a warning"
    );

    assert_eq!(
        only_read.admit_recorded(Some(Permission::Unrestricted), "session x"),
        None
    );
    let logged = captured.logged();
    assert!(
        logged.contains("WARN")
            && logged.contains("session x")
            && logged.contains("'unrestricted'")
            && logged.contains("enabled: read"),
        "an excluded level is warned about, naming the subject, the level and the set: {logged}"
    );
}

#[test]
fn shared_permission_cycle_skips_disabled() {
    let without_workspace = EnabledPermissions::from_levels([
        Permission::None,
        Permission::Read,
        Permission::Unrestricted,
    ])
    .unwrap();
    let shared = SharedPermission::new(Permission::Read, without_workspace);
    assert_eq!(shared.cycle(), Permission::Unrestricted);
    assert_eq!(shared.get(), Permission::Unrestricted);
    assert_eq!(shared.cycle(), Permission::None);
    assert_eq!(shared.cycle(), Permission::Read);
}

/// Shift+Tab reaches the confined rung before the unbounded one.
///
/// Ordering, not just membership: a user cycling toward "let the agent write" stops at
/// `workspace` first, and has to press again to give up the boundary.
#[test]
fn shared_permission_cycle_all_enabled() {
    let shared = SharedPermission::new(Permission::None, EnabledPermissions::ALL);
    assert_eq!(shared.cycle(), Permission::Read);
    assert_eq!(shared.cycle(), Permission::Workspace);
    assert_eq!(shared.cycle(), Permission::Unrestricted);
    assert_eq!(shared.cycle(), Permission::None);
}

#[test]
fn a_cycle_over_a_single_enabled_level_stays_put() {
    let only_read = EnabledPermissions::from_levels([Permission::Read]).unwrap();
    let shared = SharedPermission::new(Permission::Read, only_read);
    // Cycle returns the same level and doesn't loop forever.
    assert_eq!(shared.cycle(), Permission::Read);
    assert_eq!(shared.get(), Permission::Read);
}

#[test]
fn shared_permission_set_unchecked_bypasses_enabled() {
    // Used by tests that need to construct edge cases regardless of the configured enabled set
    // (e.g. prompt-cache invariance tests).
    let only_read = EnabledPermissions::from_levels([Permission::Read]).unwrap();
    let shared = SharedPermission::new(Permission::Read, only_read);
    shared.set_unchecked(Permission::Unrestricted);
    assert_eq!(shared.get(), Permission::Unrestricted);
}
