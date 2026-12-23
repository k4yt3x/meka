use super::{
    Column, Precision, TABLE_WIDTH, TOOL_SUMMARY_MAX_CHARS, clip_at_word_boundary, cut_chars,
    elide_to_width, excerpt, format_fields, format_size, format_table, format_timestamp,
    id_prefix_for_matching, prose_cell, quote_lines, short_description, take_columns,
    unknown_account, unknown_name, unknown_name_among, wrap_to_width,
};

/// Every line a reader may break at is quoted, so a payload cannot start one of its own
/// behind a break `str::lines` does not know.
#[test]
fn every_line_of_quoted_text_opens_with_the_quote_mark() {
    assert_eq!(
        quote_lines("a\nb\r\nc\rd\u{2028}e\u{2029}f"),
        "> a\n> b\n> c\n> d\n> e\n> f"
    );
    assert_eq!(quote_lines("a\n\nb"), "> a\n> \n> b");
    assert_eq!(quote_lines("\n \n"), "");
}

#[test]
fn a_prose_cell_collapses_whitespace_and_nothing_else() {
    assert_eq!(prose_cell("one\n\ntwo  three"), "one two three");
    assert_eq!(prose_cell(""), "");
}

const LISTING: [Column; 3] = [
    Column::content("ID"),
    Column::capped("Profile", 32),
    Column::remainder("Title"),
];

/// The remainder spends exactly what the others leave, so a long title lands the row on the
/// budget, cut and marked.
#[test]
fn a_table_spends_the_budget_exactly_when_prose_overflows() {
    let table = format_table(&LISTING, &[vec![
        "4d71eeca".to_string(),
        "p".repeat(40),
        "t".repeat(400),
    ]]);
    let row = table.lines().nth(1).expect("row");
    assert_eq!(super::display_width(row), TABLE_WIDTH, "{table}");
    assert!(row.ends_with("..."), "{row}");
    assert!(
        row.contains(&format!("{}...", "p".repeat(29))),
        "capped at 32: {row}"
    );
}

#[test]
fn a_short_table_stays_as_narrow_as_its_content() {
    let table = format_table(&LISTING, &[vec![
        "4d71eeca".to_string(),
        "work".to_string(),
        "hello".to_string(),
    ]]);
    assert_eq!(
        table,
        "ID        Profile  Title\n4d71eeca  work     hello\n"
    );
}

/// An identifier is what the reader retypes, so it is never cut; the remainder keeps its floor
/// and the row overruns, which is the failure the floor chooses.
#[test]
fn an_identifier_is_never_cut_and_the_remainder_keeps_its_floor() {
    let name = "n".repeat(150);
    let table = format_table(
        &[Column::content("Name"), Column::remainder("Description")],
        &[vec![name.clone(), "d".repeat(400)]],
    );
    let row = table.lines().nth(1).expect("row");
    assert!(row.starts_with(&name), "{row}");
    assert_eq!(
        super::display_width(row),
        150 + 2 + super::REMAINDER_MINIMUM,
        "{row}"
    );
    assert!(row.ends_with("..."), "{row}");
}

/// A ceiling is a ceiling, not a reservation: a capped column is as wide as its widest cell.
#[test]
fn a_capped_column_takes_only_what_its_cells_need() {
    let table = format_table(&LISTING, &[vec![
        "4d71eeca".to_string(),
        "work".to_string(),
        "t".repeat(400),
    ]]);
    let row = table.lines().nth(1).expect("row");
    assert!(row.starts_with("4d71eeca  work     t"), "{row}");
    assert_eq!(super::display_width(row), TABLE_WIDTH, "{row}");
}

#[test]
fn a_path_is_cut_in_the_middle() {
    let table = format_table(
        &[
            Column::capped("Path", 20).elided(),
            Column::content("Exists"),
        ],
        &[vec![
            "/home/someone/.config/meka/skills/deploy-service".to_string(),
            "yes".to_string(),
        ]],
    );
    let row = table.lines().nth(1).expect("row");
    assert_eq!(row, "/home/so...y-service  yes");
}

#[test]
fn a_header_is_never_cut() {
    let table = format_table(
        &[Column::capped("Priority", 3), Column::content("Name")],
        &[vec!["5".to_string(), "x".to_string()]],
    );
    assert_eq!(table, "Priority  Name\n5         x\n");
}

/// Every cell reaches a terminal, so every cell is flattened and stripped, the ones Meka wrote
/// included; a row short of cells is padded rather than misaligned.
#[test]
fn every_cell_is_sanitized_and_a_short_row_is_padded() {
    let table = format_table(&LISTING, &[
        vec![
            "4d71eeca".to_string(),
            "wo\u{1b}[31mrk".to_string(),
            "line\none".to_string(),
        ],
        vec!["ffffffff".to_string()],
    ]);
    assert_eq!(
        table,
        "ID        Profile  Title\n4d71eeca  work     line one\nffffffff\n"
    );
}

/// Every value starts two columns past the widest `label:`, a heading is written bare and does
/// not widen the column, and a label is measured in terminal columns rather than bytes.
#[test]
fn fields_line_up_on_the_widest_label_and_a_heading_stays_bare() {
    let rendered = format_fields(&[
        ("id", "7f3a".to_string()),
        ("permission", "read".to_string()),
        ("a heading that is longer", String::new()),
        ("日本", "wide".to_string()),
    ]);
    assert_eq!(
        rendered,
        "id:          7f3a\npermission:  read\na heading that is longer:\n日本:        wide\n"
    );
    assert_eq!(format_fields::<&str>(&[]), "");
}

/// The unit ladder and the one decimal. `3_145_727` is the case integer division gets wrong:
/// two and a half megabytes is not "2 MiB", and a body just under three is not "2" either.
#[test]
fn a_size_is_stated_in_binary_units_to_one_decimal() {
    assert_eq!(format_size(0), "0 B");
    assert_eq!(format_size(512), "512 B");
    assert_eq!(format_size(1_024), "1.0 KiB");
    assert_eq!(format_size(655_360), "640.0 KiB");
    assert_eq!(format_size(1_048_576), "1.0 MiB");
    assert_eq!(format_size(2_621_440), "2.5 MiB");
    assert_eq!(format_size(3_145_727), "3.0 MiB");
    assert_eq!(format_size(16 * super::MIB), "16.0 MiB");
}

/// Every precision renders the reader's local clock, ends in the offset that clock has from
/// UTC, occupies exactly the width it declares, and reads back to the instant it was given.
/// Parsed back rather than compared to a literal, so the assertion holds in every zone the test
/// runs in.
#[test]
fn a_timestamp_renders_in_local_time_with_its_offset_at_every_precision() {
    let instant = chrono::DateTime::parse_from_rfc3339("2026-09-02T22:57:28Z")
        .expect("a valid instant")
        .with_timezone(&chrono::Utc);
    let to_the_minute = instant - chrono::TimeDelta::seconds(28);
    let local_offset =
        chrono::TimeZone::offset_from_utc_datetime(&chrono::Local, &instant.naive_utc());
    for (precision, pattern, expected) in [
        (Precision::Seconds, "%Y-%m-%d %H:%M:%S %:z", instant),
        (Precision::Minutes, "%Y-%m-%d %H:%M %:z", to_the_minute),
        (
            Precision::WeekdayMinutes,
            "%a %Y-%m-%d %H:%M %:z",
            to_the_minute,
        ),
    ] {
        let rendered = format_timestamp(instant, precision);
        assert_eq!(rendered.len(), precision.width(), "{rendered}");
        assert!(
            rendered.ends_with(&local_offset.to_string()),
            "{rendered} must carry the local offset {local_offset}"
        );
        let parsed = chrono::DateTime::parse_from_str(&rendered, pattern)
            .unwrap_or_else(|error| panic!("{rendered} does not read back: {error}"));
        assert_eq!(parsed.with_timezone(&chrono::Utc), expected, "{rendered}");
    }
}

/// Both shapes of the template: the configured list, and the empty case that says so rather
/// than trailing a colon into nothing.
#[test]
fn an_unknown_name_is_refused_beside_the_names_that_exist() {
    assert_eq!(
        unknown_name("profile", "ghost", ["work", "personal"]),
        "no profile named 'ghost' (configured: work, personal)"
    );
    assert_eq!(
        unknown_name("account", "ghost", Vec::<String>::new()),
        "no account named 'ghost' (none configured)"
    );
    // Names the installation does not state are listed as what they are.
    assert_eq!(
        unknown_name_among("model", "ghost", ["a", "b"], "listed"),
        "no model named 'ghost' (listed: a, b)"
    );
    assert_eq!(
        unknown_name_among("model", "ghost", Vec::<String>::new(), "listed"),
        "no model named 'ghost' (none listed)"
    );
}

/// The hint tells the accounts configured from the credentials no account claims, since the
/// door takes a name of either kind.
#[test]
fn an_unknown_account_hint_tells_configured_from_orphaned() {
    let configured = vec!["work".to_string()];
    assert_eq!(
        unknown_account("x", &configured, &[]),
        "no account named 'x' (configured: work)"
    );
    assert_eq!(
        unknown_account("x", &configured, &["old".to_string()]),
        "no account named 'x' (configured: work); stored credentials with no account: old"
    );
}

/// The longest prefix that fits, whether the cut lands between characters or in front of a
/// wide one that would overflow, and the whole text when it fits: both ways out of the loop.
/// A flag is two regional indicators drawn as one glyph. A cut never lands between them: the
/// pair fits or it goes, and a third indicator starts the next flag.
#[test]
fn a_flag_is_cut_as_one_glyph() {
    assert_eq!(
        take_columns("abcdefghi\u{1F1FA}\u{1F1F8}x", 10),
        "abcdefghi"
    );
    assert_eq!(
        take_columns("ab\u{1F1FA}\u{1F1F8}", 4),
        "ab\u{1F1FA}\u{1F1F8}"
    );
    assert_eq!(
        take_columns("\u{1F1FA}\u{1F1F8}\u{1F1E6}\u{1F1FA}", 2),
        "\u{1F1FA}\u{1F1F8}"
    );
}

#[test]
fn take_columns_keeps_the_longest_prefix_that_fits() {
    assert_eq!(take_columns("abcdef", 3), "abc");
    assert_eq!(take_columns("漢字漢", 3), "漢");
    assert_eq!(take_columns("abc", 3), "abc");
    assert_eq!(take_columns("abc", 0), "");
}

/// Both ends survive with the marker between them and the tail takes the odd column; a text
/// that fits comes back as it is, and a budget too narrow for two ends falls back to a tail
/// cut.
#[test]
fn an_elision_keeps_both_ends_and_gives_the_tail_the_odd_column() {
    assert_eq!(elide_to_width("abcdefghij", 20), "abcdefghij");
    assert_eq!(elide_to_width("abcdefghijklmnop", 10), "abc...mnop");
    assert_eq!(elide_to_width("abcdefghij", 5), "ab...");
}

/// A zero budget in either dimension shows nothing: the caller has spent the width on indent,
/// and returning the text anyway is the unbounded row the budget exists to prevent.
#[test]
fn a_zero_budget_in_either_dimension_wraps_to_no_rows() {
    assert_eq!(wrap_to_width("abc", 0, 3), Vec::<String>::new());
    assert_eq!(wrap_to_width("abc", 10, 0), Vec::<String>::new());
}

/// A remainder that fits its row is the last row with no count in front of it, and a remainder
/// exactly as wide as the row fits.
#[test]
fn a_remainder_that_fits_is_the_last_row_without_a_count() {
    assert_eq!(wrap_to_width("aaaaa bbbbb", 10, 3), ["aaaaa", "bbbbb"]);
    assert_eq!(wrap_to_width("aaaaa bbbbbbbbbb", 10, 3), [
        "aaaaa",
        "bbbbbbbbbb"
    ]);
}

/// A row that fills the width up to a space breaks at that space, not at the one before it.
#[test]
fn a_row_full_up_to_a_space_breaks_at_that_space() {
    assert_eq!(wrap_to_width("aaa bbb ccc", 7, 3), ["aaa bbb", "ccc"]);
}

/// When the text does not fit, the last two rows are a count of what was skipped and the end
/// of the text, so the tail of a command being approved is never the part that is hidden.
#[test]
fn an_overflowing_wrap_ends_with_a_count_and_the_end_of_the_text() {
    let text = format!("aaaa {}", "b".repeat(60));
    let tail = "b".repeat(30);
    assert_eq!(wrap_to_width(&text, 30, 3), [
        "aaaa",
        "... 30 more characters ...",
        tail.as_str()
    ]);
}

/// Below three rows there is no room for a count and an end, so the last row is cut where it
/// lands; the row budget is still the row budget.
#[test]
fn below_three_rows_the_last_row_is_cut_and_the_row_budget_still_holds() {
    let text = "aaaaa bbbbb ccccc ddddd eeeee";
    assert_eq!(wrap_to_width(text, 10, 1), ["aaaaa b..."]);
    assert_eq!(wrap_to_width(text, 10, 2), ["aaaaa", "bbbbb c..."]);
}

/// The resolvers compare in lowercase, so a pasted uppercase prefix folds to what the store
/// holds, and a prefix shorter than the printed [`super::ID_PREFIX`] folds rather than
/// vanishes.
#[test]
fn an_id_prefix_is_folded_to_lowercase_for_matching() {
    assert_eq!(id_prefix_for_matching("4D71EECA"), "4d71eeca");
    assert_eq!(id_prefix_for_matching("4D"), "4d");
    assert_eq!(id_prefix_for_matching("4d71eeca-ab"), "4d71eeca-ab");
}

/// A URL quoted by an error loses what a key rides in and keeps what names the endpoint; text
/// around it, and a URL that is not one, are left as written.
#[test]
fn a_url_in_error_text_loses_its_userinfo_query_and_fragment() {
    assert_eq!(
        super::redact_urls(
            "error sending request for url (https://u:p@api.example.test/mcp?apiKey=SECRET#f)"
        ),
        "error sending request for url (https://api.example.test/mcp)"
    );
    assert_eq!(
        super::redact_urls("two: http://a.test/x?k=1, and https://b.test:8443/y?k=2."),
        "two: http://a.test/x, and https://b.test:8443/y."
    );
    assert_eq!(super::redact_urls("no url here"), "no url here");
    assert_eq!(super::redact_urls("https://"), "https://");
}

/// An age reads in the coarsest unit that still says something, and turns into a date once
/// it would be read as a number of weeks nobody counts.
#[test]
fn an_age_reads_in_its_coarsest_unit() {
    let now = chrono::DateTime::parse_from_rfc3339("2026-10-12T12:00:00+00:00")
        .expect("a timestamp")
        .with_timezone(&chrono::Utc);
    let ago = |seconds: i64| now - chrono::Duration::seconds(seconds);
    assert_eq!(crate::text::format_age(ago(20), now), "just now");
    assert_eq!(crate::text::format_age(ago(5 * 60), now), "5m ago");
    assert_eq!(crate::text::format_age(ago(3 * 3600), now), "3h ago");
    assert_eq!(crate::text::format_age(ago(2 * 86_400), now), "2d ago");
    assert_eq!(crate::text::format_age(ago(20 * 86_400), now), "2w ago");
    assert!(crate::text::format_age(ago(200 * 86_400), now).starts_with("2026-0"));
    assert_eq!(
        crate::text::format_age(now + chrono::Duration::seconds(5), now),
        "just now"
    );
}

/// Measuring a flood of zero-width characters stays linear and the fitted line stays inside
/// the budget.
#[test]
fn fitting_text_to_a_budget_is_bounded_by_the_budget() {
    let zalgo = format!("{}{}", "\u{0301}".repeat(40_000), "A".repeat(300));
    let started = std::time::Instant::now();
    let fitted = super::sanitize_to_line(&zalgo, 60);
    assert!(super::display_width(&fitted) <= 60);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "took {:?}",
        started.elapsed()
    );
}

/// An elision keeps both ends and never exceeds the budget, whatever the text is made of.
#[test]
fn keeping_both_ends_never_exceeds_the_budget() {
    let probes = [
        "e\u{0301}".repeat(60),
        "\u{1F1E6}\u{1F1E7}".repeat(40),
        "a\u{0300}\u{0301}\u{0302}b".repeat(30),
        "漢".repeat(60),
        "😀".repeat(40),
    ];
    for probe in &probes {
        for budget in 1..40usize {
            let elided = super::elide_to_width(probe, budget);
            assert!(
                super::display_width(&elided) <= budget,
                "budget {} gave {} columns",
                budget,
                super::display_width(&elided)
            );
        }
    }
    let path = "/home/you/projects/meka/docs/book/src/configuration/config-file.md";
    for budget in 6..40usize {
        let elided = super::elide_to_width(path, budget);
        assert!(
            elided.starts_with('/'),
            "lost the head at {budget}: {elided}"
        );
        assert!(
            elided.ends_with(|last: char| last != '.'),
            "lost the tail at {budget}: {elided}"
        );
    }
}

/// Two names that differ only in the middle stay distinguishable once elided.
#[test]
fn two_mcp_names_stay_distinguishable_when_elided() {
    let search = super::elide_to_width("mcp__exa__web_search_exa", 20);
    let fetch = super::elide_to_width("mcp__exa__web_fetch_exa", 20);
    assert_ne!(search, fetch, "elided to the same string");
    assert!(search.starts_with("mcp__exa"), "{search}");
    assert!(search.ends_with("exa"), "{search}");
}

/// A cut always says it was cut, even at a budget too small for the whole marker.
#[test]
fn a_cut_always_says_it_was_cut() {
    for budget in 1..=4 {
        let cut = super::truncate_to_width("mcp__exa__web_search_exa", budget);
        assert!(
            cut.ends_with(&super::TRUNCATION_MARKER[..super::TRUNCATION_MARKER.len().min(budget)]),
            "budget {budget} produced {cut:?}"
        );
        assert!(
            super::display_width(&cut) <= budget,
            "budget {budget} produced {cut:?}"
        );
    }
}

/// A tail of modifier-bearing emoji is measured as it is printed, not by its character count.
#[test]
fn a_tail_is_measured_in_the_order_it_is_printed() {
    let payload = "\u{1F3FB}\u{1F44D}a".repeat(400);
    for budget in [20usize, 40, 80, 160] {
        let elided = super::elide_to_width(&payload, budget);
        assert!(
            super::display_width(&elided) <= budget,
            "budget {} gave {} columns",
            budget,
            super::display_width(&elided)
        );
    }
}

#[test]
fn a_wrapped_row_never_exceeds_its_budget() {
    for budget in 1..12usize {
        for rows in [1usize, 3, 10] {
            for text in ["漢字漢字漢字", "  漢字漢字", "aaa bbb ccc", "😀😀😀", ""]
            {
                for row in super::wrap_to_width(text, budget, rows) {
                    assert!(
                        super::display_width(&row) <= budget,
                        "budget {budget} gave {row:?}"
                    );
                }
            }
        }
    }
}

/// A window reads in the largest unit that divides it. A month and a year are the lengths the
/// configuration's parser gives them, 30.44 and 365.25 days, so the test takes them from it.
#[test]
fn a_window_is_spelled_in_the_one_unit_that_divides_it() {
    use std::time::Duration;
    let written =
        |window: &str| humantime_serde::re::humantime::parse_duration(window).expect("a duration");
    assert_eq!(super::format_duration_words(written("6months")), "6 months");
    assert_eq!(super::format_duration_words(written("1month")), "1 month");
    assert_eq!(super::format_duration_words(written("1y")), "1 year");
    assert_eq!(super::format_duration_words(written("2years")), "2 years");
    assert_eq!(super::format_duration_words(written("2w")), "14 days");
    assert_eq!(
        super::format_duration_words(Duration::from_secs(90 * 86_400)),
        "90 days"
    );
    assert_eq!(
        super::format_duration_words(Duration::from_secs(36 * 3_600)),
        "36 hours"
    );
    assert_eq!(
        super::format_duration_words(Duration::from_secs(90 * 60)),
        "90 minutes"
    );
    assert_eq!(
        super::format_duration_words(Duration::from_secs(86_400)),
        "1 day"
    );
    assert_eq!(
        super::format_duration_words(Duration::from_secs(61)),
        "61 seconds"
    );
    assert_eq!(super::format_duration_words(Duration::ZERO), "0 seconds");
}

#[test]
fn a_horizon_is_the_window_before_now_and_never_panics() {
    use std::time::Duration;

    use chrono::TimeZone as _;
    let now = chrono::Utc
        .with_ymd_and_hms(2026, 10, 14, 9, 12, 34)
        .single()
        .expect("a fixed instant");
    assert_eq!(
        super::horizon_before(now, Duration::from_secs(90 * 86_400)),
        chrono::Utc
            .with_ymd_and_hms(2026, 7, 16, 9, 12, 34)
            .single()
            .expect("a fixed instant")
    );
    // Longer than the calendar: a century back, which matches nothing.
    let absurd = super::horizon_before(now, Duration::from_secs(u64::MAX));
    assert!(absurd < now - chrono::TimeDelta::days(36_000), "{absurd}");
}

/// An elapsed time keeps its seconds under an hour, where they are what a reader watches, and
/// drops them past it.
#[test]
fn an_elapsed_time_keeps_its_seconds_under_an_hour() {
    use std::time::Duration;
    assert_eq!(super::format_elapsed(Duration::from_secs(14)), "14s");
    assert_eq!(
        super::format_elapsed(Duration::from_secs(19 * 60 + 19)),
        "19m 19s"
    );
    assert_eq!(
        super::format_elapsed(Duration::from_secs(3600 + 120)),
        "1h 2m"
    );
    assert_eq!(super::format_elapsed(Duration::from_secs(0)), "0s");
}

/// A parameter documented in the third sentence must survive into the summary, because until
/// `tool_load` runs this text is all the model has.
#[test]
fn short_description_keeps_later_sentences() {
    let s = "Send a file from the local filesystem to a conversation. Use this to deliver \
                 something you produced, such as a report, an archive, or a rendered chart. Set \
                 `as_photo` for images you want shown inline rather than offered as a download.";
    let out = short_description(s);
    assert!(out.contains("as_photo"), "{out}");
    assert!(!out.ends_with('…'), "nothing was dropped: {out}");
}

/// A clip that lands on a whitespace boundary keeps the whole budget and adds the marker, so
/// the summary is one character over; a second pass must hand it back rather than cut a word
/// earlier, because the discovery renderer summarizes the snapshot's summaries.
#[test]
fn a_summary_survives_a_second_pass() {
    let text = format!("{}c tail of the description", "ab ".repeat(83));
    let once = short_description(&text);
    assert_eq!(once.chars().count(), TOOL_SUMMARY_MAX_CHARS + 1, "{once}");
    assert_eq!(short_description(&once), once);
}

#[test]
fn short_description_passes_through_short_text() {
    let s = "Read a scratchpad entry.";
    assert_eq!(short_description(s), "Read a scratchpad entry.");
}

/// Over budget, the cut lands on a sentence boundary and says so.
#[test]
fn short_description_packs_whole_sentences_then_marks_the_cut() {
    let s = format!(
        "First sentence. {} Trailing sentence.",
        "Filler word. ".repeat(30)
    );
    let out = short_description(&s);
    assert!(out.starts_with("First sentence."), "{out}");
    assert!(out.ends_with(".…"), "cut on a sentence boundary: {out}");
    assert!(out.chars().count() <= TOOL_SUMMARY_MAX_CHARS + 1);
    assert!(!out.contains("Trailing sentence"), "{out}");
}

#[test]
fn short_description_char_cap() {
    let long = "a".repeat(300);
    let out = short_description(&long);
    assert!(out.chars().count() <= TOOL_SUMMARY_MAX_CHARS + 1);
    assert!(out.ends_with('…'));
}

#[test]
fn short_description_collapses_whitespace() {
    let s = "Line one.\n\n  Line   two.  ";
    assert_eq!(short_description(s), "Line one. Line two.");
}

/// A clip must never strand the model with half a parameter name inside an unclosed code span.
#[test]
fn clip_at_word_boundary_drops_a_partial_code_span() {
    let text = format!("{} Set `as_photo` for images.", "padding word ".repeat(30));
    let out = clip_at_word_boundary(&text, TOOL_SUMMARY_MAX_CHARS);
    assert_eq!(
        out.matches('`').count() % 2,
        0,
        "unbalanced backticks: {out}"
    );
    assert!(!out.contains("`as_"), "{out}");
}

#[test]
fn clip_at_word_boundary_does_not_split_a_word() {
    let out = clip_at_word_boundary("alpha beta gamma delta", 12);
    assert_eq!(out, "alpha beta…");
}

/// An excerpt is one line, cut where a word ends: a word the cut lands just after is kept, one it
/// lands inside is dropped, and text that fits comes back without the marker.
#[test]
fn an_excerpt_is_one_line_cut_where_a_word_ends() {
    assert_eq!(excerpt("alpha\n  beta\tgamma", 10), "alpha beta…");
    assert_eq!(excerpt("alpha beta gamma", 13), "alpha beta…");
    assert_eq!(excerpt("one\n\ntwo", 80), "one two");
}

/// A hard cut counts characters, never bytes, keeps the text's lines, and says it dropped
/// something only when it did.
#[test]
fn a_hard_cut_counts_characters_and_keeps_lines() {
    let cut = cut_chars(&"é".repeat(610), 600);
    assert_eq!(cut, format!("{}…", "é".repeat(600)));
    assert_eq!(cut_chars("line one\nline two", 12), "line one\nlin…");
    assert_eq!(cut_chars("short", 600), "short");
}

#[test]
fn short_description_no_sentence_terminator_short() {
    // A short description without an ASCII/CJK sentence terminator is the complete description,
    // no ellipsis suffix, since the model is seeing the whole text already.
    let s = "no terminator at all here just words";
    assert_eq!(short_description(s), "no terminator at all here just words");
}

#[test]
fn short_description_no_sentence_terminator_long_gets_ellipsis() {
    let s = "word ".repeat(200);
    let out = short_description(&s);
    assert!(out.ends_with('…'));
    assert!(out.chars().count() <= TOOL_SUMMARY_MAX_CHARS + 1);
}

#[test]
fn short_description_empty_input() {
    assert_eq!(short_description(""), "");
    assert_eq!(short_description("   \n  "), "");
}

#[test]
fn short_description_utf8_safe() {
    let s = "读取一个文件。附加内容在这里。";
    let out = short_description(s);
    assert_eq!(out, "读取一个文件。附加内容在这里。");
}
