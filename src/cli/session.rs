//! `meka session`: the stored-conversation CLI.
//!
//! Nothing here is reachable from a turn: these are the commands a human runs against conversations
//! that already exist, through the runtime's catalog and nothing else of it.
//!
//! Export and import are the substantial part. The JSON form is versioned
//! ([`meka_store::export::SESSION_EXPORT_FORMAT_VERSION`]) and carries sub-agent descendants
//! alongside their parent; the Markdown form is a rendering for people, and is not re-importable.

use std::num::{NonZeroU32, NonZeroUsize};

use meka_base::{conversation, error::MekaError, text::Precision};

use crate::{
    cli,
    runtime::{
        catalog::{ImportBinding, Imported, Listed, Page, SessionFilter, SessionHit, SessionSweep},
        edits::{Fork, RewindTo, Transcript},
        handle::SettingChange,
        process::Runtime,
    },
    view::{SessionMatchView, SessionView},
};

/// The listing's columns: an id prefix every session command accepts, the timestamp, the profile
/// and, once the store has a project, the project for information, and the first message's words
/// spending the rest. The project column is withheld until a project exists, since a column of
/// dashes says nothing on an installation that never defined one.
///
/// A full UUID would cost 36 of the 120 to repeat what eight characters usually say, and
/// [`show_session`] has the whole one.
fn session_columns(with_project: bool) -> Vec<meka_base::text::Column> {
    let mut columns = vec![
        meka_base::text::Column::content("ID"),
        meka_base::text::Column::content("Updated"),
        meka_base::text::Column::capped("Profile", meka_base::text::NAME_WIDTH),
    ];
    if with_project {
        columns.push(meka_base::text::Column::capped(
            "Project",
            meka_base::text::NAME_WIDTH,
        ));
    }
    columns.push(meka_base::text::Column::remainder("Title"));
    columns
}

/// What marks a pinned session's title in the listing. On the title rather than in a column of
/// its own, so an installation with no pins spends nothing on it.
const PIN_MARK: &str = "*";

/// The search listing's columns: the id prefix, the timestamp, the title cut to a name's width,
/// and the words the session was found by spending the rest.
const SEARCH_COLUMNS: [meka_base::text::Column; 4] = [
    meka_base::text::Column::content("ID"),
    meka_base::text::Column::content("Updated"),
    meka_base::text::Column::capped("Title", meka_base::text::NAME_WIDTH),
    meka_base::text::Column::remainder("Match"),
];

/// `meka session fork <id>`: copy a session's conversation into a new one and print the new id.
///
/// Output split mirrors [`import_session`]: the bare id on stdout so `id=$(meka session fork …)`
/// works, the resume hint on stderr.
pub(crate) async fn fork_session_command(
    runtime: &Runtime,
    session_id: uuid::Uuid,
) -> anyhow::Result<()> {
    let catalog = runtime.catalog();
    // The copy is handed back as an id, not held: `meka -r` on it takes its own lock.
    let forked = catalog
        .fork(session_id, Fork::default())
        .await
        .map_err(cannot_copy_while_written)?
        .id()
        .ok_or(MekaError::SessionNotStored)?;

    tracing::info!("forked session {session_id} into {forked}");
    // A fork of a sub-agent is a sibling under the same parent, so the copy is a worker too and
    // `meka -r` refuses it; the hint has to say that continuing it is the parent's job. A read
    // failure decides only which hint is printed, so it must not fail a fork that has already
    // landed, but it is logged, because the fallback hint is the wrong advice for a worker's copy.
    let spawned = match catalog.spawn_terms(forked).await {
        Ok(terms) => terms,
        Err(error) => {
            tracing::debug!(
                "failed to read the fork's row to choose a hint, assuming a root: {error}"
            );
            None
        }
    };
    match spawned.map(|terms| terms.parent) {
        Some(Some(parent)) => meka_base::streams::write_stderr_line(format!(
            "Forked session; it is a sub-agent of {parent}, so continue it with `agent_followup` \
             from there."
        )),
        // A copy of a worker whose parent is not in this store: still a worker, still not
        // resumable, and with no id to name.
        Some(None) => meka_base::streams::write_stderr_line(
            "Forked session; its parent is not in this store, so it cannot be resumed.",
        ),
        None => meka_base::streams::write_stderr_line(format!(
            "Forked session; resume it with `meka -r {forked}`"
        )),
    }
    crate::render::write_stdout_line(forked)?;
    Ok(())
}

pub(crate) async fn run_session_subcommand(
    runtime: &Runtime,
    action: &cli::SessionAction,
    // `--profile` as the run was given it, which `import` binds every archived session to: `meka
    // --profile work session import` moves the archive onto a profile per run, while the
    // migration context `main` builds ignores the flag, because that stamps rows once and
    // irreversibly. `--permission` reaches the import through the settings `runtime` resolved.
    // Unused by every other action here.
    profile: Option<&str>,
) -> anyhow::Result<()> {
    match action {
        cli::SessionAction::List {
            limit,
            include_children,
            project,
            format,
        } => list_sessions(runtime, *limit, *include_children, project.clone(), *format).await,
        cli::SessionAction::Export {
            session_id,
            output,
            format,
        } => {
            let session_id = runtime.resolve(session_id).await?;
            export_session(runtime, session_id, output.as_deref(), *format).await
        }
        cli::SessionAction::Remove {
            session_ids,
            all,
            older_than_days,
        } => {
            // One id that cannot be resolved does not cancel the rest, matching the policy
            // `delete_sessions` states for a session that is in use: every id the user named is a
            // separate request.
            let mut resolved = Vec::with_capacity(session_ids.len());
            let mut unresolved = Vec::new();
            for session_id in session_ids {
                match runtime.resolve(session_id).await {
                    Ok(id) => resolved.push(id),
                    Err(error) => unresolved.push(error.to_string()),
                }
            }
            for problem in &unresolved {
                meka_base::streams::write_stderr_line(problem);
            }
            // A name that resolved to nothing is a refusal like any other, and has to reach the
            // exit code the same way: `delete_sessions` never learns these ids, so leaving it to
            // report them exited 0 on `meka session remove <good> <typo>` and a script could not
            // tell the typo from success. Clap cannot catch this, because a prefix is not a `Uuid`,
            // so the check lives here.
            //
            // Skipped only when every id the user named failed to resolve and no sweep was asked
            // for, because `delete_sessions` would then read the empty list as "no ids given" and
            // answer `specify session ids, ...`, which contradicts the command line. With no
            // ids at all that message is exactly right, so it still goes through.
            if !unresolved.is_empty() && resolved.is_empty() && !*all && older_than_days.is_none() {
                anyhow::bail!(
                    "{} of the session(s) named did not resolve; see the errors above",
                    unresolved.len()
                );
            }
            let outcome = delete_sessions(runtime, &resolved, *all, *older_than_days).await;
            if unresolved.is_empty() {
                return outcome;
            }
            outcome?;
            anyhow::bail!(
                "{} of {} session(s) named did not resolve; see the errors above",
                unresolved.len(),
                unresolved.len() + resolved.len()
            )
        }
        cli::SessionAction::Import { input } => import_session(runtime, input, profile).await,
        cli::SessionAction::Show { session_id, format } => {
            let session_id = runtime.resolve(session_id).await?;
            show_session(runtime, session_id, *format).await
        }
        cli::SessionAction::Fork { session_id } => {
            let session_id = runtime.resolve(session_id).await?;
            fork_session_command(runtime, session_id).await
        }
        cli::SessionAction::Rewind { session_id, turns } => {
            // The turn count is checked before the id is resolved, so `-n 0` blames the argument
            // rather than reporting a session it never needed to find. Pinned by
            // `session_rewind_rejects_zero_turns_without_describing_the_conversation`.
            let Some(turns) = NonZeroUsize::new(*turns) else {
                anyhow::bail!("`-n` must be 1 or more");
            };
            let session_id = runtime.resolve(session_id).await?;
            rewind_session_command(runtime, session_id, turns).await
        }
        cli::SessionAction::Set {
            session_id,
            field,
            value,
        } => {
            let session_id = runtime.resolve(session_id).await?;
            set_session_field(runtime, session_id, *field, value).await
        }
        cli::SessionAction::Search {
            query,
            limit,
            include_children,
            format,
        } => search_sessions(runtime, query, *limit, *include_children, *format).await,
        // A compaction runs a turn, which this runtime opens none for: `main` runs it on a runtime
        // of its own.
        cli::SessionAction::Compact { .. } => {
            anyhow::bail!("`session compact` is handled before the commands' runtime")
        }
    }
}

/// `meka session set <id> title <text>` and `meka session set <id> pinned true|false`: the two
/// row fields a person sets by hand. Quiet on success; the exit code carries it.
pub(crate) async fn set_session_field(
    runtime: &Runtime,
    session_id: uuid::Uuid,
    field: cli::SessionField,
    value: &str,
) -> anyhow::Result<()> {
    match field {
        cli::SessionField::Title => {
            let record = runtime
                .catalog()
                .set(session_id, SettingChange::Title(Some(value.to_string())))
                .await?;
            match record.settings.title {
                Some(title) => tracing::info!("titled session {session_id} '{title}'"),
                None => tracing::info!("cleared the title of session {session_id}"),
            }
        }
        cli::SessionField::Pinned => {
            let pinned = match value.trim() {
                "true" => true,
                "false" => false,
                _ => anyhow::bail!("`pinned` takes `true` or `false`"),
            };
            runtime
                .catalog()
                .set(session_id, SettingChange::Pinned(pinned))
                .await?;
            if pinned {
                tracing::info!("pinned session {session_id}");
            } else {
                tracing::info!("unpinned session {session_id}");
            }
        }
    }
    Ok(())
}

/// `meka session search <query>`: the sessions whose conversations hold the words, best first.
pub(crate) async fn search_sessions(
    runtime: &Runtime,
    query: &str,
    limit: u32,
    include_children: bool,
    format: cli::OutputFormat,
) -> anyhow::Result<()> {
    let catalog = runtime.catalog();
    let found = catalog
        .search(
            query,
            SessionFilter {
                include_children,
                ..Default::default()
            },
            limit as usize,
        )
        .await?;
    if format == cli::OutputFormat::Json {
        let views: Vec<SessionMatchView> = found
            .iter()
            .filter_map(|hit| {
                let row = hit.session.record.row.as_ref()?;
                Some(SessionMatchView {
                    session: SessionView::new(row, MekaError::sentence),
                    excerpt: hit.excerpt.clone(),
                    excerpt_position: hit.excerpt_at.map(|at| at.0),
                })
            })
            .collect();
        cli::write_json_listing("sessions", &views)?;
        return Ok(());
    }
    if found.is_empty() {
        meka_base::streams::write_stderr_line("No matches.");
        return Ok(());
    }
    let resolvable = catalog.ids().await?;
    crate::render::write_stdout(meka_base::text::format_table(
        &SEARCH_COLUMNS,
        &search_rows(&found, &resolvable),
    ))?;
    Ok(())
}

/// One row per match, the id shortened the way [`session_rows`] shortens it.
fn search_rows(found: &[SessionHit], resolvable: &[String]) -> Vec<Vec<String>> {
    let found: Vec<_> = found
        .iter()
        .filter_map(|hit| Some((hit.session.record.row.as_ref()?, hit)))
        .collect();
    let ids: Vec<String> = found.iter().map(|(row, _)| row.id.to_string()).collect();
    let id_width = meka_base::text::unique_prefix_len_within(
        ids.iter().map(String::as_str),
        resolvable.iter().map(String::as_str),
    )
    .max("ID".len());
    found
        .iter()
        .zip(&ids)
        .map(|((row, hit), id)| {
            vec![
                id.get(..id_width).unwrap_or(id).to_string(),
                format_stored_timestamp(&row.updated_at, Precision::Minutes),
                meka_base::text::prose_cell(&row.title),
                hit.excerpt
                    .as_deref()
                    .map(meka_base::text::prose_cell)
                    .unwrap_or_default(),
            ]
        })
        .collect()
}

/// `meka session show <id>`: one session, with the id in full.
///
/// The listing shortens an id to whatever distinguishes it, which is only safe because this prints
/// the whole thing. It also carries what the table has no room for: the working directory and the
/// permission the row records. Not the whole first message, which the row has already cut to its
/// title before this sees it; `meka session export` is the surface that has all of it.
async fn show_session(
    runtime: &Runtime,
    session_id: uuid::Uuid,
    format: cli::OutputFormat,
) -> anyhow::Result<()> {
    let shown = runtime.catalog().show(session_id).await?;
    let session = shown
        .record
        .row
        .ok_or(MekaError::SessionNotFound(session_id))?;
    if format == cli::OutputFormat::Json {
        cli::write_json(&SessionView::new(&session, MekaError::sentence))?;
        return Ok(());
    }

    let fields = [
        ("id", session.id.to_string()),
        (
            "created",
            format_stored_timestamp(&session.created_at, Precision::Seconds),
        ),
        (
            "updated",
            format_stored_timestamp(&session.updated_at, Precision::Seconds),
        ),
        // Sanitized but not capped: a profile name is a config key the user chose, and this is the
        // surface that does not truncate.
        (
            "profile",
            meka_base::text::sanitize_to_line(&session.profile, usize::MAX),
        ),
        (
            "project",
            if session.project.is_empty() {
                "-".to_string()
            } else {
                meka_base::text::sanitize_to_line(&session.project, usize::MAX)
            },
        ),
        ("working directory", match &session.cwd {
            Some(cwd) => meka_base::text::sanitize_to_line(&cwd.to_string_lossy(), usize::MAX),
            None => "-".to_string(),
        }),
        // A level the store could parse, or nothing: the row is read into `Permission` where it is
        // read, so an archive-chosen value never reaches this cell as text.
        (
            "permission",
            session.permission.map_or_else(
                || "from process config".to_string(),
                |level| level.to_string(),
            ),
        ),
        (
            "approvals",
            if session.approvals { "on" } else { "off" }.to_string(),
        ),
        ("pinned", match &session.pinned_at {
            Some(pinned_at) => format_stored_timestamp(pinned_at, Precision::Seconds),
            None => "no".to_string(),
        }),
        (
            "title",
            meka_base::text::sanitize_to_line(&session.title, usize::MAX),
        ),
    ];
    crate::render::write_stdout(meka_base::text::format_fields(&fields))?;
    Ok(())
}

/// `meka session rewind`: drop the last `turns` turns from a session that isn't currently open.
///
/// The escape hatch for content `Agent::run_turn` can't repair itself, namely anything the provider
/// refuses that was committed before the current turn. Appends an `Event::Repair` with an empty
/// replacement, so nothing is deleted and `meka session export` still shows the dropped turns.
pub(crate) async fn rewind_session_command(
    runtime: &Runtime,
    session_id: uuid::Uuid,
    turns: NonZeroUsize,
) -> anyhow::Result<()> {
    match runtime
        .catalog()
        .rewind(session_id, RewindTo::Turns(turns), None)
        .await
    {
        Ok(_) => {}
        // Worded with the count asked for, which the person typed, rather than the count the
        // conversation holds.
        Err(MekaError::TooFewTurns { .. }) => {
            anyhow::bail!("nothing to rewind: session {session_id} has fewer than {turns} turn(s)")
        }
        Err(error) => return Err(error.into()),
    }
    let rewound = meka_base::text::counted(turns.get() as u64, "turn", "turns");
    tracing::info!("rewound {rewound} of session {session_id}");
    Ok(())
}

pub(crate) async fn list_sessions(
    runtime: &Runtime,
    limit: u32,
    include_children: bool,
    project: Option<String>,
    format: cli::OutputFormat,
) -> anyhow::Result<()> {
    let catalog = runtime.catalog();
    let page = catalog
        .list(
            SessionFilter {
                include_children,
                project,
                ..Default::default()
            },
            Page {
                limit: NonZeroU32::new(limit),
                ..Page::default()
            },
        )
        .await?;
    let sessions = page.sessions;

    if format == cli::OutputFormat::Json {
        let views: Vec<SessionView> = sessions
            .iter()
            .filter_map(|listed| listed.record.row.as_ref())
            .map(|session| SessionView::new(session, MekaError::sentence))
            .collect();
        cli::write_json_listing("sessions", &views)?;
        return Ok(());
    }
    if sessions.is_empty() {
        meka_base::streams::write_stderr_line("No sessions.");
        return Ok(());
    }

    // The universe a printed prefix will be resolved against, which is every session rather than
    // the ones this listing chose to show.
    let resolvable = catalog.ids().await?;
    let with_project = !runtime.installation().projects().await?.is_empty();
    crate::render::write_stdout(meka_base::text::format_table(
        &session_columns(with_project),
        &session_rows(&sessions, &resolvable, with_project),
    ))?;

    Ok(())
}

/// One row per session, separated from printing so the layout can be asserted.
///
/// The id is the shortest prefix that resolves against every session in the store, since this
/// listing filters and the resolvers do not.
fn session_rows(
    sessions: &[Listed],
    resolvable: &[String],
    with_project: bool,
) -> Vec<Vec<String>> {
    let sessions: Vec<_> = sessions
        .iter()
        .filter_map(|listed| listed.record.row.as_ref())
        .collect();
    let ids: Vec<String> = sessions
        .iter()
        .map(|session| session.id.to_string())
        .collect();
    let id_width = meka_base::text::unique_prefix_len_within(
        ids.iter().map(String::as_str),
        resolvable.iter().map(String::as_str),
    )
    .max("ID".len());

    sessions
        .iter()
        .zip(&ids)
        .map(|(session, id)| {
            let mut row = vec![
                id.get(..id_width).unwrap_or(id).to_string(),
                format_stored_timestamp(&session.updated_at, Precision::Minutes),
                session.profile.clone(),
            ];
            if with_project {
                row.push(if session.project.is_empty() {
                    "-".to_string()
                } else {
                    session.project.clone()
                });
            }
            // A pin is marked on the label, since the pinned rows sit at the top and the mark is
            // what says why. The words are a title someone set, or a first message's, which a
            // model composed or an API caller sent through `POST /v1/sessions`.
            row.push(match session.pinned_at {
                Some(_) => format!("{PIN_MARK} {}", meka_base::text::prose_cell(&session.title)),
                None => meka_base::text::prose_cell(&session.title),
            });
            row
        })
        .collect()
}

/// Write a session out as Markdown or as the JSON envelope, to `output` (`-` for stdout), or to
/// `session-<id>.<ext>` in the working directory when no path was given.
///
/// Read while the session stands still, as a fork is: an export is a snapshot, and a snapshot of a
/// conversation mid-turn carries an unanswered user message that `meka session import` then
/// restores as an unusable session.
async fn export_session(
    runtime: &Runtime,
    session_id: uuid::Uuid,
    output: Option<&str>,
    format: cli::SessionExportFormat,
) -> anyhow::Result<()> {
    let catalog = runtime.catalog();
    let body = match format {
        cli::SessionExportFormat::Markdown => {
            let transcript = catalog
                .transcript(session_id)
                .await
                .map_err(cannot_copy_while_written)?;
            transcript_markdown(session_id, &transcript)
        }
        cli::SessionExportFormat::Json => {
            let export = catalog
                .export(session_id)
                .await
                .map_err(cannot_copy_while_written)?;
            serde_json::to_string_pretty(&export)?
        }
    };
    // The written path is only interesting to the screen; out here the shell (and the `-o` the
    // user typed) already knows where it went.
    write_session_export(session_id, output, format, &body)?;
    Ok(())
}

/// A session's transcript as the Markdown `meka session export` and the screen's `/export` write.
///
/// Rendered from the history so pre-compaction turns are included. Compaction only hides older
/// turns from the model (it appends a boundary, never deletes), so the export walks the log and
/// renders every turn once plus a marker at each compaction point.
pub(crate) fn transcript_markdown(session_id: uuid::Uuid, transcript: &Transcript) -> String {
    conversation::format_session_as_markdown(
        session_id,
        transcript
            .history
            .iter()
            .map(|recorded| (&recorded.event, recorded.reply.as_ref())),
        &transcript.scratchpad_entries,
    )
}

/// Write `body`, session `session_id`'s export in `format`, to `output` (`-` for stdout), or to
/// `session-<id>.<ext>` in the working directory when no path was given, answered with the path
/// written.
pub(crate) fn write_session_export(
    session_id: uuid::Uuid,
    output: Option<&str>,
    format: cli::SessionExportFormat,
    body: &str,
) -> anyhow::Result<Option<std::path::PathBuf>> {
    match output {
        Some("-") => {
            crate::render::write_stdout(body)?;
            Ok(None)
        }
        Some(path) => {
            write_export(std::path::Path::new(path), body)?;
            tracing::info!("exported session to {path}");
            Ok(Some(std::path::PathBuf::from(path)))
        }
        None => {
            let extension = match format {
                cli::SessionExportFormat::Markdown => "md",
                cli::SessionExportFormat::Json => "json",
            };
            let path = std::path::PathBuf::from(format!("session-{session_id}.{extension}"));
            write_export(&path, body)?;
            tracing::info!("exported session to {path}", path = path.display());
            Ok(Some(path))
        }
    }
}

/// Write an export to the destination the user named.
///
/// A regular file, or a path with nothing at it yet, is written atomically and owner-only, as
/// `memory export` writes: a transcript carries tool output, file contents and whatever was pasted,
/// and `std::fs::write` left it at the umask's mode. Anything else, a FIFO or a device, is what the
/// user chose to stream into and is written as given; replacing it with a file would not be the
/// export they asked for, and a reader that hangs up on it has to fail the command.
fn write_export(path: &std::path::Path, body: &str) -> std::io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if !metadata.is_file() && !metadata.file_type().is_symlink() => {
            std::fs::write(path, body)
        }
        _ => meka_base::fs::write_file_atomic(path, body),
    }
}

/// Recreate a session tree from a JSON export, read from `input` (`-` for stdin), under fresh ids,
/// every session bound to `profile` when one is named. The new root id is the command's output;
/// everything else said about it goes to stderr.
pub(crate) async fn import_session(
    runtime: &Runtime,
    input: &str,
    profile: Option<&str>,
) -> anyhow::Result<()> {
    // Settings that did not resolve leave nothing to check an archive's profile name or level
    // against, which the catalog refuses too; asked here first so the refusal is the file's
    // whatever the archive holds, ahead of reading it. Here rather than in `main.rs`, whose
    // unreadable-config arm serves every subcommand and has to stay open for the ones that repair
    // the file.
    runtime.installation().require_readable_config()?;
    let raw = if input == "-" {
        let mut buffer = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut buffer)
            .map_err(|error| anyhow::anyhow!("failed to read stdin: {error}"))?;
        buffer
    } else {
        read_archive(std::path::Path::new(input))?
    };
    let export = crate::runtime::catalog::parse_session_export(raw.as_bytes())?;

    // Version mismatch, an empty archive and a profile nothing here configures all surface here,
    // worded for the person who ran the command: the archive is theirs, so a refusal is about
    // their input. An image blob nobody holds is refused the same way, ahead of its write.
    let imported = runtime
        .catalog()
        .import(export, ImportBinding {
            profile: profile.map(str::to_string),
            // The level the run resolved, `--permission` included.
            level: None,
        })
        .await?;

    meka_base::streams::write_stderr_line(imported_sentence(&imported, "meka -r"));
    // The one line a script reads: the id it can resume.
    crate::render::write_stdout_line(imported.root)?;
    Ok(())
}

/// The text of the archive file at `path`, or why it could not be read, as every surface that
/// imports a file says it.
pub(crate) fn read_archive(path: &std::path::Path) -> anyhow::Result<String> {
    std::fs::read_to_string(path)
        .map_err(|error| anyhow::anyhow!("failed to read '{}': {error}", path.display()))
}

/// What an import says it did: how many sessions it wrote, and the command that resumes its root,
/// `resume` followed by the root's id, each surface giving its own.
pub(crate) fn imported_sentence(imported: &Imported, resume: &str) -> String {
    format!(
        "Imported {count} session(s); resume the root with `{resume} {root}`",
        count = imported.written,
        root = imported.root
    )
}

/// Remove the named sessions, every session, or those not updated for `older_than_days`.
pub(crate) async fn delete_sessions(
    runtime: &Runtime,
    session_ids: &[uuid::Uuid],
    all: bool,
    older_than_days: Option<u64>,
) -> anyhow::Result<()> {
    let catalog = runtime.catalog();
    if all {
        let sweep = catalog.delete_all().await?;
        tracing::info!("removed {deleted} session(s)", deleted = sweep.deleted);
        report_sessions_left_open(sweep);
        return Ok(());
    }

    // The manual counterpart to `[session].retention`, since nothing prunes by size on its own.
    // Reports the count through `info!` like the `--all` and by-id branches below: the user ran
    // this to delete, not to obtain a number, and the exit code already carries success.
    if let Some(days) = older_than_days {
        // Zero would sweep everything, which is `--all` by another name and far too easy to type
        // by accident when you meant "today's".
        if days == 0 {
            anyhow::bail!("`--older-than-days 0` would remove every session; use `--all` for that");
        }
        let sweep = catalog
            .delete_unused_for(std::time::Duration::from_secs(days.saturating_mul(86_400)))
            .await?;
        tracing::info!(
            "removed {deleted} session(s) not updated in {days} days",
            deleted = sweep.deleted
        );
        report_sessions_left_open(sweep);
        return Ok(());
    }

    if session_ids.is_empty() {
        anyhow::bail!("specify session ids, `--older-than-days <DAYS>` or `--all`");
    }

    // Every id the user named is a separate request, and one of them being in use is no reason to
    // leave the rest of the list untried, nor to swallow the count of what did go; the catalog
    // answers each in its place, and refuses one another Meka is mid-conversation on.
    let deletions = catalog.delete_each(session_ids.to_vec()).await?;
    let mut deleted = 0u64;
    let mut refused = 0usize;
    for (session_id, outcome) in session_ids.iter().zip(deletions.outcomes) {
        match outcome {
            Ok(()) => deleted += 1,
            // A refusal like any other: the user named this id and it did not go away, which a
            // script must be able to tell from success. Reachable without a race by naming one
            // session twice (a prefix and its full id), where the second pass finds it gone.
            Err(error @ MekaError::SessionNotFound(_)) => {
                meka_base::streams::write_stderr_line(error.to_string());
                refused += 1;
            }
            Err(error) => {
                meka_base::streams::write_stderr_line(format!(
                    "Cannot remove {session_id}: {error}"
                ));
                refused += 1;
            }
        }
    }
    deletions.merged?;
    tracing::info!("removed {deleted} session(s)");
    // A non-zero exit, because the user named these and a silent skip is indistinguishable from
    // success. The per-id reasons are already on stderr; this is what a script reads.
    if refused > 0 {
        // Does not name a cause. Every refusal lands here, and a database error is one as readily
        // as a lock refusal, so claiming "another Meka has them open" would report a full disk as
        // a busy session. The per-id lines above carry the real reason; this is the summary a
        // script reads.
        anyhow::bail!(
            "{refused} of {} session(s) were not removed; see the errors above",
            session_ids.len()
        );
    }
    Ok(())
}

/// Say what a sweep spared, because a count of deletions alone reads as "everything matched went".
///
/// `warn!` rather than `info!`: the user asked for these to be gone and some of them are not, which
/// is a fallback they should see at the default level rather than a lifecycle signpost.
pub(crate) fn report_sessions_left_open(sweep: SessionSweep) {
    if sweep.attached_elsewhere > 0 {
        tracing::warn!(
            "left {attached} session(s) alone: another Meka process has them open; close it and \
             run this again",
            attached = sweep.attached_elsewhere
        );
    }
}

/// The remedy for a copy refused because another process holds the source, for the two CLI doors
/// that copy a conversation; any other error passes through as itself.
fn cannot_copy_while_written(error: MekaError) -> anyhow::Error {
    match error {
        MekaError::SessionLocked(_) => anyhow::anyhow!(
            "{error}: a conversation cannot be copied while it is being written; close the Meka \
             that has it open and try again"
        ),
        other => other.into(),
    }
}

/// A stored timestamp as [`meka_base::text::format_timestamp`] renders one, or the raw value when
/// it will not parse.
///
/// The fallback is sanitized and cut to the width a real timestamp occupies, because it is the one
/// branch that prints a column's bytes rather than a rendering of them. `import_sessions` copies
/// `created_at` out of an archive verbatim, so an unparseable value is attacker-chosen on a
/// supported path: unsanitized it can erase the line above and print a second `id:` line, on the
/// command whose whole purpose is showing that id. Every other cell on both surfaces is already
/// sanitized; this is the door they have in common.
pub(crate) fn format_stored_timestamp(rfc3339: &str, precision: Precision) -> String {
    chrono::DateTime::parse_from_rfc3339(rfc3339)
        .map(|datetime| {
            meka_base::text::format_timestamp(datetime.with_timezone(&chrono::Utc), precision)
        })
        .unwrap_or_else(|_| meka_base::text::sanitize_to_line(rfc3339, precision.width()))
}
#[cfg(test)]
mod tests;
