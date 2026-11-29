use super::*;

/// An item left by `source`, saying `body`.
fn item(source: Option<&str>, body: &str) -> InboxItem {
    InboxItem {
        id: Uuid::new_v4(),
        session_id: Uuid::new_v4(),
        class: InboxClass::Followup,
        origin: InboxOrigin::Sent {
            source: source.map(str::to_string),
        },
        body: body.to_string(),
        created_at: chrono::Utc::now(),
        attempts: 0,
        not_before: None,
        last_error: None,
        appended_at: None,
        delivered_at: None,
        withdrawn_at: None,
        failure: None,
    }
}

/// No inbox row can be forged by its message or by who it says it is from, and the row stays
/// within the table.
///
/// Both are a client's words, sent through `POST /v1/sessions/{id}/inbox` or `meka inbox add`;
/// sent to the terminal raw, a newline in one draws a row of its own and an escape repaints the
/// screen.
#[test]
fn no_inbox_row_can_be_forged_by_its_message() {
    let listed = [item(
        Some("bot\u{1b}[31m"),
        &format!(
            "hello\u{1b}[2J\n00000000-0000-4000-8000-000000000000  followup  pending  {}",
            "forged ".repeat(40)
        ),
    )];

    let table = table(&listed, &[]);
    for line in table.lines() {
        assert!(
            !line.contains('\u{1b}'),
            "a line reaches a terminal verbatim, so an escape may not survive: {line:?}"
        );
        assert!(
            meka_base::text::display_width(line) <= meka_base::text::TABLE_WIDTH,
            "and the message is cut to what the row has left: {line:?}"
        );
    }
    assert_eq!(
        table.lines().count(),
        2,
        "a header and one item's row: {table}"
    );
}

/// The widest row the listing draws fits the table: an item's whole id, the longest class and
/// state an open item has, a sender's name at its cap and a fire's schedule, each with a message
/// left to read.
#[test]
fn the_widest_inbox_row_fits_the_table() {
    let mut named = item(
        Some(&"bridge-".repeat(8)),
        "look at the build before the release",
    );
    named.class = InboxClass::Interrupt;
    named.appended_at = Some(chrono::Utc::now());
    let mut fire = item(None, "check whether the nightly run has finished");
    fire.origin = InboxOrigin::Fire(meka_base::inbox::Fire {
        schedule_id: "7f3a1b2c-0000-4000-8000-000000000000".to_string(),
        gate_output: None,
        occurrences: 1,
        due_at: chrono::Utc::now(),
        fired_at: chrono::Utc::now(),
    });

    let table = table(&[named, fire], &[]);
    let lines: Vec<&str> = table.lines().collect();
    assert_eq!(lines.len(), 3, "a header and a row an item: {table}");
    for line in &lines {
        assert!(
            meka_base::text::display_width(line) <= meka_base::text::TABLE_WIDTH,
            "{line:?}"
        );
    }
    assert!(lines[1].contains("  interrupt  appended  "), "{table}");
    assert!(lines[1].contains("  look at the build"), "{table}");
    assert!(lines[2].contains("  schedule 7f3a1b2c  "), "{table}");
    assert!(lines[2].contains("  check whether"), "{table}");
}
