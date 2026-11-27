//! The permission modes and the configuration options an editor is offered, and its pick among
//! them read and refused.

use agent_client_protocol::v1::schema::{
    ConfigOptionUpdate, SessionConfigOption, SessionConfigOptionCategory,
    SessionConfigSelectOption, SessionConfigValueId, SessionMode, SessionModeId, SessionModeState,
    SessionUpdate,
};
use meka_base::permission::{Permission, SharedPermission};

use super::errors::invalid_params_error;
use crate::runtime::{doors::Levels, event::SessionSettings};

/// Map a Meka [`Permission`] to its ACP [`SessionModeId`] string: the same lowercase word
/// `Permission::Display` produces, so the id a client reads back is the one it sees in
/// `config.toml` and on the `--permission` flag.
pub(super) fn mode_id_for(permission: Permission) -> SessionModeId {
    SessionModeId::from(permission.to_string())
}
/// Parse a `SessionModeId` (treated as a `&str`) into the matching `Permission`. Returns `None` for
/// a mode id naming no level, which the caller turns into an error response.
///
/// Delegates to [`Permission`]'s [`std::str::FromStr`] rather than keeping its own table. A second
/// hand-maintained copy is the shape that grants a client a level it did not ask for: the two have
/// to stay in lock-step, and when they drift it is an id silently mapping to the wrong rung. One
/// table cannot drift from itself.
pub(super) fn parse_mode_id(id: &str) -> Option<Permission> {
    id.parse().ok()
}
/// Human-readable label for a permission level, shown in editor mode pickers next to each option.
/// Kept in lock-step with the screen's `/permission` output and the `[permissions]` keys in
/// `config.toml` so users see the same vocabulary everywhere.
pub(super) fn level_display_name(permission: Permission) -> &'static str {
    match permission {
        Permission::None => "None",
        Permission::Read => "Read",
        Permission::Workspace => "Workspace",
        Permission::Unrestricted => "Unrestricted",
    }
}
/// One-line description of what a permission level lets the agent do. Shown beneath the level's
/// label in editor pickers.
///
/// `Unrestricted` is described by its *reach*, not by the absence of approval prompts: "all tools
/// without per-call approval" is equally true of `Workspace`, so it never distinguished the two.
pub(super) fn level_description(permission: Permission) -> &'static str {
    match permission {
        Permission::None => "No tools available.",
        Permission::Read => "File reads and searches only. No writes, no shell.",
        Permission::Workspace => "Writes confined to the workspace.",
        Permission::Unrestricted => "Writes and shell commands reach anywhere on the machine.",
    }
}
/// Build the `SessionModeState` advertised on every session-creation response (`session/new`,
/// `session/load`, `session/resume`). Only levels in [`SharedPermission::enabled`] are exposed:
/// picking a level outside that set through `session/set_mode` later would only error out, so
/// they are not surfaced in the first place.
pub(super) fn build_mode_state(permission: &SharedPermission) -> SessionModeState {
    let modes: Vec<SessionMode> = permission
        .enabled()
        .iter()
        .map(|mode| {
            SessionMode::new(mode_id_for(mode), level_display_name(mode))
                .description(level_description(mode))
        })
        .collect();
    SessionModeState::new(mode_id_for(permission.get()), modes)
}
/// The `configOptions` id for the permission picker, which duplicates the `modes` field.
///
/// Both are advertised, the way the reference adapter does it: `modes` and `configOptions` are
/// separate response fields rendered in separate places, so a client that only understands `modes`
/// keeps its picker, and one that understands `configOptions` gets permission and profile side by
/// side rather than in two unrelated menus.
pub(super) const PERMISSION_CONFIG_ID: &str = "permission";
/// The `configOptions` id for the profile picker. `modes` has no counterpart for this one.
pub(super) const PROFILE_CONFIG_ID: &str = "profile";
/// The project picker, offered only where the store has a project.
pub(super) const PROJECT_CONFIG_ID: &str = "project";
/// The `configOptions` id for the approvals switch, a boolean beside the two pickers.
pub(super) const APPROVALS_CONFIG_ID: &str = "approvals";
/// The permission picker as a `configOptions` entry. The same enabled set [`build_mode_state`]
/// exposes, for the same reason: a level the client cannot actually be granted has no business in
/// the list.
pub(super) fn permission_config_option(permission: &SharedPermission) -> SessionConfigOption {
    SessionConfigOption::select(
        PERMISSION_CONFIG_ID,
        "Permission",
        SessionConfigValueId::from(permission.get().to_string()),
        permission
            .enabled()
            .iter()
            .map(|mode| {
                SessionConfigSelectOption::new(
                    SessionConfigValueId::from(mode.to_string()),
                    level_display_name(mode),
                )
                .description(level_description(mode))
            })
            .collect::<Vec<_>>(),
    )
    .category(SessionConfigOptionCategory::Mode)
    .description("What the agent may do without asking.")
}
/// The approvals switch as a `configOptions` entry: whether a call above the level is submitted
/// for approval rather than refused. Reads the same cell the dispatch door reads.
pub(super) fn approvals_config_option(permission: &SharedPermission) -> SessionConfigOption {
    SessionConfigOption::boolean(APPROVALS_CONFIG_ID, "Approvals", permission.approvals())
        .category(SessionConfigOptionCategory::Mode)
        .description(
            "Submit a call above the permission level for approval instead of refusing it.",
        )
}
/// The profile picker as a `configOptions` entry.
///
/// `current` may name no configured profile, which is what a session whose profile was deleted from
/// `config.toml` looks like. Nothing is invented for it: no option matches, so a client renders
/// "nothing selected", which is the truth. Inventing a selection would show a profile the session
/// is not going to run on.
pub(super) fn profile_config_option(
    profiles: &std::collections::BTreeMap<String, meka_base::config::ProfileConfig>,
    current: &str,
) -> SessionConfigOption {
    SessionConfigOption::select(
        PROFILE_CONFIG_ID,
        "Profile",
        SessionConfigValueId::from(current.to_string()),
        profiles
            .iter()
            .map(|(name, profile)| {
                let option = SessionConfigSelectOption::new(
                    SessionConfigValueId::from(name.clone()),
                    name.clone(),
                );
                // The model, when the profile names one. A profile that leaves it to the provider
                // has nothing truthful to put here, and inventing a label would be Meka asserting
                // a fact about someone else's system.
                match &profile.model {
                    Some(model) => option.description(model.clone()),
                    None => option,
                }
            })
            .collect::<Vec<_>>(),
    )
    .category(SessionConfigOptionCategory::Model)
    .description("The profile this session runs on.")
}
/// The project picker as a `configOptions` entry: every project behind a first entry with the
/// empty id, which is no project. No category: the protocol's are the model's and the mode's,
/// and a project is neither.
pub(super) fn project_config_option(projects: &[String], current: &str) -> SessionConfigOption {
    let mut options = vec![SessionConfigSelectOption::new(
        SessionConfigValueId::from(String::new()),
        "No project".to_string(),
    )];
    options.extend(projects.iter().map(|name| {
        SessionConfigSelectOption::new(SessionConfigValueId::from(name.clone()), name.clone())
    }));
    SessionConfigOption::select(
        PROJECT_CONFIG_ID,
        "Project",
        SessionConfigValueId::from(current.to_string()),
        options,
    )
    .description("The project this session is on, whose memories it sees beside the global ones.")
}

/// The `configOptions` list for a session at `permission` on `current_profile` and
/// `current_project`, choosing among `profiles` and `projects` as they were read for it.
pub(super) fn config_options(
    permission: &SharedPermission,
    profiles: &std::collections::BTreeMap<String, meka_base::config::ProfileConfig>,
    current_profile: &str,
    projects: &[String],
    current_project: &str,
) -> Vec<SessionConfigOption> {
    let mut options = vec![
        permission_config_option(permission),
        profile_config_option(profiles, current_profile),
    ];
    // Offered only where there is a project to pick, so an installation without any shows the
    // pickers it always had.
    if !projects.is_empty() {
        options.push(project_config_option(projects, current_project));
    }
    options.push(approvals_config_option(permission));
    options
}

/// The refusal for a mode id naming no enabled level, listing the levels the picker offers.
pub(super) fn unknown_level(
    given: &str,
    permission: &meka_base::permission::SharedPermission,
) -> String {
    meka_base::text::unknown_name(
        "permission level",
        given,
        permission.enabled().iter().map(|level| level.to_string()),
    )
}

/// The approvals switch `value` sets, refused when it is not a boolean.
pub(super) fn approvals_value(
    value: &agent_client_protocol::v1::schema::SessionConfigOptionValue,
) -> Result<bool, agent_client_protocol::Error> {
    value
        .as_bool()
        .ok_or_else(|| invalid_params_error("the approvals option takes a boolean value"))
}
/// The value id a picker's `value` names, refused when it is not one.
pub(super) fn option_value(
    value: &agent_client_protocol::v1::schema::SessionConfigOptionValue,
) -> Result<String, agent_client_protocol::Error> {
    value
        .as_value_id()
        .map(|value| value.0.as_ref().to_string())
        .ok_or_else(|| {
            invalid_params_error("the permission, profile and project options take a string value")
        })
}
/// The refusal of a configuration option named `unknown`, which is none of the session's.
pub(super) fn unknown_option(unknown: &str) -> agent_client_protocol::Error {
    invalid_params_error(meka_base::text::unknown_name(
        "configuration option",
        unknown,
        [
            PERMISSION_CONFIG_ID,
            PROFILE_CONFIG_ID,
            PROJECT_CONFIG_ID,
            APPROVALS_CONFIG_ID,
        ],
    ))
}

/// The `config_option_update` a session with `settings` is told, among the levels `levels`
/// enables, the profiles `profiles` configures and the projects `projects` names, each read as it
/// is built: what the reader makes of [`updates::Said::Options`].
///
/// [`updates::Said::Options`]: super::updates::Said::Options
pub(super) fn options_update(
    settings: &SessionSettings,
    levels: &Levels,
    profiles: &meka_base::config::ProfileCatalog,
    projects: &[String],
) -> SessionUpdate {
    SessionUpdate::ConfigOptionUpdate(ConfigOptionUpdate::new(options(
        settings, levels, profiles, projects,
    )))
}

/// The `configOptions` a session with `settings` offers, as [`options_update`] tells them.
pub(super) fn options(
    settings: &SessionSettings,
    levels: &Levels,
    profiles: &meka_base::config::ProfileCatalog,
    projects: &[String],
) -> Vec<SessionConfigOption> {
    config_options(
        &permission_of(settings, levels),
        &profiles.profiles,
        &settings.profile,
        projects,
        settings.project.as_deref().unwrap_or_default(),
    )
}

/// The modes a session with `settings` is offered, among the levels `levels` enables.
pub(super) fn modes(settings: &SessionSettings, levels: &Levels) -> SessionModeState {
    build_mode_state(&permission_of(settings, levels))
}

/// A session's level and switch as the pickers read them.
fn permission_of(settings: &SessionSettings, levels: &Levels) -> SharedPermission {
    SharedPermission::new(settings.level, levels.enabled).with_approvals(settings.approvals)
}

#[cfg(test)]
mod tests;
