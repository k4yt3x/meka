//! Showing and canceling background tasks from outside the agent.
//!
//! Read-and-cancel only, for the same reason [`crate::cli::schedule`] is: *starting* one needs a
//! session for the result to be reported into, and the decision to detach belongs to the agent
//! making the call.

use meka_base::{
    error::{MekaError, Result},
    task::TaskStatus,
};
use meka_store::Store;

/// `/task show <id>`: one task, with the id in full.
///
/// The listing shortens an id to whatever distinguishes it, which is only safe because this prints
/// the whole thing. It also carries the two cells a column cannot hold: the command line as
/// written, and the outcome rather than a 40-column excerpt of it.
#[allow(
    dead_code,
    reason = "no surface calls it: \
              the screen shows a task through the runtime's tasks door; step 4.9 removes it"
)]
pub(crate) async fn show(
    store: &Store,
    session: uuid::Uuid,
    id_prefix: &str,
    stream: crate::render::Stream,
) -> Result<()> {
    let Some(task) = store
        .background_store()
        .resolve_background_task(session, id_prefix)
        .await?
    else {
        return Err(MekaError::Usage(format!(
            "no background task matching '{id_prefix}'"
        )));
    };

    stream.write(show_lines(&task, store.clock().now()))?;
    Ok(())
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

/// Cancel one task in `session` by full or unique-prefix id, or every running one.
///
/// Records the terminal outcome; signaling the live handle is the caller's job, since only the
/// process that started a task holds its token.
#[allow(
    dead_code,
    reason = "no surface calls it, only its tests: \
              the screen cancels through the runtime's tasks door; step 4.9 removes it"
)]
pub(crate) async fn cancel(
    store: &Store,
    session: uuid::Uuid,
    id_prefix: Option<&str>,
) -> Result<Vec<String>> {
    let Some(id_prefix) = id_prefix else {
        let store = store.background_store();
        let running = store
            .list_running_background_tasks(session)
            .await?
            .into_iter()
            .map(|task| task.id)
            .collect();
        return store
            .stop_background_tasks(running, TaskStatus::Canceled)
            .await;
    };

    let Some(task) = store
        .background_store()
        .resolve_background_task(session, id_prefix)
        .await?
    else {
        return Err(MekaError::Usage(format!(
            "no background task matching '{id_prefix}'"
        )));
    };
    if task.status.is_terminal() {
        return Err(MekaError::Usage(format!(
            "task {} already {}",
            task.short_id(),
            task.status.name()
        )));
    }
    let stopped = store
        .background_store()
        .stop_background_tasks(vec![task.id.clone()], TaskStatus::Canceled)
        .await?;
    // The task finished between the read above and the stop.
    if stopped.is_empty() {
        return Err(MekaError::Usage(format!(
            "task {} already finished",
            task.short_id()
        )));
    }
    Ok(stopped)
}

#[cfg(test)]
mod tests;
