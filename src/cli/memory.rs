//! Handlers for the `meka memory <subcommand>` CLI: list, get, show, add, edit, remove, export.
//! Mirrors [`crate::cli::skills`]: parseable data goes to stdout (the user ran the command to get
//! it), lifecycle and diagnostics go through `tracing`.

use std::path::{Path, PathBuf};

use meka_base::{
    error::{MekaError, Result},
    memory,
};
use meka_store::{
    Store,
    memory::{MemoryFilter, MemoryStore, MemoryView, WriteRequest},
};

/// Ceiling on the tags column, shown for information; `get` lists them all.
const TAGS_TRUNCATE: usize = 24;

/// The listing's columns: the name `get`, `show` and `remove` take, the project once the store
/// has one, three facts, and the description spending the rest. The project column is withheld
/// until a project exists, since a column of dashes says nothing on an installation that never
/// defined one.
fn memory_columns(with_project: bool) -> Vec<meka_base::text::Column> {
    let mut columns = vec![meka_base::text::Column::content("Name")];
    if with_project {
        columns.push(meka_base::text::Column::capped(
            "Project",
            meka_base::text::NAME_WIDTH,
        ));
    }
    columns.extend([
        meka_base::text::Column::content("Priority"),
        meka_base::text::Column::content("Load"),
        meka_base::text::Column::content("Recorded"),
        meka_base::text::Column::capped("Tags", TAGS_TRUNCATE),
        meka_base::text::Column::remainder("Description"),
    ]);
    columns
}

/// Argument bag for [`run_add`], borrowed so callers don't clone every field out of the
/// clap-derived `cli::MemoryAction::Add` variant.
pub(crate) struct AddArgs<'a> {
    pub(crate) name: &'a str,
    pub(crate) description: &'a str,
    pub(crate) priority: Option<u8>,
    pub(crate) tags: &'a [String],
    pub(crate) body: Option<&'a str>,
    pub(crate) from_file: Option<&'a Path>,
    pub(crate) load: Option<memory::Load>,
    pub(crate) references: &'a [String],
    pub(crate) source: Option<&'a str>,
    /// `Some("")` clears the expiry, as the tool's `expires: ""` does.
    pub(crate) expires: Option<&'a str>,
    pub(crate) verified: bool,
    pub(crate) force: bool,
    /// `--project`: the tier to file the memory in, `Some("")` for the global tier; `None` keeps
    /// an existing memory's tier and files a new one as global.
    pub(crate) project: Option<&'a str>,
}

/// `meka memory list` under a chosen format and stream: a table of the memories the filter
/// selects, every one of them by default, in index order; or under `--format json`
/// `{"memories": [...]}`, the shape `GET /v1/memories` answers with.
pub(crate) async fn list(
    store: &MemoryStore,
    filter: &MemoryFilter,
    format: crate::cli::OutputFormat,
    stream: crate::render::Stream,
    with_project: bool,
) -> Result<()> {
    let index = store.list(filter).await?;
    if format == crate::cli::OutputFormat::Json {
        let views: Vec<crate::view::MemoryDetail> = index
            .iter()
            .map(|memory| crate::view::MemoryDetail::new(memory, None))
            .collect();
        crate::cli::write_json_listing("memories", &views)?;
        return Ok(());
    }
    if index.is_empty() {
        meka_base::streams::write_stderr_line("No memories.");
        return Ok(());
    }

    let now = std::time::SystemTime::now();
    let rows: Vec<Vec<String>> = index
        .iter()
        .map(|entry| {
            let mut row = vec![entry.name.clone()];
            if with_project {
                row.push(if entry.project.is_empty() {
                    "-".to_string()
                } else {
                    entry.project.clone()
                });
            }
            row.extend([
                entry.priority.to_string(),
                entry.load.to_string(),
                memory::render_age(entry.created_at, now),
                entry.tags.join(","),
                meka_base::text::prose_cell(&memory::render_description_for_model(
                    &entry.description,
                )),
            ]);
            row
        })
        .collect();

    stream.write(meka_base::text::format_table(
        &memory_columns(with_project),
        &rows,
    ))?;

    Ok(())
}

/// `meka memory get <name>`: the stored fields as `key: value` lines, or as one object.
pub(crate) async fn run_get(
    store: &MemoryStore,
    name: &str,
    project: Option<&str>,
    format: crate::cli::OutputFormat,
) -> Result<()> {
    let entry = require_memory(store, name, &MemoryView::for_operator(project)).await?;
    let referenced_by: Vec<String> = store
        .referenced_by(&entry.name, &MemoryView::citing(&entry.project))
        .await?
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    if format == crate::cli::OutputFormat::Json {
        let mut detail = crate::view::MemoryDetail::new(&entry, None);
        detail.referenced_by = Some(referenced_by);
        crate::cli::write_json(&detail)?;
        return Ok(());
    }
    let now = std::time::SystemTime::now();
    let mut fields = vec![
        ("name", entry.name.clone()),
        (
            "project",
            if entry.project.is_empty() {
                "-".to_string()
            } else {
                entry.project.clone()
            },
        ),
        (
            "description",
            memory::render_description_for_model(&entry.description),
        ),
        ("priority", entry.priority.to_string()),
        ("load", entry.load.to_string()),
        // Three dates, because they answer different questions. "created" is when the note was
        // made and is stamped once; "updated" is when the row last changed, which a priority
        // nudge moves without the note saying anything new; "verified" is when the fact was last
        // verified, which only an explicit verification moves.
        ("created", memory::render_age(entry.created_at, now)),
        ("updated", memory::render_age(entry.updated_at, now)),
        ("verified", memory::render_age(entry.verified_at, now)),
        ("read count", entry.read_count.to_string()),
    ];
    if let Some(expires) = entry.expires_at {
        fields.push(("expires", memory::render_expiry(expires, now)));
    }
    if !entry.source.is_empty() {
        fields.push((
            "source",
            memory::render_description_for_model(&entry.source),
        ));
    }
    if !entry.references.is_empty() {
        fields.push((
            "references",
            entry
                .references
                .iter()
                .map(|reference| memory::render_description_for_model(reference))
                .collect::<Vec<_>>()
                .join(", "),
        ));
    }
    if !referenced_by.is_empty() {
        fields.push((
            "referenced by",
            referenced_by
                .iter()
                .map(|name| memory::render_description_for_model(name))
                .collect::<Vec<_>>()
                .join(", "),
        ));
    }
    if !entry.tags.is_empty() {
        fields.push(("tags", entry.tags.join(", ")));
    }
    fields.push((
        "body",
        meka_base::text::format_size(entry.body.as_deref().unwrap_or_default().len()),
    ));
    crate::render::write_stdout(meka_base::text::format_fields(&fields))?;
    Ok(())
}

/// `meka memory show <name>`: print the body.
///
/// Sanitized, because this is a display path and a note may hold an escape sequence the terminal
/// would act on. `meka memory export` is the door that hands back exactly what is stored, and
/// `meka memory edit` is the one that round-trips it.
#[allow(
    dead_code,
    reason = "no surface calls it: \
              the screen shows a memory through the runtime's memories door; step 4.9 removes it"
)]
pub(crate) async fn run_show(store: &MemoryStore, name: &str, view: &MemoryView) -> Result<()> {
    show(
        store,
        name,
        view,
        crate::cli::OutputFormat::Plain,
        crate::render::Stream::Stderr,
    )
    .await
}

/// [`run_show`] under a chosen format; the screen's `/memory <name>` takes the door above. The
/// object carries the body as stored, since it is data rather than something a terminal will act
/// on.
pub(crate) async fn show(
    store: &MemoryStore,
    name: &str,
    view: &MemoryView,
    format: crate::cli::OutputFormat,
    stream: crate::render::Stream,
) -> Result<()> {
    let entry = require_memory(store, name, view).await?;
    if format == crate::cli::OutputFormat::Json {
        let body = entry.body.clone().unwrap_or_default();
        crate::cli::write_json(&crate::view::MemoryDetail::new(&entry, Some(body)))?;
        return Ok(());
    }
    let body = memory::render_for_model(&entry.body.unwrap_or_default());
    stream.write(&body)?;
    if !body.ends_with('\n') {
        stream.write_line("")?;
    }
    Ok(())
}

/// `meka memory add <name> --description <text> [flags]`: write a memory by hand.
pub(crate) async fn run_add(store: &MemoryStore, args: AddArgs<'_>) -> Result<()> {
    memory::validate_memory_name(args.name).map_err(MekaError::Usage)?;
    if !memory::description_says_something(args.description) {
        return Err(MekaError::Usage("description cannot be empty".to_string()));
    }
    // The rows this write would update or move: every row of the name when none or the global
    // tier is named, since an unnamed tier keeps the stored one and the global tier takes a
    // project's copy with it; the project's own and the global row when a project is named, which
    // are the two a write into it can land on.
    let touched = match args.project {
        None | Some("") => MemoryView::All,
        Some(project) => MemoryView::Session(project.to_string()),
    };
    if let Some(existing) = store.get(args.name, &touched).await?
        && !args.force
    {
        let tier = |project: &str| {
            if project.is_empty() {
                "the global tier".to_string()
            } else {
                format!("project '{project}'")
            }
        };
        return Err(MekaError::Usage(match args.project {
            // Naming the other tier moves the memory, which "overwrite" would misdescribe.
            Some(target) if target != existing.project => format!(
                "memory '{}' exists in {}; pass `--force` to move it into {}",
                args.name,
                tier(&existing.project),
                tier(target)
            ),
            _ => format!(
                "memory '{}' already exists; pass `--force` to overwrite",
                args.name
            ),
        }));
    }

    let body = match (args.body, args.from_file) {
        (Some(_), Some(_)) => {
            return Err(MekaError::Usage(
                "`--body` cannot be combined with `--from-file`".to_string(),
            ));
        }
        (Some(body), None) => Some(body.to_string()),
        (None, Some(file)) => Some(std::fs::read_to_string(file).map_err(|error| {
            MekaError::io(format!("failed to read {}: {}", file.display(), error))
        })?),
        // Omitted entirely, which the upsert reads as "leave whatever is there". `--force` with no
        // `--body` is a metadata edit, and demoting the note's contents to nothing on a call that
        // never mentioned them is the failure the omit-to-keep rule exists to prevent.
        (None, None) => None,
    };

    // No range check here: `--priority` is `value_parser!(u8).range(0..=9)`, so clap refuses an
    // out-of-range value before this runs and re-checking would be unreachable code pretending to
    // be a guard.
    //
    // An empty `--tag` list means "none given", not "clear them", for the same reason `--body` is
    // omit-to-keep.
    let tags = if args.tags.is_empty() {
        None
    } else {
        Some(memory::normalize_tags(args.tags).map_err(MekaError::Usage)?)
    };
    let references = if args.references.is_empty() {
        None
    } else {
        Some(memory::normalize_references(args.references).map_err(MekaError::Usage)?)
    };
    let source = match args.source {
        Some(source) => Some(memory::normalize_source(source).map_err(MekaError::Usage)?),
        None => None,
    };
    let expires_at = match args.expires {
        None => None,
        Some(raw) if raw.trim().is_empty() => Some(None),
        Some(raw) => Some(Some(memory::parse_expiry(raw).map_err(MekaError::Usage)?)),
    };

    let written = store
        .write(WriteRequest {
            name: args.name.to_string(),
            view: MemoryView::All,
            project: args.project.map(str::to_string),
            // As `memory_write` and `PUT /v1/memories/{name}` do. A description is a one-line label
            // at every door, and `meka memory export` writes it normalized, so storing it raw here
            // made the CLI the one door whose descriptions changed on the way through a backup.
            description: Some(memory::normalize_description(args.description)),
            tags,
            body,
            priority: args.priority,
            load: args.load,
            references,
            source,
            expires_at,
            verified: args.verified,
        })
        .await?;
    tracing::info!(
        "wrote memory '{name}' (priority {priority})",
        name = written.name,
        priority = written.priority
    );
    Ok(())
}

/// `meka memory edit <name>`: open the body in `$EDITOR` and write back what comes out.
///
/// The body only. Metadata already has a door, `meka memory add <name> --force --description
/// ...`, which keeps what it does not mention, and putting the frontmatter in front of an editor
/// would mean parsing YAML back out of it, which this store never does.
pub(crate) async fn run_edit(store: &MemoryStore, name: &str, project: Option<&str>) -> Result<()> {
    // Validated before the name becomes a path, as every other door does. `run_export`'s comment
    // records that rows carrying names Meka would not accept exist in the wild, and this function
    // joins the name onto a temp directory: `meka memory edit ../pwned` wrote the note's body to
    // `/tmp/pwned.md`, outside the directory the cleanup below removes, where it then stayed.
    memory::validate_memory_name(name).map_err(MekaError::Usage)?;
    let view = MemoryView::for_operator(project);
    let entry = require_memory(store, name, &view).await?;

    // `create_dir` rather than `create_dir_all`, on a name nothing else can be using: this fails
    // rather than reusing a directory somebody else owns, which in `/tmp` is the difference
    // between a scratch file and a symlink pointed at something of theirs.
    let directory = std::env::temp_dir().join(format!("meka-memory-edit-{}", uuid::Uuid::new_v4()));
    // 0700 straight from `mkdir(2)`, and the file below at 0600. `/tmp` is world-readable and a
    // memory body is somebody's private note; at the umask default both were readable by every
    // local user for as long as the editor stayed open.
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&directory)
            .map_err(|error| MekaError::io(format!("failed to create a temp dir: {error}")))?;
    }
    #[cfg(not(unix))]
    std::fs::create_dir(&directory)
        .map_err(|error| MekaError::io(format!("failed to create a temp dir: {error}")))?;
    // Named for the memory and suffixed `.md`, so the editor picks the right syntax mode and its
    // title bar says which note this is.
    let scratch = memory::memory_file_in(&directory, name);
    // Exactly what is stored, never the sanitized rendering. Whatever the editor does not touch has
    // to come back byte for byte, or editing one word silently strips every zero-width joiner in
    // the note.
    let original = entry.body.clone().unwrap_or_default();
    let edited = match edit_in(&scratch, &original) {
        Ok(edited) => edited,
        Err(error) => {
            return Err(unsaved_edit(
                &directory,
                &scratch,
                &original,
                reason_of(error),
            ));
        }
    };
    if edited == original {
        // The body is unchanged, which is not a failure, but the *directory* may still hold work:
        // `:saveas other.md` then `:wq` writes the buffer beside the scratch file and leaves the
        // scratch file exactly as found.
        match unstored_work(&directory, &scratch, &original) {
            Some(kept) => tracing::warn!(
                "memory '{name}' is unchanged; your editor left other files in {kept}, which \
                 nothing has read",
                kept = kept.display()
            ),
            None => {
                discard_scratch(&directory);
                tracing::info!("memory '{name}' unchanged");
            }
        }
        return Ok(());
    }

    // The body alone, through a door that names one column, and only if the stored text is still
    // the text the editor was handed: `write` would send back the description read before the
    // editor opened, and an unconditional body write would overwrite whatever the agent wrote while
    // the user was typing, both reporting success.
    //
    // The scratch directory is removed *after* this, not before: `edit_in` waits for the editor to
    // exit, so on a refused save the scratch file is the only copy of what the user typed.
    // The operator is not the agent verifying a fact, so the editor round trip never moves the
    // verification stamp.
    match store
        .write_body(&entry.name, &view, &original, edited, false)
        .await
    {
        Ok(meka_store::memory::BodyWrite::Saved) => {
            discard_scratch(&directory);
            tracing::info!("updated the body of memory '{name}'");
            Ok(())
        }
        Ok(meka_store::memory::BodyWrite::Gone) => Err(unsaved_edit(
            &directory,
            &scratch,
            &original,
            format!("memory '{name}' was deleted while the editor was open"),
        )),
        // Refused rather than merged or overwritten: Meka cannot know which version is right, so it
        // keeps both and says where each one is.
        Ok(meka_store::memory::BodyWrite::ChangedUnderneath) => Err(unsaved_edit(
            &directory,
            &scratch,
            &original,
            format!(
                "memory '{name}' was rewritten while the editor was open; `meka memory show {name}` \
                 prints the current body"
            ),
        )),
        Err(error) => Err(unsaved_edit(
            &directory,
            &scratch,
            &original,
            reason_of(error),
        )),
    }
}

/// Remove the scratch directory, once what was in it is safely stored.
fn discard_scratch(directory: &Path) {
    if let Err(error) = std::fs::remove_dir_all(directory) {
        tracing::warn!(
            "failed to remove {directory}: {error}",
            directory = directory.display()
        );
    }
}

/// Report a failure that leaves edited text unsaved, naming where that text is.
///
/// The scratch directory is kept when it holds writing the store does not have: removing it on
/// every failure is right for the privacy of a note nobody edited and wrong for a save refused
/// because the memory moved underneath, where the scratch file is the only copy of the user's work.
/// A 0600 file in a 0700 directory is the protection it had while the editor was open, and naming
/// it is what stops it being a copy quietly left in `/tmp`.
///
/// Decided on the directory's contents against `original`, not on whether the scratch file exists:
/// `edit_in` writes the scratch file before launching the editor, so it exists even when `$EDITOR`
/// was a typo or the user quit with `:cq`, and an editor told to `:saveas` under another name
/// leaves the work in the directory with the scratch file gone.
fn unsaved_edit(directory: &Path, scratch: &Path, original: &str, reason: String) -> MekaError {
    let Some(kept) = unstored_work(directory, scratch, original) else {
        discard_scratch(directory);
        return MekaError::Usage(reason);
    };
    MekaError::Usage(format!(
        "{reason}. Your edit was not saved; it is in {}",
        kept.display()
    ))
}

/// What the scratch directory holds that the store does not, and where to point the user at it.
///
/// `None` means everything in there is already stored, so the directory can go. Used by both exits
/// from [`run_edit`] that do not write, because the question is the same at each and answering it
/// separately is how the unchanged-body branch came to delete a `:saveas` copy.
///
/// Three deliberate choices:
///
/// - **Anything that cannot be read counts as worth keeping**, including a directory this function
///   cannot enumerate. This is the last chance to preserve the text, and falling through to
///   "nothing to keep" is the one direction that cannot be undone.
/// - **Only regular files are read.** `read_to_string` on a FIFO blocks forever, and on a 2 GB file
///   it reads the lot into memory. Anything that is not a plain file is kept without being read.
/// - **The length is checked before the contents.** A file of a different length cannot equal the
///   stored body, which skips the read for every real edit.
fn unstored_work(directory: &Path, scratch: &Path, original: &str) -> Option<PathBuf> {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return Some(directory.to_path_buf());
    };
    let mut differing: Vec<PathBuf> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            return Some(directory.to_path_buf());
        };
        if !metadata.is_file() || metadata.len() != original.len() as u64 {
            differing.push(path);
            continue;
        }
        // Unreadable falls through to "differs", which is the safe direction.
        if !std::fs::read_to_string(&path).is_ok_and(|text| text == original) {
            differing.push(path);
        }
    }
    match differing.as_slice() {
        [] => None,
        // The scratch file and nothing else: name the file. Anything else means the work is
        // somewhere the user chose, so name the directory; the scratch file is then the one file
        // that does *not* hold what they wrote.
        [only] if only == scratch => Some(scratch.to_path_buf()),
        _ => Some(directory.to_path_buf()),
    }
}

/// The message inside a `MekaError`, without the prefix `Display` adds to a configuration error.
///
/// [`unsaved_edit`] composes a new error out of an existing one, and re-rendering it through
/// `to_string` would prefix the prefix.
fn reason_of(error: MekaError) -> String {
    match error {
        MekaError::Config(message) | MekaError::Usage(message) => message,
        other => other.to_string(),
    }
}

/// Write `original` to `scratch`, run the user's editor on it, and read back what came out.
///
/// Split out so [`run_edit`] decides what happens to the scratch directory, which depends on
/// whether the text in it made it to the store.
fn edit_in(scratch: &Path, original: &str) -> Result<String> {
    let mut command = meka_base::entry::editor_command(scratch)
        .ok_or_else(|| MekaError::Usage("no editor: set `$VISUAL` or `$EDITOR`".to_string()))?;
    // 0600, and `create_new` so an existing path is never written through. See the directory mode
    // in `run_edit`: this is somebody's note landing in a world-readable `/tmp`.
    let mut options = std::fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    {
        use std::io::Write as _;
        options
            .open(scratch)
            .and_then(|mut file| file.write_all(original.as_bytes()))
            .map_err(|error| MekaError::io(format!("failed to write a temp file: {error}")))?;
    }
    let status = command
        .status()
        .map_err(|error| MekaError::io(format!("failed to launch your editor: {error}")))?;
    if !status.success() {
        return Err(MekaError::Usage(format!(
            "your editor exited with {status}; the memory is unchanged"
        )));
    }
    std::fs::read_to_string(scratch)
        .map_err(|error| MekaError::io(format!("failed to read the edited body back: {error}")))
}

/// `meka memory remove <name>`: delete the memory.
pub(crate) async fn run_remove(
    store: &MemoryStore,
    name: &str,
    project: Option<&str>,
) -> Result<()> {
    // The lookup rule, not the write rule. Refusing to *delete* a name this store would not have
    // written is what left a row nothing Meka ships could remove.
    memory::validate_memory_lookup(name).map_err(MekaError::Usage)?;
    if store
        .delete(name, &MemoryView::for_operator(project))
        .await?
        .is_none()
    {
        return Err(MekaError::Usage(format!("no memory named '{name}'")));
    }
    tracing::info!("removed memory '{name}'");
    Ok(())
}

/// `meka memory export --directory <path>`: one `<name>.md` per memory, frontmatter and body.
///
/// The answer for `grep`, a git repository, or a backup that is not a database. Frontmatter and
/// body, so what comes out is readable and editable on its own terms rather than a dump.
///
/// Refuses to write into a directory that already holds files, rather than merging into it. An
/// export is a snapshot, and silently leaving a stale `<name>.md` behind from a memory since
/// deleted would make it one that never quite matches the store.
pub(crate) async fn run_export(
    store: &MemoryStore,
    directory: &Path,
    project: Option<&str>,
) -> Result<()> {
    let memories = store.export_all(&MemoryView::for_operator(project)).await?;
    if memories.is_empty() {
        meka_base::streams::write_stderr_line("No memories to export.");
        return Ok(());
    }

    let mut missing_directory = false;
    match std::fs::read_dir(directory) {
        Ok(mut entries) => {
            if entries.next().is_some() {
                return Err(MekaError::Usage(format!(
                    "{} is not empty; point `--dir` at a new or empty directory",
                    directory.display()
                )));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => missing_directory = true,
        Err(error) => {
            return Err(MekaError::io(format!(
                "failed to read {}: {}",
                directory.display(),
                error
            )));
        }
    }

    // Every memory checked before a single file is written, both for a name a filesystem cannot
    // take and for a description the import would refuse: this is the one place a name becomes a
    // path, and a row can carry one Meka's own write doors would have refused, since anything
    // writing straight to the column can land a `nul.md` or a `-old.md`.
    let unusable: Vec<String> = memories
        .iter()
        .filter_map(|memory| {
            if let Err(reason) = memory::validate_memory_name(&memory.name) {
                return Some(format!("{} ({})", memory.name, reason));
            }
            // The project is the directory the file goes under, so it is held to the same rule:
            // every door that files a row under a project checks the name, but the column is a
            // column.
            if !memory.project.is_empty()
                && let Err(reason) =
                    meka_base::entry::validate_entry_name(&memory.project, "project")
            {
                return Some(format!("{} ({})", memory.name, reason));
            }
            // The import holds a file's description to what a write door asks of one, so a stored
            // description that fails it (a row no door wrote) would be a file the import refuses,
            // and with it the whole snapshot. That is a backup that does not restore, so the
            // export refuses instead.
            if !memory::description_says_something(&memory.description) {
                return Some(format!(
                    "{} (its description says nothing once control and format characters are \
                     left out, so it would not read back)",
                    memory.name
                ));
            }
            None
        })
        .collect();
    if !unusable.is_empty() {
        return Err(MekaError::Usage(format!(
            "nothing exported: {} memor{} cannot be written out ({}); repair each with \
             `meka memory add <name> --force --description <text>` or remove it",
            unusable.len(),
            if unusable.len() == 1 { "y" } else { "ies" },
            unusable.join(", "),
        )));
    }

    // Created only now that every memory is known to be writable, so a refused export leaves no
    // directory behind either. Created after the checks above, so the one command that says
    // "nothing was exported" does not change the filesystem.
    let created_directory = missing_directory;
    if created_directory {
        create_private_export_dir(directory)?;
    }
    // The manifest first, so a directory the files below are still landing in already says what
    // it is; it is removed with them if one of them fails.
    let manifest = directory.join(memory::MEMORY_EXPORT_MANIFEST);
    if let Err(error) =
        meka_base::fs::write_file_atomic(&manifest, &memory::render_export_manifest())
    {
        remove_partial_export(&[], &[], directory, created_directory);
        return Err(MekaError::io(format!(
            "failed to write {}: {error}; nothing was exported",
            manifest.display()
        )));
    }
    let mut written: Vec<PathBuf> = vec![manifest];
    written.reserve(memories.len());

    // Through `write_file_atomic`, for two properties `std::fs::write` lacks: the file is created
    // at 0600 inside a 0700 directory, as private as the database it came from, and it `fsync`s
    // before renaming into place, so "exported N memories" survives a power loss.
    //
    // It also tightens an *existing* target directory to 0700, which the memory guide documents:
    // the directory has to be empty for the export to start, so nothing else of the user's lives
    // there.
    // A project's memories go under a directory of its name, so two projects holding one name
    // write two files; the frontmatter carries the project regardless, and is what a reader
    // trusts. Created as privately as the root, on the first memory that needs it.
    let mut project_directories: Vec<PathBuf> = Vec::new();
    for memory in &memories {
        let parent = if memory.project.is_empty() {
            directory.to_path_buf()
        } else {
            directory.join(&memory.project)
        };
        if parent != directory && !project_directories.contains(&parent) {
            if let Err(error) = create_private_export_dir(&parent) {
                let remaining = remove_partial_export(
                    &written,
                    &project_directories,
                    directory,
                    created_directory,
                );
                return Err(MekaError::io(format!(
                    "failed to create {}: {error}; nothing was exported{}",
                    parent.display(),
                    if remaining > 0 {
                        ", and some files already written remain"
                    } else {
                        ""
                    }
                )));
            }
            project_directories.push(parent.clone());
        }
        let path = memory::memory_file_in(&parent, &memory.name);
        if let Err(error) = meka_base::fs::write_file_atomic(&path, &memory::export_memory(memory))
        {
            // A truncated export is worse than none: it is a valid store that restores a fraction
            // of the memories and reports success, and the retry answers "is not empty" rather
            // than naming the cause.
            let remaining =
                remove_partial_export(&written, &project_directories, directory, created_directory);
            return Err(MekaError::io(format!(
                "failed to write {}: {}; nothing was exported{}",
                path.display(),
                error,
                match (written.len(), remaining) {
                    (0, _) => String::new(),
                    (_, 0) => " and the files already written were removed".to_string(),
                    (total, remaining) => format!(
                        ", but removing {remaining} of the {total} files already written failed; \
                         clear {} before retrying",
                        directory.display()
                    ),
                }
            )));
        }
        written.push(path);
    }
    tracing::info!(
        "exported {count} memories to {directory}",
        count = memories.len(),
        directory = directory.display()
    );
    Ok(())
}

/// `meka memory import <DIR>`: the reverse of [`run_export`], every memory file of the snapshot
/// into the store in one transaction, with the manifest read first so a snapshot an older Meka
/// wrote is brought forward, or refused, before a file is parsed.
///
/// Every file is parsed and checked before the store is asked, so a refusal names the file and
/// nothing has moved; the store's own refusals, a project it lacks, a name taken in the same tier
/// without `--force`, a name the other kind of tier holds and the inline budget, roll the whole
/// import back the same way.
pub(crate) async fn run_import(store: &MemoryStore, directory: &Path, force: bool) -> Result<()> {
    let manifest_path = directory.join(memory::MEMORY_EXPORT_MANIFEST);
    let manifest = std::fs::read_to_string(&manifest_path).map_err(|error| {
        MekaError::Usage(format!(
            "{} is not a memory export: failed to read {}: {error}",
            directory.display(),
            memory::MEMORY_EXPORT_MANIFEST
        ))
    })?;
    let version = memory::parse_export_manifest(&manifest).map_err(MekaError::Usage)?;
    let files = export_files(directory)?;
    if files.is_empty() {
        return Err(MekaError::Usage(format!(
            "nothing to import: {} holds no memory files",
            directory.display()
        )));
    }
    let mut entries = Vec::with_capacity(files.len());
    for path in &files {
        let refusal = |reason: String| MekaError::Usage(format!("{}: {reason}", path.display()));
        let text = std::fs::read_to_string(path)
            .map_err(|error| refusal(format!("failed to read the file: {error}")))?;
        let (frontmatter, body) = memory::split_memory_file(&text).map_err(refusal)?;
        let mut frontmatter: yaml_serde::Value = yaml_serde::from_str(frontmatter)
            .map_err(|error| refusal(format!("the frontmatter is not YAML: {error}")))?;
        // Only the migration module knows what an older Meka wrote, so a snapshot at another
        // version is handed over file by file and read back brought forward, or refused.
        if version != memory::MEMORY_EXPORT_FORMAT_VERSION
            && !meka_store::migrations::bring_memory_file_forward(
                &mut frontmatter,
                version,
                memory::MEMORY_EXPORT_FORMAT_VERSION,
            )
        {
            return Err(MekaError::Usage(format!(
                "unsupported memory export format_version {version} (this build supports {})",
                memory::MEMORY_EXPORT_FORMAT_VERSION
            )));
        }
        let name = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .ok_or_else(|| refusal("the file name is not a memory name".to_string()))?;
        entries.push(memory::memory_from_export(name, frontmatter, body).map_err(refusal)?);
    }
    let count = store.import(entries, force).await?;
    tracing::info!(
        "imported {count} memories from {directory}",
        directory = directory.display()
    );
    Ok(())
}

/// The memory files of an export directory, sorted: the `.md` files at its root, then those one
/// directory down, where [`run_export`] puts a project's. Anything else in the tree is left
/// alone, so the manifest, a `.git` directory and an editor's leftovers are not read as memories.
fn export_files(directory: &Path) -> Result<Vec<PathBuf>> {
    let (mut files, subdirectories) = split_entries(directory)?;
    for subdirectory in subdirectories {
        files.extend(split_entries(&subdirectory)?.0);
    }
    Ok(files)
}

/// One directory's entries, sorted and split into its `.md` files and its directories, a hidden
/// directory left out.
fn split_entries(directory: &Path) -> Result<(Vec<PathBuf>, Vec<PathBuf>)> {
    let unreadable = |error: std::io::Error| {
        MekaError::io(format!("failed to read {}: {error}", directory.display()))
    };
    let mut paths: Vec<PathBuf> = std::fs::read_dir(directory)
        .map_err(unreadable)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<std::io::Result<_>>()
        .map_err(unreadable)?;
    paths.sort();
    let (directories, files): (Vec<PathBuf>, Vec<PathBuf>) =
        paths.into_iter().partition(|path| path.is_dir());
    let files = files
        .into_iter()
        .filter(|path| path.extension().is_some_and(|extension| extension == "md"))
        .collect();
    let directories = directories
        .into_iter()
        .filter(|path| {
            !path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with('.'))
        })
        .collect();
    Ok((files, directories))
}

/// Create the export directory born at 0700, rather than at whatever the umask allows.
///
/// `create_dir_all` followed by a `chmod` would leave the directory world-readable for the window
/// in between, which is the whole of the export for a fast enough reader.
///
/// The leaf is created non-recursively, so `AlreadyExists` still means something: two exports into
/// the same new path would otherwise both believe they owned it, interleave their files, and let
/// either one's cleanup unlink the other's. Parents are still created recursively, because the
/// race that matters is over the leaf, which is the directory the caller may later delete.
fn create_private_export_dir(directory: &Path) -> Result<()> {
    // `mut` earns its keep only where the mode is set; elsewhere the binding is never written.
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    if let Some(parent) = directory.parent()
        && !parent.as_os_str().is_empty()
        && !parent.exists()
    {
        let mut parents = std::fs::DirBuilder::new();
        parents.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            parents.mode(0o700);
        }
        parents.create(parent).map_err(|error| {
            MekaError::io(format!("failed to create {}: {}", parent.display(), error))
        })?;
    }
    builder.create(directory).map_err(|error| {
        if error.kind() == std::io::ErrorKind::AlreadyExists {
            return MekaError::Usage(format!(
                "{} was created while this export was starting; point `--dir` somewhere else",
                directory.display()
            ));
        }
        MekaError::io(format!(
            "failed to create {}: {}",
            directory.display(),
            error
        ))
    })
}

/// Undo a half-written export, returning how many files could *not* be removed.
///
/// Reported rather than assumed: telling the user "nothing was exported" while a partial snapshot
/// is still sitting there is the same class of lie the export refuses to commit in the first place.
fn remove_partial_export(
    written: &[PathBuf],
    project_directories: &[PathBuf],
    directory: &Path,
    created_directory: bool,
) -> usize {
    let mut remaining = 0;
    for path in written {
        if let Err(error) = std::fs::remove_file(path) {
            tracing::warn!("failed to remove {path}: {error}", path = path.display());
            remaining += 1;
        }
    }
    // Only a directory this run created, and only once it is empty again: a directory the user
    // pointed at and pre-created is theirs, and `remove_dir` refusing a non-empty one is the guard
    // that keeps this from taking anything it did not put there. The project directories first,
    // since the root is empty only once they are gone.
    for project_directory in project_directories {
        if let Err(error) = std::fs::remove_dir(project_directory) {
            tracing::warn!(
                "failed to remove {directory}: {error}",
                directory = project_directory.display()
            );
        }
    }
    if created_directory
        && remaining == 0
        && let Err(error) = std::fs::remove_dir(directory)
    {
        tracing::warn!(
            "failed to remove {directory}: {error}",
            directory = directory.display()
        );
    }
    remaining
}

/// `meka memory verify [--rebuild]`: check the search index against the table, and repair it.
///
/// The index is derived and disposable, but a desync is silent by nature (searches simply stop
/// finding things), so the check has to be reachable without a raw `sqlite3` incantation.
pub(crate) async fn run_verify(store: &MemoryStore, rebuild: bool) -> Result<()> {
    if rebuild {
        store.rebuild_index().await?;
        // After, not instead: a rebuild that still leaves the two disagreeing is worth hearing
        // about rather than reporting as a repair.
        store.integrity_check().await?;
        tracing::info!("rebuilt the memory search index");
        return Ok(());
    }
    match store.integrity_check().await {
        Ok(()) => {
            // Deliberately not "the index matches the store". FTS5 cannot tell you that for an
            // external-content table: a document changed under a trigger that stopped firing
            // leaves the structure sound and the counts equal. Claiming a guarantee the check
            // does not give is the failure this whole subsystem is written against.
            tracing::info!(
                "the memory search index is sound and holds every stored memory; a stale entry is \
                 not detectable, so pass `--rebuild` if search misses a note you know is there"
            );
            Ok(())
        }
        Err(error) => Err(MekaError::Usage(format!(
            "{error}; regenerate it with `meka memory verify --rebuild`"
        ))),
    }
}

/// The directory `meka memory export` writes to when `--directory` is not given.
pub(crate) fn default_export_dir() -> PathBuf {
    PathBuf::from("meka-memory-export")
}

async fn require_memory(
    store: &MemoryStore,
    name: &str,
    view: &MemoryView,
) -> Result<memory::Memory> {
    store
        .get(name, view)
        .await?
        .ok_or_else(|| MekaError::Usage(format!("no memory named '{name}'")))
}

pub(crate) async fn run_memory_subcommand(
    database: &Store,
    action: &crate::cli::MemoryAction,
    inline_max_bytes: usize,
) -> anyhow::Result<()> {
    // Deliberately not gated on `[memory] enabled`. That switch decides whether an *agent* keeps
    // memories; it is not a reason to refuse to show, back up or delete what is already stored.
    // The inline budget does apply: it is a bound on what the band shows whole, and an operator's
    // `add` past it would put the store in the state the agent's own writes are refused for.
    let store = database.memory_store(true, inline_max_bytes);
    match action {
        crate::cli::MemoryAction::List {
            format,
            referencing,
            unverified,
            expired,
            project,
        } => {
            let filter = MemoryFilter {
                view: MemoryView::for_operator(project.as_deref()),
                referencing: referencing.clone(),
                unverified_for: match unverified {
                    Some(window) => {
                        Some(memory::parse_unverified_window(window).map_err(|message| {
                            MekaError::Usage(format!("--unverified {message}"))
                        })?)
                    }
                    None => None,
                },
                expired: *expired,
            };
            let with_project = !database.project_names().await?.is_empty();
            crate::cli::memory::list(
                &store,
                &filter,
                *format,
                crate::render::Stream::Stdout,
                with_project,
            )
            .await?
        }
        crate::cli::MemoryAction::Get {
            name,
            format,
            project,
        } => crate::cli::memory::run_get(&store, name, project.as_deref(), *format).await?,
        crate::cli::MemoryAction::Show {
            name,
            format,
            project,
        } => {
            crate::cli::memory::show(
                &store,
                name,
                &MemoryView::for_operator(project.as_deref()),
                *format,
                crate::render::Stream::Stdout,
            )
            .await?
        }
        crate::cli::MemoryAction::Add {
            name,
            project,
            description,
            priority,
            tags,
            body,
            from_file,
            load,
            references,
            source,
            expires,
            verified,
            force,
        } => {
            // A project the store does not have is refused here, as every door that puts a row
            // on a project refuses it: the global tier is the one spelled empty.
            if let Some(project) = project.as_deref().filter(|project| !project.is_empty()) {
                database.require_project(project).await?;
            }
            crate::cli::memory::run_add(&store, crate::cli::memory::AddArgs {
                name,
                description,
                priority: *priority,
                tags,
                body: body.as_deref(),
                from_file: from_file.as_deref(),
                load: *load,
                references,
                source: source.as_deref(),
                expires: expires.as_deref(),
                verified: *verified,
                force: *force,
                project: project.as_deref(),
            })
            .await?
        }
        crate::cli::MemoryAction::Edit { name, project } => {
            crate::cli::memory::run_edit(&store, name, project.as_deref()).await?
        }
        crate::cli::MemoryAction::Remove { name, project } => {
            crate::cli::memory::run_remove(&store, name, project.as_deref()).await?
        }
        crate::cli::MemoryAction::Verify { rebuild } => {
            crate::cli::memory::run_verify(&store, *rebuild).await?
        }
        crate::cli::MemoryAction::Export { directory, project } => {
            let directory = directory
                .clone()
                .unwrap_or_else(crate::cli::memory::default_export_dir);
            crate::cli::memory::run_export(&store, &directory, project.as_deref()).await?
        }
        crate::cli::MemoryAction::Import { directory, force } => {
            crate::cli::memory::run_import(&store, directory, *force).await?
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
