//! `meka skill`: list, get, show, add, remove. Parseable data goes to stdout and lifecycle and
//! diagnostics go through `tracing`, as in [`crate::cli::mcp`].

use std::{borrow::Cow, collections::BTreeMap, path::Path};

use meka_base::{
    config::ResolvedConfig,
    error::{MekaError, Result},
    skills,
};

/// Ceiling on the author column: attribution is free text from a file Meka may not have written,
/// shown for information.
const AUTHOR_TRUNCATE: usize = 20;

/// Ceiling on the `--paths` column. The flag answers which root a skill lives in, which the root
/// and the leaf say between them; `get` has the whole path. Chosen with [`AUTHOR_TRUNCATE`] so a
/// row with an ordinary name still leaves the description its floor.
const PATH_TRUNCATE: usize = 32;

/// Argument bag for [`run_add`]. Borrowed so callers don't have to clone every field out of the
/// clap-derived `cli::SkillAction::Add` variant.
pub(crate) struct AddArgs<'a> {
    pub(crate) name: &'a str,
    pub(crate) description: Option<&'a str>,
    pub(crate) priority: Option<u8>,
    /// Raw `key=value` strings from `--metadata`, parsed by [`parse_metadata`].
    pub(crate) metadata: &'a [String],
    pub(crate) from_file: Option<&'a Path>,
    pub(crate) force: bool,
    pub(crate) edit: bool,
}

/// `meka skill list`: a column table of every installed skill, or under `--format json` the
/// palette as `{"skills": [...]}`. The empty table is a status note on stderr, not data, so a
/// caller piping it gets a clean empty stdout.
pub(crate) fn list(
    roots: &[std::path::PathBuf],
    paths: bool,
    format: crate::cli::OutputFormat,
    stream: crate::render::Stream,
    directories: &meka_base::paths::Directories,
) -> Result<()> {
    let skills = skills::discover_skills_in_roots(roots);
    let native_root = directories.skills_dir();
    if format == crate::cli::OutputFormat::Json {
        let views: Vec<crate::view::InstalledSkillView> = skills
            .skills
            .iter()
            .map(|skill| crate::view::InstalledSkillView::new(skill, native_root.as_deref()))
            .collect();
        crate::cli::write_json_listing("skills", &views)?;
        return Ok(());
    }
    print_list(&skills.skills, native_root.as_deref(), paths, stream)?;
    Ok(())
}

/// Render the table.
///
/// The column set is *fixed*, not adaptive: this goes to stdout so it can be piped, and a column
/// that appeared only when the store happened to contain a foreign skill would silently change the
/// field offsets a script reads. `External` is therefore always present and always `yes` or `no`,
/// even in the common case where every row says `no`.
///
/// `native_root` is Meka's own store, the only directory anything writes to. A skill from anywhere
/// else came from `[skills] additional_directories`, which is what `External` reports; `paths`
/// answers the question that raises, by naming where each one actually is.
///
/// Nothing else about a skill belongs here. `license`, `compatibility`, `allowed-tools`, `version`
/// and arbitrary `metadata` keys are per-skill detail, which is what `meka skill get` is for; a
/// column apiece would be mostly empty and would push `Description` off the screen.
fn print_list(
    skills: &[skills::Skill],
    native_root: Option<&Path>,
    paths: bool,
    stream: crate::render::Stream,
) -> Result<()> {
    if skills.is_empty() {
        meka_base::streams::write_stderr_line("No skills.");
        return Ok(());
    }
    stream.write(render_list(skills, native_root, paths))?;
    Ok(())
}

/// The table as text. Split from [`print_list`] only so a test can assert on the bytes a user
/// sees without capturing stdout; nothing else may call it, or the two would drift and the test
/// would be checking a copy of the layout rather than the layout.
fn render_list(skills: &[skills::Skill], native_root: Option<&Path>, paths: bool) -> String {
    let mut columns = vec![
        meka_base::text::Column::content("Name"),
        meka_base::text::Column::capped("Author", AUTHOR_TRUNCATE),
        meka_base::text::Column::content("Priority"),
        meka_base::text::Column::content("External"),
    ];
    if paths {
        columns.push(meka_base::text::Column::capped("Path", PATH_TRUNCATE).elided());
    }
    columns.push(meka_base::text::Column::remainder("Description"));

    let rows: Vec<Vec<String>> = skills
        .iter()
        .map(|skill| {
            let external = native_root.is_none_or(|native| skill.root != native);
            let mut row = vec![
                skill.name.clone(),
                display_metadata(skill.author().as_deref()),
                skill.priority.to_string(),
                if external { "yes" } else { "no" }.to_string(),
            ];
            if paths {
                row.push(display_path(&skill.source_dir));
            }
            row.push(meka_base::text::prose_cell(
                &meka_base::memory::render_description_for_model(&skill.description),
            ));
            row
        })
        .collect();

    meka_base::text::format_table(&columns, &rows)
}

/// `meka skill get <name>`: the frontmatter as `key: value` lines.
///
/// Every key the file carries, not only the ones Meka models: the unmodeled ones are preserved
/// across a rewrite, and this is the command that shows they were.
pub(crate) fn run_get(
    name: &str,
    roots: &[std::path::PathBuf],
    format: crate::cli::OutputFormat,
) -> Result<()> {
    let skill = skills::require_skill(name, roots).map_err(MekaError::Usage)?;
    if format == crate::cli::OutputFormat::Json {
        crate::cli::write_json(&crate::view::InstalledSkillDetail::new(&skill, None))?;
        return Ok(());
    }
    let body_bytes = std::fs::metadata(&skill.body_path)
        .map(|m| m.len())
        .unwrap_or(0);
    crate::render::write_stdout(meka_base::text::format_fields(&get_fields(
        &skill, body_bytes,
    )))?;
    Ok(())
}

/// The `label: value` lines of [`run_get`], separated from printing so the namespacing can be
/// asserted.
fn get_fields(skill: &skills::Skill, body_bytes: u64) -> Vec<(Cow<'static, str>, String)> {
    let mut fields: Vec<(Cow<'static, str>, String)> = vec![
        ("name".into(), skill.name.clone()),
        // Sanitized like every other cell: a directory name is chosen by whoever put the skill on
        // disk and can carry a newline or an escape, and this line goes straight to a terminal.
        ("source_dir".into(), display_path(&skill.source_dir)),
        ("body_path".into(), display_path(&skill.body_path)),
        (
            "description".into(),
            meka_base::memory::render_description_for_model(&skill.description),
        ),
        ("priority".into(), skill.priority.to_string()),
        ("license".into(), optional(skill.license.as_deref())),
        (
            "compatibility".into(),
            optional(skill.compatibility.as_deref()),
        ),
        (
            "allowed-tools".into(),
            optional(skill.allowed_tools.as_deref()),
        ),
    ];
    // Both halves sanitized: a key is arbitrary YAML text from a file Meka may not have written,
    // and an escape or a newline in one reaches the terminal or fakes an extra output line.
    let sanitized = |value: &yaml_serde::Value| {
        meka_base::entry::sanitize_stored_description(&skills::yaml_value_to_string(value))
    };
    match skill.metadata_map() {
        Some(map) => {
            for (key, value) in map {
                fields.push((
                    format!("metadata.{}", sanitized(key)).into(),
                    sanitized(value),
                ));
            }
        }
        // Whatever the file put there instead. Shown rather than skipped: Meka keeps it verbatim
        // across a rewrite, so a command that hid it would hide the thing being preserved.
        None => {
            if let Some(value) = skill.metadata.as_ref() {
                fields.push(("metadata".into(), sanitized(value)));
            }
        }
    }
    // Namespaced, like the `metadata.` lines above, rather than bare `key: value`. A frontmatter
    // key is chosen by whoever wrote the file, so a bare replay collided with the modeled lines: a
    // skill carrying a top-level `priority: 3` printed `priority` twice with two values, and a
    // hostile one could add a second `source_dir:` or `body:` line contradicting the real one. This
    // is stdout, which the project treats as parseable data.
    for (key, value) in &skill.extra {
        fields.push((format!("extra.{}", sanitized(key)).into(), sanitized(value)));
    }
    fields.push((
        "body".into(),
        meka_base::text::format_size(usize::try_from(body_bytes).unwrap_or(usize::MAX)),
    ));
    fields
}

/// `meka skill show <name>`: print the body as the agent receives it, i.e. the base-directory
/// header followed by the body verbatim.
pub(crate) async fn run_show(
    name: &str,
    roots: &[std::path::PathBuf],
    format: crate::cli::OutputFormat,
    directories: &meka_base::paths::Directories,
) -> Result<()> {
    let skill = skills::require_skill(name, roots).map_err(MekaError::Usage)?;
    let body = skills::load_skill_body(&skill, directories.skills_dir().as_deref())
        .await
        .map_err(|error| MekaError::io(format!("failed to load skill body: {error}")))?;
    if format == crate::cli::OutputFormat::Json {
        crate::cli::write_json(&crate::view::InstalledSkillDetail::new(&skill, Some(body)))?;
        return Ok(());
    }
    crate::render::write_stdout(&body)?;
    Ok(())
}

/// `meka skill add <name> [flags]`: scaffold a new skill directory. Everything `meka skill add` can
/// refuse, run before anything is destroyed.
///
/// A *function*, not a comment marking a region: a refusal placed below the delete leaves `--force`
/// having deleted a skill it then declines to replace. A new refusal added to `run_add` has nowhere
/// to go but here, and everything here returns before the caller touches the filesystem.
///
/// Returns the directory to write and the bytes to put in it.
fn prepare_add(
    args: &AddArgs<'_>,
    roots: &[std::path::PathBuf],
    directories: &meka_base::paths::Directories,
) -> Result<(std::path::PathBuf, String)> {
    skills::validate_skill_name(args.name).map_err(MekaError::Usage)?;

    // Resolved once and joined from, so there is one answer for a missing config directory.
    let native_root = directories
        .skills_dir()
        .ok_or_else(|| MekaError::io("failed to determine the config directory".to_string()))?;
    let dir = native_root.join(args.name);

    // The same refusal the agent tools and `PUT /v1/skills` apply, from the same function: a copy
    // that compared against the *loaded* skills would let a broken `SKILL.md` in a read-only root
    // be shadowed without a word.
    if let Some(refusal) = skills::refuse_foreign_write(
        &skills::discover_skills_in_roots(roots),
        args.name,
        &native_root,
    ) {
        return Err(MekaError::Usage(refusal.where_it_lives()));
    }

    if dir.exists() && !args.force {
        return Err(MekaError::Usage(format!(
            "skill '{}' already exists at {}; pass `--force` to overwrite",
            args.name,
            dir.display()
        )));
    }

    // On a case-insensitive filesystem `Deploy` and `deploy` are one directory, so creating the
    // second silently edits the first; on a case-sensitive one they are two skills the model cannot
    // tell apart in its index. `check_case_collision` ignores an exact match, so this does not fire
    // on the `--force` replace of the same name.
    if let Ok(entries) = std::fs::read_dir(&native_root) {
        let names: Vec<String> = entries
            .flatten()
            .filter(|entry| entry.path().is_dir())
            .filter_map(|entry| entry.file_name().to_str().map(str::to_string))
            .collect();
        meka_base::entry::check_case_collision(
            args.name,
            names.iter().map(String::as_str),
            "skill",
        )
        .map_err(MekaError::Usage)?;
    }

    // `remove_dir_all` does not follow a link, so a symlinked entry would lose the link and keep
    // whatever it pointed at. `delete_skill` and `write_skill` refuse this too, so `--force` cannot
    // quietly destroy an artifact the user planted deliberately.
    meka_base::fs::reject_symlinked_path(&dir, "skill").map_err(MekaError::Usage)?;

    let body = build_skill_body(args)?;
    let parsed =
        skills::parse_skill_definition(args.name, &native_root, &dir, &dir.join("SKILL.md"), &body)
            .map_err(|error| {
                MekaError::Usage(format!(
                    "refusing to write a skill that would not parse back: {error}"
                ))
            })?;

    // The rule `write_skill` applies, which this path does not go through: it renders its own bytes
    // and writes them directly, so it inherits none of that function's guards. Without the cap this
    // door would author a skill the reference validator rejects the moment it exists, and that
    // `skill_write` and `PUT /v1/skills` would have refused. Measured raw, like the validator does.
    if parsed.conformance.description_chars > skills::MAX_DESCRIPTION_CHARS {
        return Err(MekaError::Usage(format!(
            "description is {} characters; the Agent Skills spec allows at most {}",
            parsed.conformance.description_chars,
            skills::MAX_DESCRIPTION_CHARS
        )));
    }
    // `name` is required by the spec, and every *other* write door renders `name:` from the
    // directory. This one copies bytes, and Meka reads identity from the directory, so nothing
    // else would miss the key. A mismatched `name` is `parse_skill_definition`'s to refuse, above.
    //
    // Deliberately narrow: a key the spec does not define, such as a Claude Code `when_to_use`, is
    // preserved on purpose, and a missing required field is not that.
    if !parsed.conformance.declares_name {
        return Err(MekaError::Usage(format!(
            "{} declares no `name`, which the Agent Skills spec requires; add `name: {}` to its \
             frontmatter",
            args.from_file
                .map(display_path)
                .unwrap_or_else(|| "the file".to_string()),
            args.name
        )));
    }

    Ok((dir, body))
}

/// `meka skill add <name> [flags]`: scaffold a new skill directory.
pub(crate) async fn run_add(
    args: AddArgs<'_>,
    roots: &[std::path::PathBuf],
    directories: &meka_base::paths::Directories,
) -> Result<()> {
    let (dir, body) = prepare_add(&args, roots, directories)?;

    // ---- nothing above this line has changed the filesystem ----

    // The store lock `write_skill` takes, which this path does not go through: it renders its own
    // bytes and writes them directly, so it inherited none of that function's guards.
    let native_root = roots.first().cloned().unwrap_or_else(|| dir.clone());
    let _store_lock = meka_base::fs::lock_store(&native_root)
        .map_err(|error| MekaError::io(format!("failed to lock the skill store: {error}")))?;

    let skill_md = dir.join("SKILL.md");
    // The replacement lands *first*, and the old bundled files are cleared afterwards.
    //
    // Not `remove_dir_all` and then write, which is a destructive step with no guarantee anything
    // follows it. A skill directory holding a read-only subdirectory (an ordinary shape for
    // vendored data) has its `SKILL.md` unlinked and then the removal fails partway, leaving
    // nothing written, nothing to roll back to, and an error reading "failed to remove" as though
    // nothing had happened.
    //
    // `write_file_atomic` creates the parents, so no separate `create_dir_all` is needed; and
    // because it publishes by rename, the directory never holds a partial `SKILL.md`.
    meka_base::fs::write_file_atomic(&skill_md, &body).map_err(|error| {
        MekaError::io(format!("failed to write {}: {}", skill_md.display(), error))
    })?;

    // `--force` on a name that exists replaces the *skill*, bundled files included, which is what
    // the docs say. Failing to clear one is a warning rather than a lost skill: the procedure the
    // user asked for is already on disk, and a leftover script beside it is a smaller problem than
    // no skill at all.
    let mut kept: Vec<String> = Vec::new();
    if let Ok(mut entries) = tokio::fs::read_dir(&dir).await {
        while let Ok(Some(entry)) = entries.next_entry().await {
            if entry.file_name() == "SKILL.md" {
                continue;
            }
            let path = entry.path();
            let removed = match entry.file_type().await {
                // Not `remove_dir_all` on a symlinked directory: that would follow nothing but
                // would still take the link, where `remove_file` is what a link wants.
                Ok(file_type) if file_type.is_dir() => tokio::fs::remove_dir_all(&path).await,
                _ => tokio::fs::remove_file(&path).await,
            };
            if let Err(error) = removed {
                tracing::warn!("failed to remove {path}: {error}", path = path.display());
                kept.push(entry.file_name().to_string_lossy().into_owned());
            }
        }
    }
    if !kept.is_empty() {
        // Printed, not logged: the user asked for a replacement and did not entirely get one, and
        // the exit code says success.
        kept.sort();
        crate::render::render_hint(&format!(
            "The skill was written; removing {} from the previous version failed.",
            kept.join(", ")
        ));
    }

    tracing::info!("created skill '{name}'", name = args.name);
    // Held rather than propagated: the path is the answer, but `--edit` is the rest of the command,
    // and a stdout that went away must not decide whether the editor opens.
    let written = crate::render::write_stdout_line(skill_md.display());

    // Released before the editor runs. The lock exists to protect the *write*, which is finished;
    // holding it across an interactive session blocked every other `meka skill` write in every
    // other process for as long as the editor stayed open, and made a concurrent `PUT /v1/skills`
    // wait 16 seconds. `lock_store`'s own justification for blocking rather than failing is that
    // "the contended window is one small file write", which is only true if this drop happens.
    drop(_store_lock);

    if args.edit {
        // Through the shared builder, which splits `$EDITOR` on whitespace: `code --wait` is an
        // ordinary setting, and passing the whole string as a program name looks for a binary
        // literally called that.
        if let Some(mut command) = meka_base::entry::editor_command(&skill_md) {
            let status = command
                .status()
                .map_err(|error| MekaError::io(format!("failed to launch your editor: {error}")))?;
            if !status.success() {
                tracing::warn!("your editor exited with {status}");
            }
        } else {
            tracing::warn!("ignoring `--edit`: neither `$VISUAL` nor `$EDITOR` is set");
        }
    }

    written?;
    Ok(())
}

fn build_skill_body(args: &AddArgs<'_>) -> Result<String> {
    if let Some(path) = args.from_file {
        // `--from-file` copies the file byte for byte, so every field that would go into rendered
        // frontmatter is refused rather than accepted and dropped. Silently ignoring `--priority`
        // here would leave the skill at the default with no indication the flag did nothing.
        if args.description.is_some() {
            return Err(MekaError::Usage(
                "`--from-file` cannot be combined with `--description`".to_string(),
            ));
        }
        for (flag, given) in [
            ("--priority", args.priority.is_some()),
            ("--metadata", !args.metadata.is_empty()),
        ] {
            if given {
                return Err(MekaError::Usage(format!(
                    "`--from-file` cannot be combined with `{flag}`; set the key in the file"
                )));
            }
        }
        let content = std::fs::read_to_string(path).map_err(|error| {
            MekaError::io(format!("failed to read {}: {}", path.display(), error))
        })?;
        Ok(content)
    } else {
        let description = args.description.ok_or_else(|| {
            MekaError::Usage("`--description` is required without `--from-file`".to_string())
        })?;
        let priority = args.priority.unwrap_or(meka_base::entry::DEFAULT_PRIORITY);
        if priority > meka_base::entry::MAX_PRIORITY {
            return Err(MekaError::Usage(format!(
                "`--priority` must be between {} and {}",
                meka_base::entry::MIN_PRIORITY,
                meka_base::entry::MAX_PRIORITY
            )));
        }
        Ok(skills::render_template(
            args.name,
            description,
            priority,
            parse_metadata(args.metadata)?,
        ))
    }
}

/// `meka skill remove <name>`: delete the skill directory. No prompt; matches `meka mcp remove`'s
/// convention.
pub(crate) async fn run_remove(
    name: &str,
    roots: &[std::path::PathBuf],
    directories: &meka_base::paths::Directories,
) -> Result<()> {
    // Lookup rules, not write rules. A name the spec refuses is skipped rather than listed, but
    // the startup warning names it, and a remove that refused it would leave `rm -rf` as the only
    // way out.
    skills::validate_addressable_name(name).map_err(MekaError::Usage)?;

    let native_root = directories
        .skills_dir()
        .ok_or_else(|| MekaError::io("failed to determine the config directory".to_string()))?;
    // The same refusal every other delete door gives, from the same function. Without it this is
    // the one command that answers "not found" for a skill `meka skill list` just showed.
    if let Some(refusal) =
        skills::refuse_foreign_delete(&skills::discover_skills_in_roots(roots), name, &native_root)
    {
        return Err(MekaError::Usage(refusal.where_it_lives()));
    }
    let dir = native_root.join(name);
    if !dir.exists() {
        return Err(MekaError::Usage(format!(
            "no skill named '{}' in {}",
            name,
            dir.display()
        )));
    }
    // The refusal `delete_skill` gives: `remove_dir_all` does not follow the link, so removing it
    // loses the link and keeps whatever it pointed at, and reporting that as a deleted skill is a
    // lie about what happened.
    meka_base::fs::reject_symlinked_path(&dir, "skill").map_err(MekaError::Usage)?;
    // The store lock, taken explicitly because this door does not go through `delete_skill`, the
    // way `run_add` takes it for not going through `write_skill`. Without it this could
    // `remove_dir_all` a skill directory while `skill_write` or `PUT /v1/skills` is composing and
    // renaming `SKILL.md` inside it.
    let root = native_root.clone();
    let target = dir.clone();
    tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        let _store_lock = meka_base::fs::lock_store(&root)?;
        std::fs::remove_dir_all(&target)
    })
    .await
    .map_err(|error| MekaError::io(format!("failed to run the removal: {error}")))?
    .map_err(|error| MekaError::io(format!("failed to remove {}: {}", dir.display(), error)))?;
    tracing::info!("removed skill '{name}'");
    Ok(())
}

/// Parse repeated `--metadata key=value` arguments into the frontmatter's `metadata` map.
///
/// One flag rather than one per key, because the spec's `metadata` is an open map: a flag per key
/// would need a new flag every time the ecosystem settles on another convention, and could never
/// express the client-specific keys the field exists for.
///
/// Splits on the *first* `=`, so a value may contain more of them.
fn parse_metadata(pairs: &[String]) -> Result<BTreeMap<String, String>> {
    let mut metadata = BTreeMap::new();
    for pair in pairs {
        let Some((key, value)) = pair.split_once('=') else {
            return Err(MekaError::Usage(format!(
                "`--metadata` takes KEY=VALUE, got '{pair}'"
            )));
        };
        let key = key.trim();
        if key.is_empty() {
            return Err(MekaError::Usage(format!(
                "`--metadata` entry '{pair}' has an empty key"
            )));
        }
        metadata.insert(key.to_string(), value.to_string());
    }
    Ok(metadata)
}

/// A metadata value for a table cell: sanitized, since these come from a file Meka may not have
/// written and land straight in a terminal, with `-` for absent so the column stays aligned.
fn display_metadata(value: Option<&str>) -> String {
    value.map_or_else(
        || "-".to_string(),
        meka_base::entry::sanitize_stored_description,
    )
}

/// A filesystem path for display: the same sanitization every other cell gets.
///
/// A path is not Meka's own text. Its leaf is a directory name chosen by whoever installed the
/// skill, so it can carry a newline, a terminal escape or a bidi override, and both callers write
/// it straight to a terminal, one of them into a column table.
fn display_path(path: &Path) -> String {
    meka_base::entry::sanitize_stored_description(&path.display().to_string())
}

/// A `key: value` line's value, naming the absent case rather than printing an empty string.
fn optional(value: Option<&str>) -> String {
    value.map_or_else(
        || "(unset)".to_string(),
        meka_base::entry::sanitize_stored_description,
    )
}

pub(crate) async fn run_skill_subcommand(
    action: &crate::cli::SkillAction,
    cli_args: &crate::cli::Cli,
    environment: &meka_base::config::Environment,
    directories: &meka_base::paths::Directories,
) -> anyhow::Result<()> {
    // Resolved rather than defaulted: `[skills] additional_directories` decides which roots these
    // read, and a handler that ignored it would report a store the running agent does not have.
    let config = ResolvedConfig::resolve(cli_args.overrides(), environment, directories);
    config.require_readable_config()?;
    let roots = config.skill_roots();
    match action {
        crate::cli::SkillAction::List { paths, format } => crate::cli::skills::list(
            &roots,
            *paths,
            *format,
            crate::render::Stream::Stdout,
            &config.directories,
        )?,
        crate::cli::SkillAction::Get { name, format } => {
            crate::cli::skills::run_get(name, &roots, *format)?
        }
        crate::cli::SkillAction::Show { name, format } => {
            crate::cli::skills::run_show(name, &roots, *format, &config.directories).await?
        }
        crate::cli::SkillAction::Add {
            name,
            description,
            priority,
            metadata,
            from_file,
            force,
            edit,
        } => {
            crate::cli::skills::run_add(
                crate::cli::skills::AddArgs {
                    name,
                    description: description.as_deref(),
                    priority: *priority,
                    metadata,
                    from_file: from_file.as_deref(),
                    force: *force,
                    edit: *edit,
                },
                &roots,
                &config.directories,
            )
            .await?
        }
        crate::cli::SkillAction::Remove { name } => {
            crate::cli::skills::run_remove(name, &roots, &config.directories).await?
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
