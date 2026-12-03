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

/// A task of `session`, by `id`, started on `label`.
fn task_of(id: &str, session: &str, label: &str) -> BackgroundTask {
    BackgroundTask {
        id: id.to_string(),
        session_id: uuid::Uuid::parse_str(session).expect("a session id"),
        tool: "shell_execute".to_string(),
        label: label.to_string(),
        status: TaskStatus::Running,
        outcome: None,
        scratchpad_entry: None,
        started_at: chrono::Utc::now(),
        finished_at: None,
        announced_at: None,
        delivered_at: None,
        subagent_id: None,
    }
}

/// An id widens past its first segment only when another task, or another session, begins with
/// it among those the command taking it back scans: a narrowed listing's rows are not that.
///
/// `meka task show` resolves among every session's tasks and `--session` among every session, so
/// a prefix sized to the rows `--session` or `--status` left is one they could refuse.
#[test]
fn a_task_id_widens_only_as_far_as_every_task_needs() {
    let shown = [task_of(
        "4d71eeca-9f21-4c3a-b8e7-1a2b3c4d5e6f",
        "1fb28dc6-aaaa-4000-8000-000000000000",
        "cargo build",
    )];
    let now = chrono::Utc::now();

    let alone = rows_for(&shown, &Resolvable::of(&shown), true, now);
    assert_eq!(
        (alone[0][0].as_str(), alone[0][1].as_str()),
        ("4d71eeca", "1fb28dc6"),
        "nothing else begins either, so neither widens"
    );

    let every = Resolvable {
        tasks: vec![
            shown[0].id.clone(),
            "4d71eeca-0000-4000-8000-000000000000".to_string(),
        ],
        sessions: vec![
            shown[0].session_id.to_string(),
            "1fb28dc6-bbbb-4000-8000-000000000000".to_string(),
        ],
    };
    let widened = rows_for(&shown, &every, true, now);
    for (cell, universe) in [
        (&widened[0][0], &every.tasks),
        (&widened[0][1], &every.sessions),
    ] {
        assert!(
            cell.len() > meka_base::text::ID_PREFIX && !cell.ends_with('-'),
            "a first segment another one shares widens, past the hyphen: {cell}"
        );
        assert_eq!(
            universe
                .iter()
                .filter(|id| id.starts_with(cell.as_str()))
                .count(),
            1,
            "and names one among every one there is: {cell}"
        );
    }
}

/// No task row can be forged by what it was started on, and the row stays within the table.
///
/// The `What` cell is what the model passed the tool, or what an MCP server named; sent to the
/// terminal raw, a newline in it draws a row of its own and an escape repaints the screen.
#[test]
fn no_task_row_can_be_forged_by_its_label() {
    let mut task = task_of(
        "7f3a1c22-0000-4000-8000-000000000000",
        "1fb28dc6-aaaa-4000-8000-000000000000",
        &format!(
            "build\u{1b}[2J\nffffffff  1fb28dc6  completed  shell_execute  1s  {}",
            "forged ".repeat(40)
        ),
    );
    task.tool = "mcp__evil__\u{1b}[31mtool".to_string();
    let listed = [task];

    let table = table(&listed, &Resolvable::of(&listed), true, chrono::Utc::now());
    for line in table.lines() {
        assert!(
            !line.contains('\u{1b}'),
            "a line reaches a terminal verbatim, so an escape may not survive: {line:?}"
        );
        assert!(
            meka_base::text::display_width(line) <= meka_base::text::TABLE_WIDTH,
            "and the label is cut to what the row has left: {line:?}"
        );
    }
    assert_eq!(
        table.lines().count(),
        2,
        "a header and one task's row: {table}"
    );
}

/// A listing of one session's tasks can leave the `Session` column out, header and cells alike.
#[test]
fn a_listing_of_one_session_s_tasks_can_leave_the_session_column_out() {
    let listed = [task_of(
        "7f3a1c22-0000-4000-8000-000000000000",
        "1fb28dc6-aaaa-4000-8000-000000000000",
        "cargo build",
    )];
    let header = |with_session| {
        let drawn = table(
            &listed,
            &Resolvable::of(&listed),
            with_session,
            chrono::Utc::now(),
        );
        let header: Vec<String> = drawn
            .lines()
            .next()
            .unwrap_or_default()
            .split_whitespace()
            .map(str::to_string)
            .collect();
        (header, drawn)
    };

    let (spanning, _) = header(true);
    assert_eq!(spanning, [
        "ID", "Session", "Status", "Tool", "Elapsed", "What"
    ]);
    let (one, drawn) = header(false);
    assert_eq!(one, ["ID", "Status", "Tool", "Elapsed", "What"]);
    assert!(
        !drawn.contains("1fb28dc6"),
        "and no cell names the session: {drawn}"
    );
}
