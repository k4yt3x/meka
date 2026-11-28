//! How a background task is shown in full outside the agent: the lines the screen's `/task show`
//! prints. Nothing here starts one: the decision to detach belongs to the agent making the call.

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
