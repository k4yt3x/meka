use super::*;

fn rows(terminal: &ratatui::Terminal<ratatui::backend::TestBackend>) -> Vec<String> {
    let buffer = terminal.backend().buffer();
    (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol().to_string())
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect()
}

/// A picker can set its facts flush with the right edge, one column short of it, whatever
/// the length of the title before them.
#[test]
fn a_picker_s_facts_can_stand_at_the_edge() {
    let choices = [("a", "x"), ("a longer title", "yy")]
        .iter()
        .map(|(label, facts)| Choice {
            label: (*label).to_string(),
            key: None,
            description: Some((*facts).to_string()),
        })
        .collect();
    let mut panel = Panel::with_choices(Vec::new(), choices, 0).with_facts_at_the_edge();
    let backend = ratatui::backend::TestBackend::new(40, 4);
    let mut terminal = ratatui::Terminal::new(backend).expect("a test terminal");
    terminal
        .draw(|frame| panel.draw(frame, frame.area()))
        .expect("a frame");
    let shown = rows(&terminal);
    assert_eq!(shown[0].len(), 39, "{shown:#?}");
    assert!(
        shown[0].starts_with("  a ") && shown[0].ends_with("x"),
        "{shown:#?}"
    );
    assert_eq!(shown[1].len(), 39, "{shown:#?}");
    assert!(
        shown[1].starts_with("  a longer title ") && shown[1].ends_with("yy"),
        "{shown:#?}"
    );
}

/// PgUp and PgDn move the pick by the rows the panel showed, Ctrl+Home and Ctrl+End to the
/// ends, so a long list is crossed without a key per row.
#[test]
fn a_pick_moves_by_the_page_and_to_the_ends() {
    let choices = (1..=30)
        .map(|n| Choice {
            label: format!("choice {n}"),
            key: None,
            description: None,
        })
        .collect();
    let mut panel = Panel::with_choices(Vec::new(), choices, 0);
    let backend = ratatui::backend::TestBackend::new(40, 6);
    let mut terminal = ratatui::Terminal::new(backend).expect("a test terminal");
    terminal
        .draw(|frame| panel.draw(frame, frame.area()))
        .expect("a frame");
    panel.page_next(100);
    assert_eq!(panel.picked(), Some(5), "five rows were shown");
    panel.pick_last();
    assert_eq!(panel.picked(), Some(29));
    panel.page_previous(100);
    assert_eq!(panel.picked(), Some(24));
    panel.pick_first();
    assert_eq!(panel.picked(), Some(0));
}

/// A filtering picker opens browsing; `/` starts typing, the choices the text matches are
/// what is shown, a pick names the choice by its place among all of them, and stopping
/// keeps the text.
#[test]
fn a_filtering_picker_picks_among_what_it_shows() {
    let choices = ["alpha work", "beta home", "gamma work"]
        .iter()
        .map(|label| Choice {
            label: (*label).to_string(),
            key: None,
            description: None,
        })
        .collect();
    let mut panel = Panel::with_choices(Vec::new(), choices, 0).with_filter();
    assert!(!panel.is_typing(), "a filtering picker opens browsing");
    panel.start_filtering();
    assert!(panel.is_typing());
    for character in "work".chars() {
        panel.filter_type(character);
    }
    assert_eq!(
        panel.choice_for_key('2'),
        None,
        "a digit is typed, not a pick"
    );
    panel.stop_filtering();
    assert!(!panel.is_typing());
    assert_eq!(panel.picked(), Some(0));
    panel.pick_next();
    assert_eq!(
        panel.picked(),
        Some(2),
        "the second match is the third choice"
    );
    panel.pick_next();
    assert_eq!(
        panel.picked(),
        Some(2),
        "the cursor stops at the last match"
    );
    assert_eq!(
        panel.choice_for_key('2'),
        Some(2),
        "a digit counts the choices shown"
    );
    let backend = ratatui::backend::TestBackend::new(50, 5);
    let mut terminal = ratatui::Terminal::new(backend).expect("a test terminal");
    terminal
        .draw(|frame| panel.draw(frame, frame.area()))
        .expect("a frame");
    let shown = rows(&terminal);
    assert_eq!(shown[0], "  alpha work", "{shown:#?}");
    assert_eq!(shown[1], "  gamma work", "{shown:#?}");
    assert!(
        shown[4].ends_with(" · /work"),
        "the footer shows the text: {shown:#?}"
    );
    for _ in 0..4 {
        panel.filter_erase();
    }
    assert_eq!(panel.picked(), Some(0));
    panel.pick_next();
    assert_eq!(panel.picked(), Some(1), "every choice is back");
}

/// A picker with more choices than the panel has rows scrolls them to keep the pick in view,
/// so Enter runs what is seen.
#[test]
fn a_picker_taller_than_its_panel_keeps_the_pick_in_view() {
    let choices = (1..=30)
        .map(|n| Choice {
            label: format!("choice {n}"),
            key: None,
            description: None,
        })
        .collect();
    let mut panel = Panel::with_choices(Vec::new(), choices, 24);
    let backend = ratatui::backend::TestBackend::new(50, 6);
    let mut terminal = ratatui::Terminal::new(backend).expect("a test terminal");
    terminal
        .draw(|frame| panel.draw(frame, frame.area()))
        .expect("a frame");
    let shown = rows(&terminal);
    assert_eq!(shown[0], "  choice 21", "{shown:#?}");
    assert_eq!(shown[4], "  choice 25", "{shown:#?}");
    assert_eq!(shown[5], "  Enter to select · Esc to close · ↑↓ scroll");
}

/// A panel is its body under no heading, since the user typed the command, and a footer
/// naming the key that closes it, on the composer's background; a body longer than the room
/// scrolls and says how much is below.
#[test]
fn a_panel_shows_its_body_and_footer_and_scrolls_a_long_body() {
    let text: String = (1..=10).map(|n| format!("row {n}\n")).collect();
    let mut panel = Panel::with_text(&text);
    let backend = ratatui::backend::TestBackend::new(50, 6);
    let mut terminal = ratatui::Terminal::new(backend).expect("a test terminal");
    terminal
        .draw(|frame| panel.draw(frame, frame.area()))
        .expect("a frame");
    let shown = rows(&terminal);
    assert_eq!(shown[0], "  row 1");
    assert_eq!(shown[4], "  row 5");
    assert_eq!(shown[5], "  Esc to close · ↑↓ scroll · 5 below");
    let buffer = terminal.backend().buffer();
    assert_eq!(
        buffer[(buffer.area.width - 1, 2)].style().bg,
        Some(super::super::input::COMPOSER_BACKGROUND),
        "the panel wears the composer's background out to its edge"
    );
    panel.scroll_by(100);
    terminal
        .draw(|frame| panel.draw(frame, frame.area()))
        .expect("a frame");
    let shown = rows(&terminal);
    assert_eq!(
        shown[4], "  row 10",
        "the scroll clamps at the end: {shown:?}"
    );
    assert_eq!(shown[5], "  Esc to close · ↑↓ scroll · 5 above");
    assert_eq!(panel.height(50, 30), 11, "the footer and ten rows of body");
}

/// A body is scrollable where the last frame showed some of it and not all: not before a
/// frame, not where it all fits, and not where it has no row to show in.
#[test]
fn a_body_is_scrollable_only_where_some_of_it_shows_and_not_all() {
    let mut scroll = BodyScroll::default();
    assert!(!scroll.is_scrollable(), "before any frame");
    let _shown = scroll.window(5, 5);
    assert!(!scroll.is_scrollable(), "all in view");
    let _shown = scroll.window(5, 0);
    assert!(!scroll.is_scrollable(), "no row to show it in");
    let _shown = scroll.window(5, 2);
    assert!(scroll.is_scrollable());
}

/// The approval prompt's shape: a heading, a body longer than its rows, and answers under
/// it.
fn question(body_rows: usize) -> Panel {
    let body = (1..=body_rows)
        .map(|n| Line::from(format!("  row {n}")))
        .collect();
    let choices = [("Allow", 'y'), ("Deny", 'n')]
        .into_iter()
        .map(|(label, key)| Choice {
            label: label.to_string(),
            key: Some(key),
            description: None,
        })
        .collect();
    Panel::with_choices(body, choices, 0).with_heading("file_write notes.txt")
}

fn drawn(panel: &mut Panel, height: u16) -> Vec<String> {
    let backend = ratatui::backend::TestBackend::new(80, height);
    let mut terminal = ratatui::Terminal::new(backend).expect("a test terminal");
    terminal
        .draw(|frame| panel.draw(frame, frame.area()))
        .expect("a frame");
    rows(&terminal)
}

/// Under a body with answers below it, the page keys and the wheel scroll the body, a page
/// at a time at most so none of it is skipped, and the arrows go on moving the pick; the
/// footer names the keys that scroll and says how much is out of view each way. What the
/// body hides is what the answer is given to unread.
#[test]
fn a_body_over_choices_scrolls_while_the_arrows_keep_the_pick() {
    let mut panel = question(30);
    let shown = drawn(&mut panel, 10);
    assert_eq!(shown[1], "  row 1", "{shown:#?}");
    assert_eq!(shown[6], "  row 6", "{shown:#?}");
    assert_eq!(shown[7], "  Allow  y", "{shown:#?}");
    assert_eq!(
        shown[9],
        "  Enter to select · Esc to close · PgUp PgDn scroll · 24 below"
    );

    panel.pick_next();
    assert_eq!(panel.picked(), Some(1), "Down moves the pick");
    assert_eq!(drawn(&mut panel, 10)[1], "  row 1", "and leaves the body");

    panel.page_next(100);
    let shown = drawn(&mut panel, 10);
    assert_eq!(
        shown[1], "  row 7",
        "a page is the rows on screen, so the next starts under the last: {shown:#?}"
    );
    assert_eq!(panel.picked(), Some(1), "PgDn leaves the pick");
    assert_eq!(
        shown[9],
        "  Enter to select · Esc to close · PgUp PgDn scroll · 6 above · 18 below"
    );

    panel.scroll_by(2);
    assert_eq!(
        drawn(&mut panel, 10)[1],
        "  row 9",
        "the wheel scrolls it too"
    );
    panel.page_previous(3);
    assert_eq!(drawn(&mut panel, 10)[1], "  row 6");

    panel.pick_last();
    let shown = drawn(&mut panel, 10);
    assert_eq!(shown[6], "  row 30", "Ctrl+End reaches the end: {shown:#?}");
    assert_eq!(
        shown[9],
        "  Enter to select · Esc to close · PgUp PgDn scroll · 24 above"
    );
    panel.pick_first();
    assert_eq!(drawn(&mut panel, 10)[1], "  row 1");
    assert_eq!(panel.picked(), Some(1), "neither end moves the pick");
}

/// A panel too short for its answers and its body gives the body a row all the same, so
/// paging still brings every row of it into view.
#[test]
fn a_short_panel_keeps_a_row_of_the_body_over_its_choices() {
    let mut panel = question(30);
    let shown = drawn(&mut panel, 4);
    assert_eq!(
        shown[..3],
        ["file_write notes.txt", "  row 1", "  Allow  y"],
        "{shown:#?}"
    );
    panel.page_next(100);
    assert_eq!(drawn(&mut panel, 4)[1], "  row 2");
}

/// A panel with no row to spare for its body names no key that scrolls it: paging there
/// changes a count and brings nothing into view. The arrows still scroll the answers.
#[test]
fn a_panel_with_no_row_for_its_body_names_no_key_that_scrolls_it() {
    let mut panel = question(30);
    let shown = drawn(&mut panel, 3);
    assert_eq!(shown, [
        "file_write notes.txt",
        "  Allow  y",
        "  Enter to select · Esc to close · ↑↓ scroll"
    ]);
}

/// A body of more rows than a `u16` counts asks for the most the panel may have: a height
/// wrapped to nothing would leave the answers undrawn and Enter still picking the first.
#[test]
fn a_panel_s_height_is_clamped_before_it_is_narrowed() {
    let mut panel = question(usize::from(u16::MAX) + 1 - 4);
    assert_eq!(panel.height(60, 20), 20);
}

/// A text panel's words stop a column short of the right edge, a listing's description
/// wrapping under its own column; a picker's body, laid out that far already, is drawn as it
/// came rather than wrapped again.
#[test]
fn a_panel_s_words_stop_a_column_short_of_the_edge() {
    let draw = |panel: &mut Panel| {
        let backend = ratatui::backend::TestBackend::new(40, 6);
        let mut terminal = ratatui::Terminal::new(backend).expect("a test terminal");
        terminal
            .draw(|frame| panel.draw(frame, frame.area()))
            .expect("a frame");
        rows(&terminal)
    };
    let shown = draw(&mut Panel::with_text(
        "Commands:\n  /a      Pick or set whether calls above the level are asked about\n",
    ));
    assert_eq!(shown[..4], [
        "  Commands:",
        "    /a      Pick or set whether calls",
        "            above the level are asked",
        "            about",
    ]);
    let row = format!("  │ {}", "x".repeat(35));
    let shown = draw(&mut Panel::with_choices(
        vec![Line::from(row.clone())],
        vec![Choice {
            label: "Allow".to_string(),
            key: Some('y'),
            description: None,
        }],
        0,
    ));
    assert_eq!(shown[0], row, "{shown:#?}");
}

/// Choices take a cursor, a letter and a digit; a heading names what the choices are about,
/// and the keys sit in a column after the labels.
#[test]
fn a_choice_is_picked_by_the_cursor_a_letter_or_a_digit() {
    let mut panel = Panel::with_choices(
        vec![Line::from("path: notes.txt")],
        vec![
            Choice {
                label: "Allow".into(),
                key: Some('y'),
                description: None,
            },
            Choice {
                label: "Deny".into(),
                key: Some('n'),
                description: None,
            },
        ],
        0,
    )
    .with_heading("file_write notes.txt");
    assert_eq!(panel.picked(), Some(0));
    panel.pick_next();
    assert_eq!(panel.picked(), Some(1));
    panel.pick_next();
    assert_eq!(panel.picked(), Some(1), "the cursor stops at the end");
    assert_eq!(panel.choice_for_key('Y'), Some(0));
    assert_eq!(panel.choice_for_key('2'), Some(1));
    assert_eq!(panel.choice_for_key('3'), None);
    assert_eq!(panel.choice_for_key('q'), None);
    let backend = ratatui::backend::TestBackend::new(40, 6);
    let mut terminal = ratatui::Terminal::new(backend).expect("a test terminal");
    terminal
        .draw(|frame| panel.draw(frame, frame.area()))
        .expect("a frame");
    let shown = rows(&terminal);
    assert_eq!(shown[0], "file_write notes.txt");
    assert_eq!(shown[2], "  Allow  y");
    assert_eq!(shown[3], "  Deny   n");
    assert_eq!(shown[5], "  Enter to select · Esc to close");
    let buffer = terminal.backend().buffer();
    assert!(
        buffer[(0, 3)]
            .style()
            .add_modifier
            .contains(ratatui::style::Modifier::REVERSED),
        "the picked choice is the reversed row"
    );
}
