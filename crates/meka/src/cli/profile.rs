//! `meka profile` subcommand suite: the flags, the prompts and the listing, over the doors in
//! [`meka_runtime::installation::profile`].

use meka_base::config;
use meka_runtime::installation::{
    Patch,
    account::validate_backend,
    profile::{
        ParametersChange, ProfileChanges, ProfileTuning, edit_profile, parameter_from_literal,
        refuse_unsendable_parameters, remove_profile, rename_profile, write_profile,
    },
};

use super::account::{prompt_line, prompt_yes_no};
use crate::cli::ProfileAction;

/// Dispatch a `meka profile` subcommand.
pub(crate) async fn run(
    action: &ProfileAction,
    // Taken whole rather than as a bare token store because `remove` has to say how many sessions
    // it is about to strand, and only the session table can answer that.
    store: &meka_store::Store,
    directories: &meka_base::paths::Directories,
) -> anyhow::Result<()> {
    match action {
        ProfileAction::Add {
            name,
            account,
            model,
            fallback,
            context_window,
            max_output_tokens,
            max_request_bytes,
            effort,
            vision,
            deferred_tools,
            thinking,
            thinking_budget,
            cache_control,
            thinking_display,
            encrypted_reasoning,
            reasoning_summary,
            cyber_access_program,
            parameter,
        } => run_add(
            name,
            account.as_deref(),
            model.clone(),
            directories,
            ProfileTuning {
                fallbacks: fallback.clone(),
                context_window: *context_window,
                max_output_tokens: *max_output_tokens,
                max_request_bytes: *max_request_bytes,
                effort: effort.clone(),
                vision: *vision,
                deferred_tools: *deferred_tools,
                thinking: *thinking,
                thinking_budget: *thinking_budget,
                cache_control: *cache_control,
                thinking_display: *thinking_display,
                encrypted_reasoning: *encrypted_reasoning,
                reasoning_summary: *reasoning_summary,
                cyber_access_program: cyber_access_program.clone(),
                parameters: parameter_flags(parameter)?,
            },
        ),
        ProfileAction::List { format } => run_list(*format, directories),
        ProfileAction::Set {
            name,
            key,
            value,
            unset,
        } => run_set(name, key, value.as_deref(), *unset, directories),
        ProfileAction::Use { name } => run_use(name, directories),
        ProfileAction::Remove { name } => Ok(remove_profile(name, store, directories).await?),
        ProfileAction::Rename { name, new_name } => {
            rename_profile(name, new_name, store, directories).await?;
            Ok(())
        }
    }
}

fn run_add(
    name: &str,
    account_flag: Option<&str>,
    model_flag: Option<String>,
    directories: &meka_base::paths::Directories,
    tuning_flags: ProfileTuning,
) -> anyhow::Result<()> {
    meka_runtime::installation::refuse_an_unusable_name("profile", name)?;
    // Hard-fails on an unparseable config rather than warning: this guard is the only thing
    // standing between `profile add <existing>` and `upsert_profile_document` replacing the
    // profile's table, and an empty parsed map defeats it.
    let existing = config::load_config_file_or_err(directories)?;
    if existing.profiles.contains_key(name) {
        anyhow::bail!(
            "a profile named '{name}' already exists; change it with `meka profile set {name} <key> \
             <value>`"
        );
    }

    let account_name = match account_flag {
        Some(account) => account.to_string(),
        None => prompt_account(&existing)?,
    };
    let Some(account) = existing.accounts.get(&account_name) else {
        return Err(unknown_account(&account_name, existing.accounts.keys()));
    };
    // The backend decides which settings are worth asking about and which flags are inert, so it
    // is read before the prompts rather than left to fail at the first run.
    let backend = validate_backend(&account.backend)?;

    let model = match model_flag {
        // Refused here rather than left to the write door, whose remedy is `profile set` on a
        // profile this command has not created; at this door the remedy is the flag.
        Some(model) if config::require_model(name, Some(&model)).is_err() => {
            anyhow::bail!("`--model` cannot be empty")
        }
        Some(model) => model,
        None => {
            let default_model = default_model_for(backend);
            let input = prompt_line(&format!("Model name [{default_model}]: "))?;
            // Empty entry accepts the backend's default.
            if input.is_empty() {
                default_model.to_string()
            } else {
                input
            }
        }
    };

    let tuning = resolve_tuning(
        tuning_flags,
        backend,
        name,
        existing
            .session
            .as_ref()
            .and_then(|session| session.context_window),
        existing
            .thinking
            .as_ref()
            .and_then(|thinking| thinking.budget),
    )?;

    write_profile(
        name,
        &account_name,
        model.as_str(),
        &tuning,
        false,
        directories,
    )?;
    tracing::info!("added profile '{name}' on account '{account_name}'");
    Ok(())
}

/// The refusal `profile add` gives for a profile naming an account that is not configured, ahead
/// of its prompts; the door under the lock refuses in the bare words every surface shares.
fn unknown_account(
    account: &str,
    known: impl IntoIterator<Item = impl AsRef<str>>,
) -> anyhow::Error {
    anyhow::anyhow!(
        "{}; create it with `meka account add {account}`",
        meka_base::text::unknown_name("account", account, known)
    )
}

/// Ask which account a new profile bills. A sole account is offered as the default; several are
/// listed and one must be named.
fn prompt_account(config_file: &config::ConfigFile) -> anyhow::Result<String> {
    let names: Vec<&str> = config_file.accounts.keys().map(String::as_str).collect();
    match names.as_slice() {
        [] => anyhow::bail!("no accounts configured; create one with `meka account add <name>`"),
        [only] => {
            let input = prompt_line(&format!("Account [{only}]: "))?;
            Ok(if input.is_empty() {
                (*only).to_string()
            } else {
                input
            })
        }
        _ => {
            let input = prompt_line(&format!("Account ({}): ", names.join(", ")))?;
            if input.is_empty() {
                anyhow::bail!("an account is required; pass `--account <name>`");
            }
            Ok(input)
        }
    }
}

/// The model the `profile add` prompt offers on `backend`, which an empty entry takes: the one the
/// vendor's own agent client starts a paying subscriber on, under the id the backend's endpoint
/// knows it by. Read again at each parity check: the model Claude Code runs when none is chosen,
/// the first entry of Codex's bundled catalog, and the `defaultAgentModelId` of the roster the
/// Antigravity CLI is handed.
fn default_model_for(backend: config::Backend) -> &'static str {
    match backend {
        config::Backend::AnthropicMessages | config::Backend::ClaudeSubscription => {
            "claude-opus-5-6"
        }
        config::Backend::OpenAiChatCompletions
        | config::Backend::OpenAiResponses
        | config::Backend::ChatGptSubscription => "gpt-6.3-astra",
        config::Backend::GeminiInteractions => "gemini-4-neon",
        config::Backend::GoogleAiSubscription => "gemini-4-neon-high",
    }
}

/// The settings `meka profile set` will write, in [`config::ProfileConfig`]'s canonical order
/// minus `account`.
///
/// `account` is absent. Moving a profile to another account moves every session on it to another
/// credential and possibly another backend, silently, which is the one thing this command must not
/// be able to do; a new profile on that account is one command away.
pub(super) const SETTABLE_PROFILE_KEYS: &[&str] = &[
    "model",
    "fallbacks",
    "context_window",
    "max_output_tokens",
    "max_request_bytes",
    "effort",
    "vision",
    "deferred_tools",
    "thinking",
    "thinking_budget",
    "cache_control",
    "thinking_display",
    "encrypted_reasoning",
    "reasoning_summary",
    "cyber_access_program",
    "parameters",
];

/// [`SETTABLE_PROFILE_KEYS`] as a listing shows them: `parameters` by the spelling that sets a
/// field of it.
pub(super) fn settable_profile_keys_listing() -> String {
    SETTABLE_PROFILE_KEYS
        .iter()
        .map(|key| match *key {
            "parameters" => "parameters.<field>",
            key => key,
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// One `key`/`value` pair as typed at a shell, as the edit door takes it; `None` removes the key.
///
/// Each key parses the way the matching `profile add` flag does, `thinking` through the same
/// `ValueEnum` for the reason `resolve_tuning`'s prompt gives: a second hand-written match would
/// be a second thing to keep in step with the enum. What a value may be is the door's to decide,
/// where every surface meets the same answer; this only reads the shell's spelling of it.
fn parse_profile_change(key: &str, value: Option<&str>) -> anyhow::Result<ProfileChanges> {
    fn patch<T>(
        value: Option<&str>,
        parse: impl FnOnce(&str) -> anyhow::Result<T>,
    ) -> anyhow::Result<Patch<T>> {
        Ok(match value {
            None => Patch::Remove,
            Some(value) => Patch::Set(parse(value)?),
        })
    }
    let integer = |what: &str| {
        patch(value, |value| {
            value
                .parse::<u64>()
                .map_err(|_| anyhow::anyhow!("{what} must be a whole number, got '{value}'"))
        })
    };
    let boolean = |what: &str| {
        patch(value, |value| match value {
            "true" => Ok(true),
            "false" => Ok(false),
            other => anyhow::bail!("{what} must be true or false, got '{other}'"),
        })
    };
    let mut changes = ProfileChanges::default();
    if let Some(field) = key.strip_prefix("parameters.") {
        changes.parameters = ParametersChange::Field(
            parameter_field(field)?.to_string(),
            value
                .map(|value| parameter_from_literal(field, value))
                .transpose()?,
        );
        return Ok(changes);
    }
    match key {
        "model" => changes.model = patch(value, |value| Ok(value.to_string()))?,
        "parameters" => {
            if value.is_some() {
                anyhow::bail!(
                    "`parameters` is set one field at a time, as `parameters.<field> <value>`"
                );
            }
            changes.parameters = ParametersChange::Remove;
        }
        "fallbacks" => {
            changes.fallbacks = patch(value, |value| {
                let names = fallback_names(value);
                // The door refuses an empty list too; the remedy is this surface's to name.
                if names.is_empty() {
                    anyhow::bail!(
                        "fallbacks must name at least one profile, comma-separated; pass `--unset` \
                         to remove the setting"
                    );
                }
                Ok(names)
            })?;
        }
        "effort" => changes.effort = patch(value, |value| Ok(value.to_string()))?,
        "cyber_access_program" => {
            changes.cyber_access_program = patch(value, |value| Ok(value.to_string()))?;
        }
        "context_window" => changes.context_window = integer("context_window")?,
        "max_output_tokens" => changes.max_output_tokens = integer("max_output_tokens")?,
        "max_request_bytes" => changes.max_request_bytes = integer("max_request_bytes")?,
        "vision" => changes.vision = boolean("vision")?,
        "thinking_budget" => changes.thinking_budget = integer("thinking_budget")?,
        "cache_control" => changes.cache_control = boolean("cache_control")?,
        "encrypted_reasoning" => changes.encrypted_reasoning = boolean("encrypted_reasoning")?,
        "reasoning_summary" => changes.reasoning_summary = boolean("reasoning_summary")?,
        "deferred_tools" => {
            changes.deferred_tools = patch(value, |value| {
                value
                    .parse::<meka_base::config::DeferredTools>()
                    .map_err(anyhow::Error::msg)
            })?;
        }
        "thinking_display" => {
            changes.thinking_display = patch(value, |value| {
                value
                    .parse::<meka_base::config::ThinkingDisplay>()
                    .map_err(anyhow::Error::msg)
            })?;
        }
        "thinking" => {
            changes.thinking = patch(value, |value| {
                value
                    .parse::<meka_base::config::ThinkingMode>()
                    .map_err(anyhow::Error::msg)
            })?;
        }
        other => return Err(unsettable_key_refusal(other)),
    }
    Ok(changes)
}

/// The field `parameters.<field>` names: one top-level field of the request, since that is what a
/// parameter is. A dotted name would reach inside one, which is the value's to say.
fn parameter_field(field: &str) -> anyhow::Result<&str> {
    if field.trim().is_empty() {
        anyhow::bail!("`parameters.` needs a field name");
    }
    if let Some((outer, _)) = field.split_once('.') {
        anyhow::bail!(
            "`parameters.{field}` names a field inside `{outer}`; set `parameters.{outer}` whole, \
             as an inline table"
        );
    }
    Ok(field)
}

/// The `--parameter FIELD=VALUE` flags of `profile add`, each value a TOML literal.
fn parameter_flags(flags: &[String]) -> anyhow::Result<Vec<(String, toml_edit::Value)>> {
    flags
        .iter()
        .map(|flag| {
            let Some((field, value)) = flag
                .split_once('=')
                .filter(|(field, _)| !field.trim().is_empty())
            else {
                anyhow::bail!("`--parameter` takes FIELD=VALUE, got '{flag}'");
            };
            let field = parameter_field(field.trim())?;
            Ok((field.to_string(), parameter_from_literal(field, value)?))
        })
        .collect()
}

/// The names a `fallbacks` value on the command line carries: comma-separated, blanks dropped.
pub(crate) fn fallback_names(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .collect()
}

/// The refusal for a key `profile set` cannot write: one sentence, with the remedy where there
/// is one. The one spelling for the check ahead of parsing and the parser's own fall-through.
fn unsettable_key_refusal(key: &str) -> anyhow::Error {
    match key {
        // A user who typed it did not typo, and "settable: model, effort, ..." alone would read
        // as though Meka had forgotten it rather than declined it.
        "account" => anyhow::anyhow!(
            "`account` names the credential every session on the profile bills; add a profile on \
             the other account instead"
        ),
        "backend" | "base_url" | "oauth_token_url" | "client_id" | "device_id" => {
            anyhow::anyhow!("`{key}` is set on the account, under `[accounts.<name>]`")
        }
        _ => anyhow::anyhow!(
            "'{key}' is not a profile setting (settable: {})",
            settable_profile_keys_listing()
        ),
    }
}

/// Refuse a key this command will not write, naming the ones it will.
///
/// Asked before the value is looked at, so `--unset modle` is refused for the same reason and in
/// the same words as `set modle x`. Checking it inside the value branch instead would leave
/// `--unset` to accept any spelling and report success, having changed nothing.
fn ensure_settable_key(key: &str) -> anyhow::Result<()> {
    if SETTABLE_PROFILE_KEYS.contains(&key) || key.starts_with("parameters.") {
        return Ok(());
    }
    Err(unsettable_key_refusal(key))
}

/// `meka profile set <name> <key> <value>`, or `--unset` to drop the key.
fn run_set(
    name: &str,
    key: &str,
    value: Option<&str>,
    unset: bool,
    directories: &meka_base::paths::Directories,
) -> anyhow::Result<()> {
    ensure_settable_key(key)?;
    // Clap's `conflicts_with` rules out "both"; this is the other half, which it cannot express.
    let value = match (value, unset) {
        (Some(value), _) => Some(value),
        (None, true) => None,
        (None, false) => anyhow::bail!(
            "`meka profile set {name} {key}` needs a value, or `--unset` to remove the setting"
        ),
    };
    edit_profile(name, &parse_profile_change(key, value)?, false, directories)?;
    match value {
        Some(value) => tracing::info!("set {key} = {value} on profile '{name}'"),
        None => tracing::info!("cleared {key} on profile '{name}'"),
    }
    Ok(())
}

fn run_use(name: &str, directories: &meka_base::paths::Directories) -> anyhow::Result<()> {
    edit_profile(name, &ProfileChanges::default(), true, directories)?;
    tracing::info!("default profile set to '{name}'");
    Ok(())
}

/// The listing's columns: the name `--profile` and `/profile` take, the account and the model for
/// information, and the two facts.
const PROFILE_COLUMNS: [meka_base::text::Column; 6] = [
    meka_base::text::Column::content("Name"),
    meka_base::text::Column::capped("Account", meka_base::text::NAME_WIDTH),
    meka_base::text::Column::content("Backend"),
    meka_base::text::Column::remainder("Model"),
    meka_base::text::Column::capped("Fallbacks", meka_base::text::NAME_WIDTH),
    meka_base::text::Column::content("Default"),
];

fn run_list(
    format: crate::cli::OutputFormat,
    directories: &meka_base::paths::Directories,
) -> anyhow::Result<()> {
    let config_file = config::load_config_file_or_err(directories)?;
    let views = profile_views(&config_file);
    match format {
        crate::cli::OutputFormat::Json => crate::cli::write_json_listing("profiles", &views)?,
        crate::cli::OutputFormat::Plain if views.is_empty() => {
            meka_base::streams::write_stderr_line("No profiles.");
        }
        crate::cli::OutputFormat::Plain => {
            let rows: Vec<Vec<String>> = views
                .iter()
                .map(|view| {
                    vec![
                        view.name.clone(),
                        view.account.clone(),
                        view.backend.clone().unwrap_or_else(|| "-".to_string()),
                        view.model.clone().unwrap_or_else(|| "-".to_string()),
                        if view.fallbacks.is_empty() {
                            "-".to_string()
                        } else {
                            view.fallbacks.join(", ")
                        },
                        if view.default { "yes" } else { "no" }.to_string(),
                    ]
                })
                .collect();
            meka_host::render::write_stdout(meka_base::text::format_table(
                &PROFILE_COLUMNS,
                &rows,
            ))?;
        }
    }
    // After every branch, the empty one included: a `default_profile` naming nothing over zero
    // profiles is exactly the state worth reporting, and only this listing reports it.
    report_broken_profiles(&config_file);
    Ok(())
}

/// Every configured profile as either format prints it, the default marked by the selection rule a
/// run applies, so a sole profile with no `default_profile` is the default under both.
///
/// One list for both formats, so the marker cannot be computed one way for plain and another for
/// JSON. A profile on a missing account is listed without a backend and [`report_broken_profiles`]
/// says so on stderr.
fn profile_views(config_file: &config::ConfigFile) -> Vec<meka_runtime::view::ProfileView> {
    let (default_profile, _) = config::select_profile(
        config_file.default_profile.clone(),
        config::ProfileRequest::DefaultProfile,
        &config_file.profiles,
    );
    config_file
        .profiles
        .iter()
        .map(|(name, profile)| {
            meka_runtime::view::ProfileView::from_config(
                name,
                profile,
                &config_file.accounts,
                Some(name.as_str()) == default_profile.as_deref(),
            )
        })
        .collect()
}

/// Every state a listing can reveal and a run then fails on, said on stderr under either format.
fn report_broken_profiles(config_file: &config::ConfigFile) {
    let default = config_file.default_profile.as_deref();
    // A `default_profile` naming nothing renders as a table with `no` in every `Default` cell,
    // which is exactly what "no default set" looks like, and the next `meka` run then fails on
    // a setting the user believes is fine. This listing is where they come to check, so it is
    // where the discrepancy belongs.
    if let Some(default) = default
        && !config_file.profiles.contains_key(default)
    {
        let default = meka_base::text::sanitize_for_display(default);
        meka_base::streams::write_stderr_line("");
        meka_base::streams::write_stderr_line(format!(
            "`default_profile` names '{default}': {}",
            meka_base::text::unknown_name("profile", &default, config_file.profiles.keys())
        ));
        meka_host::render::render_hint("Point it at one with `meka profile use <name>`.");
    }
    // A profile whose account is gone is listed with `-` for its backend, and said aloud: it is the
    // state a hand-deleted `[accounts.<name>]` leaves, and every session on it refuses to run.
    for (name, profile) in &config_file.profiles {
        if !config_file.accounts.contains_key(&profile.account) {
            let name = meka_base::text::sanitize_for_display(name);
            let account = meka_base::text::sanitize_for_display(&profile.account);
            meka_base::streams::write_stderr_line("");
            meka_base::streams::write_stderr_line(format!(
                "Profile '{name}': {}",
                meka_base::text::unknown_name("account", &account, config_file.accounts.keys())
            ));
            meka_host::render::render_hint(&format!(
                "Create it with `meka account add {account}`."
            ));
        }
    }
    crate::cli::account::report_unknown_backends(config_file);
}

/// What declining the advanced step leaves in force, or `None` when the flags already pinned every
/// setting so there is no default left to report.
///
/// Only the still-unset ones are named: stating a default for something the flags set would
/// contradict the file this same command is about to write. Split out from the prompt so the
/// composition is testable without stdin: the prompt is the one part of `resolve_tuning` a test
/// cannot drive.
fn unset_defaults_summary(
    tuning: &ProfileTuning,
    backend: config::Backend,
    effective_window: u64,
) -> Option<String> {
    let mut defaults: Vec<String> = Vec::new();
    if backend.takes_thinking() && tuning.thinking.is_none() {
        defaults.push(format!(
            "thinking {}",
            meka_base::config::ThinkingMode::default().name()
        ));
    }
    if tuning.context_window.is_none() {
        defaults.push(format!("context window {effective_window}"));
    }
    if backend.reads_profile_key("effort") && tuning.effort.is_none() {
        defaults.push("the provider's own reasoning effort".to_string());
    }
    (!defaults.is_empty()).then(|| defaults.join(", "))
}

/// Whether the advanced step should ask for a thinking budget.
///
/// The one flag-only setting that is also prompted for, and only in the case that creates it. A
/// budget means nothing under `adaptive` (the default) or `off`, which send no `budget_tokens` at
/// all, so asking unconditionally would put a fourth question in front of every user to serve the
/// one who just answered "budgeted", and that user needs it now, because this is where the
/// `max_output_tokens` pairing starts to matter.
///
/// Split out from the prompt for the reason [`unset_defaults_summary`] is: the prompt itself is the
/// one part of [`resolve_tuning`] a test cannot drive, so the condition deciding whether it fires
/// has to be reachable on its own or it is guarded by nothing.
fn budget_is_worth_asking_about(thinking: Option<meka_base::config::ThinkingMode>) -> bool {
    thinking == Some(meka_base::config::ThinkingMode::Budgeted)
}

/// The `profile add` flag that states `key`: its own name, singular for the two that repeat.
fn add_flag(key: &str) -> String {
    match key {
        "fallbacks" => "--fallback".to_string(),
        "parameters" => "--parameter".to_string(),
        key => format!("--{}", key.replace('_', "-")),
    }
}

/// Fill in whatever the flags didn't set, offering one opt-in prompt rather than three
/// unconditional ones. Declining leaves every unset knob out of the profile, and says which
/// defaults that implies, because these are settings Meka never infers: nothing else will tell the
/// user they exist.
fn resolve_tuning(
    flags: ProfileTuning,
    backend: config::Backend,
    profile_name: &str,
    session_window: Option<u64>,
    global_budget: Option<u64>,
) -> anyhow::Result<ProfileTuning> {
    // What an unset profile would actually budget against: `[session].context_window` if the user
    // already set one, else the built-in default. Showing the constant unconditionally would state
    // a window the run is not going to use.
    let effective_window = session_window.unwrap_or(meka_base::config::DEFAULT_CONTEXT_WINDOW);
    // The same question one field over: a budget prompt showing the built-in constant while the
    // profile falls back to `[thinking].budget` would make pressing Enter to "accept the default"
    // produce a different number from typing the one on screen.
    let effective_budget =
        global_budget.unwrap_or(meka_base::config::DEFAULT_THINKING_BUDGET_TOKENS);
    // `thinking` is an Anthropic Messages request field, so an OpenAI profile is neither asked
    // about it nor told what it defaults to: writing the key there would produce a setting that
    // reads plausibly and does nothing.
    let takes_thinking = backend.takes_thinking();
    // `effort` the same way: a `google-ai-subscription` model id carries its tier, so that profile
    // is neither asked for one nor told what an unset one defaults to.
    let takes_effort = backend.reads_profile_key("effort");
    // Refused ahead of any prompt, as the door refuses the keys over HTTP: a flag the backend never
    // sends would be written as a setting that reads plausibly and does nothing. Asked of the keys
    // the door itself will check, so no flag is missed.
    let inert: Vec<String> = flags
        .stated_keys()
        .into_iter()
        .filter(|key| !backend.reads_profile_key(key))
        .map(add_flag)
        .collect();
    if !inert.is_empty() {
        anyhow::bail!(
            "a '{backend}' account never sends {}; nothing was written",
            inert.join(", ")
        );
    }
    // A field the backend writes itself, or a value no request can carry, refused before the
    // prompts too, in the words the write would use; a `native` the backend has no mechanism for
    // the same way.
    refuse_unsendable_parameters(backend, &flags.parameters)
        .map_err(|error| anyhow::anyhow!("profile '{profile_name}': {error}"))?;
    if let Some(refusal) = flags
        .deferred_tools
        .and_then(|setting| setting.refusal_on(backend))
    {
        anyhow::bail!("profile '{profile_name}': {refusal}");
    }
    let complete = flags.context_window.is_some()
        && (!takes_effort || flags.effort.is_some())
        && (!takes_thinking || flags.thinking.is_some());
    if complete {
        return Ok(flags);
    }
    if !prompt_yes_no("Configure advanced settings? [y/N]: ")? {
        if let Some(defaults) = unset_defaults_summary(&flags, backend, effective_window) {
            meka_base::streams::write_stderr_line(format!(
                "Using defaults: {defaults}; change one with `meka profile set {profile_name} \
                 <key> <value>`."
            ));
        }
        return Ok(flags);
    }

    let thinking = match flags.thinking {
        Some(mode) => Some(mode),
        None if !takes_thinking => None,
        None => {
            let input = prompt_line("  Thinking mode (adaptive, budgeted, off) [adaptive]: ")?;
            match input.as_str() {
                "" => None,
                // Parsed through the enum's own `FromStr` rather than a fourth hand-written match,
                // so this prompt accepts exactly what `--thinking` accepts.
                other => Some(
                    other
                        .parse::<meka_base::config::ThinkingMode>()
                        .map_err(anyhow::Error::msg)?,
                ),
            }
        }
    };

    let context_window =
        match flags.context_window {
            Some(window) => Some(window),
            None => {
                let input = prompt_line(&format!(
                    "  Context window in tokens [{effective_window}]: "
                ))?;
                match input.as_str() {
                    "" => None,
                    other => Some(other.parse::<u64>().map_err(|_| {
                        anyhow::anyhow!("'{other}' is not a whole number of tokens")
                    })?),
                }
            }
        };

    let effort = match flags.effort {
        Some(effort) => Some(effort),
        None if !takes_effort => None,
        None => {
            let input = prompt_line("  Reasoning effort (empty for the provider's default): ")?;
            (!input.is_empty()).then_some(input)
        }
    };

    let thinking_budget =
        match flags.thinking_budget {
            Some(budget) => Some(budget),
            None if budget_is_worth_asking_about(thinking) => {
                let input = prompt_line(&format!(
                    "  Thinking budget in tokens [{effective_budget}]: "
                ))?;
                match input.as_str() {
                    "" => None,
                    other => Some(other.parse::<u64>().map_err(|_| {
                        anyhow::anyhow!("'{other}' is not a whole number of tokens")
                    })?),
                }
            }
            None => None,
        };

    Ok(ProfileTuning {
        thinking,
        context_window,
        effort,
        thinking_budget,
        // Flag-only, so they pass through whatever the caller set. Prompting for them would make
        // the advanced step twice as long for settings that are stated far less often.
        fallbacks: flags.fallbacks,
        vision: flags.vision,
        max_output_tokens: flags.max_output_tokens,
        thinking_display: flags.thinking_display,
        max_request_bytes: flags.max_request_bytes,
        cache_control: flags.cache_control,
        deferred_tools: flags.deferred_tools,
        encrypted_reasoning: flags.encrypted_reasoning,
        reasoning_summary: flags.reasoning_summary,
        cyber_access_program: flags.cyber_access_program,
        parameters: flags.parameters,
    })
}

#[cfg(test)]
mod tests;
