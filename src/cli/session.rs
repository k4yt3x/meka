//! `meka session`: the stored-conversation CLI.
//!
//! Nothing here is reachable from a turn: these are the commands a human runs against conversations
//! that already exist, so they take a [`Store`] and nothing else of the agent.
//!
//! Export and import are the substantial part. The JSON form is versioned
//! ([`crate::store::export::SESSION_EXPORT_FORMAT_VERSION`]) and carries sub-agent descendants
//! alongside their parent; the Markdown form is a rendering for people, and is not re-importable.

use meka_base::{conversation, text::Precision};

use crate::{cli, store::Store, view::SessionView};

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
    store: &Store,
    session_id: uuid::Uuid,
) -> anyhow::Result<()> {
    // Nothing in this process holds the source, so the store probes it; see
    // `Store::fork_session_locked` for why a source being written cannot be copied.
    let (forked, copy_lock) = store
        .fork_session_locked(
            session_id,
            crate::store::ForkOverrides::default(),
            crate::store::SourceLock::Probe,
        )
        .await
        .map_err(cannot_copy_while_written)?
        .ok_or(meka_base::error::MekaError::SessionNotFound(session_id))?;
    // The copy is handed back as an id, not held: `meka -r` on it takes its own lock.
    drop(copy_lock);

    tracing::info!(
        "forked session {session_id} into {forked}",
        forked = forked.id
    );
    // A fork of a sub-agent is a sibling under the same parent, so the copy is a worker too and
    // `meka -r` refuses it; the hint has to say that continuing it is the parent's job. A read
    // failure decides only which hint is printed, so it must not fail a fork that has already
    // landed, but it is logged, because the fallback hint is the wrong advice for a worker's copy.
    let spawned = match store.spawn_terms(forked.id).await {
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
            "Forked session; resume it with `meka -r {}`",
            forked.id
        )),
    }
    crate::render::write_stdout_line(forked.id)?;
    Ok(())
}

pub(crate) async fn run_session_subcommand(
    store: &Store,
    action: &cli::SessionAction,
    // The run's flags, which `import` settles each archived session against: `meka --profile work
    // session import` moves the archive onto a profile and `--permission` names the level its
    // sessions start at, per run, while the migration context the caller builds ignores both,
    // because that stamps rows once and irreversibly. Unused by every other action here, as are
    // the environment and the installation they resolve with.
    overrides: meka_base::config::CliOverrides,
    environment: &meka_base::config::Environment,
    directories: &meka_base::paths::Directories,
) -> anyhow::Result<()> {
    match action {
        cli::SessionAction::List {
            limit,
            include_children,
            project,
            format,
        } => list_sessions(store, *limit, *include_children, project.clone(), *format).await,
        cli::SessionAction::Export {
            session_id,
            output,
            format,
        } => {
            let session_id = store.resolve_session_id(session_id).await?;
            // Held for the same reason `fork` holds its source: an export is a snapshot, and a
            // snapshot of a conversation mid-turn carries an unanswered user message that `meka
            // session import` then restores as an unusable session. See `hold_still_for_a_copy`.
            let _source = hold_still_for_a_copy(store, session_id)?;
            // The written path is only interesting to the screen; out here the shell (and the `-o`
            // the user typed) already knows where it went.
            export_session(store, session_id, output.as_deref(), *format).await?;
            Ok(())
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
                match store.resolve_session_id(session_id).await {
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
            let outcome = delete_sessions(store, &resolved, *all, *older_than_days).await;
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
        cli::SessionAction::Import { input } => {
            import_session(store, input, overrides, environment, directories).await
        }
        cli::SessionAction::Show { session_id, format } => {
            let session_id = store.resolve_session_id(session_id).await?;
            show_session(store, session_id, *format).await
        }
        cli::SessionAction::Fork { session_id } => {
            let session_id = store.resolve_session_id(session_id).await?;
            fork_session_command(store, session_id).await
        }
        cli::SessionAction::Rewind { session_id, turns } => {
            // The turn count is checked before the id is resolved, so `-n 0` blames the argument
            // rather than reporting a session it never needed to find. Pinned by
            // `session_rewind_rejects_zero_turns_without_describing_the_conversation`.
            if *turns == 0 {
                anyhow::bail!("`-n` must be 1 or more");
            }
            let session_id = store.resolve_session_id(session_id).await?;
            rewind_session_command(store, session_id, *turns).await
        }
        cli::SessionAction::Set {
            session_id,
            field,
            value,
        } => {
            let session_id = store.resolve_session_id(session_id).await?;
            set_session_field(store, session_id, *field, value).await
        }
        cli::SessionAction::Search {
            query,
            limit,
            include_children,
            format,
        } => search_sessions(store, query, *limit, *include_children, *format).await,
    }
}

/// `meka session set <id> title <text>` and `meka session set <id> pinned true|false`: the two
/// row fields a person sets by hand. Quiet on success; the exit code carries it.
pub(crate) async fn set_session_field(
    store: &Store,
    session_id: uuid::Uuid,
    field: cli::SessionField,
    value: &str,
) -> anyhow::Result<()> {
    match field {
        cli::SessionField::Title => {
            let title = crate::store::normalize_title(value)?;
            store
                .update_session(session_id, crate::store::SessionPatch {
                    title: Some(title.clone()),
                    ..Default::default()
                })
                .await?;
            match title {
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
            store
                .update_session(session_id, crate::store::SessionPatch {
                    pinned: Some(pinned),
                    ..Default::default()
                })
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
    store: &Store,
    query: &str,
    limit: u32,
    include_children: bool,
    format: cli::OutputFormat,
) -> anyhow::Result<()> {
    let found = store
        .search_sessions(
            query,
            limit as usize,
            crate::store::SessionReach::Store(crate::store::SessionFilter {
                include_children,
                ..Default::default()
            }),
        )
        .await?;
    if format == cli::OutputFormat::Json {
        let views: Vec<crate::view::SessionMatchView> = found
            .iter()
            .map(|found| {
                crate::view::SessionMatchView::new(found, meka_base::error::MekaError::sentence)
            })
            .collect();
        cli::write_json_listing("sessions", &views)?;
        return Ok(());
    }
    if found.is_empty() {
        meka_base::streams::write_stderr_line("No matches.");
        return Ok(());
    }
    let resolvable = store.all_session_ids().await?;
    crate::render::write_stdout(meka_base::text::format_table(
        &SEARCH_COLUMNS,
        &search_rows(&found, &resolvable),
    ))?;
    Ok(())
}

/// One row per match, the id shortened the way [`session_rows`] shortens it.
fn search_rows(found: &[crate::store::SessionMatch], resolvable: &[String]) -> Vec<Vec<String>> {
    let ids: Vec<String> = found
        .iter()
        .map(|found| found.session.id.to_string())
        .collect();
    let id_width = meka_base::text::unique_prefix_len_within(
        ids.iter().map(String::as_str),
        resolvable.iter().map(String::as_str),
    )
    .max("ID".len());
    found
        .iter()
        .zip(&ids)
        .map(|(found, id)| {
            vec![
                id.get(..id_width).unwrap_or(id).to_string(),
                format_stored_timestamp(&found.session.updated_at, Precision::Minutes),
                meka_base::text::prose_cell(&found.session.title),
                found
                    .excerpt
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
/// permission the row records. Not the whole first message, which `session_info` has already cut to
/// its title before this sees it; `meka session export` is the surface that has all of it.
async fn show_session(
    store: &Store,
    session_id: uuid::Uuid,
    format: cli::OutputFormat,
) -> anyhow::Result<()> {
    let session = store
        .session_info(session_id)
        .await?
        .ok_or(meka_base::error::MekaError::SessionNotFound(session_id))?;
    if format == cli::OutputFormat::Json {
        cli::write_json(&SessionView::new(
            &session,
            meka_base::error::MekaError::sentence,
        ))?;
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
    store: &Store,
    session_id: uuid::Uuid,
    turns: usize,
) -> anyhow::Result<()> {
    // Rejected before anything else: `Conversation::rewind(0)` returns `None` unconditionally, so
    // the error below would otherwise say the session has "fewer than 0 turn(s)".
    if turns == 0 {
        anyhow::bail!("`-n` must be 1 or more");
    }
    // Held for the whole read-modify-write. A screen, `meka serve`, or `meka acp` holding this
    // session has its own in-memory conversation that would overwrite the rewind on its next turn.
    if !store.session_exists(session_id).await? {
        return Err(meka_base::error::MekaError::SessionNotFound(session_id).into());
    }
    let _lock = store.lock_session(session_id)?;

    let events = store.load_events(session_id).await?;
    let mut conversation = conversation::Conversation::from_events(events);

    let Some(event) = conversation.rewind(turns) else {
        anyhow::bail!("nothing to rewind: session {session_id} has fewer than {turns} turn(s)");
    };
    store.save_rewind(session_id, &event).await?;

    let rewound = meka_base::text::counted(turns as u64, "turn", "turns");
    let remain = meka_base::text::counted(conversation.len() as u64, "message", "messages");
    tracing::info!("rewound {rewound} of session {session_id}; {remain} remain");
    Ok(())
}

pub(crate) async fn list_sessions(
    store: &Store,
    limit: u32,
    include_children: bool,
    project: Option<String>,
    format: cli::OutputFormat,
) -> anyhow::Result<()> {
    let (sessions, _next_cursor) = store
        .list_sessions(limit, None, &crate::store::SessionFilter {
            include_children,
            project,
            ..Default::default()
        })
        .await?;

    if format == cli::OutputFormat::Json {
        let views: Vec<SessionView> = sessions
            .iter()
            .map(|session| SessionView::new(session, meka_base::error::MekaError::sentence))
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
    let resolvable = store.all_session_ids().await?;
    let with_project = !store.project_names().await?.is_empty();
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
    sessions: &[crate::store::SessionSummary],
    resolvable: &[String],
    with_project: bool,
) -> Vec<Vec<String>> {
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
pub(crate) async fn export_session(
    store: &Store,
    session_id: uuid::Uuid,
    output: Option<&str>,
    format: cli::SessionExportFormat,
) -> anyhow::Result<Option<std::path::PathBuf>> {
    if !store.session_exists(session_id).await? {
        return Err(meka_base::error::MekaError::SessionNotFound(session_id).into());
    }

    let (body, default_ext) = match format {
        cli::SessionExportFormat::Markdown => {
            // Export the log as history so pre-compaction turns are included. Compaction only hides
            // older turns from the model (it appends a boundary, never deletes), so the export
            // walks the log and renders every turn once plus a marker at each compaction point.
            let events = store.load_history(session_id).await?;
            let scratchpad_entries: std::collections::HashMap<String, String> = store
                .load_all_scratchpad_entries(session_id)
                .await?
                .into_iter()
                .collect();
            (
                conversation::format_session_as_markdown(
                    session_id,
                    events
                        .iter()
                        .map(|recorded| (&recorded.event, recorded.reply.as_ref())),
                    &scratchpad_entries,
                ),
                "md",
            )
        }
        cli::SessionExportFormat::Json => {
            let export = crate::store::export::build_session_export(store, session_id).await?;
            (serde_json::to_string_pretty(&export)?, "json")
        }
    };

    match output {
        Some("-") => {
            crate::render::write_stdout(&body)?;
            Ok(None)
        }
        Some(path) => {
            write_export(std::path::Path::new(path), &body)?;
            tracing::info!("exported session to {path}");
            Ok(Some(std::path::PathBuf::from(path)))
        }
        None => {
            let path = std::path::PathBuf::from(format!("session-{session_id}.{default_ext}"));
            write_export(&path, &body)?;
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

/// Recreate a session tree from a JSON export, read from `input` (`-` for stdin), under fresh ids.
/// The new root id is the command's output; everything else said about it goes to stderr.
pub(crate) async fn import_session(
    store: &Store,
    input: &str,
    overrides: meka_base::config::CliOverrides,
    environment: &meka_base::config::Environment,
    directories: &meka_base::paths::Directories,
) -> anyhow::Result<()> {
    // A `config.toml` that did not parse leaves nothing to check an archive's profile name
    // against, so the import is refused ahead of the first write rather than writing that name
    // unchecked. Here rather than in `main.rs`, whose unreadable-config arm serves every
    // subcommand and has to stay open for the ones that repair the file.
    let config = meka_base::config::ResolvedConfig::resolve(overrides, environment, directories);
    config.require_readable_config()?;
    let raw = if input == "-" {
        let mut buffer = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut buffer)
            .map_err(|error| anyhow::anyhow!("failed to read stdin: {error}"))?;
        buffer
    } else {
        std::fs::read_to_string(input)
            .map_err(|error| anyhow::anyhow!("failed to read '{input}': {error}"))?
    };
    let export = crate::store::export::parse_session_export(raw.as_bytes())?;

    // Version mismatch, an empty archive and a profile nothing here configures all surface here,
    // worded for the person who ran the command: the archive is theirs, so a refusal is about
    // their input. An image blob nobody holds is refused the same way by `import_sessions`, ahead
    // of its write.
    let crate::store::export::ImportPlan {
        records,
        blobs,
        root_new_id,
    } = crate::store::export::plan_import(export, crate::store::export::ImportInstallation {
        // The flag as passed, and the default the file picks without it.
        selected: config.request.requested_profile.as_deref(),
        default: config.configured_default_profile.as_deref(),
        configured: Some(&config.profiles),
        projects: store.project_names().await?,
        permission: config.permission,
        approvals: config.approvals,
        accept_directory: meka_base::workspace::judge_directory,
    })?;
    let count = records.len();
    store.import_sessions(records, blobs).await?;

    meka_base::streams::write_stderr_line(format!(
        "Imported {count} session(s); resume the root with `meka -r {root_new_id}`"
    ));
    // The one line a script reads: the id it can resume.
    crate::render::write_stdout_line(root_new_id)?;
    Ok(())
}

/// Remove the named sessions, every session, or those not updated for `older_than_days`.
pub(crate) async fn delete_sessions(
    store: &Store,
    session_ids: &[uuid::Uuid],
    all: bool,
    older_than_days: Option<u64>,
) -> anyhow::Result<()> {
    if all {
        let sweep = store.delete_all_sessions().await?;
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
        let sweep = store
            .delete_expired_sessions(std::time::Duration::from_secs(days.saturating_mul(86_400)))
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

    let mut deleted = 0u64;
    // Reported at the end rather than returned at the first refusal. Every id the user named is a
    // separate request, and one of them being in use is no reason to leave the rest of the list
    // untried, nor to swallow the count of what did go, which returning early also did.
    let mut refused = Vec::new();
    for session_id in session_ids {
        // The refusing door, not the plain one: this is a session this process has never had open,
        // and deleting one another Meka is mid-conversation on cascades its messages away
        // underneath a live agent, which then fails every remaining turn on a foreign-key
        // violation.
        match store.delete_session_unless_attached(*session_id).await {
            Ok(true) => deleted += 1,
            // A refusal like any other: the user named this id and it did not go away, which a
            // script must be able to tell from success. Reachable without a race by naming one
            // session twice (a prefix and its full id), where the second pass finds it gone.
            Ok(false) => {
                meka_base::streams::write_stderr_line(
                    meka_base::error::MekaError::SessionNotFound(*session_id).to_string(),
                );
                refused.push(*session_id);
            }
            Err(error) => {
                meka_base::streams::write_stderr_line(format!(
                    "Cannot remove {session_id}: {error}"
                ));
                refused.push(*session_id);
            }
        }
    }

    if deleted > 0 {
        store.optimize_search_index().await?;
    }
    tracing::info!("removed {deleted} session(s)");
    // A non-zero exit, because the user named these and a silent skip is indistinguishable from
    // success. The per-id reasons are already on stderr; this is what a script reads.
    if !refused.is_empty() {
        // Does not name a cause. Every `Err` lands here, and `delete_session_unless_attached`
        // returns a database error as readily as a lock refusal, so claiming "another Meka has
        // them open" would report a full disk as a busy session. The per-id lines above carry the
        // real reason; this is the summary a script reads.
        anyhow::bail!(
            "{} of {} session(s) were not removed; see the errors above",
            refused.len(),
            session_ids.len()
        );
    }
    Ok(())
}

/// Say what a sweep spared, because a count of deletions alone reads as "everything matched went".
///
/// `warn!` rather than `info!`: the user asked for these to be gone and some of them are not, which
/// is a fallback they should see at the default level rather than a lifecycle signpost.
pub(crate) fn report_sessions_left_open(sweep: crate::store::SessionSweep) {
    if sweep.attached_elsewhere > 0 {
        tracing::warn!(
            "left {attached} session(s) alone: another Meka process has them open; close it and \
             run this again",
            attached = sweep.attached_elsewhere
        );
    }
}

/// Hold a session still while its conversation is copied out of it.
///
/// Both CLI doors that copy a conversation read a run of rows that a concurrent turn may be halfway
/// through writing. `Agent::run_turn` persists the user message *eagerly*, before the provider has
/// answered, so a copy taken mid-turn ends on an unanswered user message: the fork reads `user,
/// user, assistant` from its first resumed turn onward, and an exported snapshot reproduces that
/// shape through `meka session import`. It happens every time a session that is thinking is forked.
///
/// `meka session rewind` takes this lock too. Fork probes inside `Store::fork_session_locked`,
/// where every fork door reaches it; export is the door left here.
///
/// Deliberately *not* pushed down into [`export_session`]: the screen's `/export` acts on the
/// session the screen is already holding, and `flock` is per open file description, so asking again
/// inside the same process would refuse a session that is legitimately ours.
pub(crate) fn hold_still_for_a_copy(
    store: &Store,
    session_id: uuid::Uuid,
) -> anyhow::Result<meka_base::fs::FileLock> {
    store
        .lock_session(session_id)
        .map_err(cannot_copy_while_written)
}

/// The remedy for a copy refused because another process holds the source, for the two CLI doors
/// that copy a conversation; any other error passes through as itself.
fn cannot_copy_while_written(error: meka_base::error::MekaError) -> anyhow::Error {
    match error {
        meka_base::error::MekaError::SessionLocked(_) => anyhow::anyhow!(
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
