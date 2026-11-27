use super::*;

#[test]
fn parse_mode_id_covers_all_levels() {
    assert_eq!(parse_mode_id("none"), Some(Permission::None));
    assert_eq!(parse_mode_id("read"), Some(Permission::Read));
    assert_eq!(parse_mode_id("workspace"), Some(Permission::Workspace));
    assert_eq!(
        parse_mode_id("unrestricted"),
        Some(Permission::Unrestricted)
    );
}

/// An id naming no mode is refused, rather than resolving to some rung the client did not ask
/// for.
#[test]
fn parse_mode_id_rejects_garbage() {
    // One spelling per level, shared with `--permission`: a case variant names no mode either.
    for unknown in ["admin", "write", "elevated", "", "READ"] {
        assert!(
            parse_mode_id(unknown).is_none(),
            "'{unknown}' names no mode and must not resolve"
        );
    }
}

#[test]
fn build_mode_state_lists_only_enabled_modes() {
    use meka_base::permission::{EnabledPermissions, SharedPermission};
    let enabled = EnabledPermissions::from_levels([Permission::Read, Permission::Unrestricted])
        .expect("non-empty");
    let permission = SharedPermission::new(Permission::Read, enabled);

    let state = build_mode_state(&permission);
    let ids: Vec<&str> = state
        .available_modes
        .iter()
        .map(|m| m.id.0.as_ref())
        .collect();
    assert_eq!(ids, vec!["read", "unrestricted"]);
    assert_eq!(state.current_mode_id.0.as_ref(), "read");
    // Descriptions populated.
    assert!(
        state
            .available_modes
            .iter()
            .all(|m| m.description.is_some()),
        "every mode advertised must carry a description"
    );
}

#[test]
fn build_mode_state_reflects_current_after_set() {
    use meka_base::permission::{EnabledPermissions, SharedPermission};
    let permission = SharedPermission::new(Permission::Read, EnabledPermissions::ALL);
    permission
        .try_set(Permission::Unrestricted)
        .expect("unrestricted enabled");
    assert_eq!(
        build_mode_state(&permission).current_mode_id.0.as_ref(),
        "unrestricted"
    );
}

fn select_options(option: &SessionConfigOption) -> Vec<(String, Option<String>)> {
    use agent_client_protocol::v1::schema::{SessionConfigKind, SessionConfigSelectOptions};
    match &option.kind {
        SessionConfigKind::Select(select) => match &select.options {
            SessionConfigSelectOptions::Ungrouped(options) => options
                .iter()
                .map(|option| {
                    (
                        option.value.0.as_ref().to_string(),
                        option.description.clone(),
                    )
                })
                .collect(),
            other => panic!("expected an ungrouped select, got {other:?}"),
        },
        other => panic!("expected a select option, got {other:?}"),
    }
}

fn current_value(option: &SessionConfigOption) -> String {
    use agent_client_protocol::v1::schema::SessionConfigKind;
    match &option.kind {
        SessionConfigKind::Select(select) => select.current_value.0.as_ref().to_string(),
        other => panic!("expected a select option, got {other:?}"),
    }
}

fn profiles_for_test(
    entries: &[(&str, Option<&str>)],
) -> std::collections::BTreeMap<String, meka_base::config::ProfileConfig> {
    entries
        .iter()
        .map(|(name, model)| {
            (name.to_string(), meka_base::config::ProfileConfig {
                account: name.to_string(),
                model: model.map(str::to_string),
                ..Default::default()
            })
        })
        .collect()
}

/// The `configOptions` permission entry must offer exactly what the `modes` picker offers, or a
/// client driving one of the two pickers is looking at a different set of levels from a client
/// driving the other.
#[test]
fn the_permission_config_option_matches_the_mode_picker() {
    use meka_base::permission::{EnabledPermissions, SharedPermission};
    let enabled = EnabledPermissions::from_levels([Permission::Read, Permission::Unrestricted])
        .expect("non-empty");
    let permission = SharedPermission::new(Permission::Read, enabled);

    let option = permission_config_option(&permission);
    let offered: Vec<String> = select_options(&option)
        .into_iter()
        .map(|(value, _description)| value)
        .collect();
    let modes: Vec<String> = build_mode_state(&permission)
        .available_modes
        .iter()
        .map(|mode| mode.id.0.as_ref().to_string())
        .collect();

    assert_eq!(offered, modes);
    assert_eq!(current_value(&option), "read");
    assert_eq!(option.id.0.as_ref(), PERMISSION_CONFIG_ID);
}

/// The switch is advertised as a boolean option reading the same cell the dispatch door reads.
#[test]
fn the_approvals_config_option_reports_the_switch() {
    use agent_client_protocol::v1::schema::SessionConfigKind;
    use meka_base::permission::{EnabledPermissions, SharedPermission};
    fn current(option: &SessionConfigOption) -> bool {
        match &option.kind {
            SessionConfigKind::Boolean(boolean) => boolean.current_value,
            other => panic!("expected a boolean option, got {other:?}"),
        }
    }
    let permission = SharedPermission::new(Permission::Read, EnabledPermissions::ALL);
    assert!(!current(&approvals_config_option(&permission)));
    permission.set_approvals(true);
    let option = approvals_config_option(&permission);
    assert_eq!(option.id.0.as_ref(), APPROVALS_CONFIG_ID);
    assert!(current(&option));
}

/// A profile that states no model must not acquire one here: the description is shown to the
/// user as a fact about the profile, and Meka does not know what an unstated model resolves to.
#[test]
fn a_provider_option_describes_only_a_stated_model() {
    let profiles = profiles_for_test(&[("work", Some("claude-opus-5-5")), ("personal", None)]);

    let option = profile_config_option(&profiles, "personal");

    assert_eq!(option.id.0.as_ref(), PROFILE_CONFIG_ID);
    assert_eq!(current_value(&option), "personal");
    assert_eq!(select_options(&option), vec![
        ("personal".to_string(), None),
        ("work".to_string(), Some("claude-opus-5-5".to_string())),
    ],);
}

/// A session pinned to a profile that has since left `config.toml` selects nothing rather than
/// silently presenting some other profile as the one it runs on.
#[test]
fn a_provider_no_longer_configured_selects_nothing() {
    let profiles = profiles_for_test(&[("work", None)]);

    let option = profile_config_option(&profiles, "retired");

    assert_eq!(current_value(&option), "retired");
    assert!(
        !select_options(&option)
            .iter()
            .any(|(value, _description)| value == "retired"),
        "a profile that is gone must not appear among the choices"
    );
}
