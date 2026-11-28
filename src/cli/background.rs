//! `meka task`, and how a background task is shown outside the agent: the listing `meka task list`
//! prints, the lines `meka task show` and `/task show` print, and what `/task cancel` says, the
//! screen's and an editor's alike. Nothing here starts or stops one: the decision to detach belongs
//! to the agent making the call, and a task runs in the process holding its session, so a cancel
//! recorded from a shell would say canceled of a run that goes on.

use meka_base::{
    error::Result,
    task::{BackgroundTask, TaskStatus},
    text::Column,
};

use crate::{
    cli::{OutputFormat, TaskAction},
    runtime::{process::Runtime, tree::TaskFilter},
};

/// `meka task`, on a process that opens no session: a session another process holds is read as
/// any other.
pub(crate) async fn run(runtime: &Runtime, action: &TaskAction) -> anyhow::Result<()> {
    match action {
        TaskAction::List {
            session,
            status,
            format,
        } => list(runtime, session.as_deref(), *status, *format).await,
        TaskAction::Show { id, format } => show(runtime, id, *format).await,
    }
    .map_err(Into::into)
}

/// `meka task list`: every session's tasks, or one session's, or those in one status, newest
/// first.
async fn list(
    runtime: &Runtime,
    session: Option<&str>,
    status: Option<TaskStatus>,
    format: OutputFormat,
) -> Result<()> {
    // A prefix, as `meka -r` and `meka schedule list --session` accept and as the `Session` column
    // prints.
    let session = match session {
        Some(raw) => Some(runtime.resolve(raw).await?),
        None => None,
    };
    let tasks = runtime.tasks();
    let listed = tasks.list(TaskFilter { session, status }).await?;
    if format == OutputFormat::Json {
        let views: Vec<crate::view::BackgroundTaskView> =
            listed.into_iter().map(Into::into).collect();
        crate::cli::write_json_listing("tasks", &views)?;
        return Ok(());
    }
    if listed.is_empty() {
        // stderr: an empty list is a status note, not the data a script asked for.
        meka_base::streams::write_stderr_line(no_tasks());
        return Ok(());
    }
    // Every task and every session, not the rows, once the listing is narrowed: `show` and
    // `--session` still scan the whole store, so an id sized to the rows is one they could refuse.
    let resolvable = match (session, status) {
        (None, None) => Resolvable::of(&listed),
        _ => Resolvable {
            tasks: tasks
                .list(TaskFilter::default())
                .await?
                .into_iter()
                .map(|task| task.id)
                .collect(),
            sessions: runtime.catalog().ids().await?,
        },
    };
    crate::render::write_stdout(table(&listed, &resolvable, true, chrono::Utc::now()))?;
    Ok(())
}

/// `meka task show <id>`: one task in full, by its id or a unique prefix of one among every
/// session's tasks, since the operator has an id and no session.
async fn show(runtime: &Runtime, prefix: &str, format: OutputFormat) -> Result<()> {
    let task = runtime.tasks().resolve(prefix, None).await?;
    if format == OutputFormat::Json {
        crate::cli::write_json(&crate::view::BackgroundTaskView::from(task))?;
        return Ok(());
    }
    crate::render::write_stdout(show_lines(&task, chrono::Utc::now()))?;
    Ok(())
}

/// What a printed prefix will be resolved against: the tasks and the sessions the command that
/// takes it back scans.
pub(crate) struct Resolvable {
    tasks: Vec<String>,
    sessions: Vec<String>,
}

impl Resolvable {
    /// The rows as their own universe: the truth for a listing nothing narrowed, and for one
    /// session's tasks where the id is resolved in that session alone.
    pub(crate) fn of(tasks: &[BackgroundTask]) -> Self {
        Self {
            tasks: tasks.iter().map(|task| task.id.clone()).collect(),
            sessions: tasks
                .iter()
                .map(|task| task.session_id.to_string())
                .collect(),
        }
    }
}

/// The task listing's columns: the id every task command takes back, the session it reports to
/// when the rows span sessions, its status, the tool for information, how long it ran, and what it
/// was started on spending the rest.
fn columns(with_session: bool) -> Vec<Column> {
    let mut columns = vec![Column::content("ID")];
    if with_session {
        columns.push(Column::content("Session"));
    }
    columns.extend([
        Column::content("Status"),
        Column::capped("Tool", meka_base::text::NAME_WIDTH),
        Column::content("Elapsed"),
        Column::remainder("What"),
    ]);
    columns
}

/// The task listing as a terminal shows it, the `Session` column among the rest when
/// `with_session`. Each id is cut to the shortest prefix that names its task, or its session,
/// among `resolvable`'s, and never below the usual eight.
pub(crate) fn table(
    tasks: &[BackgroundTask],
    resolvable: &Resolvable,
    with_session: bool,
    now: chrono::DateTime<chrono::Utc>,
) -> String {
    meka_base::text::format_table(
        &columns(with_session),
        &rows_for(tasks, resolvable, with_session, now),
    )
}

/// One row per task, separated from printing so the widths can be asserted. The `What` cell is
/// what the model passed the tool, so it reaches [`meka_base::text::format_table`] raw, which
/// sanitizes and cuts it.
fn rows_for(
    tasks: &[BackgroundTask],
    resolvable: &Resolvable,
    with_session: bool,
    now: chrono::DateTime<chrono::Utc>,
) -> Vec<Vec<String>> {
    let task_width = meka_base::text::unique_prefix_len_within(
        tasks.iter().map(|task| task.id.as_str()),
        resolvable.tasks.iter().map(String::as_str),
    )
    .max(meka_base::text::ID_PREFIX);
    let sessions: Vec<String> = tasks
        .iter()
        .map(|task| task.session_id.to_string())
        .collect();
    let session_width = meka_base::text::unique_prefix_len_within(
        sessions.iter().map(String::as_str),
        resolvable.sessions.iter().map(String::as_str),
    )
    .max(meka_base::text::ID_PREFIX);

    tasks
        .iter()
        .zip(&sessions)
        .map(|(task, session)| {
            let mut row = vec![task.id.get(..task_width).unwrap_or(&task.id).to_string()];
            if with_session {
                row.push(session.get(..session_width).unwrap_or(session).to_string());
            }
            row.extend([
                task.status.name().to_string(),
                task.tool.clone(),
                meka_tools::background::format_elapsed(task, now),
                meka_base::text::prose_cell(&task.label),
            ]);
            row
        })
        .collect()
}

/// What a listing of a session's tasks, or every session's, says when there are none.
pub(crate) fn no_tasks() -> &'static str {
    "No background tasks."
}

/// What a cancel of every running task of a session says when none was running.
pub(crate) fn none_running() -> &'static str {
    "No running background tasks."
}

/// What a cancel says of the `count` tasks it told to stop.
pub(crate) fn canceling(count: usize) -> String {
    format!(
        "Canceling {}",
        meka_base::text::counted(count as u64, "background task", "background tasks")
    )
}

/// What a cancel of `task` says when it had finished before the cancel reached it.
pub(crate) fn already_finished(task: &BackgroundTask) -> String {
    format!("Background task {} had already finished.", task.short_id())
}

/// One `name: value` line per field, separated from printing so the alignment and the sanitizing
/// can be asserted. Five of the values are model-authored or server-chosen, and this is the one
/// surface that prints them untruncated.
pub(crate) fn show_lines(
    task: &meka_base::task::BackgroundTask,
    now: chrono::DateTime<chrono::Utc>,
) -> String {
    let mut fields = vec![
        ("id", task.id.clone()),
        ("session", task.session_id.to_string()),
        ("status", task.status.name().to_string()),
        (
            "tool",
            meka_base::text::sanitize_to_line(&task.tool, usize::MAX),
        ),
        ("elapsed", meka_tools::background::format_elapsed(task, now)),
        (
            "started",
            meka_base::text::format_timestamp(task.started_at, meka_base::text::Precision::Seconds),
        ),
        ("finished", match task.finished_at {
            Some(at) => meka_base::text::format_timestamp(at, meka_base::text::Precision::Seconds),
            None => "-".to_string(),
        }),
        (
            "what",
            meka_base::text::sanitize_to_line(&task.label, usize::MAX),
        ),
    ];
    // Named before the result is printed, because the result below is then only the part that fit.
    // `render_outcomes` and `task_list` both tell the model where the rest went; this is the
    // human-facing surface that claims to print the outcome in full, so it is the one place the
    // pointer cannot be missing.
    if let Some(scratchpad) = &task.scratchpad_entry {
        fields.push((
            "full output",
            format!(
                "scratchpad entry {}",
                meka_base::text::sanitize_to_line(scratchpad, usize::MAX)
            ),
        ));
    }
    if task.outcome.is_some() {
        fields.push(("result", String::new()));
    }
    let mut out = meka_base::text::format_fields(&fields);
    if let Some(outcome) = &task.outcome {
        // Sanitized per line rather than collapsed to one: an outcome is program output and its
        // line structure is most of what makes it readable. Indented, because it is not: a program
        // whose stdout contains `status:    completed` would otherwise render exactly like the
        // fields above it, and this command exists to be believed about what a task did.
        for line in outcome.lines() {
            out.push_str("  ");
            out.push_str(&meka_base::text::sanitize_to_line(line, usize::MAX));
            out.push('\n');
        }
    }
    out
}

#[cfg(test)]
mod tests;
