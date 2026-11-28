use meka_base::{
    permission::Permission,
    schedule::{Gate, GatePredicate, GateProbe, Schedule, Timing},
};

use super::*;

/// `meka schedule cancel` reaches a row this build cannot decode: every listing skips it, and
/// the store's warning about it names this command as the way to cancel it.
#[tokio::test]
async fn the_cli_cancels_a_schedule_this_build_cannot_decode() {
    let manager = meka_store::Store::for_test().await;
    let session = manager
        .create_session(None, "p".to_string())
        .await
        .expect("session");
    let id = uuid::Uuid::new_v4().to_string();
    let (row_id, row_session) = (id.clone(), session.to_string());
    let connection = manager.schedule_store().connection.clone();
    connection
        .call(move |connection| {
            connection.execute(
                "INSERT INTO schedules (id, session_id, kind, spec, prompt, created_at, \
                     next_fire_at) VALUES (?1, ?2, 'bogus', 'nothing this build reads', 'p', ?3, ?3)",
                rusqlite::params![row_id, row_session, chrono::Utc::now().to_rfc3339()],
            )
        })
        .await
        .expect("a row no build decodes");

    let (runtime, _directory) = commands_runtime(&manager);
    cancel(&runtime, &id[..8])
        .await
        .expect("cancel resolves the stored id");
    let left: i64 = connection
        .call(move |connection| {
            connection.query_row(
                "SELECT count(*) FROM schedules WHERE id = ?1",
                [id],
                |row| row.get(0),
            )
        })
        .await
        .expect("count");
    assert_eq!(left, 0, "the row is gone");
}

fn schedule_with(gate: Option<Gate>) -> Schedule {
    Schedule {
        id: "7f3a1b2c-0000-0000-0000-000000000000".to_string(),
        session_id: uuid::Uuid::nil(),
        timing: Timing::parse_every("1h").expect("parses"),
        prompt: "watch the thing".to_string(),
        gate,
        created_at: chrono::Utc::now(),
        last_fired_at: None,
        next_fire_at: chrono::Utc::now(),
        attempts: 0,
    }
}

fn shell_gate(command: &str, predicate: GatePredicate) -> Gate {
    Gate {
        probe: GateProbe::Shell {
            command: command.to_string(),
        },
        predicate,
        last_output: None,
        permission: Permission::Unrestricted,
    }
}

/// A process made for a command over `store`, as `main` makes one, on an installation with no
/// `config.toml`; the directory lives as long as the process is used.
fn commands_runtime(store: &meka_store::Store) -> (Runtime, tempfile::TempDir) {
    let directory = tempfile::tempdir().expect("a temporary directory");
    let config = meka_base::config::ResolvedConfig::resolve(
        meka_base::config::CliOverrides::default(),
        &meka_base::config::Environment::default(),
        &meka_base::paths::Directories::new(Some(directory.path().to_path_buf()), None),
    );
    (Runtime::for_commands(config, store.clone()), directory)
}

/// What `schedule show` says of `schedule` at `level`: the verdict the schedules door gives,
/// against `tools`, in the words this module gives it.
fn withheld_summary(
    memory: &meka_base::schedule::SchedulerMemory,
    schedule: &Schedule,
    level: Option<Permission>,
    tools: Option<&dyn meka_base::schedule::GateTools>,
) -> &'static str {
    withheld_words(
        &meka_base::schedule::schedule_withheld(memory, schedule, level, tools),
        level,
    )
}

/// Nothing the model wrote reaches the terminal as control characters or as extra rows.
///
/// Four cells carry model-authored text: a shell command, a tool name an MCP server chose, a
/// regular expression or JSON pointer the predicate gained with `matches` and `at`, and the
/// prompt itself. A `When` column that changes from a fixed enum word to authored text is the
/// kind of regression a listing that only ever printed could not be asked about.
///
/// An escape goes into every one of them. Looping over `row` while planting in only two would
/// leave the `Prompt` cell unsanitized under a test that reads as though it covered
/// everything: the loop honest and the corpus not.
#[test]
fn no_cell_can_carry_an_escape_or_forge_a_row() {
    let forged = "/chats\u{1b}[31m\nffffffff  every 1m  now  changed  -  -  harmless";
    let mut schedule = schedule_with(Some(shell_gate(
        "gh pr checks\u{1b}[31m\nsecond line",
        GatePredicate::At {
            pointer: forged.to_string(),
            is: meka_base::schedule::PointerTest::NotEmpty,
        },
    )));
    // A prompt is prose, and an agent that composed one from a page it fetched is the ordinary
    // way something hostile arrives in this column.
    schedule.prompt =
        "watch the thing\u{1b}[31m\nffffffff  every 1m  now  -  -  -  harmless".to_string();
    let rows = rows_for(&[&schedule], &Resolvable::of(&[&schedule]));

    let table = meka_base::text::format_table(&COLUMNS, &rows);
    assert_eq!(table.lines().count(), 2, "one schedule, one row: {table}");
    for line in table.lines() {
        assert!(
            !line.contains('\u{1b}'),
            "a line reaches a terminal verbatim, so an escape may not survive: {line:?}"
        );
        assert!(
            meka_base::text::display_width(line) <= meka_base::text::TABLE_WIDTH,
            "and the row is bounded, or one long spec or a paragraph of prompt wraps it into \
                 unreadability: {line:?}"
        );
    }
}

/// A verdict that needs no permission level is still reached without one.
///
/// Parking is decided by the attempt count alone. Matching on the level first and answering
/// `?` when it is absent would make the one surface an operator opens to find out why a
/// schedule stopped decline to say, about the one schedule it could have answered for outright.
#[test]
fn a_parked_schedule_is_reported_withheld_even_with_no_session_level() {
    let mut schedule = schedule_with(None);
    schedule.attempts = meka_base::schedule::MAX_CLAIM_ATTEMPTS;
    assert!(
        withheld_summary(
            &meka_base::schedule::SchedulerMemory::default(),
            &schedule,
            None,
            None
        )
        .starts_with("yes"),
        "a parked schedule is provably dead whatever the session is set to"
    );
}

/// A level this command could not establish must not read as one that permits the schedule.
///
/// Two ways to get there, and the second is why the enabled set is applied here at all: the row
/// carries no level, or it carries one this installation does not permit. The fire door clamps
/// by `[permissions].enabled` and refuses; a listing that did not would report the schedule as
/// healthy to the one audience that came here to check.
#[test]
fn an_unestablished_level_is_not_reported_as_healthy() {
    let unknown = withheld_summary(
        &meka_base::schedule::SchedulerMemory::default(),
        &schedule_with(Some(shell_gate("gh pr checks", GatePredicate::Changed))),
        None,
        None,
    );
    assert!(
        unknown.starts_with("unknown"),
        "a session whose level could not be read is unestablished, not healthy: {unknown}"
    );
}

/// The verdict answers three things, and each says which it is.
///
/// This listing has no MCP manager, so it cannot resolve a tool gate at all. Rendering that as
/// blank put "I cannot tell" in the same cell as "it will fire", under a header that reads as
/// the latter.
#[test]
fn the_verdict_distinguishes_cannot_fire_from_cannot_tell() {
    let held = withheld_summary(
        &meka_base::schedule::SchedulerMemory::default(),
        &schedule_with(Some(shell_gate("gh pr checks", GatePredicate::Changed))),
        Some(Permission::Read),
        None,
    );
    assert!(
        held.starts_with("yes"),
        "a shell gate below `unrestricted` cannot fire: {held}"
    );

    let undetermined = withheld_summary(
        &meka_base::schedule::SchedulerMemory::default(),
        &schedule_with(Some(Gate {
            probe: GateProbe::Tool {
                name: "mcp__bridge__unseen".to_string(),
                arguments: serde_json::json!({}),
            },
            predicate: GatePredicate::Changed,
            last_output: None,
            permission: Permission::Read,
        })),
        Some(Permission::Read),
        None,
    );
    assert!(
        undetermined.starts_with("unknown"),
        "a tool gate this process cannot resolve is unestablished, not healthy: {undetermined}"
    );

    let healthy = withheld_summary(
        &meka_base::schedule::SchedulerMemory::default(),
        &schedule_with(Some(shell_gate("gh pr checks", GatePredicate::Changed))),
        Some(Permission::Unrestricted),
        None,
    );
    assert_eq!(healthy, "no", "and an authorized gate is not withheld");
}

/// The table holds 120 columns against the widest cell every column can produce.
///
/// `format_duration_short` renders `{days}d {hours}h`, nine columns once the days reach four
/// digits, against the eight the budget reserves. Sizing each cell to its own ceiling and never
/// measuring the row is how a table that fits on every real store overruns on one schedule.
#[test]
fn the_table_holds_its_budget_against_the_widest_row_it_can_draw() {
    let mut schedule = schedule_with(Some(shell_gate("gh pr checks", GatePredicate::Changed)));
    schedule.prompt = "x".repeat(400);
    schedule.timing = Timing::parse_every("31536000s").expect("parses");
    // A horizon past the clamp, and one just under it: the second is the wider cell.
    // The middle one is the case that overran: four-digit days with a two-digit hour renders
    // `9990d 14h`, nine columns against the eight the budget reserves. It is only reachable
    // below a clamp set at four digits, which is why the clamp sits at three.
    for offset in [
        chrono::Duration::days(400_000),
        chrono::Duration::days(9_990) + chrono::Duration::hours(14),
        chrono::Duration::days(999) + chrono::Duration::hours(23),
    ] {
        let mut schedule = schedule.clone();
        schedule.next_fire_at = chrono::Utc::now() + offset;
        let table = meka_base::text::format_table(
            &COLUMNS,
            &rows_for(&[&schedule], &Resolvable::of(&[&schedule])),
        );
        for row in table.lines() {
            let width = meka_base::text::display_width(row);
            assert!(
                width <= meka_base::text::TABLE_WIDTH,
                "the row is {width} columns against a budget of {}: {row}",
                meka_base::text::TABLE_WIDTH
            );
        }
    }
}

/// A tool name is also a valid command, so the kind has to be on the row.
///
/// The column carries the kind and nothing else, which is what makes it 5 columns wide instead
/// of 40. The distinction it exists for survives that: an unsandboxed `sh -c` and a
/// structured call still cannot read alike. What each one *runs* is [`show`]'s job.
#[test]
fn the_gate_column_names_the_kind() {
    let shell = schedule_with(Some(shell_gate("web_fetch", GatePredicate::Changed)));
    let shell = &rows_for(&[&shell], &Resolvable::of(&[&shell]))[0][4];
    let tool = schedule_with(Some(Gate {
        probe: GateProbe::Tool {
            name: "web_fetch".to_string(),
            arguments: serde_json::json!({}),
        },
        predicate: GatePredicate::Changed,
        last_output: None,
        permission: Permission::Read,
    }));
    let tool = &rows_for(&[&tool], &Resolvable::of(&[&tool]))[0][4];

    assert_eq!(shell, "shell");
    assert_eq!(tool, "tool");
    assert_ne!(
        shell, tool,
        "an unsandboxed `sh -c` and a structured call must not read alike"
    );
    let ungated = schedule_with(None);
    assert_eq!(
        rows_for(&[&ungated], &Resolvable::of(&[&ungated]))[0][4],
        "-",
        "and an ungated schedule says so, rather than leaving the cell ambiguous"
    );
}

/// An id column shows a first segment until that stops identifying a row.
///
/// A prefix is what the reader retypes into `show`, `cancel` or `--session`, so printing one
/// that matches two rows hands them a string those commands refuse. Widening only on collision
/// is what keeps two UUID columns from spending 76 of the 120 available on every other listing.
#[test]
fn an_id_widens_only_far_enough_to_stay_unique() {
    let distinct = [
        "4d71eeca-9f21-4c3a-b8e7-1a2b3c4d5e6f",
        "1fb28dc6-0000-0000-0000-000000000000",
    ];
    assert_eq!(
        meka_base::text::unique_prefix_len(distinct.iter().copied()),
        meka_base::text::ID_PREFIX,
        "ids that differ in the first segment need no more than the first segment"
    );

    let colliding = [
        "4d71eeca-9f21-4c3a-b8e7-1a2b3c4d5e6f",
        "4d71eeca-0000-0000-0000-000000000000",
    ];
    let width = meka_base::text::unique_prefix_len(colliding.iter().copied());
    assert!(
        width > meka_base::text::ID_PREFIX,
        "a shared first segment has to widen"
    );
    assert_ne!(
        colliding[0].as_bytes()[width - 1],
        b'-',
        "and must not stop on the hyphen: {:?}",
        &colliding[0][..width]
    );
    assert_ne!(
        &colliding[0][..width],
        &colliding[1][..width],
        "the widened prefixes still have to differ"
    );

    assert_eq!(
        meka_base::text::unique_prefix_len(
            ["4d71eeca-9f21-4c3a-b8e7-1a2b3c4d5e6f"].iter().copied()
        ),
        meka_base::text::ID_PREFIX,
        "one row collides with nothing"
    );
}

/// Repeating an id is ordinary, and must not be mistaken for a collision.
///
/// One session with several schedules fills the whole `Session` column with itself. Counting
/// rows rather than distinct ids made that unsatisfiable, so the column widened to a full UUID
/// to distinguish an id from itself, and charged the prompt 28 columns for it.
#[test]
fn one_session_with_several_schedules_does_not_widen_the_session_column() {
    let session = uuid::Uuid::new_v4();
    let schedule = |id: &str| {
        let mut schedule = schedule_with(None);
        schedule.id = id.to_string();
        schedule.session_id = session;
        schedule.prompt = "x".repeat(200);
        schedule
    };
    let (first, second) = (
        schedule("7f3a1b2c-0000-0000-0000-000000000000"),
        schedule("9e5d4c3b-0000-0000-0000-000000000000"),
    );
    let rows = rows_for(&[&first, &second], &Resolvable::of(&[&first, &second]));

    assert_eq!(
        rows[0][1].chars().count(),
        meka_base::text::ID_PREFIX,
        "two schedules in one session are not two sessions: {:?}",
        rows[0][1]
    );
    for row in meka_base::text::format_table(&COLUMNS, &rows)
        .lines()
        .skip(1)
    {
        assert_eq!(
            meka_base::text::display_width(row),
            meka_base::text::TABLE_WIDTH,
            "and the prompt keeps its full width, having paid for nothing: {row}"
        );
    }
}

/// Widening an id is paid for out of the prompt, so the table holds its budget either way.
#[test]
fn a_widened_id_is_paid_for_out_of_the_prompt() {
    let long = "x".repeat(200);
    let mut first = schedule_with(None);
    let mut second = schedule_with(None);
    first.id = "4d71eeca-9f21-4c3a-b8e7-1a2b3c4d5e6f".to_string();
    second.id = "4d71eeca-0000-0000-0000-000000000000".to_string();
    first.prompt = long.clone();
    second.prompt = long;

    let rows = rows_for(&[&first, &second], &Resolvable::of(&[&first, &second]));
    let widened = rows[0][0].chars().count();
    assert!(widened > meka_base::text::ID_PREFIX);
    for row in meka_base::text::format_table(&COLUMNS, &rows)
        .lines()
        .skip(1)
    {
        assert_eq!(
            meka_base::text::display_width(row),
            meka_base::text::TABLE_WIDTH,
            "the prompt gives back exactly what the id took: {row}"
        );
    }
}

/// An occurrence that is already due is a different state from one due in no time at all.
///
/// A host that was down through a fire time leaves the schedule overdue, and
/// `format_duration_short` clamps a negative duration to `0s`, which reads as "about to fire"
/// for a schedule that should already have.
#[test]
fn an_overdue_occurrence_reads_as_due() {
    let mut schedule = schedule_with(None);
    schedule.next_fire_at = chrono::Utc::now() - chrono::Duration::hours(3);
    assert_eq!(rows_for(&[&schedule], &Resolvable::of(&[]))[0][3], "due");

    let mut soon = schedule_with(None);
    soon.next_fire_at = chrono::Utc::now() + chrono::Duration::minutes(90);
    assert_eq!(rows_for(&[&soon], &Resolvable::of(&[]))[0][3], "1h 29m");
}
