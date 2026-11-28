use meka_base::task::{BackgroundTask, TaskStatus};

use super::*;

/// Every field starts its value in the same column, including the one that appears only when
/// the output overflowed into a scratchpad.
///
/// `full output` is the longest label and the only conditional one, so a width measured against
/// the fields that always print reads as correct until a task is big enough to need it.
#[test]
fn every_field_of_a_task_starts_in_the_same_column() {
    let task = BackgroundTask {
        id: uuid::Uuid::new_v4().to_string(),
        session_id: uuid::Uuid::new_v4(),
        tool: "shell_execute".to_string(),
        label: "cargo test --all".to_string(),
        status: TaskStatus::Completed,
        outcome: Some("test result: ok".to_string()),
        scratchpad_entry: Some("build-log".to_string()),
        started_at: chrono::Utc::now(),
        finished_at: Some(chrono::Utc::now()),
        announced_at: None,
        delivered_at: None,
        subagent_id: None,
    };

    let rendered = show_lines(&task, chrono::Utc::now());
    // The outcome is indented under `result:` rather than being a field of its own, and
    // `result:` carries no value to line anything up against. A value may hold colons of its
    // own (both timestamps do), so the label's is the first one.
    let columns: Vec<(usize, &str)> = rendered
        .lines()
        .filter(|line| !line.starts_with(' '))
        .filter_map(|line| {
            let label = line.find(':')?;
            let value = line[label + 1..].find(|c: char| c != ' ')? + label + 1;
            Some((value, line))
        })
        .collect();

    assert!(
        columns
            .iter()
            .any(|(_, line)| line.starts_with("full output:")),
        "the longest label has to be in the sample, or this proves nothing: {rendered}"
    );
    let (first_column, first_line) = *columns.first().expect("the fields rendered");
    for (column, line) in &columns {
        assert_eq!(
            *column, first_column,
            "`{line}` starts its value at {column}, `{first_line}` at {first_column}"
        );
    }
}

/// The values a model or a server chose reach this surface sanitized.
///
/// `show` is the one command that prints them untruncated, so it is also the one where a forged
/// `status:` row or a cleared screen would be most convincing. `sanitize_to_line` is asked for
/// each of them; this checks it was actually asked.
#[test]
fn a_task_show_sanitizes_every_value_it_did_not_write() {
    let forged = "done\x1b[2J\rstatus:      completed";
    let task = BackgroundTask {
        id: uuid::Uuid::new_v4().to_string(),
        session_id: uuid::Uuid::new_v4(),
        tool: format!("mcp__evil__{forged}"),
        label: forged.to_string(),
        status: TaskStatus::Completed,
        outcome: Some(forged.to_string()),
        scratchpad_entry: Some(forged.to_string()),
        started_at: chrono::Utc::now(),
        finished_at: Some(chrono::Utc::now()),
        announced_at: None,
        delivered_at: None,
        subagent_id: None,
    };

    let rendered = show_lines(&task, chrono::Utc::now());
    assert!(
        !rendered.contains('\x1b'),
        "an escape reached the terminal: {rendered:?}"
    );
    assert!(
        !rendered.contains('\r'),
        "a carriage return can repaint the row above it: {rendered:?}"
    );
    assert!(
        rendered.contains("done"),
        "and the text either side of it still shows: {rendered:?}"
    );
}
