//! The profiles in `[profiles.<name>]`, each naming an account and the model and every
//! model-tied setting Meka asks that account's endpoint for: the doors `meka profile` and
//! `/v1/profiles` write through.
//!
//! A profile holds no secret and runs no login; that is the account's business, in `account.rs`,
//! whose config-editing helpers this module shares.

use meka_base::{config, paths::Directories};

use super::{
    Patch, PatchState,
    account::{
        ensure_section_table, open_document, rename_table_entry, reparse_after_edit, repoint_name,
        table_names,
    },
};

/// The settings `profile add` can write beyond the account and model it always asks for. Each is
/// `None` when the flag was absent and the user declined (or skipped) the advanced prompt, which
/// leaves the key out of the profile entirely so the documented default applies.
///
/// Only `context_window`, `effort` and `thinking` are ever *prompted* for, plus the budget when
/// the answer is `budgeted`. The rest are flag-only, so a profile of any shape can be created in
/// one non-interactive command without making the interactive path a nine-step wizard for settings
/// most users never state. `resolve_tuning` says the same thing from the other side: its
/// short-circuit tests those three and no others, because a rare flag must not silently skip the
/// prompt for the common ones.
///
/// Ordered as [`config::ProfileConfig`] is, minus the two `profile add` takes as its own arguments
/// (`account`, `model`).
#[derive(Default)]
pub(crate) struct ProfileTuning {
    pub(crate) fallbacks: Vec<String>,
    pub(crate) context_window: Option<u64>,
    pub(crate) max_output_tokens: Option<u64>,
    pub(crate) max_request_bytes: Option<u64>,
    pub(crate) effort: Option<String>,
    pub(crate) vision: Option<bool>,
    pub(crate) deferred_tools: Option<meka_base::config::DeferredTools>,
    pub(crate) thinking: Option<config::ThinkingMode>,
    pub(crate) thinking_budget: Option<u64>,
    pub(crate) cache_control: Option<bool>,
    pub(crate) thinking_display: Option<meka_base::config::ThinkingDisplay>,
    pub(crate) encrypted_reasoning: Option<bool>,
    pub(crate) reasoning_summary: Option<bool>,
    pub(crate) cyber_access_program: Option<String>,
    /// The `parameters` fields, in the order given; written as `[profiles.<name>.parameters]`.
    pub(crate) parameters: Vec<(String, toml_edit::Value)>,
}

impl ProfileTuning {
    /// The keys this states a value for, which the account's backend must read.
    pub(crate) fn stated_keys(&self) -> Vec<&'static str> {
        [
            ("fallbacks", !self.fallbacks.is_empty()),
            ("context_window", self.context_window.is_some()),
            ("max_output_tokens", self.max_output_tokens.is_some()),
            ("max_request_bytes", self.max_request_bytes.is_some()),
            (
                "effort",
                config::stated_text(self.effort.as_deref()).is_some(),
            ),
            ("vision", self.vision.is_some()),
            ("deferred_tools", self.deferred_tools.is_some()),
            ("thinking", self.thinking.is_some()),
            ("thinking_budget", self.thinking_budget.is_some()),
            ("cache_control", self.cache_control.is_some()),
            ("thinking_display", self.thinking_display.is_some()),
            ("encrypted_reasoning", self.encrypted_reasoning.is_some()),
            ("reasoning_summary", self.reasoning_summary.is_some()),
            (
                "cyber_access_program",
                config::stated_text(self.cyber_access_program.as_deref()).is_some(),
            ),
            ("parameters", !self.parameters.is_empty()),
        ]
        .into_iter()
        .filter_map(|(key, stated)| stated.then_some(key))
        .collect()
    }
}

/// Remove `[profiles.<name>]`, or a dangling `default_profile` naming it: `meka profile remove`
/// and `DELETE /v1/profiles/{name}`. The default is not removed while two or more profiles would
/// remain, since nothing would pick one; with one left, the key is dropped and the sole profile
/// is the default by the selection rule.
pub(crate) async fn remove_profile(
    name: &str,
    store: &crate::store::Store,
    directories: &Directories,
) -> meka_base::error::Result<()> {
    // `open_document` rather than the parsed config on purpose: `remove` must still run on a
    // config.toml that Meka can't deserialize, since it is one of the ways such a file gets
    // repaired. The guard is dropped before the `await` below, for the reason `account remove`
    // gives about `ConfigFileLock`'s thread-local depth counter.
    let (was_default, removed) = {
        let (_lock, path, mut document) = open_document(directories)?;
        let was_default = document
            .get("default_profile")
            .and_then(|item| item.as_str())
            == Some(name);
        // A profile another's `fallbacks` names could not be removed without leaving that list
        // naming nothing, which the next run refuses; refused here, where the name is in front
        // of the user, as `account remove` refuses an account a profile names.
        let naming = profiles_naming_as_fallback(&document, name);
        if !naming.is_empty() {
            return Err(super::refusal(format!(
                "profile(s) {} name '{name}' in `fallbacks`; remove it from them first",
                naming.join(", ")
            )));
        }
        // A dangling `default_profile`, one naming no profile, is cleanup rather than a choice
        // lost, so only a default that exists is held back.
        let profiles = table_names(&document, "profiles");
        let exists = profiles.iter().any(|profile| profile == name);
        let others: Vec<String> = profiles
            .into_iter()
            .filter(|profile| profile != name)
            .collect();
        if was_default && exists && others.len() > 1 {
            return Err(meka_base::error::MekaError::ProfileDefaultStillNeeded {
                name: name.to_string(),
                remaining: others,
            });
        }
        // Written even with no profile to remove: `default_profile` can still point at the name,
        // and dropping that dangling pointer is exactly the cleanup this case is for.
        let removed = remove_profile_document(&mut document, name);
        if !removed && !was_default {
            // The document's own table names rather than `require_profile`: this command edits
            // through `toml_edit` so it works on a file the typed config no longer parses.
            return Err(super::refusal(meka_base::text::unknown_name(
                "profile",
                name,
                table_names(&document, "profiles"),
            )));
        }
        meka_base::fs::write_file_atomic(&path, &document.to_string())?;
        (was_default, removed)
    };
    if was_default {
        tracing::info!("'{name}' was the default profile; `default_profile` is unset");
    }

    // Sessions pinned to the profile are what makes a removal consequential, and they are silent
    // otherwise: the refusal arrives whenever the user next resumes one, which may be days later
    // and in another directory. The store is already open, so this costs one count.
    match store.count_sessions_on_profile(name).await {
        Ok(0) => {}
        Ok(pinned) => tracing::warn!(
            "{pinned} session(s) run on '{name}' and will refuse to resume; move one with \
             `meka -r <id> --profile <name>`"
        ),
        // Not worth failing the removal over: the profile is already gone, and this is advisory.
        Err(error) => tracing::warn!("failed to count sessions on '{name}': {error}"),
    }

    if removed {
        tracing::info!("removed profile '{name}'");
    } else {
        tracing::info!(
            "cleared `default_profile`, which named '{name}'; no such profile was configured"
        );
    }
    Ok(())
}

/// Rename `[profiles.<name>]`, moving every session recorded on it and answering their ids:
/// `meka profile rename` and `PATCH /v1/profiles/{name}` with a `name`.
pub(crate) async fn rename_profile(
    name: &str,
    new_name: &str,
    store: &crate::store::Store,
    directories: &Directories,
) -> meka_base::error::Result<Vec<uuid::Uuid>> {
    super::refuse_an_unusable_name("profile", new_name)?;
    // Probed under a short guard, dropped before the `await` below, for the reason `account
    // remove` gives about `ConfigFileLock`; the write asks again under its own.
    {
        let (_lock, _path, document) = open_document(directories)?;
        refuse_an_unrenameable_profile(&document, name, new_name)?;
    }

    // What runs on the new name already, which `profile remove` leaves behind, would run on the
    // renamed profile instead: refused by name, since only an explicit act may move a session
    // between profiles. A root session first, which a move takes off the name, then a sub-agent
    // pinned to it, which only removing its session does.
    let run_on = store.sessions_run_on_profile_name(new_name).await?;
    if run_on.roots > 0 {
        return Err(meka_base::error::MekaError::ProfileRecordedBySessions {
            profile: new_name.to_string(),
            sessions: run_on.roots,
        });
    }
    if !run_on.pinned_under.is_empty() {
        return Err(meka_base::error::MekaError::ProfilePinnedBySubagents {
            profile: new_name.to_string(),
            under: run_on.pinned_under,
        });
    }

    // The rows move first, and move back if the config write then fails, so a session never names
    // a profile the file does not have for longer than this function runs. The other order has no
    // undo: a config already renamed makes the second half unrepeatable. The undo puts back what
    // moved and nothing else, so a sub-agent row that followed its parent onto the new name before
    // is not carried onto the old one.
    let moved = store.rename_profile(name, new_name).await?;
    let sessions = moved.sessions.clone();
    if let Err(error) = rename_profile_under_lock(name, new_name, directories) {
        if let Err(undo) = store.undo_profile_move(moved, name).await {
            tracing::warn!(
                "failed to move {count} session(s) back to '{name}': {undo}; they now run on \
                 '{new_name}'",
                count = sessions.len()
            );
        }
        return Err(error);
    }
    tracing::info!(
        "renamed profile '{name}' to '{new_name}'; {count} session(s) follow",
        count = sessions.len()
    );
    Ok(sessions)
}

/// Refuse a rename that names no profile or takes a name in use.
///
/// Asked twice by `rename_profile`, of the file as it stands each time, because a `profile add`
/// taking the new name can land between the probe and the write.
fn refuse_an_unrenameable_profile(
    document: &toml_edit::DocumentMut,
    name: &str,
    new_name: &str,
) -> meka_base::error::Result<()> {
    let profiles = table_names(document, "profiles");
    if !profiles.iter().any(|profile| profile == name) {
        return Err(super::refusal(meka_base::text::unknown_name(
            "profile", name, &profiles,
        )));
    }
    if profiles.iter().any(|profile| profile == new_name) {
        return Err(super::refusal(format!(
            "a profile named '{new_name}' already exists"
        )));
    }
    Ok(())
}

/// Rename `[profiles.<name>]` and repoint `default_profile` if it named it, as one critical
/// section under the config lock. No `await` inside, for the reason `account remove` gives about
/// `ConfigFileLock`.
fn rename_profile_under_lock(
    name: &str,
    new_name: &str,
    directories: &Directories,
) -> meka_base::error::Result<()> {
    let (_lock, path, mut document) = open_document(directories)?;
    refuse_an_unrenameable_profile(&document, name, new_name)?;
    rename_table_entry(&mut document, "profiles", name, new_name)?;
    repoint_fallbacks(&mut document, name, new_name);
    if document
        .get("default_profile")
        .and_then(|item| item.as_str())
        == Some(name)
        && let Some(item) = document.get_mut("default_profile")
    {
        repoint_name(item, new_name);
    }
    meka_base::fs::write_file_atomic(&path, &document.to_string())?;
    Ok(())
}

/// Write one key into `[profiles.<name>]`, or remove it when `value` is `None`.
///
/// Answers whether the profile was there to change, which the caller turns into the refusal: a
/// silent no-op on a mistyped profile name is the failure `meka profile remove` reports too.
///
/// A field-level edit rather than [`upsert_profile_document`]'s whole-table replace, so `toml_edit`
/// keeps every other key, its ordering, and any comment the user wrote beside it. Replacing the
/// table would silently eat all three on every `set`.
fn set_profile_field(
    document: &mut toml_edit::DocumentMut,
    name: &str,
    key: &str,
    value: Option<toml_edit::Value>,
) -> bool {
    let Some(item) = document
        .get_mut("profiles")
        .and_then(|item| item.as_table_like_mut())
        .and_then(|profiles| profiles.get_mut(name))
    else {
        return false;
    };
    let Some(profile) = item.as_table_like_mut() else {
        return false;
    };
    match value {
        Some(mut value) => {
            // A key's surroundings live in two places, and `insert` clears both. The *value*'s
            // decor holds what follows it on the line, so losing it deleted the trailing `# note`
            // beside the model being changed. The *key*'s leaf decor holds everything before it,
            // which is where `toml_edit` puts whole-line comments and blank lines above the key --
            // so losing that deleted the paragraph a user had written to explain the setting, and
            // the blank line separating it from the one above. Both are captured before the insert
            // and put back after, because `insert` is what clears them.
            if let Some(existing) = profile.get(key).and_then(|item| item.as_value()) {
                *value.decor_mut() = existing.decor().clone();
            }
            let key_decor = profile.key(key).map(|key| key.leaf_decor().clone());
            profile.insert(key, toml_edit::Item::Value(value));
            if let (Some(decor), Some(mut written)) = (key_decor, profile.key_mut(key)) {
                *written.leaf_decor_mut() = decor;
            }
        }
        None => {
            profile.remove(key);
        }
    }
    // A key `set` adds was appended, so it would otherwise sit wherever it landed. Sorting here
    // rather than only on the added key is what makes the order an invariant instead of a habit: a
    // profile written by hand, or by a Meka that ordered its keys differently, is normalized the
    // first time this command touches it.
    meka_base::config::sort_profile_keys(item);
    true
}

/// Apply `change` to `[profiles.<name>.parameters]`, a field-level edit like [`set_profile_field`]
/// so every other field keeps its place and its comments. A new table is the header table after
/// the profile's own, or an inline one inside an inline profile; one left empty is removed, since
/// it says nothing.
fn set_profile_parameters(
    document: &mut toml_edit::DocumentMut,
    name: &str,
    change: &ParametersChange,
) {
    let Some(item) = document
        .get_mut("profiles")
        .and_then(|item| item.as_table_like_mut())
        .and_then(|profiles| profiles.get_mut(name))
    else {
        return;
    };
    let inline = item.is_inline_table();
    let Some(profile) = item.as_table_like_mut() else {
        return;
    };
    fn fields(
        profile: &mut dyn toml_edit::TableLike,
        inline: bool,
    ) -> Option<&mut dyn toml_edit::TableLike> {
        if profile.get("parameters").is_none() {
            let table = if inline {
                toml_edit::Item::Value(toml_edit::Value::InlineTable(toml_edit::InlineTable::new()))
            } else {
                toml_edit::Item::Table(toml_edit::Table::new())
            };
            profile.insert("parameters", table);
        }
        profile
            .get_mut("parameters")
            .and_then(|item| item.as_table_like_mut())
    }
    match change {
        ParametersChange::Keep => return,
        ParametersChange::Remove => {
            profile.remove("parameters");
        }
        ParametersChange::Replace(replacement) => {
            if let Some(table) = fields(profile, inline) {
                table.clear();
                for (field, value) in replacement {
                    table.insert(field, toml_edit::Item::Value(value.clone()));
                }
            }
        }
        ParametersChange::Field(field, Some(value)) => {
            if let Some(table) = fields(profile, inline) {
                let mut value = value.clone();
                // Kept for the reason `set_profile_field` keeps them: `insert` clears both.
                if let Some(existing) = table.get(field).and_then(|item| item.as_value()) {
                    *value.decor_mut() = existing.decor().clone();
                }
                let key_decor = table.key(field).map(|key| key.leaf_decor().clone());
                table.insert(field, toml_edit::Item::Value(value));
                if let (Some(decor), Some(mut written)) = (key_decor, table.key_mut(field)) {
                    *written.leaf_decor_mut() = decor;
                }
            }
        }
        ParametersChange::Field(field, None) => {
            if let Some(table) = profile
                .get_mut("parameters")
                .and_then(|item| item.as_table_like_mut())
            {
                table.remove(field);
            }
        }
    }
    if profile
        .get("parameters")
        .and_then(|item| item.as_table_like())
        .is_some_and(|table| table.is_empty())
    {
        profile.remove("parameters");
    }
}

/// Refuse a key on a profile whose account's backend will never send it.
///
/// Such a key would be a setting that reads plausibly and does nothing. `profile add` refuses the
/// flag before its prompts, through the same keys, and this refuses it under the lock for every
/// door that writes one.
///
/// Every key, through [`config::Backend::reads_profile_key`], which is the one place that knows.
/// A list of the thinking keys here let `max_request_bytes` onto an `openai-responses` profile,
/// reported as set, where nothing ever read it.
///
/// Read from the document being written rather than from a parameter, because `set account` is
/// refused and so the backend cannot be the thing this command is changing. Asked only of a write:
/// `edit_profile` skips it for a removal, which can only be taking such a key out.
fn refuse_an_inert_key(
    document: &toml_edit::DocumentMut,
    name: &str,
    key: &str,
) -> meka_base::error::Result<()> {
    let account = document
        .get("profiles")
        .and_then(|item| item.as_table_like())
        .and_then(|profiles| profiles.get(name))
        .and_then(|item| item.as_table_like())
        .and_then(|profile| profile.get("account"))
        .and_then(|item| item.as_str())
        .unwrap_or_default();
    let backend = document
        .get("accounts")
        .and_then(|item| item.as_table_like())
        .and_then(|accounts| accounts.get(account))
        .and_then(|item| item.as_table_like())
        .and_then(|account| account.get("backend"))
        .and_then(|item| item.as_str())
        .unwrap_or_default();
    // An unrecognized backend, or a profile whose account is missing, is left alone:
    // `validate_backend` and `account_for` are the doors that report those, and guessing here
    // would refuse a key over a typo in a different one.
    let Ok(backend) = backend.parse::<config::Backend>() else {
        return Ok(());
    };
    if backend.reads_profile_key(key) {
        return Ok(());
    }
    Err(super::refusal(format!(
        "profile '{name}' bills '{account}', a '{backend}' account, which never sends `{key}`; \
         nothing was written"
    )))
}

/// What an edit of `[profiles.<name>]` changes: each key `meka profile set` writes, kept, removed
/// or set. `account` is not here, because moving it moves every session on the profile onto
/// another credential, and `device_id` is not, because Meka resolves it. The shell's strings and a
/// request's JSON both arrive as this, so the door reads a value once, in one way.
#[derive(Debug, Default)]
pub(crate) struct ProfileChanges {
    pub(crate) model: Patch<String>,
    pub(crate) fallbacks: Patch<Vec<String>>,
    pub(crate) context_window: Patch<u64>,
    pub(crate) max_output_tokens: Patch<u64>,
    pub(crate) max_request_bytes: Patch<u64>,
    pub(crate) effort: Patch<String>,
    pub(crate) vision: Patch<bool>,
    pub(crate) deferred_tools: Patch<meka_base::config::DeferredTools>,
    pub(crate) thinking: Patch<meka_base::config::ThinkingMode>,
    pub(crate) thinking_budget: Patch<u64>,
    pub(crate) cache_control: Patch<bool>,
    pub(crate) thinking_display: Patch<meka_base::config::ThinkingDisplay>,
    pub(crate) encrypted_reasoning: Patch<bool>,
    pub(crate) reasoning_summary: Patch<bool>,
    pub(crate) cyber_access_program: Patch<String>,
    pub(crate) parameters: ParametersChange,
}

/// What an edit does to `[profiles.<name>.parameters]`: the table replaced or removed whole, as a
/// request's JSON says it, or one field set or removed, as `profile set parameters.<field>` does.
#[derive(Debug, Default)]
pub(crate) enum ParametersChange {
    #[default]
    Keep,
    Remove,
    Replace(Vec<(String, toml_edit::Value)>),
    /// One field, set to the value or removed with `None`; the table goes with its last field.
    Field(String, Option<toml_edit::Value>),
}

impl ParametersChange {
    /// Which of the three [`Patch`] states this is, for a caller that names keys. An empty
    /// replacement writes nothing and leaves no table, so it is a removal, which a backend that
    /// never sends `parameters` takes as the remedy rather than the offense.
    fn state(&self) -> PatchState {
        match self {
            Self::Keep => PatchState::Keep,
            Self::Remove | Self::Field(_, None) => PatchState::Remove,
            Self::Replace(fields) if fields.is_empty() => PatchState::Remove,
            Self::Replace(_) | Self::Field(_, Some(_)) => PatchState::Set,
        }
    }
}

impl ProfileChanges {
    /// Every key with what happens to it, in the order the file carries the keys.
    fn states(&self) -> [(&'static str, PatchState); 16] {
        [
            ("model", self.model.state()),
            ("fallbacks", self.fallbacks.state()),
            ("context_window", self.context_window.state()),
            ("max_output_tokens", self.max_output_tokens.state()),
            ("max_request_bytes", self.max_request_bytes.state()),
            ("effort", self.effort.state()),
            ("vision", self.vision.state()),
            ("deferred_tools", self.deferred_tools.state()),
            ("thinking", self.thinking.state()),
            ("thinking_budget", self.thinking_budget.state()),
            ("cache_control", self.cache_control.state()),
            ("thinking_display", self.thinking_display.state()),
            ("encrypted_reasoning", self.encrypted_reasoning.state()),
            ("reasoning_summary", self.reasoning_summary.state()),
            ("cyber_access_program", self.cyber_access_program.state()),
            ("parameters", self.parameters.state()),
        ]
    }

    /// The keys changed, set or removed.
    pub(crate) fn keys(&self) -> Vec<&'static str> {
        self.states()
            .into_iter()
            .filter(|(_, state)| *state != PatchState::Keep)
            .map(|(key, _)| key)
            .collect()
    }

    /// Whether nothing is changed.
    pub(crate) fn is_empty(&self) -> bool {
        self.keys().is_empty()
    }

    /// The changes as the document takes them: each changed key with the TOML value it is set to,
    /// or `None` for one removed. A value no profile may carry is refused here, ahead of the lock:
    /// a blank `model`, which is the model no provider has; a `fallbacks` naming nothing; an
    /// integer past the largest TOML can hold. A blank string on a string key is a removal.
    fn to_document(
        &self,
        name: &str,
    ) -> meka_base::error::Result<Vec<(&'static str, Option<toml_edit::Value>)>> {
        let mut changes: Vec<(&'static str, Option<toml_edit::Value>)> = Vec::new();
        let integer = |key: &'static str, patch: &Patch<u64>| -> meka_base::error::Result<_> {
            Ok(match patch {
                Patch::Keep => None,
                Patch::Remove => Some((key, None)),
                Patch::Set(value) => Some((
                    key,
                    Some(toml_edit::Value::from(toml_integer(key, *value)?)),
                )),
            })
        };
        let boolean = |key: &'static str, patch: &Patch<bool>| match patch {
            Patch::Keep => None,
            Patch::Remove => Some((key, None)),
            Patch::Set(value) => Some((key, Some(toml_edit::Value::from(*value)))),
        };
        let text = |key: &'static str, patch: &Patch<String>| match patch.clone().blank_removes() {
            Patch::Keep => None,
            Patch::Remove => Some((key, None)),
            Patch::Set(value) => Some((key, Some(toml_edit::Value::from(value)))),
        };
        let named = |key: &'static str, state: PatchState, name: Option<&'static str>| match state {
            PatchState::Keep => None,
            PatchState::Remove => Some((key, None)),
            PatchState::Set => name.map(|name| (key, Some(toml_edit::Value::from(name)))),
        };
        match &self.model {
            Patch::Keep => {}
            Patch::Remove => changes.push(("model", None)),
            // The predicate the write door applies, asked of the value alone so `""` is refused
            // as the model no provider has rather than written and then sent.
            Patch::Set(model) => {
                config::require_model(name, Some(model))?;
                changes.push(("model", Some(toml_edit::Value::from(model.as_str()))));
            }
        }
        match &self.fallbacks {
            Patch::Keep => {}
            Patch::Remove => changes.push(("fallbacks", None)),
            Patch::Set(names) => {
                let names = fallback_names(names)?;
                changes.push((
                    "fallbacks",
                    Some(toml_edit::Value::Array(fallbacks_array(&names))),
                ));
            }
        }
        changes.extend(integer("context_window", &self.context_window)?);
        changes.extend(integer("max_output_tokens", &self.max_output_tokens)?);
        changes.extend(integer("max_request_bytes", &self.max_request_bytes)?);
        changes.extend(text("effort", &self.effort));
        changes.extend(boolean("vision", &self.vision));
        changes.extend(named(
            "deferred_tools",
            self.deferred_tools.state(),
            match &self.deferred_tools {
                Patch::Set(setting) => Some(setting.name()),
                _ => None,
            },
        ));
        changes.extend(named(
            "thinking",
            self.thinking.state(),
            match &self.thinking {
                Patch::Set(mode) => Some(mode.name()),
                _ => None,
            },
        ));
        changes.extend(integer("thinking_budget", &self.thinking_budget)?);
        changes.extend(boolean("cache_control", &self.cache_control));
        changes.extend(named(
            "thinking_display",
            self.thinking_display.state(),
            match &self.thinking_display {
                Patch::Set(display) => Some(display.name()),
                _ => None,
            },
        ));
        changes.extend(boolean("encrypted_reasoning", &self.encrypted_reasoning));
        changes.extend(boolean("reasoning_summary", &self.reasoning_summary));
        changes.extend(text("cyber_access_program", &self.cyber_access_program));
        Ok(changes)
    }
}

/// Write `changes` into `[profiles.<name>]` and point `default_profile` at the profile when
/// `make_default`: one critical section, one validation of the result, one write.
///
/// The one door for every edit of a profile that exists. `meka profile set` sends one change,
/// `meka profile use` none, and `PATCH /v1/profiles/{name}` any number with or without the
/// default, so the three cannot disagree about what a profile may be left as. A key the profile's
/// backend never sends is refused on a write and allowed on a removal, for the reason
/// [`refuse_an_inert_key`] gives, and the result is refused whole when the profile could not run
/// on it or a fallback chain breaks, for the reason [`refuse_a_profile_that_cannot_run`] gives.
pub(crate) fn edit_profile(
    name: &str,
    changes: &ProfileChanges,
    make_default: bool,
    directories: &Directories,
) -> meka_base::error::Result<()> {
    let parameters = &changes.parameters;
    let changes = changes.to_document(name)?;
    // `_lock` is held to the end of the function, so the read, the validation and the write are one
    // critical section.
    let (_lock, path, mut document) = open_document(directories)?;
    let before = document.to_string();
    // The document's own table names, for the reason `remove_profile` gives.
    if !table_names(&document, "profiles")
        .iter()
        .any(|profile| profile == name)
    {
        return Err(super::refusal(meka_base::text::unknown_name(
            "profile",
            name,
            table_names(&document, "profiles"),
        )));
    }
    for (key, value) in &changes {
        set_profile_field(&mut document, name, key, value.clone());
        // Only a write is refused. A removal of such a key moves the profile *towards* the state
        // this guards, and a hand-edited file is the one place an inert key can already be
        // sitting, so refusing to remove it would leave no door that could.
        if value.is_some() {
            refuse_an_inert_key(&document, name, key)?;
        }
    }
    set_profile_parameters(&mut document, name, parameters);
    if parameters.state() == PatchState::Set {
        refuse_an_inert_key(&document, name, "parameters")?;
    }
    // Asked of the document about to be written, not of the one on disk, so no write door can
    // leave behind a profile another would have refused. Checked here rather than at the next run
    // because a config that fails to start is a worse answer than a command that declines, and the
    // value that broke it is in front of the user right now.
    let after = document.to_string();
    refuse_a_profile_that_cannot_run(&before, &after, name)?;
    if make_default {
        // `entry().or_insert()` is what an index assignment does: a present key keeps its decor,
        // where `insert` would reset it.
        *document
            .entry("default_profile")
            .or_insert(toml_edit::Item::None) = toml_edit::value(name);
    }
    meka_base::fs::write_file_atomic(&path, &document.to_string())?;
    Ok(())
}

/// Narrow a profile's `u64` setting to the `i64` a TOML integer actually is.
///
/// TOML has one integer type and it is signed 64-bit, so a `u64` past `i64::MAX` has no
/// representation at all; `as i64` would wrap it silently into a file every later command refuses,
/// the `profile set` that would repair it included.
pub(crate) fn toml_integer(field: &str, value: u64) -> meka_base::error::Result<i64> {
    i64::try_from(value).map_err(|_| {
        super::refusal(format!(
            "{} must be at most {} (the largest TOML integer), got {}",
            field,
            i64::MAX,
            value
        ))
    })
}

/// A `parameters` value as typed at a shell: a TOML literal, so `0.6` is a number, `true` a
/// boolean and `'"text"'` a string. A bare word is refused rather than read as a string, since a
/// guess that reads `1.10` as a number has already sent `1.1`; the refusal shows it quoted when
/// quoting is what it lacks.
pub(crate) fn parameter_from_literal(
    field: &str,
    literal: &str,
) -> meka_base::error::Result<toml_edit::Value> {
    let literal = literal.trim();
    literal.parse::<toml_edit::Value>().map_err(|_| {
        let quoted = format!("\"{literal}\"");
        let is_a_word = !literal.starts_with(['[', '{', '"', '\''])
            && quoted
                .parse::<toml_edit::Value>()
                .is_ok_and(|value| value.as_str() == Some(literal));
        super::refusal(if is_a_word {
            format!(
                "'{literal}' for `parameters.{field}` is not a TOML value; a string takes quotes: \
                 '{quoted}'"
            )
        } else {
            format!("'{literal}' for `parameters.{field}` is not a TOML value")
        })
    })
}

/// Refuse `fields` as load would refuse them on a `backend` profile, for a door that asks before
/// it prompts: read back in the file's own terms, so the answer is the check's and nothing else's.
pub(crate) fn refuse_unsendable_parameters(
    backend: config::Backend,
    fields: &[(String, toml_edit::Value)],
) -> meka_base::error::Result<()> {
    if fields.is_empty() {
        return Ok(());
    }
    let mut document = toml_edit::DocumentMut::new();
    for (field, value) in fields {
        document.insert(field, toml_edit::Item::Value(value.clone()));
    }
    // Every value here was parsed or built by `toml_edit`, so one that does not read back is Meka's
    // fault, never the user's.
    let table: toml::Table = toml::from_str(&document.to_string()).map_err(|error| {
        meka_base::error::MekaError::Internal(format!("failed to read parameters back: {error}"))
    })?;
    config::request_parameters(backend, Some(&table))
        .map(|_| ())
        .map_err(super::refusal)
}

/// A request's `parameters` object as the fields the table holds, or the first value TOML cannot:
/// a `null`, which TOML has no word for, and an integer past the signed 64 bits TOML has.
pub(crate) fn parameters_from_json(
    parameters: &serde_json::Map<String, serde_json::Value>,
) -> meka_base::error::Result<Vec<(String, toml_edit::Value)>> {
    fn convert(
        path: &str,
        value: &serde_json::Value,
    ) -> meka_base::error::Result<toml_edit::Value> {
        Ok(match value {
            serde_json::Value::Null => {
                return Err(super::refusal(format!(
                    "`{path}` is null, which TOML cannot hold; leave the field out"
                )));
            }
            serde_json::Value::Bool(flag) => toml_edit::Value::from(*flag),
            serde_json::Value::Number(number) => match (number.as_i64(), number.as_f64()) {
                (Some(integer), _) => toml_edit::Value::from(integer),
                (None, Some(float)) if !number.is_u64() => toml_edit::Value::from(float),
                _ => {
                    return Err(super::refusal(format!(
                        "`{path}` must be at most {} (the largest TOML integer), got {number}",
                        i64::MAX
                    )));
                }
            },
            serde_json::Value::String(text) => toml_edit::Value::from(text.as_str()),
            serde_json::Value::Array(items) => toml_edit::Value::Array(
                items
                    .iter()
                    .enumerate()
                    .map(|(index, item)| convert(&format!("{path}[{index}]"), item))
                    .collect::<meka_base::error::Result<toml_edit::Array>>()?,
            ),
            serde_json::Value::Object(fields) => {
                let mut table = toml_edit::InlineTable::new();
                for (key, item) in fields {
                    table.insert(key, convert(&format!("{path}.{key}"), item)?);
                }
                toml_edit::Value::InlineTable(table)
            }
        })
    }
    parameters
        .iter()
        .map(|(field, value)| {
            Ok((
                field.clone(),
                convert(&format!("parameters.{field}"), value)?,
            ))
        })
        .collect()
}

/// Insert `[profiles.<name>]` into `document`. Pure mutation so it can be unit-tested without
/// touching the filesystem.
fn upsert_profile_document(
    document: &mut toml_edit::DocumentMut,
    name: &str,
    account: &str,
    model: &str,
    tuning: &ProfileTuning,
) -> meka_base::error::Result<()> {
    let mut profile = toml_edit::Table::new();
    // Written in [`config::ProfileConfig`]'s canonical order, so a profile Meka authors reads the
    // way the reference documents it.
    //
    // An unset knob is left out rather than written at its default, so the profile records only
    // what the user actually chose and a later change to a default reaches existing profiles.
    profile.insert("account", toml_edit::value(account));
    profile.insert("model", toml_edit::value(model));
    if !tuning.fallbacks.is_empty() {
        profile.insert(
            "fallbacks",
            toml_edit::value(fallbacks_array(&fallback_names(&tuning.fallbacks)?)),
        );
    }
    if let Some(window) = tuning.context_window {
        profile.insert(
            "context_window",
            toml_edit::value(toml_integer("context_window", window)?),
        );
    }
    if let Some(cap) = tuning.max_output_tokens {
        profile.insert(
            "max_output_tokens",
            toml_edit::value(toml_integer("max_output_tokens", cap)?),
        );
    }
    if let Some(bytes) = tuning.max_request_bytes {
        profile.insert(
            "max_request_bytes",
            toml_edit::value(toml_integer("max_request_bytes", bytes)?),
        );
    }
    if let Some(effort) = config::stated_text(tuning.effort.as_deref()) {
        profile.insert("effort", toml_edit::value(effort));
    }
    if let Some(vision) = tuning.vision {
        profile.insert("vision", toml_edit::value(vision));
    }
    if let Some(setting) = tuning.deferred_tools {
        profile.insert("deferred_tools", toml_edit::value(setting.name()));
    }
    if let Some(mode) = tuning.thinking {
        profile.insert("thinking", toml_edit::value(mode.name()));
    }
    if let Some(budget) = tuning.thinking_budget {
        profile.insert(
            "thinking_budget",
            toml_edit::value(toml_integer("thinking_budget", budget)?),
        );
    }
    if let Some(cache_control) = tuning.cache_control {
        profile.insert("cache_control", toml_edit::value(cache_control));
    }
    if let Some(display) = tuning.thinking_display {
        profile.insert("thinking_display", toml_edit::value(display.name()));
    }
    if let Some(encrypted_reasoning) = tuning.encrypted_reasoning {
        profile.insert("encrypted_reasoning", toml_edit::value(encrypted_reasoning));
    }
    if let Some(reasoning_summary) = tuning.reasoning_summary {
        profile.insert("reasoning_summary", toml_edit::value(reasoning_summary));
    }
    if let Some(program) = config::stated_text(tuning.cyber_access_program.as_deref()) {
        profile.insert("cyber_access_program", toml_edit::value(program));
    }
    if !tuning.parameters.is_empty() {
        let mut parameters = toml_edit::Table::new();
        for (field, value) in &tuning.parameters {
            parameters.insert(field, toml_edit::Item::Value(value.clone()));
        }
        profile.insert("parameters", toml_edit::Item::Table(parameters));
    }
    // Redundant here, since the inserts above already run in order, and deliberately kept: it is
    // the one line that makes "every writer leaves the canonical order" true of this writer too,
    // rather than true only for as long as nobody adds an insert in the wrong place.
    let mut profile = toml_edit::Item::Table(profile);
    config::sort_profile_keys(&mut profile);
    ensure_section_table(document, "profiles")?.insert(name, profile);
    // No `default_profile` for the profile written. A sole profile is the default by the selection
    // rule, and `use` is the command that points the key at a profile; written here too, `add` on
    // a config whose key had been deleted by hand silently rebound every new session to the
    // profile just added. `write_profile` names the one that was alone when this one joins it,
    // which rebinds nothing.
    Ok(())
}

/// Remove `[profiles.<name>]` from `document`, clearing `default_profile` if it pointed at the
/// removed profile. Pure mutation, unit-testable.
///
/// Answers whether a profile was actually removed, because the caller cannot tell from anywhere
/// else. Inferring it from a separate `as_table` probe made `remove` report the opposite of what it
/// did on an inline `profiles`: the profile probed as absent, so the command dropped
/// `default_profile`, left `[profiles.<name>]` untouched in the file, and said "no profile was
/// configured" about one `meka profile list` still shows.
fn remove_profile_document(document: &mut toml_edit::DocumentMut, name: &str) -> bool {
    let removed = document
        .get_mut("profiles")
        .and_then(|item| item.as_table_like_mut())
        .and_then(|profiles| profiles.remove(name))
        .is_some();
    // If this profile was the default, drop the dangling pointer.
    if document
        .get("default_profile")
        .and_then(|item| item.as_str())
        == Some(name)
    {
        document.as_table_mut().remove("default_profile");
    }
    removed
}

/// Write `[profiles.<name>]`, and point `default_profile` at it when `make_default`: `meka
/// profile add` once its prompts are answered, and `POST /v1/profiles`.
pub(crate) fn write_profile(
    name: &str,
    account: &str,
    model: &str,
    tuning: &ProfileTuning,
    make_default: bool,
    directories: &Directories,
) -> meka_base::error::Result<()> {
    super::refuse_an_unusable_name("profile", name)?;
    // `_lock` is held to the end of the function, so the read above and the write below are one
    // critical section.
    let (_lock, path, mut document) = open_document(directories)?;
    // The same refusal `run_add` gave before its prompts, asked again now that the lock is held:
    // the prompts between the two take as long as the user takes, and a profile written in that
    // window by another `profile add` or by hand was replaced wholesale.
    if document
        .get("profiles")
        .and_then(|profiles| profiles.get(name))
        .is_some()
    {
        return Err(super::refusal(format!(
            "a profile named '{name}' already exists"
        )));
    }
    // The account too, for the same reason: `account remove` re-asks its own side under this lock,
    // and the pair only holds if this side asks as well. Read off the document rather than the
    // config `run_add` parsed, because that parse is what has gone stale.
    if !table_names(&document, "accounts")
        .iter()
        .any(|configured| configured == account)
    {
        return Err(super::refusal(meka_base::text::unknown_name(
            "account",
            account,
            table_names(&document, "accounts"),
        )));
    }
    let alone = table_names(&document, "profiles");
    let before = document.to_string();
    upsert_profile_document(&mut document, name, account, model, tuning)?;
    for key in tuning.stated_keys() {
        refuse_an_inert_key(&document, name, key)?;
    }
    let after = document.to_string();
    refuse_a_profile_that_cannot_run(&before, &after, name)?;
    if make_default {
        *document
            .entry("default_profile")
            .or_insert(toml_edit::Item::None) = toml_edit::value(name);
    } else if document.get("default_profile").is_none()
        && let [alone] = alone.as_slice()
    {
        // A sole profile is the default by the selection rule, so a second one joining it would
        // leave the installation with none, and nothing in the answer to the add would say so.
        // Naming the one that was alone moves no session: every new one was already on it.
        *document
            .entry("default_profile")
            .or_insert(toml_edit::Item::None) = toml_edit::value(alone);
    }
    meka_base::fs::write_file_atomic(&path, &document.to_string())?;
    Ok(())
}

/// A `fallbacks` list as a door writes it, whichever door: each name trimmed and a blank one
/// dropped, and a list that names nothing then refused, since a list stated is a list meant.
fn fallback_names(names: &[String]) -> meka_base::error::Result<Vec<String>> {
    let names: Vec<String> = names
        .iter()
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
        .collect();
    if names.is_empty() {
        return Err(super::refusal(
            "fallbacks must name at least one profile; remove the setting for none",
        ));
    }
    Ok(names)
}

/// The TOML array a `fallbacks` list is written as.
pub(crate) fn fallbacks_array(fallbacks: &[String]) -> toml_edit::Array {
    fallbacks.iter().map(String::as_str).collect()
}

/// The profiles whose `fallbacks` name `name`, which is what keeps `name` from being removed.
fn profiles_naming_as_fallback(document: &toml_edit::DocumentMut, name: &str) -> Vec<String> {
    let Some(profiles) = document
        .get("profiles")
        .and_then(|item| item.as_table_like())
    else {
        return Vec::new();
    };
    profiles
        .iter()
        .filter(|(_, profile)| {
            profile
                .as_table_like()
                .and_then(|profile| profile.get("fallbacks"))
                .and_then(|item| item.as_array())
                .is_some_and(|array| array.iter().any(|value| value.as_str() == Some(name)))
        })
        .map(|(profile, _)| profile.to_string())
        .collect()
}

/// Point every `fallbacks` entry naming `name` at `new_name`, keeping whatever comment sat beside
/// it: a rename moves the name everywhere it is recorded.
fn repoint_fallbacks(document: &mut toml_edit::DocumentMut, name: &str, new_name: &str) {
    let Some(profiles) = document
        .get_mut("profiles")
        .and_then(|item| item.as_table_like_mut())
    else {
        return;
    };
    for (_, profile) in profiles.iter_mut() {
        let Some(array) = profile
            .as_table_like_mut()
            .and_then(|profile| profile.get_mut("fallbacks"))
            .and_then(|item| item.as_array_mut())
        else {
            continue;
        };
        for value in array.iter_mut() {
            if value.as_str() == Some(name) {
                let decor = value.decor().clone();
                *value = toml_edit::Value::from(new_name);
                *value.decor_mut() = decor;
            }
        }
    }
}

/// Refuse a write that would leave `name` unusable, before the file is touched.
///
/// Both write doors ask this, and that is the point of it being one function. With `set` asking and
/// `add` not, `profile add work --thinking budgeted --thinking-budget 32000 --max-output-tokens
/// 8000` would exit 0 and write a profile that fails at *startup* on every later run, and then be a
/// trap, because the `profile set` sent to repair it would re-derive the same refusal from the two
/// keys already on disk and decline an unrelated edit.
///
/// The parse itself is [`reparse_after_edit`]'s, shared with the account writer.
pub(crate) fn refuse_a_profile_that_cannot_run(
    before: &str,
    after: &str,
    name: &str,
) -> meka_base::error::Result<()> {
    let candidate = reparse_after_edit(before, after)?;
    if let Some(profile) = candidate.profiles.get(name) {
        // `--unset model` and `--model ""` both arrive here as a profile a run would refuse by
        // name; the predicate the run applies refuses the write first.
        config::refuse_an_unrunnable_profile(
            name,
            profile,
            &candidate.accounts,
            candidate
                .thinking
                .as_ref()
                .and_then(|thinking| thinking.budget),
        )?;
    }
    // The chains, over the whole file rather than `name` alone: an edit to one profile's window or
    // `vision` changes the answer for every chain that names it, which no per-profile check sees.
    // A chain the file already broke by hand is not blamed on an edit that leaves it as it was,
    // since the run refuses either way and the repair has to come through this door.
    if let Err(reason) = fallback_chains_of(&candidate)
        && toml::from_str::<config::ConfigFile>(before)
            .is_ok_and(|previous| fallback_chains_of(&previous).is_ok())
    {
        return Err(super::refusal(reason));
    }
    Ok(())
}

/// The startup rule for every `fallbacks` chain, asked of a parsed file.
fn fallback_chains_of(config_file: &config::ConfigFile) -> Result<(), String> {
    config::validate_fallback_chains(
        &config_file.accounts,
        &config_file.profiles,
        config_file
            .session
            .as_ref()
            .and_then(|session| session.context_window),
    )
}

#[cfg(test)]
mod tests;
