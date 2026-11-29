//! `meka task`: background tasks listed and shown from the shell. Nothing here starts or stops one:
//! the decision to detach belongs to the agent making the call, and a task runs in the process
//! holding its session, so a cancel recorded from a shell would say canceled of a run that goes on.

use meka_base::{error::Result, task::TaskStatus};
use meka_host::render::task::{Resolvable, no_tasks, show_lines, table};
use meka_runtime::{process::Runtime, tree::TaskFilter};

use crate::cli::{OutputFormat, TaskAction};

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
        let views: Vec<meka_runtime::view::BackgroundTaskView> =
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
    meka_host::render::write_stdout(table(&listed, &resolvable, true, chrono::Utc::now()))?;
    Ok(())
}

/// `meka task show <id>`: one task in full, by its id or a unique prefix of one among every
/// session's tasks, since the operator has an id and no session.
async fn show(runtime: &Runtime, prefix: &str, format: OutputFormat) -> Result<()> {
    let task = runtime.tasks().resolve(prefix, None).await?;
    if format == OutputFormat::Json {
        crate::cli::write_json(&meka_runtime::view::BackgroundTaskView::from(task))?;
        return Ok(());
    }
    meka_host::render::write_stdout(show_lines(&task, chrono::Utc::now()))?;
    Ok(())
}
