use super::*;

fn connection_for_test() -> rusqlite::Connection {
    rusqlite::Connection::open_in_memory().expect("an in-memory database")
}

/// The schema as SQLite understands it, rather than as it was typed.
///
/// Compared structurally because the two paths this file cares about cannot produce identical
/// text even when they are identical schemas: one runs `CREATE TABLE`, the other runs that plus
/// `ALTER TABLE ADD`/`DROP COLUMN`, and SQLite rewrites `sqlite_master.sql` differently for
/// each. `pragma_table_info` answers what the columns actually are, which is the thing that has
/// to match.
fn fingerprint(connection: &rusqlite::Connection) -> String {
    let objects: Vec<(String, String)> = {
        let mut statement = connection
            .prepare(
                "SELECT type, name FROM sqlite_master WHERE name NOT LIKE 'sqlite_%' \
                     ORDER BY type, name",
            )
            .expect("sqlite_master is readable");
        let rows = statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .expect("sqlite_master rows");
        rows.collect::<rusqlite::Result<_>>()
            .expect("sqlite_master rows")
    };
    let mut lines = Vec::new();
    for (kind, name) in objects {
        lines.push(format!("{kind} {name}"));
        if kind != "table" {
            continue;
        }
        let mut statement = connection
            .prepare(
                "SELECT cid, name, type, \"notnull\", ifnull(dflt_value, ''), pk \
                     FROM pragma_table_info(?1) ORDER BY cid",
            )
            .expect("pragma_table_info is queryable");
        let columns = statement
            .query_map([&name], |row| {
                Ok(format!(
                    "  {} {} {} notnull={} default={} pk={}",
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, i64>(5)?,
                ))
            })
            .expect("column rows")
            .collect::<rusqlite::Result<Vec<_>>>()
            .expect("column rows");
        lines.extend(columns);
    }
    lines.join("\n")
}

/// Bring a baseline store to where the binary before the named entry left it: every earlier
/// step run, and stamped as such. Returns that version, which is what `plan` reports as `from`.
///
/// By name rather than by `head - 1`, so a test about one entry keeps testing that entry after
/// the next one is appended.
fn stopped_before(connection: &mut rusqlite::Connection, name: &str) -> u32 {
    let position = MIGRATIONS
        .iter()
        .position(|migration| migration.name == name)
        .unwrap_or_else(|| panic!("no ledger entry named {name}"));
    {
        let transaction = connection.transaction().expect("transaction");
        for migration in MIGRATIONS.iter().take(position) {
            match &migration.step {
                Step::Sql(sql) => transaction.execute_batch(sql),
                Step::Rust(run) => run(&transaction),
                Step::Contextual(run) => run(&transaction, &Context::adopting(Some("p"))),
            }
            .unwrap_or_else(|error| panic!("{} failed: {error}", migration.name));
        }
        transaction.commit().expect("commit");
    }
    connection
        .execute_batch(&format!("PRAGMA user_version = {position};"))
        .expect("stamp the version that binary would have written");
    position as u32
}

/// A store as the 0.42 binary left one: the baseline shape, and nothing in `user_version`.
fn store_as_0_42_left_it() -> rusqlite::Connection {
    let connection = connection_for_test();
    connection
        .execute_batch(BASELINE_0_42)
        .expect("the baseline builds");
    connection
}

fn plant_job(
    connection: &rusqlite::Connection,
    id: &str,
    command: Option<&str>,
    fire: Option<&str>,
) {
    connection
        .execute(
            "INSERT INTO sessions (id, created_at, updated_at) VALUES ('s', 'now', 'now') \
                 ON CONFLICT(id) DO NOTHING",
            [],
        )
        .expect("a session to hang the job from");
    connection
        .execute(
            "INSERT INTO scheduled_jobs \
                 (id, session_id, kind, spec, prompt, gate_command, gate_fire, gate_permission, \
                  created_at, next_fire_at) \
                 VALUES (?1, 's', 'every', '30s', 'p', ?2, ?3, 'unrestricted', 'now', 'later')",
            rusqlite::params![id, command, fire],
        )
        .expect("a planted job");
}

fn gate_of(connection: &rusqlite::Connection, id: &str) -> (Option<String>, Option<String>) {
    connection
        .query_row(
            "SELECT gate_kind, gate_spec_json FROM schedules WHERE id = ?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("the row survives")
}

/// A fresh install runs the whole chain; an existing store starts partway along it. Those are
/// two different paths through the same ledger and they must land in the same place. What this
/// catches is a migration that behaves differently depending on whether the objects it touches
/// were created a moment ago or were already there: `gates_become_kind_and_spec` has exactly
/// such a branch in its `has("gate_command")` early return, and a future step guarded the same
/// way is the likely place for it to happen again.
///
/// It does **not** catch a column added to `BASELINE_0_42` instead of appended as a new
/// migration, because the 0.42 fixture below is built from that same constant, so an edit lands
/// in both paths and they agree. Verified by making that exact edit: this test passed and
/// `the_ledger_is_append_only` failed. That one is the guard for edits; this one is the guard
/// for divergence.
#[test]
fn a_fresh_store_and_an_upgraded_one_have_the_same_schema() {
    let mut built_from_scratch = connection_for_test();
    create_for_test(&mut built_from_scratch).expect("a fresh store reaches head");

    let mut carried_forward = store_as_0_42_left_it();
    let plan = plan(&carried_forward).expect("a 0.42 store is classified");
    assert_eq!(plan.from, 1, "the baseline is version 1, not a fresh store");
    apply(&mut carried_forward, plan, &Context::default()).expect("the remaining steps apply");

    assert_eq!(
        fingerprint(&built_from_scratch),
        fingerprint(&carried_forward),
        "a store built by the whole chain and one carried forward through part of it must end \
             up with the same schema"
    );
}

/// Every stopping point in the ledger resumes to the shape a fresh store gets.
///
/// What it does catch: a step that fails or converts differently depending on whether the
/// objects it touches were made a moment ago by an earlier step or were already there. Every
/// guarded step is a candidate, and the guards are why this file has so many of them.
///
/// **What it cannot catch is renumbering.** The intermediate store is built by running
/// `MIGRATIONS[..stopped_at]`, the *current* list, so "a store at version N" means whatever
/// this build says N is. Delete an entry and the yardstick moves with the ledger: prefix and
/// suffix still compose to the whole list, the fingerprints still match, and this test passes.
/// Verified by re-introducing the exact deletion that caused the outage; this test was green
/// and only [`the_ledger_is_append_only`] failed.
///
/// That is the general shape of every test in this file bar one: the "before" state is built
/// from the code under test, so no test here can see a defect that depends on what a *previous*
/// binary left behind. The single guard against renumbering is the hand-written name list in
/// [`the_ledger_is_append_only`], and it is hand-written for exactly that reason.
#[test]
fn every_reachable_version_converges_on_the_fresh_shape() {
    let head = MIGRATIONS.len() as u32;

    let mut reference = store_as_0_42_left_it();
    let reference_plan = plan(&reference).expect("classified");
    apply(
        &mut reference,
        reference_plan,
        &Context::adopting(Some("p")),
    )
    .expect("migrated");
    let expected = fingerprint(&reference);

    for stopped_at in 0..=head {
        // A store as a binary carrying only the first `stopped_at` steps would have left it.
        let mut store = store_as_0_42_left_it();
        {
            let transaction = store.transaction().expect("transaction");
            for migration in MIGRATIONS.iter().take(stopped_at as usize) {
                match &migration.step {
                    Step::Sql(sql) => transaction.execute_batch(sql),
                    Step::Rust(run) => run(&transaction),
                    Step::Contextual(run) => run(&transaction, &Context::adopting(Some("p"))),
                }
                .unwrap_or_else(|error| {
                    panic!(
                        "building a store at {stopped_at} failed on {}: {error}",
                        migration.name
                    )
                });
            }
            transaction.commit().expect("commit");
        }
        store
            .execute_batch(&format!("PRAGMA user_version = {stopped_at};"))
            .expect("stamp the version that binary would have written");

        // A store at 0 or 1 is classified by shape rather than believed; both are covered by
        // their own tests. What matters here is that the migration completes and converges.
        let step_plan = plan(&store).expect("a store at any reachable version is planned");
        apply(&mut store, step_plan, &Context::adopting(Some("p")))
            .unwrap_or_else(|error| panic!("a store at {stopped_at} must migrate: {error}"));

        assert_eq!(
            fingerprint(&store),
            expected,
            "a store stamped {stopped_at} did not converge on the fresh shape"
        );
        assert_eq!(
            user_version(&store).expect("read the version back"),
            head,
            "a store stamped {stopped_at} did not end up at head"
        );
    }
}

/// A store stamped above head is refused, not migrated.
///
/// This fires for a store a *newer* Meka wrote, and that is the only thing it is for. 0.44
/// briefly relied on it for something else: `sessions_record_their_model_overrides` was deleted
/// rather than reversed, on the reasoning that an unreleased entry belongs to nobody, and this
/// refusal was supposed to catch the development stores that shortening the list left stranded
/// above head. It caught nothing, because the stores that mattered were stamped *below* the new
/// head, not above it: they skipped the step the hole renumbered past and reported success. The
/// entry was restored and reversed by an appended step, so the list only ever grows and this
/// test is back to guarding one thing.
///
/// The refusal has to name the version and change nothing, because the remedy is the user's to
/// choose: recreate the store, restore the pre-upgrade backup, or converge it by hand.
#[test]
fn a_store_stamped_above_head_is_refused_rather_than_migrated() {
    let connection = store_as_0_42_left_it();
    let head = MIGRATIONS.len() as u32;
    connection
        .execute_batch(&format!("PRAGMA user_version = {};", head + 1))
        .expect("stamp it as a newer Meka would");

    let error = plan(&connection).expect_err("a store from the future must not be migrated");
    let message = error.to_string();
    assert!(
        message.contains(&(head + 1).to_string()) && message.contains(&head.to_string()),
        "the refusal names both versions so the user can tell which way to go: {message}"
    );
    assert!(
        message.contains("Nothing has been changed"),
        "and says it did not touch the store: {message}"
    );

    let still_there = user_version(&connection).expect("read the version back");
    assert_eq!(
        still_there,
        head + 1,
        "a refused plan leaves the version exactly as it found it"
    );
}

/// Editing a migration that has already shipped changes what new stores get and nothing else,
/// because the users who ran it will never run it again. Reordering or renaming one does the
/// same. None of that is visible downstream, so it is checked here rather than hoped for.
///
/// A `Rust` step's body is not covered, and cannot be: it is a function pointer, so only its
/// name and position are pinned. That matters more than it sounds, because
/// `gates_become_kind_and_spec` carries five `ADD COLUMN` and two `DROP COLUMN` statements
/// -- more DDL than anything here covers apart from the baseline. Editing one of those
/// (a default, say) passes this test *and* the convergence test, since both paths run the
/// edited step and therefore agree. The conversion tests below pin the gate JSON, not the
/// DDL. Treat a `Rust` step's body as guarded by review alone.
/// The pin, so a schema change is a deliberate edit here as well as in the ledger. Prints the
/// value it found, which is what the failure message needs.
#[test]
fn the_head_schema_fingerprint_is_pinned() {
    let mut connection = rusqlite::Connection::open_in_memory().expect("open");
    let plan = plan(&connection).expect("plan");
    apply(&mut connection, plan, &Context::default()).expect("apply");
    let fingerprint = schema_fingerprint(&connection).expect("fingerprint");
    assert_eq!(
        fingerprint, HEAD_SCHEMA_FINGERPRINT,
        "the head schema changed; set HEAD_SCHEMA_FINGERPRINT to {fingerprint} in the same \
             change that appended the migration"
    );
}

/// A store that reached head through the ledger passes the guard. Its added columns sit at the
/// end of each table, where `ALTER TABLE` put them, while a fresh baseline has them inline; a
/// digest that included the position refused every store that had ever been migrated, which is
/// every real one.
#[test]
fn a_store_migrated_from_the_baseline_passes_the_fingerprint() {
    let mut connection = store_as_0_42_left_it();
    let plan_before = plan(&connection).expect("plan");
    assert!(
        plan_before.has_work(),
        "the baseline store has steps to run"
    );
    apply(&mut connection, plan_before, &Context::default()).expect("apply");
    let plan_after = plan(&connection).expect("a migrated store is a current store");
    assert!(!plan_after.has_work());
    assert_eq!(
        schema_fingerprint(&connection).expect("fingerprint"),
        HEAD_SCHEMA_FINGERPRINT,
        "the migrated shape must digest like the fresh one"
    );
}

/// A table Meka did not create is not Meka's shape. Digesting every table in `sqlite_master`
/// refused a store beside which a replication tool kept its own bookkeeping, and told the user
/// to copy a `-wal` that would have changed nothing.
#[test]
fn a_foreign_table_beside_the_ledger_s_own_is_not_a_shape_change() {
    let mut connection = rusqlite::Connection::open_in_memory().expect("open");
    let plan_before = plan(&connection).expect("plan");
    apply(&mut connection, plan_before, &Context::default()).expect("apply");
    connection
        .execute_batch("CREATE TABLE _litestream_seq (id INTEGER PRIMARY KEY, seq INTEGER)")
        .expect("another tool's table");
    let plan_after = plan(&connection).expect("a foreign table is not the ledger's concern");
    assert!(!plan_after.has_work());
}

/// A store stamped at head with some other shape is refused, and the message says what to copy.
#[test]
fn a_head_stamped_store_with_another_shape_is_refused() {
    let mut connection = rusqlite::Connection::open_in_memory().expect("open");
    let plan_before = plan(&connection).expect("plan");
    apply(&mut connection, plan_before, &Context::default()).expect("apply");
    assert!(plan(&connection).is_ok(), "a store at head plans cleanly");
    connection
        .execute_batch("ALTER TABLE sessions ADD COLUMN stray TEXT")
        .expect("tamper");
    let error = plan(&connection).expect_err("a tampered head store is refused");
    assert!(
        error.to_string().contains("-wal"),
        "the refusal names the companion files: {error}"
    );
}

#[test]
fn the_ledger_is_append_only() {
    // FNV-1a, written out rather than taken from `DefaultHasher`, whose output Rust explicitly
    // does not promise to keep stable across releases. A test that changes its own expectation
    // when the toolchain moves is not a guard.
    fn digest(input: &str) -> u64 {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for byte in input.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        hash
    }
    /// Every entry, in order, because **an entry is frozen once any store has run it** -- which
    /// is not the same as having shipped.
    ///
    /// Pinning the released prefix only, on the reasoning that an unreleased entry belongs to
    /// nobody, is not enough. It does not: a development store has run it, and `user_version`
    /// is a positional index, so removing an entry renumbers every entry after it and a store
    /// stamped between the hole and the new head skips a step it never ran while reporting a
    /// clean migration. That happened. `sessions_record_their_model_overrides` was deleted as
    /// "unreleased, therefore free", and a store at 4 silently lost
    /// `mcp_credentials_hold_every_kind`, then stamped itself current so nothing would revisit
    /// it. Every MCP connection failed with `no such table: mcp_credentials`.
    ///
    /// Still a **prefix** check, so appending stays legal and is the only legal move. Adding a
    /// migration means adding a line here, which is the point: it is a deliberate, reviewable
    /// act rather than a silent renumbering. If this fires for any other reason, append; never
    /// paste the new vector out of the failure, which re-freezes the edit alongside whatever
    /// was legitimately added and launders exactly what this guards.
    ///
    /// The values move together only when the digest itself changes, and then only once the
    /// last release's file is shown to digest the new way to the new values; the SQL entries
    /// keep theirs.
    const SHIPPED: &[(&str, u64)] = &[
        ("baseline_0_42", 9890918125805624612_u64),
        ("gates_become_kind_and_spec", 10824300382461519644_u64),
        ("sessions_name_their_provider", 17838913510850573512_u64),
        (
            "sessions_record_their_model_overrides",
            16447649218508969861_u64,
        ),
        ("mcp_credentials_hold_every_kind", 15819882144504089346_u64),
        ("scheduled_jobs_forget_isolation", 2924328199513258016_u64),
        (
            "sessions_forget_their_model_overrides",
            11650393866885008471_u64,
        ),
        (
            "mcp_credentials_exist_on_every_store",
            1218548169117643806_u64,
        ),
        (
            "background_tasks_announce_before_they_deliver",
            13677593927469062408_u64,
        ),
        ("prompt_history_is_in_the_ledger", 7340959758223132754_u64),
        ("sessions_record_their_profile", 4452082150572100278_u64),
        ("credentials_belong_to_accounts", 4645333150285749858_u64),
        ("sessions_carry_approvals", 9305602474708262108_u64),
        (
            "user_turns_carry_their_context_as_a_block",
            753895093100704199_u64,
        ),
        ("images_live_in_blobs", 8613966599644656087_u64),
        ("columns_follow_one_naming_rule", 6989040896223063432_u64),
        ("repair_rows_retag_their_thinking", 3721487409980884821_u64),
        (
            "root_rows_take_the_default_level_once_the_config_reads",
            14930254625248649959_u64,
        ),
        (
            "background_tasks_spell_canceled_with_one_l",
            10686117140380679488_u64,
        ),
        (
            "sessions_record_their_context_tokens",
            6060548574527943491_u64,
        ),
        ("names_follow_the_vocabulary", 7810525614731406363_u64),
        ("sessions_have_an_inbox", 5664388226393763354_u64),
        ("messages_are_indexed_by_kind", 3120448634739482323_u64),
        ("tool_use_blocks_call_tool_load", 1564862944052864466_u64),
        (
            "tool_calls_take_their_class_first_names",
            6168942621003956629_u64,
        ),
        (
            "gate_tools_take_their_class_first_names",
            4959369985507603683_u64,
        ),
        (
            "sessions_take_a_title_a_pin_and_a_search_index",
            4553256674406173219_u64,
        ),
        (
            "search_indexes_fold_every_diacritic",
            7730251297735454426_u64,
        ),
        ("sessions_number_their_turns", 5808736416454632722_u64),
        ("turns_are_rows", 15575599497470500669_u64),
        (
            "background_tasks_name_their_subagent",
            6141819771244746906_u64,
        ),
        (
            "boundaries_carry_a_checklist_snapshot",
            13167535928224751627_u64,
        ),
        (
            "tool_calls_take_their_checklist_names",
            6221659085346372509_u64,
        ),
        ("nudges_are_blocks", 8905212851839945928_u64),
        (
            "sessions_name_their_working_directory",
            16218093789996852617_u64,
        ),
        ("subagent_specs_name_their_network", 3915572646307258472_u64),
        (
            "inbox_items_fires_and_reports_are_blocks",
            5171122152059920151_u64,
        ),
        ("repairs_take_the_relayed_blocks", 8975702034087659152_u64),
        (
            "background_reports_name_only_their_tasks",
            13535459457406678923_u64,
        ),
        (
            "turns_record_why_they_were_canceled",
            12927975797737627528_u64,
        ),
        (
            "turns_record_the_profile_that_served_them",
            6987396903242226646_u64,
        ),
        (
            "inbox_items_remember_why_their_last_turn_failed",
            9697083894545299276_u64,
        ),
        (
            "inbox_items_record_errors_as_objects",
            9199573064185723127_u64,
        ),
        (
            "subagent_specs_name_their_allow_lists",
            7164776193585964014_u64,
        ),
        (
            "memories_carry_load_references_source_verification_and_expiry",
            7000727370084981065_u64,
        ),
        (
            "projects_are_rows_named_by_sessions_and_memories",
            17160008959945555_u64,
        ),
        (
            "compact_boundaries_record_their_compaction",
            14985646600417395900_u64,
        ),
        (
            "mcp_credentials_count_their_writes",
            5989719722207488857_u64,
        ),
        (
            "mcp_credentials_name_their_endpoint",
            10686759914084055085_u64,
        ),
        ("messages_record_unsigned_thinking", 5083750834782537321_u64),
        ("scheduled_jobs_name_their_zone", 11818223669390445530_u64),
        (
            "sealed_reasoning_names_its_endpoint",
            6113827880568241459_u64,
        ),
        (
            "messages_hold_invocations_and_resources",
            1827432928261299486_u64,
        ),
        (
            "messages_mark_the_copies_compactions_kept",
            2056776001206291594_u64,
        ),
        ("sessions_mark_an_unfinished_copy", 8368756446981473698_u64),
        (
            "tool_results_record_what_screens_draw",
            7203346369074214339_u64,
        ),
        (
            "compact_boundaries_record_their_checkpoint",
            14423921668058135046_u64,
        ),
        (
            "compact_boundaries_record_an_empty_checkpoint",
            11206217433122002708_u64,
        ),
        (
            "turns_record_their_permission_level",
            1862092677876982260_u64,
        ),
        (
            "compact_boundaries_record_their_written_summary",
            17212040837895353316_u64,
        ),
        ("recall_entries_take_their_name", 2132857182174405754_u64),
        (
            "kept_copies_say_where_they_were_said",
            7155948609130484468_u64,
        ),
        (
            "inbox_errors_name_their_type_under_meka_bot",
            5298058929951792361_u64,
        ),
        (
            "background_starts_record_their_task",
            1392066146600183403_u64,
        ),
        ("meka_s_own_content_is_typed", 17452181306727884340_u64),
        (
            "messages_record_what_a_reply_returned",
            9925406482029992082_u64,
        ),
        ("replies_are_recorded_as_returned", 3089291456316266763_u64),
        ("messages_keep_their_own_fields", 11616838473919552756_u64),
        (
            "sessions_record_the_tools_they_used",
            15382173615299672697_u64,
        ),
        (
            "compact_boundaries_record_whether_a_tail_was_asked_for",
            9052938040928972348_u64,
        ),
        (
            "compact_boundaries_count_a_lone_prompt_as_no_recent_turn",
            7542107224716512193_u64,
        ),
        (
            "turns_record_an_output_cap_too_large",
            9469365220726110664_u64,
        ),
        (
            "failures_keep_their_refusal_typed",
            10595463980612986822_u64,
        ),
        ("schedules_take_their_name", 3536161058682433172_u64),
        ("inbox_items_name_their_schedule", 5363837774328468658_u64),
        (
            "failures_record_an_account_gone_while_in_use",
            16697655577844797835_u64,
        ),
        (
            "recorded_directories_take_their_canonical_spelling",
            9278625792665302940_u64,
        ),
        (
            "oauth_credentials_record_their_scopes",
            11228774300694529381_u64,
        ),
        ("session_answers_name_every_flag", 16146881677781871717_u64),
        ("subagent_specs_name_every_term", 13751603330655265190_u64),
        ("redacted_images_name_their_item", 14672477052295132740_u64),
        ("tool_gates_name_their_arguments", 16095113386428739851_u64),
        (
            "thinking_blocks_record_a_thought_signature",
            8772862175996257174_u64,
        ),
        ("stops_record_their_explanation", 1765779841476605064_u64),
    ];
    /// Every column-zero item of `production` that a step can name, by a call, as a value or
    /// as a constant it reads, whatever its visibility, with its text: an item the digest
    /// missed would be one a step could change without its digest moving.
    fn items_of(production: &str) -> std::collections::HashMap<&str, &str> {
        const OPENINGS: &[&str] = &[
            "fn ", "pub", "const ", "static ", "//", "#[", "struct ", "enum ", "impl ", "type ",
            "use ", "mod ", "}",
        ];
        let lines: Vec<(usize, &str)> = production
            .split_inclusive('\n')
            .scan(0, |offset, line| {
                let start = *offset;
                *offset += line.len();
                Some((start, line))
            })
            .collect();
        let mut items = std::collections::HashMap::new();
        for (index, (start, line)) in lines.iter().enumerate() {
            let declared = ["pub(crate) ", "pub(super) ", "pub ", ""]
                .iter()
                .find_map(|visibility| line.strip_prefix(visibility))
                .and_then(|rest| {
                    ["fn ", "const ", "static "]
                        .iter()
                        .find_map(|keyword| rest.strip_prefix(keyword).map(|name| (*keyword, name)))
                });
            let Some((keyword, rest)) = declared else {
                continue;
            };
            let name: &str = &rest[..rest
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(rest.len())];
            // A function runs to its column-zero brace, a constant to the next column-zero
            // line that opens an item or its comment.
            let end = lines
                .iter()
                .skip(index + 1)
                .find(|(_, next)| {
                    if keyword == "fn " {
                        next.starts_with("}\n") || *next == "}"
                    } else {
                        OPENINGS.iter().any(|opening| next.starts_with(opening))
                    }
                })
                .map_or(production.len(), |(next_start, next)| {
                    if keyword == "fn " {
                        next_start + next.len()
                    } else {
                        *next_start
                    }
                });
            items.entry(name).or_insert(&production[*start..end]);
        }
        // The ledger is digested entry by entry, and a step that reads it reads positions,
        // which an append does not move. The shape classifier and its table run once per store
        // ahead of the ledger and are edited by design when a step renames (AGENTS.md), so a
        // local that shares one of their names must not draw them into a step's digest.
        for machinery in ["MIGRATIONS", "classify_by_shape", "BASELINE_OBJECTS"] {
            items.remove(machinery);
        }
        items
    }
    /// The text of item `name` and, in name order, of every item its code names, recursively.
    /// What a Rust step does is its body and what it reaches, so both are what freezing it
    /// means; a shared helper that changes changes every step that reaches it, which is the
    /// signal. A name on a comment line is not followed: a step's comment may point at the
    /// shape classifier, whose rename edits AGENTS.md asks for.
    fn source_of(items: &std::collections::HashMap<&str, &str>, name: &str) -> String {
        let mut wanted = vec![name];
        let mut seen: Vec<&str> = Vec::new();
        while let Some(current) = wanted.pop() {
            if seen.contains(&current) {
                continue;
            }
            let body = items
                .get(current)
                .unwrap_or_else(|| panic!("no column-zero `{current}` in migrations.rs"));
            // Only a line that is all comment is passed over: cutting a line at `//` would
            // also cut it inside a string, `"http://"`, and drop the names after it.
            let code = body
                .lines()
                .filter(|line| !line.trim_start().starts_with("//"));
            for ident in
                code.flat_map(|line| line.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')))
            {
                if ident != current
                    && !seen.contains(&ident)
                    && let Some((known, _)) = items.get_key_value(ident)
                {
                    wanted.push(known);
                }
            }
            seen.push(current);
        }
        seen.sort_unstable();
        seen.iter()
            .filter_map(|name| items.get(name).copied())
            .collect::<Vec<_>>()
            .join("\n")
    }
    // A Windows checkout may carry CRLF line endings; the digest is of the text, not of how
    // git stored it, so every platform hashes the same bytes.
    let source = include_str!("../migrations.rs").replace("\r\n", "\n");
    let items = items_of(&source);
    let current: Vec<(&str, u64)> = MIGRATIONS
        .iter()
        .map(|migration| {
            let body = match &migration.step {
                Step::Sql(sql) => digest(sql),
                Step::Rust(_) | Step::Contextual(_) => digest(&source_of(&items, migration.name)),
            };
            (migration.name, digest(migration.name) ^ body)
        })
        .collect();
    assert!(
        current.len() >= SHIPPED.len(),
        "a shipped migration was removed; the ledger is append-only"
    );
    assert_eq!(
        &current[..SHIPPED.len()],
        SHIPPED,
        "a shipped migration changed. Append a *new* migration instead of editing one users \
             have already run; do not repair this by pasting the current values over `SHIPPED`"
    );
}

/// The rule that a migration may not call Meka's own code, enforced rather than remembered. A
/// migration that reached for `Gate::spec` would keep passing every test in the suite and
/// quietly start doing something else the day those types are refactored.
///
/// `super::` is checked as well as `crate::`, and that is not belt-and-braces. `migrations.rs` is
/// a child of the store crate's root, so every item that root names is reachable as `super::…`,
/// which a scan for `crate::` alone accepts. `meka_base::` is Meka's own code as well, in the
/// crate below, where `Gate::spec` itself lives.
///
/// The whole file is scanned, its test-only helpers included: cutting at the first
/// `#[cfg(test)]` would let a helper placed above a migration truncate the scanned region to
/// nothing, and the test would pass vacuously.
#[test]
fn no_migration_calls_meka_s_own_code() {
    let source = include_str!("../migrations.rs").replace("\r\n", "\n");
    assert!(
        source.contains("fn gates_become_kind_and_spec"),
        "the scanned file no longer holds the migrations, so this test proves nothing"
    );
    for line in source.lines() {
        let code = line.trim_start();
        if code.starts_with("//")
            || !["crate::", "super::", "meka_base::"]
                .iter()
                .any(|path| code.contains(path))
        {
            continue;
        }
        assert_eq!(
            code, "use meka_base::error::{MekaError, Result};",
            "a migration may not reach into Meka's own code, by any path; see the module docs"
        );
    }
}

fn plant_session(connection: &rusqlite::Connection, id: &str) {
    connection
        .execute(
            "INSERT INTO sessions (id, created_at, updated_at) VALUES (?1, 'now', 'now')",
            [id],
        )
        .expect("a session to carry forward");
}

fn plant_credential(connection: &rusqlite::Connection, profile: &str) {
    connection
        .execute(
            "INSERT INTO provider_credentials (profile, credentials_json, updated_at) \
                 VALUES (?1, '{}', 'now')",
            [profile],
        )
        .expect("a credential");
}

/// The profile a session's row names once the whole ledger has run.
fn provider_of(connection: &rusqlite::Connection, id: &str) -> String {
    connection
        .query_row("SELECT profile FROM sessions WHERE id = ?1", [id], |row| {
            row.get(0)
        })
        .expect("the row survives")
}

/// The two 0.46 renames: a 0.45 row's `provider` is read back as `profile`, and the credential
/// stored under `provider_credentials(profile)` as `account_credentials(account)`. A replay
/// over the renamed store keeps what the row says and drops the column the frozen 0.44 step
/// adds back, rather than failing or re-stamping.
#[test]
fn the_profile_and_account_renames_land_and_replay_as_a_no_op() {
    fn columns(connection: &rusqlite::Connection) -> Vec<String> {
        connection
            .prepare("SELECT name FROM pragma_table_info('sessions')")
            .expect("prepare")
            .query_map([], |row| row.get(0))
            .expect("query")
            .collect::<rusqlite::Result<_>>()
            .expect("rows")
    }
    fn accounts(connection: &rusqlite::Connection) -> Vec<String> {
        connection
            .prepare("SELECT account FROM account_credentials ORDER BY 1")
            .expect("the renamed table with its renamed column")
            .query_map([], |row| row.get(0))
            .expect("query")
            .collect::<rusqlite::Result<_>>()
            .expect("rows")
    }
    let mut connection = store_as_0_42_left_it();
    plant_session(&connection, "carried");
    plant_credential(&connection, "work");
    let first = plan(&connection).expect("classified");
    apply(&mut connection, first, &Context::adopting(Some("work"))).expect("migrated");

    assert!(
        columns(&connection)
            .iter()
            .any(|column| column == "profile")
    );
    assert!(
        !columns(&connection)
            .iter()
            .any(|column| column == "provider")
    );
    assert_eq!(provider_of(&connection, "carried"), "work");
    assert_eq!(accounts(&connection), vec!["work".to_string()]);

    connection
        .execute_batch("PRAGMA user_version = 0;")
        .expect("the round trip that drops the version");
    let replayed = plan(&connection).expect("classified by shape");
    apply(&mut connection, replayed, &Context::adopting(Some("other")))
        .expect("the replay must not fail");
    assert_eq!(
        provider_of(&connection, "carried"),
        "work",
        "the row keeps what it recorded"
    );
    assert!(
        !columns(&connection)
            .iter()
            .any(|column| column == "provider"),
        "the column the frozen step re-added is dropped again"
    );
    assert_eq!(accounts(&connection), vec!["work".to_string()]);
}

/// The ordinary upgrade: whatever the caller resolved is what existing sessions adopt.
#[test]
fn an_existing_session_adopts_the_resolved_default() {
    let mut connection = store_as_0_42_left_it();
    plant_session(&connection, "carried");
    let plan = plan(&connection).expect("classified");
    apply(&mut connection, plan, &Context::adopting(Some("work"))).expect("migrated");

    assert_eq!(provider_of(&connection, "carried"), "work");
}

/// With nothing resolved, one stored credential is the only evidence in the store about which
/// profile ran these sessions, and it is better than admitting nothing.
#[test]
fn a_sole_credential_stands_in_when_no_default_resolves() {
    let mut connection = store_as_0_42_left_it();
    plant_session(&connection, "carried");
    plant_credential(&connection, "the-only-one");
    let plan = plan(&connection).expect("classified");
    apply(&mut connection, plan, &Context::default()).expect("migrated");

    assert_eq!(provider_of(&connection, "carried"), "the-only-one");
}

/// Two credentials say nothing about which ran any given session, so nothing is claimed. The
/// empty value is not special-cased anywhere: it simply does not name a configured profile.
#[test]
fn two_credentials_are_not_guessed_between() {
    let mut connection = store_as_0_42_left_it();
    plant_session(&connection, "carried");
    plant_credential(&connection, "one");
    plant_credential(&connection, "two");
    let plan = plan(&connection).expect("classified");
    apply(&mut connection, plan, &Context::default()).expect("migrated");

    assert_eq!(
        provider_of(&connection, "carried"),
        "",
        "an ambiguous store is left saying nothing rather than guessing"
    );
}

/// The caller's answer beats the store's, because config is the current statement of intent and
/// a credential can outlive the profile that used it.
#[test]
fn the_resolved_default_beats_a_sole_credential() {
    let mut connection = store_as_0_42_left_it();
    plant_session(&connection, "carried");
    plant_credential(&connection, "stale");
    let plan = plan(&connection).expect("classified");
    apply(&mut connection, plan, &Context::adopting(Some("current"))).expect("migrated");

    assert_eq!(provider_of(&connection, "carried"), "current");
}

/// Rule 3. A store that lost its `user_version` replays every step, and this one must not fail
/// with `duplicate column name` nor overwrite a session that has since moved profile.
#[test]
fn a_replay_neither_fails_nor_rewrites_a_chosen_provider() {
    let mut connection = store_as_0_42_left_it();
    plant_session(&connection, "carried");
    let first = plan(&connection).expect("classified");
    apply(&mut connection, first, &Context::adopting(Some("first"))).expect("migrated");

    connection
        .execute(
            "UPDATE sessions SET profile = 'chosen' WHERE id = 'carried'",
            [],
        )
        .expect("the user repins it");
    connection
        .execute_batch("PRAGMA user_version = 0;")
        .expect("the round trip that drops the version");

    let replayed = plan(&connection).expect("classified by shape");
    apply(
        &mut connection,
        replayed,
        &Context::adopting(Some("second")),
    )
    .expect("the replay must not fail");

    assert_eq!(
        provider_of(&connection, "carried"),
        "chosen",
        "a replay only fills what is empty"
    );
}

/// The level a session's row records once the whole ledger has run, and its approvals switch.
fn level_of(connection: &rusqlite::Connection, id: &str) -> (Option<String>, i64) {
    connection
        .query_row(
            "SELECT permission, approvals FROM sessions WHERE id = ?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("the row survives")
}

/// `ask` was "every call asks", which is `none` with the switch on; a row that recorded no
/// level adopts the caller's default, and a sub-agent's row does not.
#[test]
fn an_ask_session_becomes_none_with_approvals_and_a_bare_row_adopts_the_default() {
    let mut connection = store_as_0_42_left_it();
    plant_session(&connection, "asked");
    plant_session(&connection, "bare");
    plant_session(&connection, "sub-agent");
    connection
        .execute_batch(
            "UPDATE sessions SET permission = 'ask' WHERE id = 'asked';
                 UPDATE sessions SET parent_session_id = 'bare' WHERE id = 'sub-agent';",
        )
        .expect("shape the rows");
    let first = plan(&connection).expect("classified");
    apply(
        &mut connection,
        first,
        &Context::adopting(Some("p")).starting_at("read"),
    )
    .expect("migrated");

    assert_eq!(
        level_of(&connection, "asked"),
        (Some("none".to_string()), 1)
    );
    assert_eq!(level_of(&connection, "bare"), (Some("read".to_string()), 0));
    assert_eq!(
        level_of(&connection, "sub-agent"),
        (None, 0),
        "a sub-agent's level travels in its spawn terms, not on the row"
    );

    // The user then moves the session, and the round trip that drops the version replays the
    // step over it.
    connection
        .execute_batch(
            "UPDATE sessions SET permission = 'unrestricted', approvals = 0 WHERE id = 'asked'",
        )
        .expect("the user repins it");
    connection
        .execute_batch("PRAGMA user_version = 0;")
        .expect("the round trip that drops the version");
    let replayed = plan(&connection).expect("classified by shape");
    apply(
        &mut connection,
        replayed,
        &Context::adopting(Some("p")).starting_at("workspace"),
    )
    .expect("the replay must not fail");
    assert_eq!(
        level_of(&connection, "asked"),
        (Some("unrestricted".to_string()), 0),
        "a replay only converts what is still in the old shape"
    );
    assert_eq!(level_of(&connection, "bare"), (Some("read".to_string()), 0));
}

/// A `repair` row's thinking blocks are retagged where `columns_follow_one_naming_rule` passed
/// them over, the row decodes again through the store, and a replay rewrites nothing.
///
/// Through `Store::open` and `load_events` rather than the transaction alone, because what the
/// defect cost was the decode: a row that no longer parsed was dropped with a warning, and the
/// conversation replayed the messages the repair had withdrawn.
#[tokio::test]
async fn a_repair_row_decodes_again_once_its_thinking_is_retagged() {
    use meka_base::conversation::{ContentBlock, Event, OpaqueReasoning};

    let directory = tempfile::tempdir().expect("a directory for the store");
    let path = directory.path().join("meka.db");
    let session = uuid::Uuid::new_v4().to_string();
    let repair = r#"{"Repair":{"replaced_count":2,"messages":[{"role":"assistant","content":[{"type":"thinking","thinking":"hmm","opaque":{"kind":"signed","signature":"SIG"}},{"type":"text","text":"hi"}]}]}}"#;
    // Already in the new shape, and a tool call whose arguments happen to look like one: both
    // are left byte for byte as they were.
    let retagged = r#"{"Repair":{"replaced_count":1,"messages":[{"role":"assistant","content":[{"type":"thinking","thinking":"s","opaque":{"type":"sealed","encrypted_content":"E"}}]}]}}"#;
    let arguments = r#"{"Repair":{"replaced_count":1,"messages":[{"role":"assistant","content":[{"type":"tool_use","id":"t1","name":"memory_write","input":{"opaque":{"kind":"signed"}}}]}]}}"#;
    {
        let mut connection = rusqlite::Connection::open(&path).expect("open");
        connection
            .execute_batch(BASELINE_0_42)
            .expect("the baseline builds");
        stopped_before(&mut connection, "repair_rows_retag_their_thinking");
        plant_session(&connection, &session);
        plant_message(&connection, &session, "repair", repair);
        plant_message(&connection, &session, "repair", retagged);
        plant_message(&connection, &session, "repair", arguments);
    }

    let store = crate::Store::open(
        &path,
        &Context::default(),
        meka_base::clock::Clock::system(),
    )
    .await
    .expect("the store migrates on open");
    let events = store
        .load_events(session.parse().expect("a uuid"))
        .await
        .expect("load");
    let Some(Event::Repair {
        replaced_count: 2,
        messages,
    }) = events.first()
    else {
        panic!("the repair row must decode as the first event: {events:?}");
    };
    assert!(
        matches!(
            messages[0].content.first(),
            Some(ContentBlock::Thinking {
                opaque: Some(OpaqueReasoning::Signed { signature }),
                ..
            }) if signature == "SIG"
        ),
        "the repair's thinking block survives with its signature: {messages:?}"
    );
    assert_eq!(
        events.len(),
        3,
        "every repair row decodes, the two the step left alone included: {events:?}"
    );

    let mut connection = rusqlite::Connection::open(&path).expect("reopen");
    let after = stored_messages(&connection);
    // Untouched by the retag; the 0.87 step names the endpoint its sealed block came from,
    // none here, as it does for every sealed block written before it, and 0.92 records its
    // text as the summary part it was.
    assert_eq!(
        after[1].1,
        r#"{"Repair":{"replaced_count":1,"messages":[{"role":"assistant","content":[{"type":"thinking","opaque":{"type":"sealed","encrypted_content":"E","origin":null},"parts":[{"kind":"summary","text":"s"}]}]}]}}"#,
        "a row in the new shape is untouched"
    );
    assert_eq!(
        after[2].1, arguments,
        "a tool call's arguments are not a thinking block"
    );
    let transaction = connection.transaction().expect("transaction");
    repair_rows_retag_their_thinking(&transaction).expect("replay");
    transaction.commit().expect("commit");
    assert_eq!(
        stored_messages(&connection),
        after,
        "a replay finds nothing left in the old shape"
    );
}

/// 0.60 renames `load_tool` to `tool_load`, and the active tool set is recovered by scanning
/// for that name, so a stored call under the old name is renamed where it is stored: in an
/// assistant row's block list and inside a `repair` envelope alike. Prose that merely mentions
/// the old name and a call whose arguments spell it are not calls and stay byte for byte; a
/// second run finds nothing to do.
#[tokio::test]
async fn stored_load_tool_calls_are_renamed_once() {
    let directory = tempfile::tempdir().expect("a directory for the store");
    let path = directory.path().join("meka.db");
    let session = uuid::Uuid::new_v4().to_string();
    let call = r#"[{"type":"tool_use","id":"t1","name":"load_tool","input":{"name":"mcp__notion__search"}}]"#;
    let repair = r#"{"Repair":{"replaced_count":1,"messages":[{"role":"assistant","content":[{"type":"tool_use","id":"t2","name":"load_tool","input":{"name":"mcp__notion__fetch"}}]}]}}"#;
    let prose = r#"[{"type":"text","text":"call \"load_tool\" first"}]"#;
    let arguments = r#"[{"type":"tool_use","id":"t3","name":"memory_write","input":{"type":"tool_use","name":"load_tool"}}]"#;
    {
        let mut connection = rusqlite::Connection::open(&path).expect("open");
        connection
            .execute_batch(BASELINE_0_42)
            .expect("the baseline builds");
        stopped_before(&mut connection, "tool_use_blocks_call_tool_load");
        plant_session(&connection, &session);
        plant_message_of_kind(&connection, &session, "assistant", call);
        plant_message_of_kind(&connection, &session, "repair", repair);
        plant_message_of_kind(&connection, &session, "assistant", prose);
        plant_message_of_kind(&connection, &session, "assistant", arguments);
    }

    crate::Store::open(
        &path,
        &Context::default(),
        meka_base::clock::Clock::system(),
    )
    .await
    .expect("the store migrates on open");

    let mut connection = rusqlite::Connection::open(&path).expect("reopen");
    let after = stored_messages(&connection);
    assert_eq!(after[0].1, call.replace("load_tool", "tool_load"));
    assert_eq!(after[1].1, repair.replace("load_tool", "tool_load"));
    assert_eq!(after[2].1, prose, "prose naming the old tool is not a call");
    assert_eq!(after[3].1, arguments, "a call's arguments are not a call");

    let transaction = connection.transaction().expect("transaction");
    tool_use_blocks_call_tool_load(&transaction).expect("a replay");
    transaction.commit().expect("commit");
    assert_eq!(
        stored_messages(&connection),
        after,
        "a second run changes nothing"
    );
}

fn plant_message(connection: &rusqlite::Connection, session: &str, role: &str, content: &str) {
    connection
        .execute(
            "INSERT INTO messages (session_id, role, content, created_at) \
                 VALUES (?1, ?2, ?3, 'now')",
            rusqlite::params![session, role, content],
        )
        .expect("a message to carry forward");
}

/// [`plant_message`] for a store past `columns_follow_one_naming_rule`, where the column is
/// `kind`.
/// 0.60 gives every built-in a `<noun>_<verb>` name and splits `todo` three ways. Every place
/// the store holds a tool name is converted: calls in assistant rows and `repair` envelopes,
/// `todo` calls by the shape of their arguments, the `denied_tools` of a sub-agent spec, and
/// a finished task's tool. A call's arguments are not calls and stay; a second run changes
/// nothing.
#[tokio::test]
async fn stored_calls_take_their_class_first_names() {
    let directory = tempfile::tempdir().expect("a directory for the store");
    let path = directory.path().join("meka.db");
    let session = uuid::Uuid::new_v4().to_string();
    let read = r#"[{"type":"tool_use","id":"a","name":"read_file","input":{"path":"x"}}]"#;
    let write =
        r#"[{"type":"tool_use","id":"b","name":"todo","input":{"title":"T","items":["x"]}}]"#;
    let edit = r#"[{"type":"tool_use","id":"c","name":"todo","input":{"set":{"1":"completed"}}}]"#;
    let look = r#"[{"type":"tool_use","id":"d","name":"todo","input":{}}]"#;
    let repair = r#"{"Repair":{"replaced_count":1,"messages":[{"role":"assistant","content":[{"type":"tool_use","id":"e","name":"execute_command","input":{"command":"ls"}}]}]}}"#;
    let arguments =
        r#"[{"type":"tool_use","id":"f","name":"tool_load","input":{"name":"read_file"}}]"#;
    let spec = r#"{"permission":"read","denied_tools":["write_file","todo","memory_read"]}"#;
    {
        let mut connection = rusqlite::Connection::open(&path).expect("open");
        connection
            .execute_batch(BASELINE_0_42)
            .expect("the baseline builds");
        stopped_before(&mut connection, "tool_calls_take_their_class_first_names");
        plant_session(&connection, &session);
        for content in [read, write, edit, look, arguments] {
            plant_message_of_kind(&connection, &session, "assistant", content);
        }
        plant_message_of_kind(&connection, &session, "repair", repair);
        connection
            .execute(
                "UPDATE sessions SET subagent_spec_json = ?1 WHERE id = ?2",
                rusqlite::params![spec, session],
            )
            .expect("a spec");
        connection
            .execute(
                "INSERT INTO background_tasks \
                         (id, session_id, tool, label, status, started_at) \
                     VALUES ('task', ?1, 'execute_command', 'l', 'completed', 'now')",
                [&session],
            )
            .expect("a task");
    }

    crate::Store::open(
        &path,
        &Context::default(),
        meka_base::clock::Clock::system(),
    )
    .await
    .expect("the store migrates on open");

    let mut connection = rusqlite::Connection::open(&path).expect("reopen");
    let after = stored_messages(&connection);
    assert_eq!(after[0].1, read.replace("read_file", "file_read"));
    // The ledger runs to its head: the 0.60 split lands the three todo names, and the 0.70
    // rename takes them on to the checklist names, the input left as the model wrote it.
    assert_eq!(after[1].1, write.replace("\"todo\"", "\"checklist_add\""));
    assert_eq!(after[2].1, edit.replace("\"todo\"", "\"checklist_edit\""));
    assert_eq!(after[3].1, look.replace("\"todo\"", "\"checklist_read\""));
    assert_eq!(after[4].1, arguments, "a call's arguments are not a call");
    assert_eq!(
        after[5].1,
        repair.replace("execute_command", "shell_execute")
    );
    let spec_after: String = connection
        .query_row(
            "SELECT subagent_spec_json FROM sessions WHERE id = ?1",
            [&session],
            |row| row.get(0),
        )
        .expect("the spec");
    assert_eq!(
        spec_after,
        r#"{"permission":"read","denied_tools":["file_write","checklist_edit","checklist_read","checklist_add","memory_read"],"network":"host","allowed_servers":null,"allowed_tools":null,"enabled_permissions":[],"denied_servers":[],"memory":"none","instructions":"none","inherited_scratchpad":[],"remaining_depth":0,"absolute_depth":0}"#
    );
    let task_tool: String = connection
        .query_row(
            "SELECT tool FROM background_tasks WHERE id = 'task'",
            [],
            |row| row.get(0),
        )
        .expect("the task");
    assert_eq!(task_tool, "shell_execute");

    let transaction = connection.transaction().expect("transaction");
    tool_calls_take_their_class_first_names(&transaction).expect("a replay");
    transaction.commit().expect("commit");
    assert_eq!(
        stored_messages(&connection),
        after,
        "a second run changes nothing"
    );
}

/// A gate that calls a built-in by name is the one place outside the conversation a stored
/// tool name decides behavior: the scheduler withholds a job whose gate names no tool. The
/// tool gate takes the 0.60 name, a shell gate is left byte for byte, and a second run
/// changes nothing.
#[tokio::test]
async fn stored_gates_name_their_tools_class_first() {
    let directory = tempfile::tempdir().expect("a directory for the store");
    let path = directory.path().join("meka.db");
    let session = uuid::Uuid::new_v4().to_string();
    let watcher = r#"{"tool":{"name":"read_file","arguments":{"path":"x"}},"when":"changed"}"#;
    let shell = r#"{"shell":{"command":"gh pr checks"},"when":"changed"}"#;
    {
        let mut connection = rusqlite::Connection::open(&path).expect("open");
        connection
            .execute_batch(BASELINE_0_42)
            .expect("the baseline builds");
        stopped_before(&mut connection, "gate_tools_take_their_class_first_names");
        plant_session(&connection, &session);
        for (id, kind, spec) in [("watch", "tool", watcher), ("checks", "shell", shell)] {
            connection
                .execute(
                    "INSERT INTO scheduled_jobs (id, session_id, kind, spec, prompt, \
                             gate_kind, gate_spec_json, created_at, next_fire_at) \
                         VALUES (?1, ?2, 'every', '6h', 'p', ?3, ?4, 'now', 'later')",
                    rusqlite::params![id, session, kind, spec],
                )
                .expect("a gated job");
        }
    }

    crate::Store::open(
        &path,
        &Context::default(),
        meka_base::clock::Clock::system(),
    )
    .await
    .expect("the store migrates on open");

    let mut connection = rusqlite::Connection::open(&path).expect("reopen");
    let gates = |connection: &rusqlite::Connection| -> Vec<(String, String)> {
        let mut statement = connection
            .prepare("SELECT id, gate_spec_json FROM schedules ORDER BY id")
            .expect("prepare");
        statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .expect("query")
            .collect::<rusqlite::Result<_>>()
            .expect("rows")
    };
    let after = gates(&connection);
    assert_eq!(after[0], ("checks".to_string(), shell.to_string()));
    assert_eq!(
        after[1],
        (
            "watch".to_string(),
            watcher.replace("read_file", "file_read")
        )
    );

    let transaction = connection.transaction().expect("transaction");
    gate_tools_take_their_class_first_names(&transaction).expect("a replay");
    transaction.commit().expect("commit");
    assert_eq!(gates(&connection), after, "a second run changes nothing");
}

/// The archive door hands an older archive here and reads the answer: a 0.59 archive, whose
/// tool names are 0.60's concern, comes back in the current shape with every call, and the
/// `denied_tools` of its sub-agent spec, under the current names, and nothing past the door
/// sees an old one. Driven through the door itself, since that is the path an import takes.
#[test]
fn a_previous_archive_is_brought_forward_at_the_door() {
    use meka_base::conversation::{ContentBlock, Event};

    use crate::export::{SESSION_EXPORT_FORMAT_VERSION, parse_session_export};

    let archive = serde_json::json!({
        "format_version": 3,
        "meka_version": "0.59.0",
        "exported_at": "now",
        "root_session_id": "11111111-1111-4111-8111-111111111111",
        "sessions": [{
            "id": "11111111-1111-4111-8111-111111111111",
            "parent_id": null,
            "created_at": "2020-01-01T00:00:00Z",
            "updated_at": "2020-01-01T00:00:00Z",
            "cwd": null,
            "permission": "read",
            "capabilities_json": null,
            "profile": "work",
            "subagent_spec_json": "{\"permission\":\"read\",\"denied_tools\":[\"write_file\",\"todo\"]}",
            "stats": meka_base::stats::SessionStatsSnapshot::default(),
            "events": [{
                "at": "2020-01-01T00:00:00Z",
                "event": {"Append": {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "t1", "name": "load_tool",
                     "input": {"name": "mcp__notion__search"}},
                    {"type": "tool_use", "id": "t2", "name": "read_file",
                     "input": {"path": "x"}},
                    {"type": "tool_use", "id": "t3", "name": "todo",
                     "input": {"set": {"1": "completed"}}},
                ]}},
            }],
            "scratchpad_entries": {},
        }],
    });
    let export = parse_session_export(archive.to_string().as_bytes())
        .expect("an older archive is brought forward rather than refused");
    assert_eq!(export.format_version, SESSION_EXPORT_FORMAT_VERSION);
    let Event::Append(message) = &export.sessions[0].events[0].event else {
        panic!("the event survives conversion");
    };
    let names: Vec<&str> = message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolUse { name, .. } => Some(name.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(names, ["tool_load", "file_read", "checklist_edit"]);
    assert_eq!(
        export.sessions[0].subagent_spec_json.as_deref(),
        Some(
            r#"{"permission":"read","denied_tools":["file_write","checklist_edit","checklist_read","checklist_add"],"network":"host","allowed_servers":null,"allowed_tools":null,"enabled_permissions":[],"denied_servers":[],"memory":"none","instructions":"none","inherited_scratchpad":[],"remaining_depth":0,"absolute_depth":0}"#
        )
    );
    // And the fields 0.59 never wrote arrive with what their absence meant.
    assert!(export.blobs.is_empty());
    assert!(!export.sessions[0].approvals);
    assert!(
        export.sessions[0]
            .additional_workspace_directories
            .is_empty()
    );
    assert_eq!(
        export.sessions[0].profile, "work",
        "a field written is kept"
    );
}

/// An archive 0.60 through 0.64 wrote may lack the fields those releases added without a
/// version bump. Brought forward, it carries every one with the value its absence meant, a
/// field it did write is kept as written, and a second pass over the result changes nothing
/// but the version, which it already has.
#[test]
fn a_0_64_archive_takes_the_fields_it_never_wrote_at_the_door() {
    use crate::export::{SESSION_EXPORT_FORMAT_VERSION, parse_session_export};

    let archive = serde_json::json!({
        "format_version": 4,
        "meka_version": "0.64.0",
        "exported_at": "now",
        "root_session_id": "11111111-1111-4111-8111-111111111111",
        "sessions": [{
            "id": "11111111-1111-4111-8111-111111111111",
            "parent_id": null,
            "created_at": "2020-01-01T00:00:00Z",
            "updated_at": "2020-01-01T00:00:00Z",
            "cwd": null,
            "permission": "read",
            "capabilities_json": null,
            "stats": meka_base::stats::SessionStatsSnapshot::default(),
            "events": [],
            "scratchpad_entries": {},
        }],
    });
    let export = parse_session_export(archive.to_string().as_bytes())
        .expect("an archive lacking the fields is brought forward rather than refused");
    assert_eq!(export.format_version, SESSION_EXPORT_FORMAT_VERSION);
    assert!(export.blobs.is_empty());
    let session = &export.sessions[0];
    assert!(!session.approvals);
    assert!(session.additional_workspace_directories.is_empty());
    assert!(session.subagent_spec_json.is_none());
    assert_eq!(session.profile, "");

    let mut written = archive.clone();
    written["sessions"][0]["profile"] = "work".into();
    written["sessions"][0]["approvals"] = true.into();
    let export = parse_session_export(written.to_string().as_bytes()).expect("brought forward");
    assert_eq!(export.sessions[0].profile, "work");
    assert!(export.sessions[0].approvals);

    let current = u64::from(SESSION_EXPORT_FORMAT_VERSION);
    let mut document = archive;
    assert!(bring_archive_forward(&mut document, current));
    let once = document.clone();
    document["format_version"] = 4.into();
    assert!(bring_archive_forward(&mut document, current));
    assert_eq!(
        document, once,
        "a replay over a converted archive is a no-op"
    );
}

/// The one place that decides which sessions number their turns: a row with turns behind it
/// takes `NULL`, a row without takes zero, and a replay changes neither.
#[test]
fn a_session_with_turns_behind_it_numbers_nothing_and_an_empty_one_numbers_from_zero() {
    let mut connection = store_as_0_42_left_it();
    plant_session(&connection, "old");
    plant_session(&connection, "empty");
    connection
        .execute("UPDATE sessions SET stat_turns = 3 WHERE id = 'old'", [])
        .expect("turns behind it");
    let plan = plan(&connection).expect("plan");
    apply(&mut connection, plan, &Context::default()).expect("apply");
    fn position(connection: &rusqlite::Connection, id: &str) -> (Option<i64>, Option<i64>) {
        connection
            .query_row(
                "SELECT prompt_index, turn_index FROM sessions WHERE id = ?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("row")
    }
    assert_eq!(position(&connection, "old"), (None, None));
    assert_eq!(position(&connection, "empty"), (Some(0), Some(0)));
    // A row inserted afterwards numbers from zero without anyone saying so.
    plant_session(&connection, "new");
    assert_eq!(position(&connection, "new"), (Some(0), Some(0)));
    // A replay over settled rows changes nothing, whatever the counters say by then.
    connection
        .execute("UPDATE sessions SET turns = 2 WHERE id = 'new'", [])
        .expect("a turn since");
    let transaction = connection.transaction().expect("transaction");
    sessions_number_their_turns(&transaction).expect("replay");
    transaction.commit().expect("commit");
    assert_eq!(position(&connection, "old"), (None, None));
    assert_eq!(position(&connection, "new"), (Some(0), Some(0)));
}

/// A 0.66 archive's stats take the position by the same rule, and a converted one is kept.
#[test]
fn a_format_5_archive_takes_a_turn_position_by_its_turns() {
    let session = |id: &str, turns: u64| {
        serde_json::json!({
            "id": id,
            "parent_id": null,
            "created_at": "2020-01-01T00:00:00Z",
            "updated_at": "2020-01-01T00:00:00Z",
            "cwd": null,
            "permission": "read",
            "capabilities_json": null,
            "approvals": false,
            "additional_roots": [],
            "subagent_spec_json": null,
            "profile": "work",
            "stats": {
                "turns": turns,
                "input_tokens": 0,
                "output_tokens": 0,
                "cache_creation_input_tokens": 0,
                "cache_read_input_tokens": 0,
                "redactions": 0,
                "redacted_images": 0,
                "redacted_bytes": 0,
            },
            "events": [],
            "scratchpad_entries": {},
        })
    };
    let mut document = serde_json::json!({
        "format_version": 5,
        "meka_version": "0.66.0",
        "exported_at": "now",
        "root_session_id": "11111111-1111-4111-8111-111111111111",
        "blobs": [],
        "sessions": [
            session("11111111-1111-4111-8111-111111111111", 3),
            session("22222222-2222-4222-8222-222222222222", 0),
        ],
    });
    let current = u64::from(crate::export::SESSION_EXPORT_FORMAT_VERSION);
    assert!(bring_archive_forward(&mut document, current));
    assert_eq!(
        document["sessions"][0]["stats"]["turn_position"],
        serde_json::Value::Null
    );
    assert_eq!(
        document["sessions"][1]["stats"]["turn_position"],
        serde_json::json!({"prompt_index": 0, "turn_index": 0})
    );
    let once = document.clone();
    document["format_version"] = 5.into();
    assert!(bring_archive_forward(&mut document, current));
    assert_eq!(document, once, "a replay is a no-op");
    let export = crate::export::parse_session_export(once.to_string().as_bytes())
        .expect("a converted archive reads");
    assert_eq!(export.sessions[0].stats.turn_position, None);
    assert_eq!(
        export.sessions[1].stats.turn_position,
        Some(meka_base::stats::TurnPosition::default())
    );
}

/// A 0.67 to 0.69 archive carries no turns: each session takes an empty list and each event
/// names none, so the import writes the rows a migrated store of that age holds.
#[test]
fn a_format_6_archive_takes_the_turns_it_never_wrote() {
    let mut document = serde_json::json!({
        "format_version": 6,
        "meka_version": "0.69.0",
        "exported_at": "now",
        "root_session_id": "11111111-1111-4111-8111-111111111111",
        "blobs": [],
        "sessions": [{
            "id": "11111111-1111-4111-8111-111111111111",
            "parent_id": null,
            "created_at": "2020-01-01T00:00:00Z",
            "updated_at": "2020-01-01T00:00:00Z",
            "cwd": null,
            "permission": "read",
            "capabilities_json": null,
            "approvals": false,
            "additional_roots": [],
            "subagent_spec_json": null,
            "profile": "work",
            "stats": {
                "turns": 1,
                "input_tokens": 0,
                "output_tokens": 0,
                "cache_creation_input_tokens": 0,
                "cache_read_input_tokens": 0,
                "redactions": 0,
                "redacted_images": 0,
                "redacted_bytes": 0,
                "turn_position": null,
            },
            "events": [{
                "at": "2020-01-01T00:00:00Z",
                "event": {"Append": {"role": "user", "content": [{"type": "text", "text": "hi"}]}},
            }],
            "scratchpad_entries": {},
        }],
    });
    let current = u64::from(crate::export::SESSION_EXPORT_FORMAT_VERSION);
    assert!(bring_archive_forward(&mut document, current));
    assert_eq!(document["sessions"][0]["turns"], serde_json::json!([]));
    assert_eq!(
        document["sessions"][0]["events"][0]["turn_id"],
        serde_json::Value::Null
    );
    let once = document.clone();
    document["format_version"] = 6.into();
    assert!(bring_archive_forward(&mut document, current));
    assert_eq!(document, once, "a replay is a no-op");
    let export = crate::export::parse_session_export(once.to_string().as_bytes())
        .expect("a converted archive reads");
    assert!(export.sessions[0].turns.is_empty());
    assert_eq!(export.sessions[0].events[0].turn_id, None);
}

/// A nudge an older build wrote as a `user` row of text becomes a `user_blocks` row holding
/// the nudge's block, by its kind; the person's rows and a row already converted are left
/// alone, so a replay changes nothing.
#[tokio::test]
async fn nudge_rows_become_blocks_and_the_persons_rows_do_not() {
    let directory = tempfile::tempdir().expect("a directory for the store");
    let path = directory.path().join("meka.db");
    let session = uuid::Uuid::new_v4().to_string();
    let checklist_nudge = "[Checklist: items are still open, so this turn is not over.]\n\n\
                               Open:\n- [ ] 1 a\n";
    {
        let mut connection = rusqlite::Connection::open(&path).expect("open");
        connection
            .execute_batch(BASELINE_0_42)
            .expect("the baseline builds");
        stopped_before(&mut connection, "nudges_are_blocks");
        plant_session(&connection, &session);
        plant_message_of_kind(&connection, &session, "user", "a person's words");
        plant_message_of_kind(&connection, &session, "user", THINKING_ONLY_NUDGE_0_70);
        plant_message_of_kind(&connection, &session, "user", checklist_nudge);
        plant_message_of_kind(
            &connection,
            &session,
            "user",
            "[Checklist: a person who typed this] is not a nudge",
        );
    }

    crate::Store::open(
        &path,
        &Context::default(),
        meka_base::clock::Clock::system(),
    )
    .await
    .expect("the store migrates on open");

    let mut connection = rusqlite::Connection::open(&path).expect("reopen");
    let after = stored_messages(&connection);
    assert_eq!(
        after[0],
        (
            "user_blocks".to_string(),
            r#"[{"type":"text","text":"a person's words"}]"#.to_string()
        )
    );
    assert_eq!(after[1].0, "user_blocks");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&after[1].1).expect("json"),
        serde_json::json!([{
            "type": "nudge", "kind": "visible_reply", "text": THINKING_ONLY_NUDGE_0_70
        }])
    );
    assert_eq!(after[2].0, "user_blocks");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&after[2].1).expect("json"),
        serde_json::json!([{"type": "nudge", "kind": "checklist", "text": checklist_nudge}])
    );
    assert_eq!(
        after[3].0, "user_blocks",
        "words that open like a nudge were a nudge when written as one row of text, which \
             only the loop wrote"
    );
    let blocks: Vec<meka_base::conversation::ContentBlock> =
        serde_json::from_str(&after[2].1).expect("the row decodes under the current shape");
    assert!(matches!(blocks.as_slice(), [
        meka_base::conversation::ContentBlock::Nudge {
            kind: meka_base::conversation::NudgeKind::Checklist,
            ..
        }
    ]));

    let transaction = connection.transaction().expect("begin");
    nudges_are_blocks(&transaction).expect("a replay");
    transaction.commit().expect("commit");
    assert_eq!(
        stored_messages(&connection),
        after,
        "a replay changes nothing"
    );
}

/// Words that open the way Meka's own text did before 0.76 typed it are a person's in an
/// archive written since, and stay as typed: only the formats that held the old shape are read
/// by its opening words.
#[test]
fn a_later_archive_keeps_a_person_s_words_that_open_like_an_old_header() {
    let mut document = serde_json::json!({
        "format_version": ARCHIVE_FORMAT_0_85,
        "meka_version": "0.85.0",
        "exported_at": "now",
        "root_session_id": "11111111-1111-4111-8111-111111111111",
        "blobs": [],
        "sessions": [{
            "id": "11111111-1111-4111-8111-111111111111",
            "parent_id": null,
            "events": [
                {
                    "at": "2020-01-01T00:00:00Z",
                    "turn_id": null,
                    "event": {"Append": {"role": "user", "content": [
                        {"type": "text", "text": "[Message from Alice, arrived Monday]\nhi"}
                    ]}},
                },
                {
                    "at": "2020-01-01T00:00:00Z",
                    "turn_id": null,
                    "event": {"Append": {"role": "user", "content": [
                        {"type": "text", "text": "[Checklist: items are still open, so this turn is not over.]"}
                    ]}},
                }
            ],
        }],
    });
    let current = u64::from(crate::export::SESSION_EXPORT_FORMAT_VERSION);
    assert!(bring_archive_forward(&mut document, current));
    let events = &document["sessions"][0]["events"];
    assert_eq!(events[0]["event"]["Append"]["content"][0]["type"], "text");
    assert_eq!(events[1]["event"]["Append"]["content"][0]["type"], "text");
}

/// An archive from the builds that wrote a nudge as text takes the nudge's block on import.
#[test]
fn a_format_8_archive_takes_the_nudges_block() {
    let mut document = serde_json::json!({
        "format_version": 8,
        "meka_version": "0.70.0-dev",
        "exported_at": "now",
        "root_session_id": "11111111-1111-4111-8111-111111111111",
        "blobs": [],
        "sessions": [{
            "id": "11111111-1111-4111-8111-111111111111",
            "parent_id": null,
            "created_at": "2020-01-01T00:00:00Z",
            "updated_at": "2020-01-01T00:00:00Z",
            "cwd": null,
            "permission": "read",
            "capabilities_json": null,
            "approvals": false,
            "additional_roots": [],
            "subagent_spec_json": null,
            "profile": "work",
            "stats": {
                "turns": 1,
                "input_tokens": 0,
                "output_tokens": 0,
                "cache_creation_input_tokens": 0,
                "cache_read_input_tokens": 0,
                "redactions": 0,
                "redacted_images": 0,
                "redacted_bytes": 0,
                "turn_position": null,
            },
            "turns": [],
            "events": [
                {
                    "at": "2020-01-01T00:00:00Z",
                    "turn_id": null,
                    "event": {"Append": {"role": "user", "content": [
                        {"type": "text", "text": "plan it"}
                    ]}},
                },
                {
                    "at": "2020-01-01T00:00:00Z",
                    "turn_id": null,
                    "event": {"Append": {"role": "user", "content": [
                        {"type": "text", "text": "[Checklist: items are still open, so this turn is not over.]"}
                    ]}},
                },
                {
                    "at": "2020-01-01T00:00:00Z",
                    "turn_id": null,
                    "event": {"Append": {"role": "user", "content": [
                        {"type": "text", "text": THINKING_ONLY_NUDGE_0_70}
                    ]}},
                }
            ],
            "scratchpad_entries": {},
        }],
    });
    let current = u64::from(crate::export::SESSION_EXPORT_FORMAT_VERSION);
    assert!(bring_archive_forward(&mut document, current));
    let events = &document["sessions"][0]["events"];
    assert_eq!(events[0]["event"]["Append"]["content"][0]["type"], "text");
    assert_eq!(events[1]["event"]["Append"]["content"][0]["type"], "nudge");
    assert_eq!(
        events[1]["event"]["Append"]["content"][0]["kind"],
        "checklist"
    );
    assert_eq!(
        events[2]["event"]["Append"]["content"][0]["kind"],
        "visible_reply"
    );
    let export = crate::export::parse_session_export(
        serde_json::to_string(&document).expect("json").as_bytes(),
    )
    .expect("the converted archive parses under the current shape");
    assert!(matches!(
        &export.sessions[0].events[1].event,
        meka_base::conversation::Event::Append(message) if message.is_nudge()
    ));
}

/// A boundary row written before the checklist was recorded takes an empty one, so the row
/// still decodes under the current shape, and keeps what it did carry. A row that carries one
/// is left alone, which is what makes the step safe to run twice.
#[tokio::test]
async fn boundary_rows_take_the_checklist_they_never_recorded() {
    let directory = tempfile::tempdir().expect("a directory for the store");
    let path = directory.path().join("meka.db");
    let session = uuid::Uuid::new_v4().to_string();
    let boundary = r#"{"CompactBoundary":{"summary":{"role":"user","content":[{"type":"text","text":"[summary]"}]},"replaced_count":2,"loaded_tools_snapshot":["web_fetch"]}}"#;
    {
        let mut connection = rusqlite::Connection::open(&path).expect("open");
        connection
            .execute_batch(BASELINE_0_42)
            .expect("the baseline builds");
        stopped_before(&mut connection, "boundaries_carry_a_checklist_snapshot");
        plant_session(&connection, &session);
        plant_message_of_kind(&connection, &session, "compact_boundary", boundary);
    }

    crate::Store::open(
        &path,
        &Context::default(),
        meka_base::clock::Clock::system(),
    )
    .await
    .expect("the store migrates on open");

    let mut connection = rusqlite::Connection::open(&path).expect("reopen");
    let after = stored_messages(&connection);
    let value: serde_json::Value = serde_json::from_str(&after[0].1).expect("json");
    assert_eq!(
        value["CompactBoundary"]["checklist_snapshot"],
        serde_json::json!({"next_id": 1, "items": []})
    );
    assert_eq!(
        value["CompactBoundary"]["loaded_tools_snapshot"],
        serde_json::json!(["web_fetch"])
    );
    let event: meka_base::conversation::Event =
        serde_json::from_str(&after[0].1).expect("the row decodes under the current shape");
    assert!(matches!(
        event,
        meka_base::conversation::Event::CompactBoundary { .. }
    ));

    let transaction = connection.transaction().expect("begin");
    boundaries_carry_a_checklist_snapshot(&transaction).expect("a replay");
    transaction.commit().expect("commit");
    assert_eq!(
        stored_messages(&connection)[0].1,
        after[0].1,
        "a replay changes nothing"
    );
}

/// A format-7 archive, the one 0.70's development builds wrote, takes the checklist tools'
/// names in its calls and its specs and an empty checklist on each boundary, and reads.
#[test]
fn a_format_7_archive_takes_the_checklist_names_and_the_snapshot_it_never_wrote() {
    let mut document = serde_json::json!({
        "format_version": 7,
        "meka_version": "0.70.0-dev",
        "exported_at": "now",
        "root_session_id": "11111111-1111-4111-8111-111111111111",
        "blobs": [],
        "sessions": [{
            "id": "11111111-1111-4111-8111-111111111111",
            "parent_id": null,
            "created_at": "2020-01-01T00:00:00Z",
            "updated_at": "2020-01-01T00:00:00Z",
            "cwd": null,
            "permission": "read",
            "capabilities_json": null,
            "approvals": false,
            "additional_roots": [],
            "subagent_spec_json": "{\"permission\":\"read\",\"denied_tools\":[\"todo_read\",\"mcp__x__todo_read\"]}",
            "profile": "work",
            "stats": {
                "turns": 1,
                "input_tokens": 0,
                "output_tokens": 0,
                "cache_creation_input_tokens": 0,
                "cache_read_input_tokens": 0,
                "redactions": 0,
                "redacted_images": 0,
                "redacted_bytes": 0,
                "turn_position": null,
            },
            "turns": [],
            "events": [
                {
                    "at": "2020-01-01T00:00:00Z",
                    "turn_id": null,
                    "event": {"Append": {"role": "assistant", "content": [
                        {"type": "tool_use", "id": "a", "name": "todo_write",
                         "input": {"title": "T", "items": ["x"]}}
                    ]}},
                },
                {
                    "at": "2020-01-01T00:00:00Z",
                    "turn_id": null,
                    "event": {"CompactBoundary": {
                        "summary": {"role": "user", "content": [{"type": "text", "text": "[summary]"}]},
                        "replaced_count": 1,
                        "loaded_tools_snapshot": []
                    }},
                }
            ],
            "scratchpad_entries": {},
        }],
    });
    let current = u64::from(crate::export::SESSION_EXPORT_FORMAT_VERSION);
    assert!(bring_archive_forward(&mut document, current));
    let session = &document["sessions"][0];
    assert_eq!(
        session["events"][0]["event"]["Append"]["content"][0]["name"],
        "checklist_add"
    );
    assert_eq!(
        session["events"][0]["event"]["Append"]["content"][0]["input"],
        serde_json::json!({"title": "T", "items": ["x"]}),
        "the input is the model's words"
    );
    assert_eq!(
        session["events"][1]["event"]["CompactBoundary"]["checklist_snapshot"],
        serde_json::json!({"next_id": 1, "items": []})
    );
    assert_eq!(
        session["subagent_spec_json"],
        "{\"permission\":\"read\",\"denied_tools\":[\"checklist_read\",\"mcp__x__todo_read\"],\"network\":\"host\",\"allowed_servers\":null,\"allowed_tools\":null,\"enabled_permissions\":[],\"denied_servers\":[],\"memory\":\"none\",\"instructions\":\"none\",\"inherited_scratchpad\":[],\"remaining_depth\":0,\"absolute_depth\":0}",
        "a name is matched whole"
    );
    let once = document.clone();
    document["format_version"] = 7.into();
    assert!(bring_archive_forward(&mut document, current));
    assert_eq!(document, once, "a replay is a no-op");
    let export = crate::export::parse_session_export(once.to_string().as_bytes())
        .expect("a converted archive reads");
    assert!(matches!(
        export.sessions[0].events[1].event,
        meka_base::conversation::Event::CompactBoundary { .. }
    ));
}

fn plant_message_of_kind(
    connection: &rusqlite::Connection,
    session: &str,
    kind: &str,
    content: &str,
) {
    connection
        .execute(
            "INSERT INTO messages (session_id, kind, content, created_at) \
                 VALUES (?1, ?2, ?3, 'now')",
            rusqlite::params![session, kind, content],
        )
        .expect("a message to carry forward");
}

/// Every stored user message, as `(kind, content)`, oldest first.
fn stored_messages(connection: &rusqlite::Connection) -> Vec<(String, String)> {
    let mut statement = connection
        .prepare("SELECT kind, content FROM messages ORDER BY id ASC")
        .expect("prepare");
    statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .expect("query")
        .collect::<rusqlite::Result<_>>()
        .expect("rows")
}

/// The inline preamble a 0.45 turn stored becomes a `turn_context` block ahead of the words,
/// on a plain-text row and on one that already carried blocks; a row without the preamble and a
/// converted row are left alone, so the replay is a no-op.
#[test]
fn a_stored_turn_s_preamble_becomes_its_own_block() {
    let mut connection = store_as_0_42_left_it();
    plant_session(&connection, "s");
    plant_message(
        &connection,
        "s",
        "user",
        "<context>\n[Permission context]\nCurrent permission level: read\n</context>\n\nhello \
             world",
    );
    plant_message(
        &connection,
        "s",
        "user_blocks",
        "[{\"type\":\"text\",\"text\":\"<context>\\nx\\n</context>\\n\\nwith image\"},\
             {\"type\":\"image\",\"source\":{\"type\":\"base64\",\"media_type\":\"image/png\",\
             \"data\":\"QUJD\"}}]",
    );
    plant_message(&connection, "s", "user", "plain words");
    plant_message(
        &connection,
        "s",
        "user",
        "<context>\nonly context\n</context>\n\n",
    );
    let first = plan(&connection).expect("classified");
    apply(&mut connection, first, &Context::adopting(Some("p"))).expect("migrated");

    let after = stored_messages(&connection);
    let expected = vec![
        (
            "user_blocks".to_string(),
            "[{\"type\":\"turn_context\",\"text\":\"<context>\\n[Permission context]\\nCurrent \
                 permission level: read\\n</context>\"},{\"type\":\"text\",\"text\":\"hello world\"}]"
                .to_string(),
        ),
        (
            "user_blocks".to_string(),
            // The image goes on to `images_live_in_blobs`, which is why the bytes ("ABC") are
            // a reference here rather than the payload the row was planted with.
            "[{\"type\":\"turn_context\",\"text\":\"<context>\\nx\\n</context>\"},{\"type\":\
                 \"text\",\"text\":\"with image\"},{\"type\":\"image\",\"source\":{\"type\":\
                 \"blob\",\"hash\":\"b5d4045c3f466fa91fe2cc6abe79232a1a57cdf104f7a26e716e0a1e2789df78\",\
                 \"media_type\":\"image/png\",\"size\":3}}]"
                .to_string(),
        ),
        (
            "user_blocks".to_string(),
            r#"[{"type":"text","text":"plain words"}]"#.to_string(),
        ),
        (
            "user_blocks".to_string(),
            "[{\"type\":\"turn_context\",\"text\":\"<context>\\nonly context\\n</context>\"}]"
                .to_string(),
        ),
    ];
    assert_eq!(after, expected);

    connection
        .execute_batch("PRAGMA user_version = 0;")
        .expect("the round trip that drops the version");
    let replayed = plan(&connection).expect("classified by shape");
    apply(&mut connection, replayed, &Context::adopting(Some("p"))).expect("replay");
    assert_eq!(
        stored_messages(&connection),
        expected,
        "a replay finds nothing left in the old shape"
    );
}

/// One image in two rows becomes one blob with two references, each row in the reference shape;
/// a row with no image and a converted row are left alone, so the replay is a no-op.
#[test]
fn inline_images_move_into_blobs_once() {
    let mut connection = store_as_0_42_left_it();
    plant_session(&connection, "s");
    // "hello", base64.
    let inline = "{\"type\":\"base64\",\"media_type\":\"image/png\",\"data\":\"aGVsbG8=\"}";
    plant_message(
        &connection,
        "s",
        "user_blocks",
        &format!(
            "[{{\"type\":\"text\",\"text\":\"look\"}},{{\"type\":\"image\",\"source\":{inline}}}]"
        ),
    );
    plant_message(
        &connection,
        "s",
        "tool_results",
        &format!(
            "[{{\"type\":\"tool_result\",\"tool_use_id\":\"u1\",\"content\":[{{\"type\":\"image\",\
                 \"source\":{inline}}}],\"is_error\":false}}]"
        ),
    );
    plant_message(&connection, "s", "user", "no image here");
    // A tool call whose arguments happen to be shaped like an image source: the model's words,
    // not an image Meka stored, so they must be left exactly as they were.
    let arguments = format!(
        "[{{\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"scratchpad_write\",\"input\":{inline}}}]"
    );
    plant_message(&connection, "s", "assistant", &arguments);
    let first = plan(&connection).expect("classified");
    apply(&mut connection, first, &Context::adopting(Some("p"))).expect("migrated");

    let hash = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
    let (count, size, media_type): (i64, i64, String) = connection
        .query_row(
            "SELECT count(*), max(size_bytes), max(media_type) FROM blobs",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("blobs");
    assert_eq!((count, size, media_type.as_str()), (1, 5, "image/png"));
    let references: i64 = connection
        .query_row(
            "SELECT count(*) FROM message_blobs WHERE hash = ?1",
            [hash],
            |row| row.get(0),
        )
        .expect("references");
    assert_eq!(references, 2);
    let after = stored_messages(&connection);
    assert!(
        after.iter().take(2).all(|(_, content)| {
            content.contains(&format!("\"hash\":\"{hash}\"")) && !content.contains("aGVsbG8=")
        }),
        "both rows reference the blob and neither carries the bytes: {after:?}"
    );
    assert_eq!(
        after[2],
        (
            "user_blocks".to_string(),
            r#"[{"type":"text","text":"no image here"}]"#.to_string()
        )
    );
    assert_eq!(
        after[3],
        ("assistant".to_string(), arguments),
        "a tool call's arguments are not an image, whatever their shape"
    );

    connection
        .execute_batch("PRAGMA user_version = 0;")
        .expect("the round trip that drops the version");
    let replayed = plan(&connection).expect("classified by shape");
    apply(&mut connection, replayed, &Context::adopting(Some("p"))).expect("replay");
    assert_eq!(stored_messages(&connection), after);
}

/// The 0.46 names land on a store shaped as 0.45 left it: three columns and four indexes are
/// renamed, the JSON in two of the columns moves with them, and a replay over the renamed
/// store, which puts `gate_spec` and `claimed_until` back through the frozen 0.43 step, drops
/// them again and rewrites nothing.
#[test]
fn the_0_46_names_land_and_replay_as_a_no_op() {
    fn indexes(connection: &rusqlite::Connection) -> Vec<String> {
        connection
            .prepare("SELECT name FROM sqlite_master WHERE type = 'index' ORDER BY name")
            .expect("prepare")
            .query_map([], |row| row.get(0))
            .expect("query")
            .collect::<rusqlite::Result<_>>()
            .expect("rows")
    }
    fn job_spec(connection: &rusqlite::Connection, id: &str) -> (String, Option<String>) {
        connection
            .query_row(
                "SELECT gate_spec_json, claim_expires_at FROM schedules WHERE id = ?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("the row survives")
    }
    let mut connection = store_as_0_42_left_it();
    let before = stopped_before(&mut connection, "columns_follow_one_naming_rule");
    plant_session(&connection, "s");
    let watched = r#"{"tool":{"name":"t","arguments":{}},"when":{"at":{"pointer":"/chats","is":"not-empty"}}}"#;
    // A command that merely contains the word is the operator's text, not a pointer test.
    let plain = r#"{"shell":{"command":"echo not-empty"},"when":"changed"}"#;
    for (id, kind, spec) in [("watched", "tool", watched), ("plain", "shell", plain)] {
        connection
            .execute(
                "INSERT INTO scheduled_jobs (id, session_id, kind, spec, prompt, gate_kind, \
                     gate_spec, gate_permission, claimed_by, claimed_until, created_at, \
                     next_fire_at) \
                     VALUES (?1, 's', 'every', '1h', 'p', ?2, ?3, 'read', 'host', 'later', 'now', \
                     'soon')",
                rusqlite::params![id, kind, spec],
            )
            .expect("a gated job");
    }
    connection
        .execute(
            "INSERT INTO memories (name, description, recorded_at, updated_at) \
                 VALUES ('m', 'd', 'then', 'now')",
            [],
        )
        .expect("a memory");
    let signed = r#"[{"type":"thinking","thinking":"hmm","opaque":{"kind":"signed","signature":"SIG"}},{"type":"text","text":"hi"}]"#;
    let sealed = r#"[{"type":"thinking","thinking":"s","opaque":{"kind":"sealed","encrypted_content":"E","id":"rs_1"}}]"#;
    // The same shape inside a tool call's arguments is the model's, and stays as it was.
    let arguments = r#"[{"type":"tool_use","id":"t1","name":"memory_write","input":{"opaque":{"kind":"signed"}}}]"#;
    plant_message(&connection, "s", "assistant", signed);
    plant_message(&connection, "s", "assistant", sealed);
    plant_message(&connection, "s", "assistant", arguments);
    plant_message(&connection, "s", "user", "a plain row that says opaque");

    let first = plan(&connection).expect("planned");
    assert_eq!(
        first.from, before,
        "this entry and the ones after it are pending"
    );
    apply(&mut connection, first, &Context::default()).expect("migrated");

    let scheduled = table_columns(&connection, "schedules").expect("columns");
    let memories = table_columns(&connection, "memories").expect("columns");
    for (table, gone, renamed) in [
        (&scheduled, "gate_spec", "gate_spec_json"),
        (&scheduled, "claimed_until", "claim_expires_at"),
        (&memories, "recorded_at", "created_at"),
    ] {
        assert!(!table.iter().any(|c| c == gone), "{gone} should be renamed");
        assert!(table.iter().any(|c| c == renamed), "{renamed} should exist");
    }
    assert_eq!(
        job_spec(&connection, "watched"),
        (
            r#"{"tool":{"name":"t","arguments":{}},"when":{"at":{"pointer":"/chats","is":"not_empty"}}}"#.to_string(),
            Some("later".to_string())
        ),
        "the pointer test is respelled and the lease carries over under its new name"
    );
    assert_eq!(job_spec(&connection, "plain").0, plain);
    let created: String = connection
        .query_row(
            "SELECT created_at FROM memories WHERE name = 'm'",
            [],
            |row| row.get(0),
        )
        .expect("the memory survives");
    assert_eq!(created, "then");
    let after = stored_messages(&connection);
    assert_eq!(
        after,
        vec![
            (
                "assistant".to_string(),
                r#"[{"type":"thinking","opaque":{"type":"signed","signature":"SIG"},"parts":[{"kind":"reasoning","text":"hmm"}]},{"type":"text","text":"hi"}]"#.to_string()
            ),
            // Respelled; the 0.87 step names no endpoint on a sealed block from before it.
            (
                "assistant".to_string(),
                r#"[{"type":"thinking","opaque":{"type":"sealed","encrypted_content":"E","id":"rs_1","origin":null},"parts":[{"kind":"summary","text":"s"}]}]"#.to_string()
            ),
            ("assistant".to_string(), arguments.to_string()),
            (
                "user_blocks".to_string(),
                r#"[{"type":"text","text":"a plain row that says opaque"}]"#.to_string()
            ),
        ]
    );
    let names = indexes(&connection);
    for renamed in [
        "idx_sessions_parent_session_id",
        "idx_schedules_next_fire_at",
        "idx_schedules_session_id",
        "idx_memories_priority_created_at",
    ] {
        assert!(names.iter().any(|n| n == renamed), "{renamed} should exist");
    }
    for gone in [
        "idx_sessions_parent",
        "idx_scheduled_jobs_next_fire",
        "idx_scheduled_jobs_session",
        "memories_rank",
        "idx_memories_rank",
    ] {
        assert!(!names.iter().any(|n| n == gone), "{gone} should be renamed");
    }
    let shape = fingerprint(&connection);

    connection
        .execute_batch("PRAGMA user_version = 0;")
        .expect("the round trip that drops the version");
    let replayed = plan(&connection).expect("classified by shape");
    apply(&mut connection, replayed, &Context::default()).expect("replay");
    assert_eq!(
        fingerprint(&connection),
        shape,
        "the columns the frozen step re-added are dropped again"
    );
    assert_eq!(stored_messages(&connection), after);
    assert_eq!(
        job_spec(&connection, "watched").1,
        Some("later".to_string())
    );
}

/// A caller that read the file and knows no default leaves a bare row bare rather than
/// inventing a level; one that could not read the file is refused, below.
#[test]
fn a_bare_row_stays_bare_when_no_default_is_known() {
    let mut connection = store_as_0_42_left_it();
    plant_session(&connection, "bare");
    let first = plan(&connection).expect("classified");
    apply(&mut connection, first, &Context::adopting(Some("p"))).expect("migrated");
    assert_eq!(level_of(&connection, "bare"), (None, 0));
}

/// The store 0.46.0 left when launched against an unreadable config: the frozen approvals step
/// ran, stamped nothing, and the ledger moved past it. A root row and a sub-agent's row that
/// recorded no level, brought to the entry before the head one.
fn store_the_approvals_step_passed_over() -> (rusqlite::Connection, u32) {
    let mut connection = store_as_0_42_left_it();
    plant_session(&connection, "bare");
    plant_session(&connection, "sub-agent");
    connection
        .execute_batch("UPDATE sessions SET parent_session_id = 'bare' WHERE id = 'sub-agent'")
        .expect("shape the rows");
    let from = stopped_before(
        &mut connection,
        "root_rows_take_the_default_level_once_the_config_reads",
    );
    assert_eq!(
        level_of(&connection, "bare"),
        (None, 0),
        "the frozen step must have left the root row bare for this to test anything"
    );
    (connection, from)
}

/// The gap the head step closes: a root row the approvals step passed over takes the file's
/// default once a run can read it, a sub-agent's row does not, and a replay over the stamped
/// store rewrites nothing.
#[test]
fn a_root_row_the_approvals_step_passed_over_takes_the_default_once_the_config_reads() {
    let (mut connection, _) = store_the_approvals_step_passed_over();
    let first = plan(&connection).expect("classified");
    apply(
        &mut connection,
        first,
        &Context::adopting(Some("p")).starting_at("read"),
    )
    .expect("migrated");
    assert_eq!(level_of(&connection, "bare"), (Some("read".to_string()), 0));
    assert_eq!(
        level_of(&connection, "sub-agent"),
        (None, 0),
        "a sub-agent's level travels in its spawn terms, not on the row"
    );

    connection
        .execute_batch("PRAGMA user_version = 0;")
        .expect("the round trip that drops the version");
    let replayed = plan(&connection).expect("classified by shape");
    apply(
        &mut connection,
        replayed,
        &Context::adopting(Some("p")).starting_at("workspace"),
    )
    .expect("the replay must not fail");
    assert_eq!(
        level_of(&connection, "bare"),
        (Some("read".to_string()), 0),
        "a replay only fills what is empty"
    );
    assert_eq!(level_of(&connection, "sub-agent"), (None, 0));
}

/// The 0.44 refusal, for a level: with a root row to stamp and no file to take the level from,
/// the migration errors rather than advancing past the stamp, and the transaction it aborts
/// takes `user_version` back with it. The sub-agent's row is not among the rows counted.
#[test]
fn a_bare_root_row_refuses_the_migration_while_the_config_cannot_be_read() {
    let (mut connection, from) = store_the_approvals_step_passed_over();
    let pending = plan(&connection).expect("classified");
    assert!(pending.has_work());
    let error = apply(&mut connection, pending, &Context::on_unreadable_config())
        .expect_err("a root row without a level refuses an unreadable config");
    assert!(
        error
            .to_string()
            .contains("cannot record a level for 1 root session(s)"),
        "{error}"
    );
    assert_eq!(
        user_version(&connection).expect("read the version back"),
        from,
        "the transaction rolled back, so the version must not have moved"
    );
    assert_eq!(level_of(&connection, "bare"), (None, 0));
}

/// With nothing to stamp there is nothing to refuse: a store whose root rows all record a
/// level opens under an unreadable config, which is what keeps `meka profile remove` and its
/// siblings able to repair the file. A sub-agent's row without a level is not a reason.
#[test]
fn a_store_with_no_bare_root_row_opens_while_the_config_cannot_be_read() {
    let mut connection = store_as_0_42_left_it();
    plant_session(&connection, "pinned");
    plant_session(&connection, "sub-agent");
    connection
        .execute_batch(
            "UPDATE sessions SET permission = 'read' WHERE id = 'pinned';
                 UPDATE sessions SET parent_session_id = 'pinned' WHERE id = 'sub-agent';",
        )
        .expect("shape the rows");
    stopped_before(
        &mut connection,
        "root_rows_take_the_default_level_once_the_config_reads",
    );
    let pending = plan(&connection).expect("classified");
    apply(&mut connection, pending, &Context::on_unreadable_config())
        .expect("nothing to stamp, so nothing to refuse");
    assert_eq!(
        user_version(&connection).expect("read the version back"),
        MIGRATIONS.len() as u32
    );
    assert_eq!(
        level_of(&connection, "pinned"),
        (Some("read".to_string()), 0)
    );
    assert_eq!(level_of(&connection, "sub-agent"), (None, 0));
}

/// The OAuth rows a 0.42 store holds arrive in the new table under kind `oauth`, and the table
/// they came from is gone. Nothing outside this module may know it ever existed, which is only
/// true if the copy is complete.
#[test]
fn every_oauth_credential_carries_over_and_the_old_table_goes() {
    let mut connection = store_as_0_42_left_it();
    connection
        .execute_batch(
            "INSERT INTO mcp_oauth_credentials (server_name, credentials_json, updated_at) \
                 VALUES ('docs', '{\"access_token\":\"at1\"}', '2026-01-01T00:00:00Z'), \
                        ('api',  '{\"access_token\":\"at2\"}', '2026-01-02T00:00:00Z')",
        )
        .expect("two authorized servers");

    let plan = plan(&connection).expect("classified");
    apply(&mut connection, plan, &Context::adopting(Some("p"))).expect("migrated");

    let mut statement = connection
        .prepare("SELECT server, kind, secret, updated_at FROM mcp_credentials ORDER BY 1")
        .expect("the new table exists");
    let rows: Vec<(String, String, String, String)> = statement
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .expect("query")
        .collect::<rusqlite::Result<_>>()
        .expect("rows");
    assert_eq!(
        rows,
        vec![
            (
                "api".to_string(),
                "oauth".to_string(),
                "{\"access_token\":\"at2\"}".to_string(),
                "2026-01-02T00:00:00Z".to_string(),
            ),
            (
                "docs".to_string(),
                "oauth".to_string(),
                "{\"access_token\":\"at1\"}".to_string(),
                "2026-01-01T00:00:00Z".to_string(),
            ),
        ],
        "every row carries over, at kind oauth, with its timestamp"
    );

    let old: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master \
                 WHERE type = 'table' AND name = 'mcp_oauth_credentials'",
            [],
            |row| row.get(0),
        )
        .expect("query");
    assert_eq!(old, 0, "the table named for one kind is gone");
}

/// Every MCP credential is bound once to the URL its server is configured with, a row no
/// server claims to none; a replay rebinds nothing, not even a row bound to none whose name a
/// server has taken since; and while a row is to be bound, an unreadable config, or a `url`
/// the environment leaves unresolved, refuses the migration whole rather than binding it to
/// nothing or to the literal.
#[test]
fn every_mcp_credential_is_bound_once_to_its_server_s_url() {
    let mut connection = store_as_0_42_left_it();
    let from = stopped_before(&mut connection, "mcp_credentials_name_their_endpoint");
    connection
        .execute_batch(
            "INSERT INTO mcp_credentials (server, kind, secret, updated_at) VALUES \
                 ('docs', 'oauth', '{}', '2026-01-01T00:00:00Z'), \
                 ('docs', 'client_secret', 'cs', '2026-01-01T00:00:00Z'), \
                 ('gone', 'bearer', 'b', '2026-01-01T00:00:00Z')",
        )
        .expect("three stored credentials");
    let endpoints = |connection: &rusqlite::Connection| -> Vec<(String, String, String)> {
        let mut statement = connection
            .prepare("SELECT server, kind, endpoint FROM mcp_credentials ORDER BY 1, 2")
            .expect("the column exists");
        statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .expect("query")
            .collect::<rusqlite::Result<_>>()
            .expect("rows")
    };

    let pending = plan(&connection).expect("classified");
    let error = apply(&mut connection, pending, &Context::on_unreadable_config())
        .expect_err("a row to bind refuses an unreadable config");
    assert!(
        error
            .to_string()
            .contains("cannot bind 3 MCP credential(s)"),
        "{error}"
    );
    assert_eq!(user_version(&connection).expect("version"), from);

    let pending = plan(&connection).expect("classified");
    let error = apply(
        &mut connection,
        pending,
        &Context::adopting(Some("p")).binding_mcp_credentials_to(vec![(
            "docs".to_string(),
            Err("environment variable(s) [\"HOST\"] are unset".to_string()),
        )]),
    )
    .expect_err("a row to bind refuses a url the environment leaves unresolved");
    assert!(
        error.to_string().contains(
            "cannot bind 2 MCP credential(s) to 'docs' while its `url` does not resolve: \
                 environment variable(s) [\"HOST\"] are unset"
        ),
        "{error}"
    );
    assert_eq!(user_version(&connection).expect("version"), from);

    let pending = plan(&connection).expect("classified");
    apply(
        &mut connection,
        pending,
        &Context::adopting(Some("p")).binding_mcp_credentials_to(vec![(
            "docs".to_string(),
            Ok("https://docs.example/mcp".to_string()),
        )]),
    )
    .expect("migrated");
    let bound = vec![
        (
            "docs".to_string(),
            "client_secret".to_string(),
            "https://docs.example/mcp".to_string(),
        ),
        (
            "docs".to_string(),
            "oauth".to_string(),
            "https://docs.example/mcp".to_string(),
        ),
        ("gone".to_string(), "bearer".to_string(), String::new()),
    ];
    assert_eq!(endpoints(&connection), bound);

    connection
        .execute_batch("PRAGMA user_version = 0;")
        .expect("the round trip that drops the version");
    let replayed = plan(&connection).expect("classified by shape");
    apply(
        &mut connection,
        replayed,
        &Context::adopting(Some("p")).binding_mcp_credentials_to(vec![
            (
                "docs".to_string(),
                Ok("https://elsewhere.example/mcp".to_string()),
            ),
            (
                "gone".to_string(),
                Ok("https://new.example/mcp".to_string()),
            ),
        ]),
    )
    .expect("the replay must not fail");
    assert_eq!(endpoints(&connection), bound, "a replay rebinds nothing");
}

/// Rule 3, for the step that rebuilds a table rather than altering one. A bare `CREATE TABLE`
/// here would fail with `table … already exists` and refuse the store on every start.
#[test]
fn a_replay_neither_fails_nor_discards_a_stored_credential() {
    let mut connection = store_as_0_42_left_it();
    connection
        .execute_batch(
            "INSERT INTO mcp_oauth_credentials (server_name, credentials_json, updated_at) \
                 VALUES ('docs', '{\"access_token\":\"at1\"}', '2026-01-01T00:00:00Z')",
        )
        .expect("one authorized server");
    let first = plan(&connection).expect("classified");
    apply(&mut connection, first, &Context::adopting(Some("first"))).expect("migrated");

    // A secret acquired after the migration, of a kind the old table could not hold.
    connection
        .execute_batch(
            "INSERT INTO mcp_credentials (server, kind, secret, updated_at) \
                 VALUES ('docs', 'client_secret', 'cs-not-a-real-secret', '2026-02-01T00:00:00Z')",
        )
        .expect("a client secret beside the bundle");
    connection
        .execute_batch("PRAGMA user_version = 0;")
        .expect("the round trip that drops the version");

    let replayed = plan(&connection).expect("classified by shape");
    apply(
        &mut connection,
        replayed,
        &Context::adopting(Some("second")),
    )
    .expect("the replay must not fail");

    let kinds: Vec<String> = connection
        .prepare("SELECT kind FROM mcp_credentials WHERE server = 'docs' ORDER BY 1")
        .expect("prepare")
        .query_map([], |row| row.get(0))
        .expect("query")
        .collect::<rusqlite::Result<_>>()
        .expect("rows");
    assert_eq!(
        kinds,
        vec!["client_secret".to_string(), "oauth".to_string()],
        "a replay leaves both secrets where they were"
    );
}

/// The store the broken build actually left, rebuilt by hand rather than by this ledger.
///
/// Every other test here derives its "before" from the code under test, which is why none of
/// them could see the renumbering and why none of them reaches
/// [`mcp_credentials_exist_on_every_store`]'s body: by the time index 7 runs, index 4 has
/// always just created the table. This one writes the damaged shape out in SQL -- stamped past
/// the step, `mcp_credentials` absent, `mcp_oauth_credentials` still holding a bundle -- so the
/// repair has something to repair. Without it the `CREATE TABLE`, the `INSERT … SELECT` and the
/// `DROP TABLE` are all dead under test, and a wrong column name or a mistyped `kind` would
/// lose every user's OAuth bundle with the suite green.
#[test]
fn the_repair_rebuilds_a_table_the_renumbered_ledger_skipped() {
    let mut connection = store_as_0_42_left_it();
    connection
        .execute_batch(
            // What that build had done by the time it stamped 5: named the provider, and
            // skipped the table. Written out rather than run, because a store built from
            // today's list cannot be missing a step today's list contains.
            "ALTER TABLE sessions ADD COLUMN provider TEXT NOT NULL DEFAULT '';
                 INSERT INTO mcp_oauth_credentials (server_name, credentials_json, updated_at) \
                 VALUES ('docs', '{\"access_token\":\"at1\"}', '2026-01-01T00:00:00Z');
                 PRAGMA user_version = 5;",
        )
        .expect("the shape the renumbered ledger left");

    let planned = plan(&connection).expect("classified");
    assert_eq!(planned.from, 5, "taken at its word, as a version is");
    apply(&mut connection, planned, &Context::adopting(Some("p"))).expect("repaired");

    let carried: Vec<(String, String, String)> = connection
        .prepare("SELECT server, kind, secret FROM mcp_credentials")
        .expect("the table the broken build never created")
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .expect("query")
        .collect::<rusqlite::Result<_>>()
        .expect("rows");
    assert_eq!(
        carried,
        vec![(
            "docs".to_string(),
            "oauth".to_string(),
            "{\"access_token\":\"at1\"}".to_string()
        )],
        "the bundle is carried across under the kind the reader looks for, not dropped"
    );
    let old: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = \
                 'mcp_oauth_credentials'",
            [],
            |row| row.get(0),
        )
        .expect("count the superseded table");
    assert_eq!(
        old, 0,
        "and the table it came from is gone, as on any other path"
    );
    assert_eq!(
        user_version(&connection).expect("read the version back"),
        MIGRATIONS.len() as u32,
        "a repaired store is at head like any other"
    );
}

/// Rule 3 for [`sessions_forget_their_model_overrides`], on the store that makes it bite.
///
/// A fresh install on the broken build never ran the step that *added* the override columns,
/// yet is stamped past the step that drops them. Replaying the drop over that store is the only
/// way its guard is ever consulted: on every path built from the current ledger, index 3 has
/// added the columns before index 6 removes them. Drop the guard and this is the one test that
/// notices, while such a store would be refused on every start with `no such column`.
#[test]
fn dropping_the_override_columns_replays_over_a_store_that_never_had_them() {
    let mut connection = store_as_0_42_left_it();
    connection
        .execute_batch(
            "ALTER TABLE sessions ADD COLUMN provider TEXT NOT NULL DEFAULT '';
                 CREATE TABLE mcp_credentials (
                     server_name TEXT NOT NULL,
                     kind        TEXT NOT NULL,
                     secret      TEXT NOT NULL,
                     updated_at  TEXT NOT NULL,
                     PRIMARY KEY (server_name, kind)
                 );
                 DROP TABLE mcp_oauth_credentials;
                 PRAGMA user_version = 5;",
        )
        .expect("a fresh store as the broken build built one");

    let planned = plan(&connection).expect("classified");
    apply(&mut connection, planned, &Context::adopting(Some("p")))
        .expect("the drop must skip a column that was never added, not fail on it");

    let columns: Vec<String> = connection
        .prepare("SELECT name FROM pragma_table_info('sessions')")
        .expect("prepare")
        .query_map([], |row| row.get(0))
        .expect("query")
        .collect::<rusqlite::Result<_>>()
        .expect("rows");
    assert!(
        !columns.iter().any(|column| column == "model_override")
            && !columns.iter().any(|column| column == "base_url_override"),
        "and leaves the table without them either way: {columns:?}"
    );
}

/// Every job survives losing the column, keeps its schedule, and is still readable afterwards.
///
/// The column sat at index 9 of a positionally-decoded row, so dropping it moves four fields
/// under the reader. Reading the schedule and the fire time back out is what would catch a
/// half-applied shift: a timestamp read from the wrong column does not parse.
#[test]
fn a_job_survives_losing_the_isolated_column() {
    let mut connection = store_as_0_42_left_it();
    connection
        .execute_batch(
            "INSERT INTO sessions (id, created_at, updated_at) \
                 VALUES ('s1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
                 INSERT INTO scheduled_jobs \
                   (id, session_id, kind, spec, prompt, isolated, created_at, next_fire_at) \
                 VALUES ('j-solo', 's1', 'every', '1h', 'check the feed', 1, \
                         '2026-01-01T00:00:00Z', '2026-01-01T01:00:00Z'), \
                        ('j-joined', 's1', 'every', '2h', 'check the other feed', 0, \
                         '2026-01-01T00:00:00Z', '2026-01-01T02:00:00Z')",
        )
        .expect("one job of each kind");

    let planned = plan(&connection).expect("classified");
    apply(&mut connection, planned, &Context::adopting(Some("p"))).expect("migrated");

    let columns: Vec<String> = connection
        .prepare("SELECT name FROM pragma_table_info('schedules')")
        .expect("prepare")
        .query_map([], |row| row.get(0))
        .expect("query")
        .collect::<rusqlite::Result<_>>()
        .expect("rows");
    assert!(
        !columns.iter().any(|column| column == "isolated"),
        "the column is gone: {columns:?}"
    );

    let rows: Vec<(String, String, String)> = connection
        .prepare("SELECT id, spec, next_fire_at FROM schedules ORDER BY id")
        .expect("prepare")
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .expect("query")
        .collect::<rusqlite::Result<_>>()
        .expect("rows");
    assert_eq!(
        rows,
        vec![
            (
                "j-joined".to_string(),
                "2h".to_string(),
                "2026-01-01T02:00:00Z".to_string()
            ),
            (
                "j-solo".to_string(),
                "1h".to_string(),
                "2026-01-01T01:00:00Z".to_string()
            ),
        ],
        "both jobs keep their schedule and their next fire; the one that was isolated is now \
             an ordinary job on the same session"
    );
}

/// Rule 3 for the column drop. A bare `ALTER TABLE … DROP COLUMN` would fail with
/// `no such column: isolated` on the second pass and refuse the store on every start.
#[test]
fn dropping_the_isolated_column_replays_cleanly() {
    let mut connection = store_as_0_42_left_it();
    connection
        .execute_batch(
            "INSERT INTO sessions (id, created_at, updated_at) \
                 VALUES ('s1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
                 INSERT INTO scheduled_jobs \
                   (id, session_id, kind, spec, prompt, isolated, created_at, next_fire_at) \
                 VALUES ('j1', 's1', 'every', '1h', 'watch it', 1, \
                         '2026-01-01T00:00:00Z', '2026-01-01T01:00:00Z')",
        )
        .expect("a job");
    let first = plan(&connection).expect("classified");
    apply(&mut connection, first, &Context::adopting(Some("p"))).expect("migrated");

    connection
        .execute_batch("PRAGMA user_version = 0;")
        .expect("the round trip that drops the version");
    let replayed = plan(&connection).expect("classified by shape");
    apply(&mut connection, replayed, &Context::adopting(Some("p")))
        .expect("the replay must not fail");

    let surviving: i64 = connection
        .query_row("SELECT COUNT(*) FROM schedules", [], |row| row.get(0))
        .expect("query");
    assert_eq!(surviving, 1, "and the job is still there");
}

/// The step speaks exactly when it has something to say, and says which profile it chose.
///
/// Both halves matter and both were wrong. It warned on the literal first run of a fresh
/// install, where there are no sessions to leave without a provider, which teaches a reader to
/// skip the message that does matter. And it adopted a profile for every carried-forward
/// session in silence: for anyone with two accounts that is a guess, and a session that ran on
/// the other one now names this one and bills here when resumed.
#[test]
fn the_step_reports_the_profile_it_adopted_and_only_then() {
    // INFO rather than WARN, because the adoption notice is a lifecycle signpost and the
    // empty-profile complaint above it is a warning; capturing both keeps one test honest
    // about which level each uses.
    let migrate = |plant: bool, default: Option<&str>| -> String {
        let captured = meka_base::streams::capture::capture_logs(tracing::Level::INFO);
        let mut connection = store_as_0_42_left_it();
        if plant {
            plant_session(&connection, "carried");
        }
        let plan = plan(&connection).expect("classified");
        apply(&mut connection, plan, &Context::adopting(default)).expect("migrated");
        captured.logged()
    };

    let text = migrate(true, Some("work"));
    assert!(
        text.contains("recorded provider profile 'work'") && text.contains(" 1 session"),
        "the adoption must name the profile and how many rows it touched: {text}"
    );

    // Nothing carried forward: the step still runs and still has nothing to report.
    let text = migrate(false, Some("work"));
    assert!(
        !text.contains("recorded provider profile"),
        "a store with no sessions has nothing to adopt: {text}"
    );
    let text = migrate(false, None);
    assert!(
        !text.contains("left without one"),
        "a fresh install must not be warned about sessions it does not have: {text}"
    );
}

#[test]
fn each_fire_mode_becomes_its_predicate() {
    for (fire, expected) in [("on-change", "changed"), ("on-success", "succeeded")] {
        let mut connection = store_as_0_42_left_it();
        plant_job(&connection, "job", Some("gh pr checks"), Some(fire));
        let plan = plan(&connection).expect("classified");
        apply(&mut connection, plan, &Context::default()).expect("converted");

        let (kind, spec) = gate_of(&connection, "job");
        assert_eq!(kind.as_deref(), Some("shell"));
        let spec: serde_json::Value =
            serde_json::from_str(&spec.expect("a spec")).expect("valid JSON");
        assert_eq!(spec["shell"]["command"], "gh pr checks");
        assert_eq!(spec["when"], expected);
    }
}

/// A command is arbitrary user text and has to survive byte for byte. The corpus is the one the
/// retired Python script used, for the same reason it chose it.
#[test]
fn a_command_with_quotes_newlines_and_non_ascii_survives() {
    let awkward = "curl -f 'https://x' # naïve — ünïcødé ✓ 日本語\nsecond \"line\"\\";
    let mut connection = store_as_0_42_left_it();
    plant_job(&connection, "job", Some(awkward), Some("on-change"));
    let plan = plan(&connection).expect("classified");
    apply(&mut connection, plan, &Context::default()).expect("converted");

    let (_, spec) = gate_of(&connection, "job");
    let spec: serde_json::Value = serde_json::from_str(&spec.expect("a spec")).expect("valid JSON");
    assert_eq!(spec["shell"]["command"], awkward);
}

/// The expensive failure, and the reason the unconvertible row is written the way it is.
///
/// 0.42 refused to load these, so they never fired. Leaving both gate columns null would read
/// as *no gate at all*, turning a watcher that never fired into a timer that fires every
/// interval. Setting `gate_kind` without `gate_spec` keeps them refused by the reader's own
/// corrupt-row rule, which names no version and would say the same of a hand-edited row.
#[test]
fn a_gate_that_cannot_be_converted_stays_refused_rather_than_becoming_ungated() {
    let mut connection = store_as_0_42_left_it();
    plant_job(
        &connection,
        "unknown-fire",
        Some("echo hi"),
        Some("on-tuesday"),
    );
    plant_job(&connection, "half-written", Some("echo hi"), None);
    plant_job(&connection, "no-command", None, Some("on-change"));
    let plan = plan(&connection).expect("classified");
    apply(&mut connection, plan, &Context::default()).expect("converted");

    for id in ["unknown-fire", "half-written", "no-command"] {
        let (kind, spec) = gate_of(&connection, id);
        assert_eq!(kind.as_deref(), Some("shell"), "{id} keeps a gate kind");
        assert_eq!(
            spec, None,
            "{id} must stay unreadable, because a null kind *and* spec reads as ungated"
        );
    }
}

#[test]
fn the_retired_columns_are_gone_and_the_lease_columns_are_present() {
    let mut connection = store_as_0_42_left_it();
    let plan = plan(&connection).expect("classified");
    apply(&mut connection, plan, &Context::default()).expect("converted");

    let columns = table_columns(&connection, "schedules").expect("columns");
    for gone in ["gate_command", "gate_fire"] {
        assert!(
            !columns.iter().any(|c| c == gone),
            "{gone} should be dropped"
        );
    }
    for present in [
        "gate_kind",
        "gate_spec_json",
        "claimed_by",
        "claim_expires_at",
        "attempts",
    ] {
        assert!(
            columns.iter().any(|c| c == present),
            "{present} should exist"
        );
    }
}

/// Enforcement is suspended for the steps, so `apply` has to put it back. A connection left
/// with foreign keys off would go on serving the whole process, silently accepting writes the
/// schema forbids.
#[test]
fn foreign_keys_are_suspended_for_the_steps_and_restored_afterwards() {
    let mut connection = store_as_0_42_left_it();
    connection
        .execute_batch("PRAGMA foreign_keys = ON;")
        .expect("enforcement on, as `Store::open` leaves it");
    let plan = plan(&connection).expect("classified");
    apply(&mut connection, plan, &Context::default()).expect("migrated");

    let enforcing: i64 = connection
        .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
        .expect("readable");
    assert_eq!(
        enforcing, 1,
        "foreign keys must be back on after a migration"
    );
}

/// The count is what decides whether a migration is refused, so a constant in its place disarms
/// the guard while every other test still passes. The comparison that reads this is `after >
/// before`, which any constant return value makes false, so the value itself has to be pinned.
#[test]
fn dangling_references_are_counted_rather_than_assumed() {
    let mut connection = store_as_0_42_left_it();
    let transaction = connection.transaction().expect("a transaction");
    assert_eq!(
        count_dangling_references(&transaction).expect("count"),
        0,
        "a store with no rows has nothing dangling"
    );
    drop(transaction);

    // Only reachable with enforcement off, which is how these rows come to exist at all.
    connection
        .execute_batch(
            "PRAGMA foreign_keys = OFF;
                 INSERT INTO scheduled_jobs (id, session_id, kind, spec, prompt, created_at, \
                     next_fire_at) \
                 VALUES ('a', 'no-such-session', 'every', '6h', 'p', 'now', 'later');
                 INSERT INTO scheduled_jobs (id, session_id, kind, spec, prompt, created_at, \
                     next_fire_at) \
                 VALUES ('b', 'no-such-session', 'every', '6h', 'p', 'now', 'later');",
        )
        .expect("two orphaned rows");
    let transaction = connection.transaction().expect("a transaction");
    assert_eq!(
        count_dangling_references(&transaction).expect("count"),
        2,
        "both orphans are counted, not just noticed"
    );
}

/// The warning is the only signal a user gets that a job was left inert, and the only place the
/// ids appear. Nothing else reads the log, so without this the guard can be inverted to fire on
/// the empty case and stay green.
#[test]
fn only_a_store_with_unreadable_gates_is_warned_about() {
    let logs = meka_base::streams::capture::capture_logs(tracing::Level::WARN);

    let mut clean = store_as_0_42_left_it();
    plant_job(&clean, "fine", Some("gh pr checks"), Some("on-change"));
    let clean_plan = plan(&clean).expect("classified");
    apply(&mut clean, clean_plan, &Context::default()).expect("converted");
    assert!(
        !logs.logged().contains("stay inert"),
        "a store whose gates all convert must not be warned about: {}",
        logs.logged()
    );

    let mut damaged = store_as_0_42_left_it();
    plant_job(&damaged, "unreadable", Some("echo hi"), Some("on-tuesday"));
    let damaged_plan = plan(&damaged).expect("classified");
    apply(&mut damaged, damaged_plan, &Context::default()).expect("converted");
    let warnings = logs.logged();
    assert!(warnings.contains("stay inert"), "{warnings}");
    assert!(
        warnings.contains("unreadable"),
        "the warning must name the row, since nothing else will: {warnings}"
    );
}

/// The whole point of suspending enforcement, and until [`with_foreign_keys_suspended`] was
/// split out there was no way to reach it: no shipped migration rebuilds a table, so nothing
/// could exercise the case the suspension exists for.
///
/// `sessions` is the parent of `messages`, `tool_outputs`, `scheduled_jobs` and
/// `background_tasks`, every one `ON DELETE CASCADE`. SQLite's documented procedure for the
/// table changes `ALTER TABLE` cannot express ends in `DROP TABLE sessions`, and with
/// enforcement on that deletes the entire conversation history inside a transaction that then
/// commits successfully. Measured before the fix: one child row before, zero after.
#[test]
fn a_step_that_rebuilds_a_parent_table_does_not_delete_its_children() {
    let mut connection = store_as_0_42_left_it();
    connection
        .execute_batch(
            "PRAGMA foreign_keys = ON;
                 INSERT INTO sessions (id, created_at, updated_at) VALUES ('s', 'x', 'x');
                 INSERT INTO messages (session_id, role, content, created_at) \
                     VALUES ('s', 'user', 'keep me', 'x');",
        )
        .expect("a session with a message hanging off it");

    // The rebuild `MIGRATIONS` does not contain, handed in the way a future migration would
    // perform it.
    let rebuilt = with_foreign_keys_suspended(&mut connection, |connection| {
        let transaction = connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .expect("a transaction");
        transaction
            .execute_batch(
                "CREATE TABLE sessions_new (id TEXT PRIMARY KEY, created_at TEXT NOT NULL, \
                         updated_at TEXT NOT NULL);
                     INSERT INTO sessions_new SELECT id, created_at, updated_at FROM sessions;
                     DROP TABLE sessions;
                     ALTER TABLE sessions_new RENAME TO sessions;",
            )
            .expect("the rebuild runs");
        transaction.commit().expect("and commits");
        Ok(())
    });
    rebuilt.expect("the wrapper returns cleanly");

    let survivors: i64 = connection
        .query_row("SELECT count(*) FROM messages", [], |row| row.get(0))
        .expect("count the messages");
    assert_eq!(
        survivors, 1,
        "rebuilding the parent must not cascade; with enforcement on this reads 0 and the \
             conversation is gone"
    );
    let enforcing: i64 = connection
        .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
        .expect("readable");
    assert_eq!(enforcing, 1, "and enforcement is back on afterwards");
}

/// A store round-tripped through `sqlite3 .dump` keeps its schema and loses its version, so
/// every step after the baseline replays over data that already has it. Plain `VACUUM` keeps
/// the version; `.dump` does not, and that round trip is what people reach for to repair or
/// move a database.
///
/// Survivable only because `gates_become_kind_and_spec` guards each `ALTER TABLE` and returns
/// early once `gate_command` is gone. This pins that, so the day a step is written without
/// those guards it fails here rather than on a stranger's machine, permanently.
///
/// Built at the shape before [`names_follow_the_vocabulary`], the last one that still carries
/// the `provider_credentials` view: a store without it is classified past every step here and
/// replays nothing, which `a_store_without_the_view_is_classified_past_the_step_that_reads_it`
/// covers.
#[test]
fn a_store_that_lost_its_version_replays_without_damage() {
    let mut connection = store_as_0_42_left_it();
    stopped_before(&mut connection, NAMES_FOLLOW_THE_VOCABULARY);
    connection
        .execute(
            "INSERT INTO sessions (id, created_at, updated_at) VALUES ('s', 'now', 'now')",
            [],
        )
        .expect("a session");
    connection
        .execute(
            "INSERT INTO scheduled_jobs (id, session_id, kind, spec, prompt, gate_kind, \
                 gate_spec_json, created_at, next_fire_at) \
                 VALUES ('j', 's', 'every', '6h', 'p', 'shell', ?1, 'now', 'later')",
            [r#"{"shell":{"command":"gh pr checks"},"when":"changed"}"#],
        )
        .expect("an already-converted job");
    let mut reference = connection_for_test();
    create_for_test(&mut reference).expect("a store at head");

    // What `.dump` into a fresh database leaves: the schema, the rows, and no version.
    connection
        .execute_batch("PRAGMA user_version = 0;")
        .expect("lose the version");

    let replayed = plan(&connection).expect("classified by shape");
    assert_eq!(
        replayed.from, 1,
        "shape says the baseline is applied, which it is"
    );
    apply(&mut connection, replayed, &Context::default()).expect("the replay must not fail");

    assert_eq!(
        fingerprint(&reference),
        fingerprint(&connection),
        "the replay carries the store to head"
    );
    let (kind, spec) = gate_of(&connection, "j");
    assert_eq!(kind.as_deref(), Some("shell"));
    assert_eq!(
        spec.as_deref(),
        Some(r#"{"shell":{"command":"gh pr checks"},"when":"changed"}"#),
        "the already-converted gate is left alone rather than converted twice"
    );
}

/// Damage a store already carries must not block it forever. Enforcement is on for every normal
/// write, so arranging this takes hand-editing, and refusing the migration would leave such a
/// user with no way forward at all.
#[test]
fn a_dangling_reference_that_predates_the_migration_does_not_block_it() {
    let mut connection = store_as_0_42_left_it();
    // Written with enforcement off, which is the only way this row can exist.
    connection
        .execute_batch(
            "PRAGMA foreign_keys = OFF;
                 INSERT INTO scheduled_jobs (id, session_id, kind, spec, prompt, created_at, \
                     next_fire_at) \
                 VALUES ('orphan', 'no-such-session', 'every', '6h', 'p', 'now', 'later');",
        )
        .expect("an orphaned row");

    let plan = plan(&connection).expect("classified");
    apply(&mut connection, plan, &Context::default())
        .expect("the migration is not blocked by inherited damage");
    assert_eq!(
        user_version(&connection).expect("version"),
        MIGRATIONS.len() as u32
    );
}

/// Returning 1 asserts the whole baseline is present. The old code filled a gap silently on
/// every open; nothing does now, so a store missing a table has to be named rather than
/// stamped at head with the table still absent.
#[test]
fn a_half_built_store_is_named_rather_than_stamped_as_current() {
    let connection = store_as_0_42_left_it();
    connection
        .execute_batch("DROP TABLE background_tasks;")
        .expect("a store an interrupted first run could leave");

    let error = plan(&connection).expect_err("refused");
    let message = error.to_string();
    assert!(message.contains("background_tasks"), "{message}");
    assert!(message.contains("Nothing has been changed"), "{message}");
}

#[test]
fn a_second_run_finds_nothing_to_do() {
    let mut connection = store_as_0_42_left_it();
    plant_job(&connection, "job", Some("echo hi"), Some("on-change"));
    let first = plan(&connection).expect("classified");
    apply(&mut connection, first, &Context::default()).expect("converted");
    let before = fingerprint(&connection);

    let second = plan(&connection).expect("classified again");
    assert!(!second.has_work(), "a converted store has nothing pending");
    apply(&mut connection, second, &Context::default()).expect("a no-op");
    assert_eq!(before, fingerprint(&connection), "nothing moved");
    assert_eq!(
        user_version(&connection).expect("version"),
        MIGRATIONS.len() as u32
    );
}

/// The store a hand-run of the retired script left behind: gates already converted, and on an
/// early build of it, no lease columns. It has to converge here rather than be refused.
#[test]
fn a_store_converted_by_hand_still_reaches_head() {
    let mut connection = store_as_0_42_left_it();
    connection
        .execute_batch(
            "ALTER TABLE scheduled_jobs ADD COLUMN gate_kind TEXT;
                 ALTER TABLE scheduled_jobs ADD COLUMN gate_spec TEXT;
                 ALTER TABLE scheduled_jobs DROP COLUMN gate_command;
                 ALTER TABLE scheduled_jobs DROP COLUMN gate_fire;",
        )
        .expect("a hand conversion");
    let plan = plan(&connection).expect("classified");
    apply(&mut connection, plan, &Context::default()).expect("the lease columns still arrive");

    let columns = table_columns(&connection, "schedules").expect("columns");
    for present in ["claimed_by", "claim_expires_at", "attempts"] {
        assert!(
            columns.iter().any(|c| c == present),
            "{present} should exist"
        );
    }
}

#[test]
fn a_0_41_store_is_refused_by_name_rather_than_converted() {
    let connection = connection_for_test();
    connection
        .execute_batch(
            "CREATE TABLE sessions (id TEXT PRIMARY KEY);
                 CREATE TABLE scheduled_jobs (id TEXT PRIMARY KEY, gate_command TEXT, \
                     gate_fire TEXT);",
        )
        .expect("a 0.41 shape");
    let error = plan(&connection).expect_err("0.41 is refused");
    let message = error.to_string();
    assert!(message.contains("migrate-0.41-to-0.42.py"), "{message}");
    assert!(message.contains("Nothing has been changed"), "{message}");
}

/// A refusal has to name the file it is about. Meka creates a store on any invocation while
/// `config.toml` appears only once a provider is added, so a machine that ran an old Meka once
/// and was never configured holds a store its owner has no reason to believe exists. Told only
/// that "this store" is in the 0.41 shape, the honest reading there is that Meka is wrong about
/// a database that was never set up.
///
/// Every refusal, not only the one that prompted this: each ends with the reader going to look
/// at a file, and a later one added without the path would be exactly as unlocatable.
///
/// Matched on the file name rather than the whole path, because SQLite reports the path it
/// opened and that is not textually the one passed on every platform.
#[test]
fn every_refusal_names_the_store_it_is_about() {
    // Each is the smallest shape that reaches one refusal, paired with a phrase unique to it so
    // a case that starts landing on a *different* refusal fails rather than passing by luck.
    let shapes: &[(&str, &str, &str)] = &[
        (
            "newer.db",
            "PRAGMA user_version = 999;",
            "is at schema version",
        ),
        (
            "pre-042.db",
            "CREATE TABLE sessions (id TEXT PRIMARY KEY);",
            "has tables but no `scheduled_jobs`",
        ),
        (
            "shape-041.db",
            "CREATE TABLE sessions (id TEXT PRIMARY KEY);
                 CREATE TABLE scheduled_jobs (id TEXT PRIMARY KEY, gate_command TEXT);",
            "is in the 0.41 shape",
        ),
        (
            "half-built.db",
            "CREATE TABLE sessions (id TEXT PRIMARY KEY);
                 CREATE TABLE scheduled_jobs (id TEXT PRIMARY KEY, gate_permission TEXT);",
            "is missing",
        ),
    ];

    let directory = tempfile::tempdir().expect("a temp dir");
    for (file, shape, phrase) in shapes {
        let connection =
            rusqlite::Connection::open(directory.path().join(file)).expect("a file-backed store");
        connection.execute_batch(shape).expect("the planted shape");

        let message = plan(&connection).expect_err("refused").to_string();
        assert!(
            message.contains(phrase),
            "{file} hit another refusal: {message}"
        );
        assert!(message.contains(file), "{file} must be named: {message}");
    }
}

/// The fallback arm, which every unit test above reaches. An in-memory store reports an empty
/// path rather than `None`, so a bare `unwrap_or` would put the refusal's subject at the front
/// of the sentence as nothing at all.
#[test]
fn a_store_with_no_path_is_still_given_a_subject() {
    let connection = connection_for_test();
    connection
        .execute_batch(
            "CREATE TABLE sessions (id TEXT PRIMARY KEY);
                 CREATE TABLE scheduled_jobs (id TEXT PRIMARY KEY, gate_command TEXT);",
        )
        .expect("a 0.41 shape");

    let message = plan(&connection).expect_err("0.41 is refused").to_string();
    assert!(
        message.contains("the session store is in the 0.41 shape"),
        "{message}"
    );
}

/// The whole basis for distrusting a stored `1`, pinned so it cannot quietly stop being true.
/// If the ledger could ever stamp that value, `plan` would be second-guessing a store this
/// build itself wrote, and the shape probe would run on every start forever.
#[test]
fn the_ledger_can_never_stamp_the_retired_flag() {
    assert!(
        MIGRATIONS.len() as u32 > RETIRED_INITIALIZED_FLAG,
        "`apply` stamps `MIGRATIONS.len()`, so a ledger of one step would write the same \
             number the retired schema system used as its initialized flag, and nothing could tell \
             the two apart afterwards"
    );
}

/// The bug [`RETIRED_INITIALIZED_FLAG`] exists for, found by running against a real store.
///
/// Every Meka up to 0.41 stamped `user_version = 1` on a store it had finished initializing, so
/// a 0.41 store in the wild carries it. Taking that at face value skipped the shape probe,
/// which is where this refusal lives; the gate conversion then ran against a table with no
/// `gate_permission`, dropped the columns it had read, committed, and stamped head. Reproduced
/// end to end: every later read failed with `no such column: gate_permission`, and because the
/// store was stamped current nothing would ever revisit it.
#[test]
fn a_0_41_store_carrying_the_retired_stamp_is_still_refused() {
    let connection = connection_for_test();
    connection
        .execute_batch(
            "CREATE TABLE sessions (id TEXT PRIMARY KEY);
                 CREATE TABLE scheduled_jobs (id TEXT PRIMARY KEY, gate_command TEXT, \
                     gate_fire TEXT);
                 PRAGMA user_version = 1;",
        )
        .expect("a 0.41 store as that release left one");
    let error = plan(&connection).expect_err("refused, not converted into something unreadable");
    assert!(
        error.to_string().contains("migrate-0.41-to-0.42.py"),
        "{error}"
    );
}

/// The other half: distrusting the stamp must not cost a 0.42 store its upgrade. The shape
/// probe reaches the same answer the stamp claimed, so this one converts normally.
#[test]
fn a_0_42_store_carrying_the_retired_stamp_migrates_normally() {
    let mut connection = store_as_0_42_left_it();
    connection
        .execute_batch("PRAGMA user_version = 1;")
        .expect("the stamp every release up to 0.41 left");
    plant_job(&connection, "job", Some("gh pr checks"), Some("on-change"));

    let plan = plan(&connection).expect("classified by shape rather than by the stamp");
    assert_eq!(
        plan.from, 1,
        "the shape says the baseline is applied, and it is"
    );
    apply(&mut connection, plan, &Context::default()).expect("converted");
    let (kind, spec) = gate_of(&connection, "job");
    assert_eq!(kind.as_deref(), Some("shell"));
    assert!(
        spec.is_some(),
        "the gate converted rather than being left unreadable"
    );
}

#[test]
fn a_store_from_a_newer_meka_is_refused_and_left_alone() {
    let mut connection = connection_for_test();
    create_for_test(&mut connection).expect("a fresh store");
    connection
        .execute_batch("PRAGMA user_version = 99;")
        .expect("a version from the future");
    let before = fingerprint(&connection);

    let error = plan(&connection).expect_err("a newer store is refused");
    assert!(error.to_string().contains("newer release"), "{error}");
    assert_eq!(before, fingerprint(&connection), "nothing was touched");
    assert_eq!(user_version(&connection).expect("version"), 99);
}

/// A file Meka did not write is not a store to carry forward. Every release before this one
/// created its tables alongside whatever was already there, and so does this.
#[test]
fn a_database_that_is_not_a_meka_store_is_built_rather_than_refused() {
    let mut connection = connection_for_test();
    connection
        .execute_batch("CREATE TABLE placeholder (id INTEGER);")
        .expect("an unrelated table");
    let plan = plan(&connection).expect("classified as new");
    assert_eq!(
        plan.from, 0,
        "there is nothing of Meka's here to carry forward"
    );
    apply(&mut connection, plan, &Context::default()).expect("the schema is built");
    assert!(
        !table_columns(&connection, "sessions")
            .expect("columns")
            .is_empty()
    );
}

/// An unreadable `config.toml` must not be turned into "no profile" and stamped.
///
/// The adopt step runs once and `user_version` moves with it, so a value derived from a parse
/// error is written to every carried-forward session and never revisited: one typo, and 476
/// sessions permanently record no profile with nothing said. "Nothing resolved" and "I could
/// not read the file" are different answers and only the first may be adopted.
///
/// The refusal is conditional on there being rows to stamp, which is what keeps `meka mcp
/// remove` and `meka provider remove` usable: those edit the raw document through `toml_edit`
/// and are how a user repairs such a config, so a store with nothing to migrate must still
/// open.
#[test]
fn an_unreadable_config_refuses_to_stamp_carried_sessions_but_not_an_empty_store() {
    let mut carrying = store_as_0_42_left_it();
    carrying
        .execute_batch(
            "INSERT INTO sessions (id, created_at, updated_at) VALUES \
                 ('11111111-1111-4111-8111-111111111111', '2020-01-01', '2020-01-01')",
        )
        .expect("a session that predates Meka recording a provider");
    let before = fingerprint(&carrying);

    let carrying_plan = plan(&carrying).expect("classified");
    assert!(carrying_plan.has_work());
    let error = apply(
        &mut carrying,
        carrying_plan,
        &Context::on_unreadable_config(),
    )
    .expect_err("a store with rows to stamp must refuse");
    assert!(
        error.to_string().contains("config.toml"),
        "the refusal must name what has to be fixed: {error}"
    );
    assert_eq!(
        before,
        fingerprint(&carrying),
        "the store must be exactly as it was, so a later run can migrate it correctly"
    );
    assert_eq!(
        user_version(&carrying).expect("version"),
        0,
        "and the version must not move, or the step never runs again"
    );

    // Nothing to stamp, so nothing to get wrong: the repair commands keep working.
    let mut empty = store_as_0_42_left_it();
    let empty_plan = plan(&empty).expect("classified");
    apply(&mut empty, empty_plan, &Context::on_unreadable_config())
        .expect("a store with no carried sessions opens on an unreadable config");
    assert_eq!(
        user_version(&empty).expect("version"),
        MIGRATIONS.len() as u32,
        "and reaches head"
    );
}

/// One transaction, so a step that fails leaves the version and the tables where they were.
/// Without this the store can end up carrying half a migration with nothing recording that.
#[test]
fn a_failing_step_leaves_the_store_untouched() {
    let mut connection = store_as_0_42_left_it();
    plant_job(&connection, "job", Some("gh pr checks"), Some("on-change"));
    // A store that classifies cleanly as 0.42 but that the gate conversion cannot finish: the
    // trigger aborts the `UPDATE` that writes the converted spec, after the step has already
    // added five columns. That partial state is exactly what the single transaction has to
    // undo, so forcing the failure *mid-step* is the point rather than an accident of setup.
    connection
        .execute_batch(
            "CREATE TRIGGER refuse_the_conversion BEFORE UPDATE ON scheduled_jobs \
                 BEGIN SELECT RAISE(ABORT, 'this store will not take the update'); END;",
        )
        .expect("a store the next step cannot get through");
    let before = fingerprint(&connection);

    let plan = plan(&connection).expect("classified");
    assert!(plan.has_work());
    let error = apply(&mut connection, plan, &Context::default()).expect_err("the step fails");
    assert!(
        error.to_string().contains("The store is unchanged"),
        "{error}"
    );
    assert_eq!(
        before,
        fingerprint(&connection),
        "the tables are as they were"
    );
    assert_eq!(
        user_version(&connection).expect("version"),
        0,
        "the version must not move without the schema it describes"
    );
    assert!(
        table_columns(&connection, "scheduled_jobs")
            .expect("columns")
            .iter()
            .any(|column| column == "gate_command"),
        "the columns the failed step meant to drop are still there"
    );
}

/// The column arrives on an existing store, and the backfill restates history without inventing
/// any.
///
/// A delivered row was announced in the same statement under the old design, so copying the
/// stamp across is what did happen. An undelivered one was never announced, and its NULL is
/// what lets the poller announce it once -- including an `Interrupted` task that no host ever
/// got to report, which previously fired no `task.finished` at all.
#[test]
fn announcing_is_split_from_delivering_and_backfilled_from_what_happened() {
    // Seeded *before* migrating, because the backfill is about rows a previous binary wrote.
    let mut store = store_as_0_42_left_it();
    store
        .execute_batch(
            "INSERT INTO sessions (id, created_at, updated_at) VALUES ('s', 'now', 'now');
                 INSERT INTO background_tasks \
                     (id, session_id, tool_name, label, status, started_at, delivered_at) \
                     VALUES ('done', 's', 't', 'l', 'completed', 'now', 'stamped');
                 INSERT INTO background_tasks \
                     (id, session_id, tool_name, label, status, started_at, delivered_at) \
                     VALUES ('waiting', 's', 't', 'l', 'canceled', 'now', NULL);",
        )
        .expect("seed");

    let plan = plan(&store).expect("classified");
    apply(&mut store, plan, &Context::adopting(Some("p"))).expect("migrated");

    // A `.dump` round trip drops `user_version`, so every step replays over data that has it.
    let transaction = store.transaction().expect("transaction");
    background_tasks_announce_before_they_deliver(&transaction).expect("safe to run twice");
    transaction.commit().expect("commit");

    let announced = |id: &str| -> Option<String> {
        store
            .query_row(
                "SELECT announced_at FROM background_tasks WHERE id = ?1",
                [id],
                |row| row.get::<_, Option<String>>(0),
            )
            .expect("read")
    };
    assert_eq!(
        announced("done").as_deref(),
        Some("stamped"),
        "a delivered row was announced at the same instant, so the stamp carries across"
    );
    assert_eq!(
        announced("waiting"),
        None,
        "an undelivered one was never announced, so the poller still owes it"
    );
}

/// A task an earlier Meka stopped on request recorded `cancelled`, and the reader accepts only
/// the spelling Meka writes now. Replayed, the step finds nothing left to rewrite.
#[test]
fn a_task_status_spelled_with_two_ls_reads_back_as_canceled() {
    let mut store = store_as_0_42_left_it();
    store
        .execute_batch(
            "INSERT INTO sessions (id, created_at, updated_at) VALUES ('s', 'now', 'now');
                 INSERT INTO background_tasks \
                     (id, session_id, tool_name, label, status, started_at) \
                     VALUES ('stopped', 's', 't', 'l', 'cancelled', 'now');
                 INSERT INTO background_tasks \
                     (id, session_id, tool_name, label, status, started_at) \
                     VALUES ('done', 's', 't', 'l', 'completed', 'now');",
        )
        .expect("seed");

    let plan = plan(&store).expect("classified");
    apply(&mut store, plan, &Context::adopting(Some("p"))).expect("migrated");

    let status_of = |id: &str| -> String {
        store
            .query_row(
                "SELECT status FROM background_tasks WHERE id = ?1",
                [id],
                |row| row.get(0),
            )
            .expect("read")
    };
    assert_eq!(
        status_of("stopped").parse::<meka_base::task::TaskStatus>(),
        Ok(meka_base::task::TaskStatus::Canceled),
        "the row reads back through the one spelling the reader accepts"
    );
    assert_eq!(
        status_of("done"),
        "completed",
        "every other status is left as it was"
    );

    // A `.dump` round trip drops `user_version`, so every step replays over data that has it.
    let rewritten = store
        .execute(BACKGROUND_TASKS_CANCELED, [])
        .expect("safe to run twice");
    assert_eq!(rewritten, 0, "a replay finds nothing left to rewrite");
}

/// The rename step's every door, once forward and once replayed.
#[test]
fn the_vocabulary_names_land_and_replay_as_a_no_op() {
    fn columns(connection: &rusqlite::Connection, table: &str) -> Vec<String> {
        connection
            .prepare("SELECT name FROM pragma_table_info(?1)")
            .expect("prepare")
            .query_map([table], |row| row.get(0))
            .expect("query")
            .collect::<rusqlite::Result<_>>()
            .expect("rows")
    }
    fn objects(connection: &rusqlite::Connection) -> Vec<String> {
        connection
            .prepare("SELECT name FROM sqlite_master WHERE name NOT LIKE 'sqlite_%' ORDER BY 1")
            .expect("prepare")
            .query_map([], |row| row.get(0))
            .expect("query")
            .collect::<rusqlite::Result<_>>()
            .expect("rows")
    }
    let mut connection = store_as_0_42_left_it();
    plant_session(&connection, "s");
    plant_message(&connection, "s", "user", "hello");
    connection
        .execute_batch(
            "INSERT INTO tool_outputs (session_id, name, content, created_at) \
                     VALUES ('s', 'out', 'c', 'now');
                 INSERT INTO background_tasks \
                     (id, session_id, tool_name, label, status, scratchpad_name, started_at) \
                     VALUES ('t', 's', 'shell_execute', 'l', 'completed', 'out', 'now');
                 INSERT INTO mcp_oauth_credentials (server_name, credentials_json, updated_at) \
                     VALUES ('docs', '{}', 'now');
                 INSERT INTO memories (name, description, recorded_at, updated_at, last_read_at) \
                     VALUES ('n', 'd', 'now', 'now', 'now');
                 UPDATE sessions SET stat_turns = 3 WHERE id = 's';",
        )
        .expect("rows in every renamed table");
    let first = plan(&connection).expect("classified");
    apply(&mut connection, first, &Context::adopting(Some("p"))).expect("migrated");

    let names = objects(&connection);
    for gone in [
        "provider_credentials",
        "tool_outputs",
        "idx_memories_rank",
        "idx_background_tasks_session_status",
    ] {
        assert!(
            !names.iter().any(|name| name == gone),
            "{gone} should be gone"
        );
    }
    for present in [
        "scratchpad_entries",
        "idx_memories_priority_created_at",
        "idx_background_tasks_session_id_status",
    ] {
        assert!(
            names.iter().any(|name| name == present),
            "{present} should exist"
        );
    }
    assert!(columns(&connection, "messages").contains(&"kind".to_string()));
    assert!(!columns(&connection, "messages").contains(&"role".to_string()));
    assert!(!columns(&connection, "memories").contains(&"last_read_at".to_string()));
    let sessions = columns(&connection, "sessions");
    assert!(
        !sessions.iter().any(|column| column.starts_with("stat_")),
        "{sessions:?}"
    );
    assert!(columns(&connection, "blobs").contains(&"size_bytes".to_string()));
    let (kind, content): (String, String) = connection
        .query_row("SELECT kind, content FROM messages", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .expect("the message row");
    assert_eq!(
        (kind.as_str(), content.as_str()),
        ("user_blocks", r#"[{"type":"text","text":"hello"}]"#)
    );
    let (tool, entry): (String, String) = connection
        .query_row(
            "SELECT tool, scratchpad_entry FROM background_tasks",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("the task row");
    assert_eq!((tool.as_str(), entry.as_str()), ("shell_execute", "out"));
    let server: String = connection
        .query_row("SELECT server FROM mcp_credentials", [], |row| row.get(0))
        .expect("the credential row");
    assert_eq!(server, "docs");
    let turns: i64 = connection
        .query_row("SELECT turns FROM sessions WHERE id = 's'", [], |row| {
            row.get(0)
        })
        .expect("the counter");
    assert_eq!(turns, 3);
    let entry: String = connection
        .query_row("SELECT name FROM scratchpad_entries", [], |row| row.get(0))
        .expect("the entry row");
    assert_eq!(entry, "out");
    let after = fingerprint(&connection);

    connection
        .execute_batch("PRAGMA user_version = 0;")
        .expect("the round trip that drops the version");
    let replayed = plan(&connection).expect("classified by shape");
    apply(&mut connection, replayed, &Context::adopting(Some("p")))
        .expect("the replay must not fail");
    assert_eq!(
        after,
        fingerprint(&connection),
        "a replay finds nothing left to rename"
    );
}

/// The reason the `provider_credentials` view could go. The frozen
/// `sessions_name_their_provider` reads that name when no default profile resolves, and a
/// replay from the baseline would reach it; a store without the view is classified past it
/// instead, so the replay never starts.
#[test]
fn a_store_without_the_view_is_classified_past_the_step_that_reads_it() {
    let mut connection = connection_for_test();
    create_for_test(&mut connection).expect("a store at head");
    let before = fingerprint(&connection);
    // The shape a store had before the later renames, which their floors would otherwise
    // answer for.
    connection
        .execute_batch(
            "ALTER TABLE recall_entries RENAME TO prompt_history; \
                 ALTER TABLE schedules RENAME TO scheduled_jobs; PRAGMA user_version = 0;",
        )
        .expect("lose the version");

    let replayed = plan(&connection).expect("classified by shape");
    // Past the rename step, not past the ledger: the steps appended after it replay, which
    // rule 3 makes safe, and is what a store that lost its version has to pay.
    assert_eq!(
        replayed.from,
        version_after(NAMES_FOLLOW_THE_VOCABULARY).expect("the rename step is in the ledger"),
        "no `provider_credentials` object means the rename step has run"
    );
    apply(&mut connection, replayed, &Context::adopting(None))
        .expect("the inbox step replays without touching the view");
    assert_eq!(before, fingerprint(&connection));
    assert_eq!(
        user_version(&connection).expect("version"),
        MIGRATIONS.len() as u32
    );
}

/// A store holding `recall_entries` that lost its version is classified past the step that
/// named the table so, since the frozen step before it would make `prompt_history` again
/// beside it; the replay keeps the entries and leaves the head's shape.
#[test]
fn a_store_with_recall_entries_is_classified_past_their_rename() {
    let mut connection = connection_for_test();
    create_for_test(&mut connection).expect("a store at head");
    connection
        .execute(
            "INSERT INTO recall_entries (command_line, created_at) VALUES ('kept', 'now')",
            [],
        )
        .expect("an entry");
    let before = fingerprint(&connection);
    // The shape a store had between the two renames, which the later floor would otherwise
    // answer for.
    connection
        .execute_batch("ALTER TABLE schedules RENAME TO scheduled_jobs; PRAGMA user_version = 0;")
        .expect("lose the version");

    let replayed = plan(&connection).expect("classified by shape");
    assert_eq!(
        replayed.from,
        version_after(RECALL_ENTRIES_TAKE_THEIR_NAME).expect("the step is in the ledger"),
    );
    apply(&mut connection, replayed, &Context::adopting(None)).expect("the replay");
    assert_eq!(before, fingerprint(&connection));
    let kept: String = connection
        .query_row("SELECT command_line FROM recall_entries", [], |row| {
            row.get(0)
        })
        .expect("the entry stays");
    assert_eq!(kept, "kept");
}

/// The rename carries the entries over, and a replay over the renamed store is a no-op.
#[test]
fn recall_entries_take_their_name_with_their_rows() {
    let mut connection = connection_for_test();
    create_for_test(&mut connection).expect("a store at head");
    connection
        .execute_batch(
            "ALTER TABLE recall_entries RENAME TO prompt_history; \
                 INSERT INTO prompt_history (command_line, created_at) VALUES ('typed', 'now');",
        )
        .expect("the old shape");
    let transaction = connection.transaction().expect("transaction");
    recall_entries_take_their_name(&transaction).expect("the step");
    recall_entries_take_their_name(&transaction).expect("a replay");
    transaction.commit().expect("commit");
    let typed: String = connection
        .query_row("SELECT command_line FROM recall_entries", [], |row| {
            row.get(0)
        })
        .expect("the entry moved");
    assert_eq!(typed, "typed");
    let old: i64 = connection
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE name = 'prompt_history'",
            [],
            |row| row.get(0),
        )
        .expect("count");
    assert_eq!(old, 0);
}

/// A store holding `schedules` that lost its version is classified past the step that named
/// the table so, since the frozen steps before it name `scheduled_jobs`; the replay keeps the
/// schedules and leaves the head's shape.
#[test]
fn a_store_with_schedules_is_classified_past_their_rename() {
    let mut connection = connection_for_test();
    create_for_test(&mut connection).expect("a store at head");
    plant_session(&connection, "s");
    connection
        .execute(
            "INSERT INTO schedules (id, session_id, kind, spec, prompt, created_at, \
                 next_fire_at) VALUES ('j', 's', 'every', '1h', 'kept', 'now', 'later')",
            [],
        )
        .expect("a schedule");
    let before = fingerprint(&connection);
    connection
        .execute_batch("PRAGMA user_version = 0;")
        .expect("lose the version");

    let replayed = plan(&connection).expect("classified by shape");
    assert_eq!(
        replayed.from,
        version_after(SCHEDULES_TAKE_THEIR_NAME).expect("the step is in the ledger"),
    );
    apply(&mut connection, replayed, &Context::adopting(None)).expect("the replay");
    assert_eq!(before, fingerprint(&connection));
    let kept: String = connection
        .query_row("SELECT prompt FROM schedules", [], |row| row.get(0))
        .expect("the schedule stays");
    assert_eq!(kept, "kept");
}

/// The rename carries the schedules over and gives the table's indexes its name, a `scheduled`
/// block names its schedule `schedule_id` in each kind of row that stores one, a block that
/// already does and a call's arguments are left as they are, and a replay is a no-op.
#[test]
fn schedules_take_their_name_with_their_rows_indexes_and_blocks() {
    let mut connection = connection_for_test();
    create_for_test(&mut connection).expect("a store at head");
    connection
        .execute_batch(
            "ALTER TABLE schedules RENAME TO scheduled_jobs; \
                 DROP INDEX idx_schedules_next_fire_at; \
                 DROP INDEX idx_schedules_session_id; \
                 CREATE INDEX IF NOT EXISTS idx_scheduled_jobs_next_fire_at \
                     ON scheduled_jobs(next_fire_at); \
                 CREATE INDEX IF NOT EXISTS idx_scheduled_jobs_session_id \
                     ON scheduled_jobs(session_id);",
        )
        .expect("the old shape");
    plant_session(&connection, "s");
    connection
        .execute(
            "INSERT INTO scheduled_jobs (id, session_id, kind, spec, prompt, created_at, \
                 next_fire_at) VALUES ('j', 's', 'every', '1h', 'watch it', 'now', 'later')",
            [],
        )
        .expect("a schedule");
    let text = "[Scheduled job j fired now]\n\nwatch it";
    let old =
        serde_json::json!({"type": "scheduled", "job_id": "j", "prompt": "watch it", "text": text});
    let new = serde_json::json!({"type": "scheduled", "schedule_id": "j", "prompt": "watch it", "text": text});
    let message =
        |block: &serde_json::Value| serde_json::json!({"role": "user", "content": [block]});
    let rows = |block: &serde_json::Value| {
        vec![
            ("user_blocks", serde_json::json!([block])),
            (
                "repair",
                serde_json::json!({"Repair": {"replaced_count": 1, "messages": [message(block)]}}),
            ),
            (
                "compact_boundary",
                serde_json::json!({"CompactBoundary": {
                    "summary": {"role": "user", "content": [{"type": "summary", "text": "s"}]},
                    "checkpoint": [message(block)],
                }}),
            ),
            (
                "compaction_failed",
                serde_json::json!({"CompactionFailed": {
                    "trigger": "manual", "memories_written": [], "checkpoint": [message(block)],
                }}),
            ),
        ]
    };
    let arguments = serde_json::json!([{"type": "tool_use", "id": "t1", "name": "memory_write", "input": {"role": "user", "content": [old]}}]);
    for (kind, content) in rows(&old) {
        plant_message_of_kind(&connection, "s", kind, &content.to_string());
    }
    plant_message_of_kind(
        &connection,
        "s",
        "user_blocks",
        &serde_json::json!([new]).to_string(),
    );
    plant_message_of_kind(&connection, "s", "assistant", &arguments.to_string());

    let transaction = connection.transaction().expect("transaction");
    schedules_take_their_name(&transaction).expect("the step");
    transaction.commit().expect("commit");
    let converted = stored_messages(&connection);
    let read: Vec<(String, serde_json::Value)> = converted
        .iter()
        .map(|(kind, content)| {
            (
                kind.clone(),
                serde_json::from_str(content).expect("a stored event"),
            )
        })
        .collect();
    let mut expected: Vec<(String, serde_json::Value)> = rows(&new)
        .into_iter()
        .map(|(kind, content)| (kind.to_string(), content))
        .collect();
    expected.push(("user_blocks".to_string(), serde_json::json!([new])));
    expected.push(("assistant".to_string(), arguments));
    assert_eq!(read, expected);
    let prompt: String = connection
        .query_row("SELECT prompt FROM schedules WHERE id = 'j'", [], |row| {
            row.get(0)
        })
        .expect("the schedule moved");
    assert_eq!(prompt, "watch it");
    let objects = |connection: &rusqlite::Connection| -> Vec<String> {
        connection
            .prepare(
                "SELECT name FROM sqlite_master WHERE name NOT LIKE 'sqlite_%' \
                     AND (name LIKE '%scheduled_jobs%' OR name LIKE '%schedules%') ORDER BY name",
            )
            .expect("prepare")
            .query_map([], |row| row.get(0))
            .expect("query")
            .collect::<rusqlite::Result<_>>()
            .expect("rows")
    };
    assert_eq!(objects(&connection), [
        "idx_schedules_next_fire_at",
        "idx_schedules_session_id",
        "schedules"
    ]);

    let transaction = connection.transaction().expect("transaction");
    schedules_take_their_name(&transaction).expect("a replay");
    transaction.commit().expect("commit");
    assert_eq!(
        stored_messages(&connection),
        converted,
        "a replay is a no-op"
    );
    assert_eq!(objects(&connection), [
        "idx_schedules_next_fire_at",
        "idx_schedules_session_id",
        "schedules"
    ]);
}

/// A call answered in the background records the task its answer named, by the whole id and
/// with the sub-agent its row links, or by the short id once the row is gone; a result pairs
/// with the latest call under its id, so a reused id's later inline call converts nothing; a
/// result that records a start already is kept; and a replay changes nothing.
#[test]
fn background_starts_record_the_task_their_answer_named() {
    let mut connection = connection_for_test();
    create_for_test(&mut connection).expect("a store at head");
    let call = |input: serde_json::Value| {
        serde_json::json!([{"type": "tool_use", "id": "c1", "name": "shell_execute", "input": input}])
            .to_string()
    };
    let result = |text: &str, display: Option<serde_json::Value>| {
        let mut block = serde_json::json!({
            "type": "tool_result",
            "tool_use_id": "c1",
            "content": [{"type": "text", "text": text}],
            "is_error": false,
        });
        if let Some(display) = display {
            block["display"] = display;
        }
        serde_json::json!([block]).to_string()
    };
    let rows = [
        (
            "assistant",
            call(serde_json::json!({"command": "make", "background": true})),
        ),
        (
            "tool_results",
            result(
                "Started in the background as task 7f3a1c22 (make). Use `task_list` for \
                     status.",
                None,
            ),
        ),
        ("assistant", call(serde_json::json!({"command": "echo"}))),
        (
            "tool_results",
            result("Started in the background as task 99999999 (echo).", None),
        ),
        (
            "assistant",
            call(serde_json::json!({"command": "make", "background": true})),
        ),
        (
            "tool_results",
            result(
                "Started in the background as task 7f3a1c22 (make).",
                Some(serde_json::json!({"background": {"task": "kept"}})),
            ),
        ),
        (
            "assistant",
            call(serde_json::json!({"command": "make", "background": true})),
        ),
        (
            "tool_results",
            result("Started in the background as task 5a5a5a5a (make).", None),
        ),
    ];
    connection
        .execute_batch(
            "INSERT INTO sessions (id, created_at, updated_at) VALUES ('s', 'then', 'then'); \
                 INSERT INTO background_tasks (id, session_id, tool, label, status, started_at, \
                     subagent_id) \
                 VALUES ('7f3a1c22-0000-4000-8000-000000000000', 's', 'agent_spawn', 'make', \
                     'completed', 'then', '3e9b51d0-0000-4000-8000-000000000000');",
        )
        .expect("a session and its task");
    for (id, (kind, content)) in (1_i64..).zip(&rows) {
        connection
            .execute(
                "INSERT INTO messages (id, session_id, kind, content, created_at) \
                     VALUES (?1, 's', ?2, ?3, 'then')",
                rusqlite::params![id, kind, content],
            )
            .expect("a row");
    }
    let starts = |connection: &rusqlite::Connection| -> Vec<serde_json::Value> {
        connection
            .prepare("SELECT content FROM messages WHERE kind = 'tool_results' ORDER BY id")
            .expect("prepare")
            .query_map([], |row| row.get::<_, String>(0))
            .expect("query")
            .map(|content| {
                let blocks: serde_json::Value =
                    serde_json::from_str(&content.expect("row")).expect("json");
                blocks[0]["display"]["background"].clone()
            })
            .collect()
    };
    let transaction = connection.transaction().expect("transaction");
    background_starts_record_their_task(&transaction).expect("the step");
    let converted = starts(&transaction);
    assert_eq!(converted, [
        serde_json::json!({
            "task": "7f3a1c22-0000-4000-8000-000000000000",
            "subagent": "3e9b51d0-0000-4000-8000-000000000000",
        }),
        serde_json::Value::Null,
        serde_json::json!({"task": "kept"}),
        serde_json::json!({"task": "5a5a5a5a"}),
    ]);
    background_starts_record_their_task(&transaction).expect("a replay");
    assert_eq!(starts(&transaction), converted);

    let mut archive = serde_json::json!({
        "format_version": ARCHIVE_FORMAT_0_90,
        "sessions": [{"events": rows.iter().map(|(kind, content)| {
            let role = if *kind == "assistant" { "assistant" } else { "user" };
            let content: serde_json::Value = serde_json::from_str(content).expect("json");
            serde_json::json!({"event": {"Append": {"role": role, "content": content}}})
        }).collect::<Vec<_>>()}],
    });
    assert!(bring_archive_forward(
        &mut archive,
        u64::from(crate::export::SESSION_EXPORT_FORMAT_VERSION)
    ));
    let events = &archive["sessions"][0]["events"];
    assert_eq!(
        events[1]["event"]["Append"]["content"][0]["display"]["background"],
        serde_json::json!({"task": "7f3a1c22"}),
        "an archive carries no task rows, so no sub-agent"
    );
    assert!(events[3]["event"]["Append"]["content"][0]["display"].is_null());
}

/// 0.92 records replies as returned: a person's `user` row becomes one text block, a thinking
/// block's text the one part it was, and the sentence Meka wrote in place of a reply of no
/// words goes, the stop it named kept in the reply's record, as a turn's last reply keeps its
/// turn's class. A sentence beside other words or a call is not one Meka wrote alone, and
/// stays. A replay finds nothing left to do.
#[test]
fn replies_are_recorded_as_returned_in_every_place_and_a_look_alike_stays() {
    let mut connection = connection_for_test();
    create_for_test(&mut connection).expect("a store at head");
    let text = |text: &str| serde_json::json!({"type": "text", "text": text});
    let sealed = serde_json::json!({"type": "thinking", "thinking": "s",
        "opaque": {"type": "sealed", "encrypted_content": "E", "origin": null}});
    let plain = serde_json::json!({"type": "thinking", "thinking": "r"});
    let call =
        serde_json::json!({"type": "tool_use", "id": "c1", "name": "file_read", "input": {}});
    let rows: Vec<(&str, String, Option<&str>)> = vec![
        ("user", "hello".to_string(), None),
        (
            "assistant",
            serde_json::json!([
                sealed,
                text("[The model returned an empty response (stop reason: pause_turn).]"),
            ])
            .to_string(),
            None,
        ),
        (
            "assistant",
            serde_json::json!([text("[The model declined to respond to this request.]")])
                .to_string(),
            None,
        ),
        (
            "assistant",
            serde_json::json!([
                text("[The model returned an empty response.]"),
                text("more")
            ])
            .to_string(),
            None,
        ),
        (
            "assistant",
            serde_json::json!([text("[The model returned an empty response.]"), call]).to_string(),
            None,
        ),
        (
            "repair",
            serde_json::json!({"Repair": {"replaced_count": 1, "messages": [
                {"role": "assistant", "content": [plain, text("kept")]},
            ]}})
            .to_string(),
            None,
        ),
        (
            "assistant",
            serde_json::json!([text("the end")]).to_string(),
            Some("t1"),
        ),
        (
            "assistant",
            serde_json::json!([text(
                "[The model returned an empty response (stop reason: \
                     model_context_window_exceeded).]"
            )])
            .to_string(),
            None,
        ),
        (
            "assistant",
            serde_json::json!([text("an answer")]).to_string(),
            Some("t2"),
        ),
        (
            "assistant",
            serde_json::json!([text("the end")]).to_string(),
            None,
        ),
    ];
    connection
        .execute_batch(
            "INSERT INTO sessions (id, created_at, updated_at) VALUES ('s', 'then', 'then');
                 INSERT INTO turns (id, session_id, source, started_at, status, stop_reason)
                 VALUES ('t1', 's', 'client', 'then', 'succeeded', 'max_tokens'),
                        ('t2', 's', 'client', 'then', 'succeeded', 'end_turn');",
        )
        .expect("a session and its turns");
    for (id, (kind, content, turn)) in (1_i64..).zip(&rows) {
        connection
            .execute(
                "INSERT INTO messages (id, session_id, kind, content, created_at, turn_id) \
                     VALUES (?1, 's', ?2, ?3, 'then', ?4)",
                rusqlite::params![id, kind, content, turn],
            )
            .expect("a row");
    }
    connection
        .execute("UPDATE messages SET copy_of = 7 WHERE id = 10", [])
        .expect("a kept copy of the turn's last reply");
    let read =
        |connection: &rusqlite::Connection| -> Vec<(String, serde_json::Value, Option<String>)> {
            connection
                .prepare("SELECT kind, content, reply FROM messages ORDER BY id")
                .expect("prepare")
                .query_map([], |row| {
                    let content: String = row.get(1)?;
                    Ok((
                        row.get(0)?,
                        serde_json::from_str(&content)
                            .unwrap_or(serde_json::Value::String(content)),
                        row.get(2)?,
                    ))
                })
                .expect("query")
                .collect::<rusqlite::Result<_>>()
                .expect("rows")
        };
    let transaction = connection.transaction().expect("transaction");
    replies_are_recorded_as_returned(&transaction).expect("the step");
    let recorded = read(&transaction);
    assert_eq!(
        (recorded[0].0.as_str(), &recorded[0].1),
        ("user_blocks", &serde_json::json!([text("hello")]))
    );
    assert_eq!(
        recorded[1].1,
        serde_json::json!([{"type": "thinking",
            "opaque": {"type": "sealed", "encrypted_content": "E", "origin": null},
            "parts": [{"kind": "summary", "text": "s"}]}])
    );
    assert_eq!(
        recorded[1]
            .2
            .as_deref()
            .map(|reply| serde_json::from_str::<serde_json::Value>(reply).expect("json")),
        Some(serde_json::json!({"stop": {"reason": "unknown", "word": "pause_turn"}}))
    );
    assert_eq!(recorded[2].1, serde_json::json!([]));
    assert_eq!(
        recorded[2]
            .2
            .as_deref()
            .map(|reply| serde_json::from_str::<serde_json::Value>(reply).expect("json")),
        Some(serde_json::json!({"stop": {"reason": "refusal"}})),
        "a sentence that named a stop's class keeps it"
    );
    assert_eq!(
        recorded[3].1,
        serde_json::from_str::<serde_json::Value>(&rows[3].1).expect("json")
    );
    assert_eq!(
        recorded[4].1,
        serde_json::from_str::<serde_json::Value>(&rows[4].1).expect("json")
    );
    assert_eq!(
        recorded[5].1["Repair"]["messages"][0]["content"][0],
        serde_json::json!({"type": "thinking", "parts": [{"kind": "reasoning", "text": "r"}]})
    );
    assert_eq!(
        recorded[6]
            .2
            .as_deref()
            .map(|reply| serde_json::from_str::<serde_json::Value>(reply).expect("json")),
        Some(serde_json::json!({"stop": {"reason": "max_tokens"}})),
        "a turn's last reply stopped as its turn did"
    );
    let record_of = |index: usize| {
        recorded[index]
            .2
            .as_deref()
            .map(|reply| serde_json::from_str::<serde_json::Value>(reply).expect("json"))
    };
    assert_eq!(
        record_of(7),
        Some(serde_json::json!({"stop": {"reason": "context_window",
            "word": "model_context_window_exceeded"}})),
        "a word this release classes is recorded under its class"
    );
    assert_eq!(
        record_of(8),
        None,
        "an `end_turn` turn row says nothing of how its reply stopped"
    );
    assert_eq!(record_of(9), record_of(6), "a kept copy stands for its row");
    replies_are_recorded_as_returned(&transaction).expect("a replay");
    assert_eq!(
        read(&transaction),
        recorded,
        "a replay finds nothing left to do"
    );

    let mut archive = serde_json::json!({
        "format_version": ARCHIVE_FORMAT_0_92_DEVELOPMENT,
        "sessions": [{
            "turns": [{"id": "t1", "status": "succeeded", "stop_reason": "refusal"},
                {"id": "t2", "status": "succeeded", "stop_reason": "end_turn"}],
            "events": [
                {"at": "then", "turn_id": "t1", "event": {"Append": {"role": "assistant",
                    "content": [plain_for_archive(), text("[The model returned an empty response (stop reason: odd).]")]}}},
                {"at": "then", "turn_id": "t1", "event": {"Append": {"role": "assistant",
                    "content": [text("the answer")]}}},
                {"at": "then", "turn_id": "t2", "event": {"Append": {"role": "assistant",
                    "content": [text("another")]}}},
                {"at": "then", "copy_of": 1, "event": {"Append": {"role": "assistant",
                    "content": [text("the answer")]}}},
                {"at": "then", "event": {"Append": {"role": "assistant", "content": [
                    text("[The model reached its output limit before producing a response.]")]}}},
                {"at": "then", "event": {"Append": {"role": "assistant", "content": [
                    text("[The model returned an empty response.]")]}}},
            ],
        }],
    });
    assert!(bring_archive_forward(
        &mut archive,
        ARCHIVE_FORMAT_0_92_DEVELOPMENT + 1
    ));
    let events = &archive["sessions"][0]["events"];
    assert_eq!(
        events[0]["event"]["Append"]["content"],
        serde_json::json!([{"type": "thinking", "parts": [{"kind": "reasoning", "text": "r"}]}])
    );
    assert_eq!(
        events[0]["reply"],
        serde_json::json!({"stop": {"reason": "unknown", "word": "odd"}})
    );
    assert_eq!(
        events[1]["reply"],
        serde_json::json!({"stop": {"reason": "refusal"}})
    );
    assert_eq!(events[2].get("reply"), None, "an `end_turn` says nothing");
    assert_eq!(
        events[3]["reply"], events[1]["reply"],
        "a kept copy stands for its row"
    );
    assert_eq!(
        (
            &events[4]["event"]["Append"]["content"],
            &events[4]["reply"]
        ),
        (
            &serde_json::json!([]),
            &serde_json::json!({"stop": {"reason": "max_tokens"}})
        )
    );
    assert_eq!(
        (
            &events[5]["event"]["Append"]["content"],
            events[5].get("reply")
        ),
        (&serde_json::json!([]), None),
        "a sentence that named no stop leaves no record"
    );
}

fn plain_for_archive() -> serde_json::Value {
    serde_json::json!({"type": "thinking", "thinking": "r"})
}

/// The step types what Meka wrote as text, in every wording a release wrote it and wherever
/// it sits: a note in a user message, glued onto a flattened row's words or its own block; a
/// note, a caption ahead of its image, a large output's reference and an appended schema note
/// in a result; a call that did not parse or that a refused request emptied; a summary in a
/// boundary or a pre-boundary row. A person's look-alike, a caption with no image after it and
/// the model's own words are left; a replay changes nothing; an archive at 0.91's format comes
/// forward the same way.
#[test]
fn meka_s_own_content_is_typed_in_every_wording_and_place() {
    let mut connection = connection_for_test();
    create_for_test(&mut connection).expect("a store at head");
    let note = |text: &str| serde_json::json!({"type": "text", "text": text});
    let result = |items: serde_json::Value| {
        serde_json::json!([{
            "type": "tool_result", "tool_use_id": "c1", "content": items, "is_error": false,
        }])
        .to_string()
    };
    let call = |input: serde_json::Value| serde_json::json!({"type": "tool_use", "id": "c1", "name": "file_read", "input": input});
    let image = serde_json::json!({"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "QUJD"}});
    let rows: Vec<(&str, String)> = vec![
        (
            "user",
            "look at this[meka] An image attached to this message was removed because the \
                 provider refused it: too big."
                .to_string(),
        ),
        (
            "user",
            "[Conversation summary from session compaction]\n\nwhat came before".to_string(),
        ),
        (
            "user",
            "[meka harness] what does this label mean?".to_string(),
        ),
        (
            "user_blocks",
            serde_json::json!([
                {"type": "turn_context", "text": "<context/>"},
                note("words"),
                note(
                    "[meka harness] An image attached to this message was removed because \
                         the provider rejected it: too big."
                ),
            ])
            .to_string(),
        ),
        (
            "tool_results",
            result(serde_json::json!([
                note(
                    "output\n\n[meka harness] Called without loading its schema. These \
                         documented parameters were omitted:\n  limit"
                ),
                note("[Image: a.png]"),
                image.clone(),
                note("[Image: b.png]"),
                note(
                    "[meka] The provider refused this tool result, so its non-text content \
                         was removed to keep the conversation usable: r. Do not repeat this call \
                         unchanged."
                ),
                note(
                    "<large-output name=\"shell_execute_a_1\" size=\"40000\">\nOutput too \
                         large (39.1 KiB). Read it with `scratchpad_read`.\n\nPreview (first 5 \
                         bytes):\nhello\n...\n</large-output>"
                ),
                note(
                    "<large-output name=\"old\" size=\"9\">\nOutput too large.\n\nPreview \
                         (first 4 characters):\nhéy\n...\n</large-output>"
                ),
                note("[image redacted to fit request size budget]"),
            ])),
        ),
        (
            "assistant",
            serde_json::json!([
                note("[meka harness] Called without loading its schema, I think"),
                call(serde_json::json!({"_meka_invalid_arguments": "invalid JSON arguments: x"})),
                call(serde_json::json!({"_agsh_invalid_arguments": "invalid JSON arguments: y"})),
                call(serde_json::json!({
                    "[meka harness]": "arguments removed; they are quoted in this call's result"
                })),
                call(serde_json::json!({"path": "notes.md"})),
            ])
            .to_string(),
        ),
        (
            "repair",
            serde_json::json!({"Repair": {"replaced_count": 1, "messages": [{
                "role": "user",
                "content": [note(
                    "[meka harness] An image here was removed: it is declared image/png but \
                         the bytes are something else, which the provider refuses."
                )],
            }]}})
            .to_string(),
        ),
        (
            "compact_boundary",
            serde_json::json!({"CompactBoundary": {
                "summary": {"role": "user", "content": [note(
                    "[Conversation summary from session compaction]\n\nthe summary"
                )]},
                "replaced_count": 2,
                "loaded_tools_snapshot": [],
                "checklist_snapshot": {"items": []},
                "trigger": "manual",
                "source": "summarizer",
                "memories_written": [],
                "kept_recent": true,
                "checkpoint": [],
                "written_summary": "the summary",
            }})
            .to_string(),
        ),
        (
            "user_blocks",
            serde_json::json!([
                note("[Conversation summary from session compaction]\n\nthe summary"),
                {"type": "inbox", "text": "[Message from bot]\nhi", "body": "hi"},
            ])
            .to_string(),
        ),
        (
            "tool_results",
            result(serde_json::json!([note(
                "it said:\n\n[meka harness] Called without loading its schema. quoted\n\n\
                     [meka harness] Called without loading its schema. These documented \
                     parameters were omitted:\n  limit"
            )])),
        ),
    ];
    connection
        .execute_batch(
            "INSERT INTO sessions (id, created_at, updated_at) VALUES ('s', 'then', 'then');",
        )
        .expect("a session");
    for (id, (kind, content)) in (1_i64..).zip(&rows) {
        connection
            .execute(
                "INSERT INTO messages (id, session_id, kind, content, created_at) \
                     VALUES (?1, 's', ?2, ?3, 'then')",
                rusqlite::params![id, kind, content],
            )
            .expect("a row");
    }
    let read = |connection: &rusqlite::Connection| -> Vec<(String, String)> {
        connection
            .prepare("SELECT kind, content FROM messages ORDER BY id")
            .expect("prepare")
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .expect("query")
            .collect::<rusqlite::Result<_>>()
            .expect("rows")
    };
    let json =
        |content: &str| -> serde_json::Value { serde_json::from_str(content).expect("json") };
    let harness_note = |text: &str| serde_json::json!({"type": "harness_note", "note": text});
    let transaction = connection.transaction().expect("transaction");
    meka_s_own_content_is_typed(&transaction).expect("the step");
    let typed = read(&transaction);

    assert_eq!(typed[0].0, "user_blocks", "a glued note makes blocks");
    assert_eq!(
        json(&typed[0].1),
        serde_json::json!([
            note("look at this"),
            harness_note(
                "An image attached to this message was removed because the provider refused \
                     it: too big."
            ),
        ])
    );
    assert_eq!(
        json(&typed[1].1),
        serde_json::json!([{
            "type": "summary",
            "text": "[Conversation summary from session compaction]\n\nwhat came before",
        }])
    );
    assert_eq!(
        typed[2],
        (rows[2].0.to_string(), rows[2].1.clone()),
        "a person's look-alike is theirs"
    );
    assert_eq!(
        json(&typed[3].1)[2],
        harness_note(
            "An image attached to this message was removed because the provider rejected \
                 it: too big."
        )
    );
    assert_eq!(
        json(&typed[4].1)[0]["content"],
        serde_json::json!([
            note("output"),
            harness_note(
                "Called without loading its schema. These documented parameters were \
                     omitted:\n  limit"
            ),
            {"type": "image_caption", "caption": "Image: a.png"},
            image,
            note("[Image: b.png]"),
            harness_note(
                "The provider refused this tool result, so its non-text content was removed \
                     to keep the conversation usable: r. Do not repeat this call unchanged."
            ),
            {
                "type": "large_output",
                "scratchpad_entry": "shell_execute_a_1",
                "size_bytes": 40000,
                "preview": "hello",
            },
            {"type": "large_output", "scratchpad_entry": "old", "size_bytes": 9, "preview": "héy"},
            harness_note(BUDGET_NOTE_0_92),
        ])
    );
    let calls = json(&typed[5].1);
    assert_eq!(
        calls[0],
        note("[meka harness] Called without loading its schema, I think"),
        "the model's words are its own"
    );
    assert_eq!(calls[1]["input"], serde_json::json!({}));
    assert_eq!(
        calls[1]["unparsed"],
        serde_json::json!({"error": "invalid JSON arguments: x"})
    );
    assert_eq!(
        calls[2]["unparsed"],
        serde_json::json!({"error": "invalid JSON arguments: y"})
    );
    assert_eq!(calls[3]["input"], serde_json::json!({}));
    assert!(calls[3].get("unparsed").is_none());
    assert_eq!(calls[4]["input"], serde_json::json!({"path": "notes.md"}));
    assert_eq!(
        json(&typed[6].1)["Repair"]["messages"][0]["content"],
        serde_json::json!([harness_note(
            "An image here was removed: it is declared image/png but the bytes are something \
                 else, which the provider refuses."
        )])
    );
    assert_eq!(
        json(&typed[7].1)["CompactBoundary"]["summary"]["content"],
        serde_json::json!([{
            "type": "summary",
            "text": "[Conversation summary from session compaction]\n\nthe summary",
        }])
    );
    assert_eq!(
        json(&typed[8].1)[0]["type"],
        "summary",
        "a summary an interrupt joined its arrivals onto"
    );
    assert_eq!(
        json(&typed[9].1)[0]["content"],
        serde_json::json!([
            {"type": "text", "text": "it said:\n\n[meka harness] Called without loading its \
                    schema. quoted"},
            {"type": "harness_note", "note": "Called without loading its schema. These \
                    documented parameters were omitted:\n  limit"},
        ]),
        "the last note splits off, the quoted one stays the tool's"
    );
    meka_s_own_content_is_typed(&transaction).expect("a replay");
    assert_eq!(read(&transaction), typed, "a replay changes nothing");

    let mut archive = serde_json::json!({
        "format_version": ARCHIVE_FORMAT_0_91,
        "sessions": [{"events": [
            {"event": {"Append": {"role": "user", "content": [note(&rows[0].1)]}}},
            {"event": {"Append": {"role": "assistant", "content": json(&rows[5].1)}}},
        ]}],
    });
    assert!(bring_archive_forward(
        &mut archive,
        u64::from(crate::export::SESSION_EXPORT_FORMAT_VERSION)
    ));
    let events = &archive["sessions"][0]["events"];
    assert_eq!(events[0]["event"]["Append"]["content"], json(&typed[0].1));
    assert_eq!(events[1]["event"]["Append"]["content"], calls);
}

/// The note the step writes where the budget took an image out is the one the replay computes
/// today, so a kept copy equals the view an archive's import recomputes. A change to the note
/// is a change to stored data, and wants a step of its own.
#[test]
fn the_budget_note_a_step_writes_is_the_one_the_replay_computes() {
    assert_eq!(
        BUDGET_NOTE_0_92,
        meka_base::conversation::BUDGET_REDACTION_NOTE
    );
}

/// The step gives every copy a compaction kept, a copy of a copy included, the turn and the
/// time of the row its chain starts from, or where a row on the chain says it was said; leaves
/// a copy that says already as it is, and one linked up the log saying nothing; and a replay
/// changes nothing else.
#[test]
fn kept_copies_say_where_they_were_said_from_the_row_they_stand_for() {
    let mut connection = connection_for_test();
    create_for_test(&mut connection).expect("a store at head");
    connection
        .execute_batch(
            "DROP INDEX idx_messages_said_turns; \
                 ALTER TABLE messages DROP COLUMN said_turn_id; \
                 ALTER TABLE messages DROP COLUMN said_at; \
                 INSERT INTO sessions (id, created_at, updated_at) VALUES ('s', 'then', 'then'); \
                 INSERT INTO messages (id, session_id, kind, content, created_at, turn_id) \
                     VALUES (1, 's', 'user', 'kept', 'when it was said', 'the turn'); \
                 INSERT INTO messages (id, session_id, kind, content, created_at, turn_id) \
                     VALUES (2, 's', 'compact_boundary', '{}', 'later', 'compacting'); \
                 INSERT INTO messages (id, session_id, kind, content, created_at, turn_id, copy_of) \
                     VALUES (3, 's', 'user', 'kept', 'later', 'compacting', 1); \
                 INSERT INTO messages (id, session_id, kind, content, created_at, turn_id) \
                     VALUES (4, 's', 'compact_boundary', '{}', 'later still', 'again'); \
                 INSERT INTO messages (id, session_id, kind, content, created_at, turn_id, copy_of) \
                     VALUES (5, 's', 'user', 'kept', 'later still', 'again', 3);",
        )
        .expect("the old shape");
    let said = |connection: &rusqlite::Connection| -> Vec<(Option<String>, Option<String>)> {
        connection
            .prepare("SELECT said_turn_id, said_at FROM messages ORDER BY id")
            .expect("prepare")
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .expect("query")
            .collect::<rusqlite::Result<_>>()
            .expect("rows")
    };
    let says = |turn: &str, at: &str| (Some(turn.to_string()), Some(at.to_string()));
    let transaction = connection.transaction().expect("transaction");
    kept_copies_say_where_they_were_said(&transaction).expect("the step");
    assert_eq!(said(&transaction), [
        (None, None),
        (None, None),
        says("the turn", "when it was said"),
        (None, None),
        says("the turn", "when it was said"),
    ]);
    transaction
        .execute_batch(
            "UPDATE messages SET said_turn_id = 'by hand', said_at = 'by hand' WHERE id = 5; \
                 INSERT INTO messages (id, session_id, kind, content, created_at, turn_id, copy_of) \
                     VALUES (6, 's', 'user', 'kept', 'last', 'last', 5); \
                 INSERT INTO messages (id, session_id, kind, content, created_at, turn_id, copy_of) \
                     VALUES (7, 's', 'user', 'ahead', 'last', 'last', 8); \
                 INSERT INTO messages (id, session_id, kind, content, created_at, turn_id) \
                     VALUES (8, 's', 'user', 'ahead', 'last', 'last');",
        )
        .expect("a copy that says already, a copy of it, and a link up the log");
    kept_copies_say_where_they_were_said(&transaction).expect("a replay");
    transaction.commit().expect("commit");
    assert_eq!(said(&connection), [
        (None, None),
        (None, None),
        says("the turn", "when it was said"),
        (None, None),
        says("by hand", "by hand"),
        says("by hand", "by hand"),
        (None, None),
        (None, None),
    ]);
}

/// The step moves the `type` of every inbox item's recorded error to the new namespace and
/// leaves the rest of the object as it was, the same words quoted inside a `detail` included;
/// a replay changes nothing.
#[test]
fn inbox_errors_name_their_type_under_the_new_namespace() {
    let mut connection = connection_for_test();
    create_for_test(&mut connection).expect("a store at head");
    let quoted = r#"{"detail":"it said \"type\":\"https://meka.run/errors/x\"","status":500,"type":"https://meka.run/errors/internal"}"#;
    connection
        .execute(
            "INSERT INTO sessions (id, created_at, updated_at) VALUES ('s', 'then', 'then')",
            [],
        )
        .expect("a session");
    for (id, last_error) in [
        (
            "deferred",
            Some(r#"{"status":503,"type":"https://meka.run/errors/provider-exhausted"}"#),
        ),
        ("quoted", Some(quoted)),
        (
            "moved",
            Some(r#"{"type":"https://meka.bot/errors/provider"}"#),
        ),
        ("waiting", None),
    ] {
        connection
            .execute(
                "INSERT INTO inbox_items (id, session_id, class, source, body, created_at, \
                     last_error) VALUES (?1, 's', 'steer', 'api', 'hi', 'then', ?2)",
                rusqlite::params![id, last_error],
            )
            .expect("an item");
    }
    let recorded = |connection: &rusqlite::Connection| -> Vec<Option<String>> {
        connection
            .prepare("SELECT last_error FROM inbox_items ORDER BY rowid")
            .expect("prepare")
            .query_map([], |row| row.get(0))
            .expect("query")
            .collect::<rusqlite::Result<_>>()
            .expect("rows")
    };
    let expected = [
        Some(r#"{"status":503,"type":"https://meka.bot/errors/provider-exhausted"}"#.to_string()),
        Some(quoted.replace(
            r#""type":"https://meka.run/errors/internal""#,
            r#""type":"https://meka.bot/errors/internal""#,
        )),
        Some(r#"{"type":"https://meka.bot/errors/provider"}"#.to_string()),
        None,
    ];
    let transaction = connection.transaction().expect("transaction");
    inbox_errors_name_their_type_under_meka_bot(&transaction).expect("the step");
    assert_eq!(recorded(&transaction), expected);
    inbox_errors_name_their_type_under_meka_bot(&transaction).expect("a replay");
    transaction.commit().expect("commit");
    assert_eq!(recorded(&connection), expected);
}

/// The step gives every item the columns a fire is told by and the index a schedule's waiting
/// fire is found by; an item written before names no schedule, and a replay changes nothing.
#[test]
fn inbox_items_take_the_columns_a_fire_is_told_by_and_replay_as_a_no_op() {
    let mut connection = store_as_0_42_left_it();
    stopped_before(&mut connection, "inbox_items_name_their_schedule");
    connection
        .execute_batch(
            "INSERT INTO sessions (id, created_at, updated_at) VALUES ('s', 'then', 'then');
                 INSERT INTO inbox_items (id, session_id, class, source, body, created_at) \
                 VALUES ('sent', 's', 'steer', 'api', 'hi', 'then');",
        )
        .expect("an item written before");
    let shape = |connection: &rusqlite::Connection| {
        let columns: Vec<(String, String)> = connection
            .prepare(
                "SELECT name, type FROM pragma_table_info('inbox_items') \
                     WHERE name IN ('schedule_id', 'gate_output', 'occurrences', 'due_at', \
                     'fired_at') ORDER BY name",
            )
            .expect("prepare")
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .expect("query")
            .collect::<rusqlite::Result<_>>()
            .expect("columns");
        let indexed: i64 = connection
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type = 'index' \
                     AND name = 'idx_inbox_items_schedule_id'",
                [],
                |row| row.get(0),
            )
            .expect("the index");
        let named: i64 = connection
            .query_row(
                "SELECT count(*) FROM inbox_items WHERE schedule_id IS NULL \
                     AND gate_output IS NULL AND occurrences IS NULL AND due_at IS NULL \
                     AND fired_at IS NULL",
                [],
                |row| row.get(0),
            )
            .expect("the item");
        (columns, indexed, named)
    };
    let expected = (
        [
            ("due_at", "TEXT"),
            ("fired_at", "TEXT"),
            ("gate_output", "TEXT"),
            ("occurrences", "INTEGER"),
            ("schedule_id", "TEXT"),
        ]
        .map(|(name, kind)| (name.to_string(), kind.to_string()))
        .to_vec(),
        1,
        1,
    );
    let transaction = connection.transaction().expect("transaction");
    inbox_items_name_their_schedule(&transaction).expect("the step");
    assert_eq!(shape(&transaction), expected);
    inbox_items_name_their_schedule(&transaction).expect("a replay");
    transaction.commit().expect("commit");
    assert_eq!(shape(&connection), expected);
}

/// An archive from before 0.89 has each copy a compaction kept, a copy of a copy included,
/// say the turn and the time of the event its chain starts from.
#[test]
fn an_older_archive_s_copies_say_where_they_were_said() {
    let mut document = serde_json::json!({"sessions": [{"events": [
        {"at": "when it was said", "turn_id": "the turn", "copy_of": null},
        {"at": "later", "turn_id": "compacting", "copy_of": 0},
        {"at": "later still", "turn_id": null, "copy_of": 1},
        {"at": "unkept", "turn_id": "another", "copy_of": null},
    ]}]});
    say_where_kept_copies_were_said_0_89(&mut document);
    let said: Vec<(serde_json::Value, serde_json::Value)> = document["sessions"][0]["events"]
        .as_array()
        .expect("events")
        .iter()
        .map(|event| (event["said_turn_id"].clone(), event["said_at"].clone()))
        .collect();
    let null = serde_json::Value::Null;
    assert_eq!(said, [
        (null.clone(), null.clone()),
        ("the turn".into(), "when it was said".into()),
        ("the turn".into(), "when it was said".into()),
        (null.clone(), null),
    ]);
}

/// 0.76's steps rename the two columns with their data intact, restate every spec in the
/// three scope fields, the first writable root the working directory and the rest the
/// additional workspace directories, the readable roots the additional readable directories
/// beside the row's directory, a bare spec staying bare and an empty or null old key dropped,
/// and stamp `host` on every spec that names no network while one that does is left alone,
/// and `null` for each allow-list a spec lacks while one it has is kept. A replay over the
/// converted store changes nothing.
#[tokio::test]
async fn sessions_name_their_working_directory_renames_the_columns_and_restates_every_spec() {
    let temp = tempfile::tempdir().expect("tempdir");
    let path = temp.path().join("meka.db");
    let specs = [
        (
            "a",
            r#"{"permission":"workspace","writable_roots":["/w/a","/w/b"]}"#,
            serde_json::json!({
                "permission": "workspace",
                "working_directory": "/w/a",
                "additional_workspace_directories": ["/w/b"],
                "network": "host",
                "allowed_servers": null,
                "allowed_tools": null,
            }),
        ),
        (
            "b",
            r#"{"permission":"read","readable_roots":["/r"]}"#,
            serde_json::json!({
                "permission": "read",
                "working_directory": "/w",
                "additional_readable_directories": ["/r"],
                "network": "host",
                "allowed_servers": null,
                "allowed_tools": null,
            }),
        ),
        (
            "c",
            r#"{"permission":"read"}"#,
            serde_json::json!({
                "permission": "read", "network": "host",
                "allowed_servers": null, "allowed_tools": null,
            }),
        ),
        (
            "d",
            r#"{"permission":"read","writable_roots":[],"readable_roots":null}"#,
            serde_json::json!({
                "permission": "read", "network": "host",
                "allowed_servers": null, "allowed_tools": null,
            }),
        ),
        (
            "e",
            r#"{"permission":"read","network":"none","allowed_tools":["file_read"]}"#,
            serde_json::json!({
                "permission": "read", "network": "none",
                "allowed_servers": null, "allowed_tools": ["file_read"],
            }),
        ),
    ];
    {
        let mut connection = rusqlite::Connection::open(&path).expect("open");
        connection
            .execute_batch(BASELINE_0_42)
            .expect("the baseline builds");
        stopped_before(&mut connection, "sessions_name_their_working_directory");
        for (id, spec, _) in &specs {
            plant_session(&connection, id);
            connection
                .execute(
                    "UPDATE sessions SET cwd = '/w', additional_roots_json = '[\"/w/x\"]', \
                         subagent_spec_json = ?1 WHERE id = ?2",
                    rusqlite::params![spec, id],
                )
                .expect("a spec on a row that recorded its directory");
        }
    }

    crate::Store::open(
        &path,
        &Context::default(),
        meka_base::clock::Clock::system(),
    )
    .await
    .expect("the store migrates on open");

    let mut connection = rusqlite::Connection::open(&path).expect("reopen");
    let columns = table_columns(&connection, "sessions").expect("columns");
    assert!(
        columns.iter().any(|column| column == "working_directory")
            && columns
                .iter()
                .any(|column| column == "additional_workspace_directories_json")
            && !columns
                .iter()
                .any(|column| column == "cwd" || column == "additional_roots_json"),
        "{columns:?}"
    );
    let stored = |connection: &rusqlite::Connection, id: &str| -> (String, String, String) {
        connection
            .query_row(
                "SELECT working_directory, additional_workspace_directories_json, \
                     subagent_spec_json FROM sessions WHERE id = ?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("the row")
    };
    for (id, _, expected) in &specs {
        let (directory, roots, spec) = stored(&connection, id);
        assert_eq!(directory, "/w", "the data moves with the column");
        assert_eq!(roots, "[\"/w/x\"]");
        // The whole ledger has run, so each spec also names every term a later step gives it.
        let mut whole = expected.clone();
        if let Some(fields) = whole.as_object_mut() {
            for (term, absent) in every_term_absent() {
                fields.entry(term).or_insert(absent);
            }
        }
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&spec).expect("json"),
            whole,
            "spec {id}"
        );
    }

    let before: Vec<(String, String, String)> = specs
        .iter()
        .map(|(id, ..)| stored(&connection, id))
        .collect();
    let transaction = connection.transaction().expect("transaction");
    sessions_name_their_working_directory(&transaction).expect("a replay");
    subagent_specs_name_their_network(&transaction).expect("a replay");
    subagent_specs_name_their_allow_lists(&transaction).expect("a replay");
    transaction.commit().expect("commit");
    let after: Vec<(String, String, String)> = specs
        .iter()
        .map(|(id, ..)| stored(&connection, id))
        .collect();
    assert_eq!(after, before, "a replay is a no-op");
}

/// A format-9 archive, the one 0.70 through 0.75 wrote, takes 0.76's names for a session's
/// directories and the three scope fields for its spec, with the session's own directory as
/// the row's; a replay is a no-op, and the converted archive reads. A format-14 archive, the
/// one 0.78 wrote, takes the allow-list keys its older specs lack and nothing else.
#[test]
fn a_format_9_archive_takes_the_working_directory_names() {
    let mut document = serde_json::json!({
        "format_version": 9,
        "meka_version": "0.75.0",
        "exported_at": "now",
        "root_session_id": "11111111-1111-4111-8111-111111111111",
        "blobs": [],
        "sessions": [{
            "id": "11111111-1111-4111-8111-111111111111",
            "parent_id": null,
            "created_at": "2020-01-01T00:00:00Z",
            "updated_at": "2020-01-01T00:00:00Z",
            "cwd": "/w",
            "permission": "read",
            "capabilities_json": null,
            "approvals": false,
            "additional_roots": ["/w/x"],
            "subagent_spec_json": "{\"permission\":\"read\",\"readable_roots\":[\"/r\"]}",
            "profile": "work",
            "stats": {
                "turns": 0,
                "input_tokens": 0,
                "output_tokens": 0,
                "cache_creation_input_tokens": 0,
                "cache_read_input_tokens": 0,
                "redactions": 0,
                "redacted_images": 0,
                "redacted_bytes": 0,
                "turn_position": {"prompt_index": 0, "turn_index": 0},
            },
            "turns": [],
            "events": [],
            "scratchpad_entries": {},
        }],
    });
    let current = u64::from(crate::export::SESSION_EXPORT_FORMAT_VERSION);
    assert!(bring_archive_forward(&mut document, current));
    let session = &document["sessions"][0];
    assert_eq!(session["working_directory"], "/w");
    assert_eq!(
        session["additional_workspace_directories"],
        serde_json::json!(["/w/x"])
    );
    assert!(session.get("cwd").is_none() && session.get("additional_roots").is_none());
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(
            session["subagent_spec_json"].as_str().expect("spec")
        )
        .expect("json"),
        serde_json::json!({
            "permission": "read",
            "working_directory": "/w",
            "additional_readable_directories": ["/r"],
            "network": "host",
            "allowed_servers": null,
            "allowed_tools": null,
            "enabled_permissions": [],
            "denied_servers": [],
            "denied_tools": [],
            "memory": "none",
            "instructions": "none",
            "inherited_scratchpad": [],
            "remaining_depth": 0,
            "absolute_depth": 0,
        })
    );
    let once = document.clone();
    document["format_version"] = 9.into();
    assert!(bring_archive_forward(&mut document, current));
    assert_eq!(document, once, "a replay is a no-op");
    let export = crate::export::parse_session_export(once.to_string().as_bytes())
        .expect("a converted archive reads");
    assert_eq!(
        export.sessions[0].working_directory.as_deref(),
        Some(std::path::Path::new("/w"))
    );

    // 0.78 wrote format 14 with the names above, and a spec of a worker from before 0.76
    // without the allow-list keys, which nothing had stamped by then; the door gives them.
    let mut later = once.clone();
    later["format_version"] = 14.into();
    later["sessions"][0]["subagent_spec_json"] = concat!(
        r#"{"permission":"read","working_directory":"/w","#,
        r#""additional_readable_directories":["/r"],"network":"host"}"#
    )
    .into();
    assert!(bring_archive_forward(&mut later, current));
    assert_eq!(
        later, once,
        "a 0.78 archive's spec takes the keys at the door"
    );
}

/// 0.76's last step types what Meka wrote into a user message on another's behalf: a `user`
/// row that is an inbox item becomes a `user_blocks` row holding the item's block, with the
/// source and the words the header carried and neither an id nor a class, which it never
/// held; a `text` block that is a scheduled fire or a report takes its kind, the job's and the
/// tasks' ids resolved against the session's own rows where they are there and kept short
/// otherwise; a report written as the last section of a context block moves out behind it; a
/// person's words are left alone; and a replay changes nothing.
#[tokio::test]
async fn inbox_items_fires_and_reports_are_blocks_types_what_meka_relayed() {
    let temp = tempfile::tempdir().expect("tempdir");
    let path = temp.path().join("meka.db");
    let report = "[Background task reporting at 2026-10-15 14:33 +00:00]\nYou started these \
                      earlier and did not wait for them.\n\n---\n\n**e099fc5f** (sleep 6) \
                      finished after 6s.\n\nBUILD-OK\n";
    let context_with_report = format!(
        "<context>\n[Permission context]\nLevel: read.\n\n[Skills]\nnone\n\n{report}</context>"
    );
    let fire = "[Scheduled job 1a2b3c4d fired 2026-10-15 14:02 +00:00]\n\ncheck the \
                    news\n\n[Gate output]\nnew items";
    {
        let mut connection = rusqlite::Connection::open(&path).expect("open");
        connection
            .execute_batch(BASELINE_0_42)
            .expect("the baseline builds");
        stopped_before(&mut connection, "inbox_items_fires_and_reports_are_blocks");
        plant_session(&connection, "s");
        connection
            .execute(
                "INSERT INTO background_tasks (id, session_id, tool, label, status, \
                     started_at) VALUES ('e099fc5f-0000-4000-8000-000000000000', 's', \
                     'shell_execute', 'sleep 6', 'completed', 'now')",
                [],
            )
            .expect("a task row");
        connection
            .execute(
                "INSERT INTO scheduled_jobs (id, session_id, kind, spec, prompt, created_at, \
                     next_fire_at) VALUES ('1a2b3c4d-0000-4000-8000-000000000000', 's', 'at', \
                     '2026-10-15T14:02:00Z', 'check the news', 'now', 'now')",
                [],
            )
            .expect("a job row");
        plant_message_of_kind(
            &connection,
            "s",
            "user",
            "[Message from telegram, arrived 2026-10-15 14:00 +00:00]\nhello there",
        );
        plant_message_of_kind(
            &connection,
            "s",
            "user_blocks",
            &serde_json::json!([
                { "type": "turn_context", "text": context_with_report },
                { "type": "text", "text": "typed words" },
            ])
            .to_string(),
        );
        plant_message_of_kind(
            &connection,
            "s",
            "tool_results",
            &serde_json::json!([
                { "type": "tool_result", "tool_use_id": "t", "content": [], "is_error": false },
                { "type": "text", "text": report },
                { "type": "text", "text": "[Message arrived 2026-10-15 14:01 +00:00 while you were working]\nstop" },
            ])
            .to_string(),
        );
        plant_message_of_kind(
            &connection,
            "s",
            "user_blocks",
            &serde_json::json!([
                { "type": "turn_context", "text": "<context>\n[Permission context]\n</context>" },
                { "type": "text", "text": fire },
            ])
            .to_string(),
        );
        plant_message_of_kind(&connection, "s", "user", "plain words");
    }

    crate::Store::open(
        &path,
        &Context::default(),
        meka_base::clock::Clock::system(),
    )
    .await
    .expect("the store migrates on open");

    let mut connection = rusqlite::Connection::open(&path).expect("reopen");
    let rows = |connection: &rusqlite::Connection| -> Vec<(String, serde_json::Value)> {
        let mut statement = connection
            .prepare("SELECT kind, content FROM messages ORDER BY id")
            .expect("prepare");
        statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .expect("query")
            .map(|row| {
                let (kind, content) = row.expect("row");
                let content =
                    serde_json::from_str(&content).unwrap_or(serde_json::Value::String(content));
                (kind, content)
            })
            .collect()
    };
    let converted = rows(&connection);
    assert_eq!(converted[0].0, "user_blocks");
    assert_eq!(
        converted[0].1,
        serde_json::json!([{
            "type": "inbox",
            "source": "telegram",
            "body": "hello there",
            "text": "[Message from telegram, arrived 2026-10-15 14:00 +00:00]\nhello there",
        }])
    );
    assert_eq!(
        converted[1].1,
        serde_json::json!([
            { "type": "turn_context", "text": "<context>\n[Permission context]\nLevel: read.\n\n[Skills]\nnone\n</context>" },
            { "type": "background_report", "task_ids": ["e099fc5f-0000-4000-8000-000000000000"], "text": report },
            { "type": "text", "text": "typed words" },
        ]),
        "the report moves out of the context block, behind it"
    );
    assert_eq!(converted[2].0, "tool_results");
    assert_eq!(
        converted[2].1[1],
        serde_json::json!({ "type": "background_report", "task_ids": ["e099fc5f-0000-4000-8000-000000000000"], "text": report })
    );
    assert_eq!(
        converted[2].1[2],
        serde_json::json!({
            "type": "inbox",
            "body": "stop",
            "text": "[Message arrived 2026-10-15 14:01 +00:00 while you were working]\nstop",
        })
    );
    assert_eq!(
        converted[3].1[1],
        serde_json::json!({
            "type": "scheduled",
            "schedule_id": "1a2b3c4d-0000-4000-8000-000000000000",
            "prompt": "check the news",
            "text": fire,
        })
    );
    assert_eq!(
        converted[4],
        (
            "user_blocks".to_string(),
            serde_json::json!([{"type": "text", "text": "plain words"}])
        ),
        "a person's words are left alone, as the one text block every one is written as"
    );

    let transaction = connection.transaction().expect("transaction");
    inbox_items_fires_and_reports_are_blocks(&transaction).expect("a replay");
    transaction.commit().expect("commit");
    assert_eq!(rows(&connection), converted, "a replay is a no-op");
}

/// A format-10 archive, the one 0.76's development builds wrote, takes the blocks 0.76 gives
/// what Meka relayed, with a task or a job named by the short id the text carried, since an
/// archive has no rows to resolve it against; a replay is a no-op, and the converted archive
/// reads.
#[test]
fn a_format_10_archive_takes_the_relayed_blocks() {
    let mut document = serde_json::json!({
        "format_version": 10,
        "meka_version": "0.76.0",
        "exported_at": "now",
        "root_session_id": "11111111-1111-4111-8111-111111111111",
        "blobs": [],
        "sessions": [{
            "id": "11111111-1111-4111-8111-111111111111",
            "parent_id": null,
            "created_at": "2020-01-01T00:00:00Z",
            "updated_at": "2020-01-01T00:00:00Z",
            "working_directory": "/w",
            "permission": "read",
            "capabilities_json": null,
            "approvals": false,
            "additional_workspace_directories": [],
            "subagent_spec_json": null,
            "profile": "work",
            "stats": {
                "turns": 0,
                "input_tokens": 0,
                "output_tokens": 0,
                "cache_creation_input_tokens": 0,
                "cache_read_input_tokens": 0,
                "redactions": 0,
                "redacted_images": 0,
                "redacted_bytes": 0,
                "turn_position": {"prompt_index": 0, "turn_index": 0},
            },
            "turns": [],
            "events": [{
                "at": "2020-01-01T00:00:00Z",
                "turn_id": null,
                "event": {"Append": {"role": "user", "content": [
                    {"type": "turn_context", "text": "<context>\n[Permission context]\n\n[Background task reporting at now]\n**7f3a1c22** (make) finished after 6s.\n\nok\n</context>"},
                    {"type": "text", "text": "[Message from a client, arrived now]\nhello"},
                ]}},
            }],
            "scratchpad_entries": {},
        }],
    });
    let current = u64::from(crate::export::SESSION_EXPORT_FORMAT_VERSION);
    assert!(bring_archive_forward(&mut document, current));
    let content = &document["sessions"][0]["events"][0]["event"]["Append"]["content"];
    assert_eq!(
        *content,
        serde_json::json!([
            {"type": "turn_context", "text": "<context>\n[Permission context]\n</context>"},
            {"type": "background_report", "task_ids": ["7f3a1c22"], "text": "[Background task reporting at now]\n**7f3a1c22** (make) finished after 6s.\n\nok\n"},
            {"type": "inbox", "source": "a client", "body": "hello", "text": "[Message from a client, arrived now]\nhello"},
        ])
    );
    let once = document.clone();
    document["format_version"] = 10.into();
    assert!(bring_archive_forward(&mut document, current));
    assert_eq!(document, once, "a replay is a no-op");
    let export = crate::export::parse_session_export(once.to_string().as_bytes())
        .expect("a converted archive reads");
    assert!(matches!(
        &export.sessions[0].events[0].event,
        meka_base::conversation::Event::Append(message)
            if matches!(message.content[1], meka_base::conversation::ContentBlock::BackgroundReport { .. })
    ));
}

/// A `repair` row's replacement messages take the blocks the rows they replaced took: an
/// inbox item typed, a report moved out of the context block; the assistant's message and a
/// repair holding nothing are left alone, and a replay changes nothing.
#[tokio::test]
async fn repairs_take_the_relayed_blocks_types_the_replacement_messages() {
    let temp = tempfile::tempdir().expect("tempdir");
    let path = temp.path().join("meka.db");
    let repair = serde_json::json!({"Repair": {"replaced_count": 2, "messages": [
        {"role": "user", "content": [
            {"type": "turn_context", "text": "<context>\n[Permission context]\n\n[Background task reporting at now]\n**7f3a1c22** (make) finished after 6s.\n\nok\n</context>"},
            {"type": "text", "text": "[Message from a client, arrived now]\nhello"},
        ]},
        {"role": "assistant", "content": [
            {"type": "text", "text": "[Message from me, arrived now]\nnot a user message"},
        ]},
    ]}});
    let empty = r#"{"Repair":{"replaced_count":1,"messages":[]}}"#;
    {
        let mut connection = rusqlite::Connection::open(&path).expect("open");
        connection
            .execute_batch(BASELINE_0_42)
            .expect("the baseline builds");
        stopped_before(&mut connection, "repairs_take_the_relayed_blocks");
        plant_session(&connection, "s");
        plant_message_of_kind(&connection, "s", "repair", &repair.to_string());
        plant_message_of_kind(&connection, "s", "repair", empty);
    }

    crate::Store::open(
        &path,
        &Context::default(),
        meka_base::clock::Clock::system(),
    )
    .await
    .expect("the store migrates on open");

    let mut connection = rusqlite::Connection::open(&path).expect("reopen");
    let converted = stored_messages(&connection);
    let event: serde_json::Value = serde_json::from_str(&converted[0].1).expect("json");
    assert_eq!(
        event["Repair"]["messages"][0]["content"],
        serde_json::json!([
            {"type": "turn_context", "text": "<context>\n[Permission context]\n</context>"},
            {"type": "background_report", "task_ids": ["7f3a1c22"], "text": "[Background task reporting at now]\n**7f3a1c22** (make) finished after 6s.\n\nok\n"},
            {"type": "inbox", "source": "a client", "body": "hello", "text": "[Message from a client, arrived now]\nhello"},
        ])
    );
    assert_eq!(
        event["Repair"]["messages"][1], repair["Repair"]["messages"][1],
        "the assistant's message is left alone"
    );
    assert_eq!(converted[1].1, empty);

    let transaction = connection.transaction().expect("transaction");
    repairs_take_the_relayed_blocks(&transaction).expect("a replay");
    transaction.commit().expect("commit");
    assert_eq!(
        stored_messages(&connection),
        converted,
        "a replay is a no-op"
    );
}

/// A report block names the tasks its id lines name and nothing else: an id the block holds
/// for a line is kept in full though the row is gone, one it holds none for resolves to the
/// session's row where there is one and stays short otherwise, a bold line of a task's own
/// output names no task, a report in a repair's messages is read the same, a block already
/// right is left alone, and a replay changes nothing.
#[tokio::test]
async fn background_reports_name_only_their_tasks_reads_the_id_lines() {
    let temp = tempfile::tempdir().expect("tempdir");
    let path = temp.path().join("meka.db");
    let report = "[Background tasks (2) reporting at now]\nYou started these.\n\n---\n\n\
                      **2a843993** (web_search) finished after 9s.\n\n**Sources:**\n- one\n\n\
                      ---\n\n**deadbeef** (make) failed after 1s.\n\n**Top news (today):**\n\
                      **Summary** (one line):\n**cafebabe**: a commit\n";
    let named = serde_json::json!(["2a843993-0000-4000-8000-000000000000", "deadbeef"]);
    let swept = "deadbeef-0000-4000-8000-000000000000";
    let right = serde_json::json!([
        {"type": "turn_context", "text": "<context/>"},
        {"type": "background_report", "task_ids": named, "text": report},
    ])
    .to_string();
    {
        let mut connection = rusqlite::Connection::open(&path).expect("open");
        connection
            .execute_batch(BASELINE_0_42)
            .expect("the baseline builds");
        stopped_before(&mut connection, "background_reports_name_only_their_tasks");
        plant_session(&connection, "s");
        connection
            .execute(
                "INSERT INTO background_tasks (id, session_id, tool, label, status, \
                     started_at) VALUES ('2a843993-0000-4000-8000-000000000000', 's', \
                     'web_search', 'news', 'completed', 'now')",
                [],
            )
            .expect("a task row");
        plant_message_of_kind(
            &connection,
            "s",
            "tool_results",
            &serde_json::json!([
                {"type": "tool_result", "tool_use_id": "t", "content": [], "is_error": false},
                {"type": "background_report", "task_ids": ["2a843993-0000-4000-8000-000000000000", "Sources:", swept, "Top news (today):"], "text": report},
            ])
            .to_string(),
        );
        plant_message_of_kind(&connection, "s", "user_blocks", &right);
        plant_message_of_kind(
            &connection,
            "s",
            "repair",
            &serde_json::json!({"Repair": {"replaced_count": 1, "messages": [
                {"role": "user", "content": [
                    {"type": "background_report", "task_ids": ["Sources:"], "text": report},
                ]},
            ]}})
            .to_string(),
        );
    }

    crate::Store::open(
        &path,
        &Context::default(),
        meka_base::clock::Clock::system(),
    )
    .await
    .expect("the store migrates on open");

    let mut connection = rusqlite::Connection::open(&path).expect("reopen");
    let converted = stored_messages(&connection);
    let results: serde_json::Value = serde_json::from_str(&converted[0].1).expect("json");
    assert_eq!(
        results[1]["task_ids"],
        serde_json::json!(["2a843993-0000-4000-8000-000000000000", swept]),
        "the swept task keeps the full id the block held: {results}"
    );
    assert_eq!(converted[1].1, right, "a block already right is left alone");
    let repair: serde_json::Value = serde_json::from_str(&converted[2].1).expect("json");
    assert_eq!(
        repair["Repair"]["messages"][0]["content"][0]["task_ids"], named,
        "{repair}"
    );

    let transaction = connection.transaction().expect("transaction");
    background_reports_name_only_their_tasks(&transaction).expect("a replay");
    transaction.commit().expect("commit");
    assert_eq!(
        stored_messages(&connection),
        converted,
        "a replay is a no-op"
    );
}

/// A format-10 archive's `Repair` events take the blocks its `Append`s take, and a report in
/// either names only the tasks its id lines name; a replay is a no-op, and the converted
/// archive reads.
#[test]
fn a_format_10_archive_types_its_repairs_and_names_only_the_tasks() {
    let mut document = serde_json::json!({
        "format_version": 10,
        "meka_version": "0.76.0",
        "exported_at": "now",
        "root_session_id": "11111111-1111-4111-8111-111111111111",
        "blobs": [],
        "sessions": [{
            "id": "11111111-1111-4111-8111-111111111111",
            "parent_id": null,
            "created_at": "2020-01-01T00:00:00Z",
            "updated_at": "2020-01-01T00:00:00Z",
            "working_directory": "/w",
            "permission": "read",
            "capabilities_json": null,
            "approvals": false,
            "additional_workspace_directories": [],
            "subagent_spec_json": null,
            "profile": "work",
            "stats": {
                "turns": 0,
                "input_tokens": 0,
                "output_tokens": 0,
                "cache_creation_input_tokens": 0,
                "cache_read_input_tokens": 0,
                "redactions": 0,
                "redacted_images": 0,
                "redacted_bytes": 0,
                "turn_position": {"prompt_index": 0, "turn_index": 0},
            },
            "turns": [],
            "events": [{
                "at": "2020-01-01T00:00:00Z",
                "turn_id": null,
                "event": {"Repair": {"replaced_count": 1, "messages": [
                    {"role": "user", "content": [
                        {"type": "turn_context", "text": "<context>\n[Permission context]\n</context>"},
                        {"type": "text", "text": "[Background task reporting at now]\n**7f3a1c22** (make) finished after 6s.\n\n**Sources:**\n- one\n**Summary** (one line):\n**cafebabe**: a commit\n"},
                    ]},
                ]}},
            }],
            "scratchpad_entries": {},
        }],
    });
    let current = u64::from(crate::export::SESSION_EXPORT_FORMAT_VERSION);
    assert!(bring_archive_forward(&mut document, current));
    let content =
        &document["sessions"][0]["events"][0]["event"]["Repair"]["messages"][0]["content"];
    assert_eq!(
        *content,
        serde_json::json!([
            {"type": "turn_context", "text": "<context>\n[Permission context]\n</context>"},
            {"type": "background_report", "task_ids": ["7f3a1c22"], "text": "[Background task reporting at now]\n**7f3a1c22** (make) finished after 6s.\n\n**Sources:**\n- one\n**Summary** (one line):\n**cafebabe**: a commit\n"},
        ])
    );
    let once = document.clone();
    document["format_version"] = 10.into();
    assert!(bring_archive_forward(&mut document, current));
    assert_eq!(document, once, "a replay is a no-op");
    let export = crate::export::parse_session_export(once.to_string().as_bytes())
        .expect("a converted archive reads");
    assert!(matches!(
        &export.sessions[0].events[0].event,
        meka_base::conversation::Event::Repair { messages, .. }
            if matches!(messages[0].content[1], meka_base::conversation::ContentBlock::BackgroundReport { .. })
    ));
}

/// A 0.76 archive whose events hold no shape older than the current one takes the version
/// stamp and the link 0.87 gives every event, none for an event that copies nothing, and no
/// more.
#[test]
fn a_format_11_archive_takes_only_its_stamp_and_its_links() {
    let mut document = serde_json::json!({
        "format_version": 11,
        "meka_version": "0.76.0",
        "exported_at": "now",
        "root_session_id": "11111111-1111-4111-8111-111111111111",
        "blobs": [],
        "sessions": [{
            "id": "11111111-1111-4111-8111-111111111111",
            "parent_id": null,
            "created_at": "2020-01-01T00:00:00Z",
            "updated_at": "2020-01-01T00:00:00Z",
            "working_directory": "/w",
            "permission": "read",
            "capabilities_json": null,
            "approvals": false,
            "additional_workspace_directories": [],
            "subagent_spec_json": null,
            "profile": "work",
            "stats": {
                "turns": 0,
                "input_tokens": 0,
                "output_tokens": 0,
                "cache_creation_input_tokens": 0,
                "cache_read_input_tokens": 0,
                "redactions": 0,
                "redacted_images": 0,
                "redacted_bytes": 0,
                "turn_position": {"prompt_index": 0, "turn_index": 0},
            },
            "turns": [],
            "events": [{
                "at": "2020-01-01T00:00:00Z",
                "turn_id": null,
                "event": {"Append": {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "hmm", "opaque": {"type": "signed", "signature": "MAC"}},
                    {"type": "text", "text": "answer"},
                ]}},
            }],
            "scratchpad_entries": {},
        }],
    });
    let current = u64::from(crate::export::SESSION_EXPORT_FORMAT_VERSION);
    let mut before = document.clone();
    before["format_version"] = current.into();
    // An event copies none, which an archive before 0.87 does not say, 0.92 records the
    // thinking's text as the part it was, and the session names no tool it called.
    before["sessions"][0]["events"][0]["copy_of"] = serde_json::Value::Null;
    before["sessions"][0]["stats"]["tools_used"] = serde_json::json!([]);
    before["sessions"][0]["events"][0]["event"]["Append"]["content"][0] = serde_json::json!(
        {"type": "thinking", "opaque": {"type": "signed", "signature": "MAC"},
         "parts": [{"kind": "reasoning", "text": "hmm"}]}
    );
    assert!(bring_archive_forward(&mut document, current));
    assert_eq!(
        document, before,
        "nothing else to convert but the version stamp"
    );
    let export = crate::export::parse_session_export(document.to_string().as_bytes())
        .expect("a 0.76 archive reads");
    assert!(matches!(
        &export.sessions[0].events[0].event,
        meka_base::conversation::Event::Append(message)
            if matches!(&message.content[0], meka_base::conversation::ContentBlock::Thinking {
                opaque: Some(meka_base::conversation::OpaqueReasoning::Signed { .. }), ..
            })
    ));
}

/// A 0.77 archive's turns carry every column but the cancel reason, the serving profile and the
/// refusal, which each take `null`, and the level, which a turn no opening names one for takes
/// from its session: a canceled turn comes back canceled by nobody in particular.
#[test]
fn a_format_12_archive_s_turns_take_a_level_and_name_every_key() {
    let mut document = serde_json::json!({
        "format_version": 12,
        "meka_version": "0.77.0",
        "exported_at": "now",
        "root_session_id": "11111111-1111-4111-8111-111111111111",
        "blobs": [],
        "sessions": [{
            "id": "11111111-1111-4111-8111-111111111111",
            "parent_id": null,
            "created_at": "2020-01-01T00:00:00Z",
            "updated_at": "2020-01-01T00:00:00Z",
            "working_directory": "/w",
            "permission": "read",
            "capabilities_json": null,
            "approvals": false,
            "additional_workspace_directories": [],
            "subagent_spec_json": null,
            "profile": "work",
            "stats": {
                "turns": 1,
                "input_tokens": 0,
                "output_tokens": 0,
                "cache_creation_input_tokens": 0,
                "cache_read_input_tokens": 0,
                "redactions": 0,
                "redacted_images": 0,
                "redacted_bytes": 0,
                "turn_position": {"prompt_index": 1, "turn_index": 1},
            },
            "turns": [{
                "id": "22222222-2222-4222-8222-222222222222",
                "source": "client",
                "started_at": "2020-01-01T00:00:00Z",
                "ended_at": "2020-01-01T00:00:01Z",
                "status": "canceled",
                "stop_reason": null,
                "error_type": null,
                "detail": null,
                "usage": {
                    "input_tokens": 0,
                    "output_tokens": 0,
                    "cache_creation_input_tokens": 0,
                    "cache_read_input_tokens": 0,
                },
            }],
            "events": [],
            "scratchpad_entries": {},
        }],
    });
    let current = u64::from(crate::export::SESSION_EXPORT_FORMAT_VERSION);
    let mut before = document.clone();
    before["format_version"] = current.into();
    // With no opening message to read a level from, the turn takes its session's, and the
    // session names no tool it called.
    before["sessions"][0]["turns"][0]["permission"] = "read".into();
    before["sessions"][0]["stats"]["tools_used"] = serde_json::json!([]);
    for key in ["refusal", "cancel_reason", "profile"] {
        before["sessions"][0]["turns"][0][key] = serde_json::Value::Null;
    }
    assert!(bring_archive_forward(&mut document, current));
    assert_eq!(
        document, before,
        "nothing to convert but the version stamp, the turn's level, its keys and the tools"
    );
    let once = document.clone();
    document["format_version"] = 12.into();
    assert!(bring_archive_forward(&mut document, current));
    assert_eq!(document, once, "a replay is a no-op");
    let export = crate::export::parse_session_export(once.to_string().as_bytes())
        .expect("a 0.77 archive reads");
    let turn = &export.sessions[0].turns[0];
    assert_eq!(turn.status.as_deref(), Some("canceled"));
    assert_eq!(turn.cancel_reason, None);
}

/// A format 13 archive's turns carry every column but the serving profile and the refusal,
/// which each take `null`, and the level, which a turn no opening names one for takes from its
/// session: every turn reads as the session's own profile's.
#[test]
fn a_format_13_archive_s_turns_take_a_level_and_name_every_key() {
    let mut document = serde_json::json!({
        "format_version": 13,
        "meka_version": "0.78.0-dev",
        "exported_at": "now",
        "root_session_id": "11111111-1111-4111-8111-111111111111",
        "blobs": [],
        "sessions": [{
            "id": "11111111-1111-4111-8111-111111111111",
            "parent_id": null,
            "created_at": "2020-01-01T00:00:00Z",
            "updated_at": "2020-01-01T00:00:00Z",
            "working_directory": "/w",
            "permission": "read",
            "capabilities_json": null,
            "approvals": false,
            "additional_workspace_directories": [],
            "subagent_spec_json": null,
            "profile": "work",
            "stats": {
                "turns": 1,
                "input_tokens": 0,
                "output_tokens": 0,
                "cache_creation_input_tokens": 0,
                "cache_read_input_tokens": 0,
                "redactions": 0,
                "redacted_images": 0,
                "redacted_bytes": 0,
                "turn_position": {"prompt_index": 1, "turn_index": 1},
            },
            "turns": [{
                "id": "22222222-2222-4222-8222-222222222222",
                "source": "client",
                "started_at": "2020-01-01T00:00:00Z",
                "ended_at": "2020-01-01T00:00:01Z",
                "status": "succeeded",
                "stop_reason": "end_turn",
                "error_type": null,
                "detail": null,
                "cancel_reason": null,
                "usage": {
                    "input_tokens": 0,
                    "output_tokens": 0,
                    "cache_creation_input_tokens": 0,
                    "cache_read_input_tokens": 0,
                },
            }],
            "events": [],
            "scratchpad_entries": {},
        }],
    });
    let current = u64::from(crate::export::SESSION_EXPORT_FORMAT_VERSION);
    let mut before = document.clone();
    before["format_version"] = current.into();
    // With no opening message to read a level from, the turn takes its session's, and the
    // session names no tool it called.
    before["sessions"][0]["turns"][0]["permission"] = "read".into();
    before["sessions"][0]["stats"]["tools_used"] = serde_json::json!([]);
    for key in ["refusal", "profile"] {
        before["sessions"][0]["turns"][0][key] = serde_json::Value::Null;
    }
    assert!(bring_archive_forward(&mut document, current));
    assert_eq!(
        document, before,
        "nothing to convert but the version stamp, the turn's level, its keys and the tools"
    );
    let once = document.clone();
    document["format_version"] = 13.into();
    assert!(bring_archive_forward(&mut document, current));
    assert_eq!(document, once, "a replay is a no-op");
    let export = crate::export::parse_session_export(once.to_string().as_bytes())
        .expect("a format 13 archive reads");
    let turn = &export.sessions[0].turns[0];
    assert_eq!(turn.status.as_deref(), Some("succeeded"));
    assert_eq!(turn.profile, None);
}

/// A boundary from before 0.84 decodes with the commonest record, the row is rewritten once
/// in the shape a 0.84 write produces, a boundary already carrying a record keeps it, and a
/// replay rewrites nothing.
///
/// Through `Store::open` and `load_events`, because the record is required at decode: a row
/// without it would be dropped with a warning and the resume would lose the summary.
#[tokio::test]
async fn a_boundary_from_before_0_84_takes_the_commonest_record() {
    use meka_base::conversation::{CompactionSource, CompactionTrigger, Event};

    let directory = tempfile::tempdir().expect("a directory for the store");
    let path = directory.path().join("meka.db");
    let session = uuid::Uuid::new_v4().to_string();
    let bare = r#"{"CompactBoundary":{"summary":{"role":"user","content":[{"type":"text","text":"s"}]},"replaced_count":2,"loaded_tools_snapshot":[],"checklist_snapshot":{"next_id":1,"items":[]}}}"#;
    let recorded = r#"{"CompactBoundary":{"summary":{"role":"user","content":[{"type":"text","text":"s"}]},"replaced_count":3,"loaded_tools_snapshot":[],"checklist_snapshot":{"next_id":1,"items":[]},"trigger":"manual","source":"summarizer","memories_written":["notes"],"kept_recent":false}}"#;
    {
        let mut connection = rusqlite::Connection::open(&path).expect("open");
        connection
            .execute_batch(BASELINE_0_42)
            .expect("the baseline builds");
        stopped_before(
            &mut connection,
            "compact_boundaries_record_their_compaction",
        );
        plant_session(&connection, &session);
        plant_message_of_kind(&connection, &session, "compact_boundary", bare);
        plant_message_of_kind(&connection, &session, "compact_boundary", recorded);
    }

    let store = crate::Store::open(
        &path,
        &Context::default(),
        meka_base::clock::Clock::system(),
    )
    .await
    .expect("the store migrates on open");
    let events = store
        .load_events(session.parse().expect("a uuid"))
        .await
        .expect("load");
    let records: Vec<_> = events
        .iter()
        .map(|event| match event {
            Event::CompactBoundary { record, .. } => record.clone(),
            other => panic!("every row is a boundary: {other:?}"),
        })
        .collect();
    assert_eq!(records.len(), 2, "{events:?}");
    assert_eq!(records[0].trigger, CompactionTrigger::Reactive);
    assert_eq!(records[0].source, CompactionSource::Checkpoint);
    assert!(records[0].memories_written.is_empty());
    assert!(records[0].kept_recent);
    assert_eq!(records[1].trigger, CompactionTrigger::Manual);
    assert_eq!(records[1].source, CompactionSource::Summarizer);
    assert_eq!(records[1].memories_written, vec!["notes".to_string()]);
    assert!(!records[1].kept_recent);

    let mut connection = rusqlite::Connection::open(&path).expect("reopen");
    let after = stored_messages(&connection);
    assert_eq!(
        after[1].1,
        recorded.replace(
            r#""kept_recent":false}}"#,
            r#""kept_recent":false,"checkpoint":[],"written_summary":""}}"#
        ),
        "a row carrying its record keeps it, and takes only what 0.88 records beside it"
    );
    assert_eq!(
        after[0].1,
        serde_json::to_string(&events[0]).expect("encodes"),
        "the rewritten row is byte for byte what a 0.84 write produces"
    );
    let transaction = connection.transaction().expect("transaction");
    compact_boundaries_record_their_compaction(&transaction).expect("replay");
    transaction.commit().expect("commit");
    assert_eq!(
        stored_messages(&connection),
        after,
        "a replay finds nothing left in the old shape"
    );
}

/// A boundary from before 0.88 takes an empty checkpoint, since it recorded no rounds, a
/// boundary that recorded its rounds keeps them, and a replay rewrites nothing. Through
/// `Store::open` and `load_events`, because the checkpoint is required at decode.
#[tokio::test]
async fn a_boundary_from_before_0_88_records_an_empty_checkpoint() {
    use meka_base::conversation::Event;

    let directory = tempfile::tempdir().expect("a directory for the store");
    let path = directory.path().join("meka.db");
    let session = uuid::Uuid::new_v4().to_string();
    let bare = r#"{"CompactBoundary":{"summary":{"role":"user","content":[{"type":"text","text":"s"}]},"replaced_count":2,"loaded_tools_snapshot":[],"checklist_snapshot":{"next_id":1,"items":[]},"trigger":"manual","source":"checkpoint","memories_written":["notes"],"kept_recent":true}}"#;
    let recorded = r#"{"CompactBoundary":{"summary":{"role":"user","content":[{"type":"text","text":"s"}]},"replaced_count":2,"loaded_tools_snapshot":[],"checklist_snapshot":{"next_id":1,"items":[]},"trigger":"manual","source":"checkpoint","memories_written":[],"kept_recent":true,"checkpoint":[{"role":"assistant","content":[{"type":"text","text":"saving"}]}]}}"#;
    {
        let mut connection = rusqlite::Connection::open(&path).expect("open");
        connection
            .execute_batch(BASELINE_0_42)
            .expect("the baseline builds");
        stopped_before(
            &mut connection,
            "compact_boundaries_record_an_empty_checkpoint",
        );
        plant_session(&connection, &session);
        plant_message_of_kind(&connection, &session, "compact_boundary", bare);
        plant_message_of_kind(&connection, &session, "compact_boundary", recorded);
    }

    let store = crate::Store::open(
        &path,
        &Context::default(),
        meka_base::clock::Clock::system(),
    )
    .await
    .expect("the store migrates on open");
    let events = store
        .load_events(session.parse().expect("a uuid"))
        .await
        .expect("load");
    let rounds: Vec<usize> = events
        .iter()
        .map(|event| match event {
            Event::CompactBoundary { record, .. } => record.checkpoint.len(),
            other => panic!("every row is a boundary: {other:?}"),
        })
        .collect();
    assert_eq!(rounds, vec![0, 1], "{events:?}");

    let mut connection = rusqlite::Connection::open(&path).expect("reopen");
    let after = stored_messages(&connection);
    let checkpoint = |content: &str| {
        serde_json::from_str::<serde_json::Value>(content).expect("json")["CompactBoundary"]
            ["checkpoint"]
            .clone()
    };
    assert_eq!(
        checkpoint(&after[1].1),
        checkpoint(recorded),
        "a recorded checkpoint is untouched"
    );
    assert_eq!(
        after[0].1,
        serde_json::to_string(&events[0]).expect("encodes"),
        "the rewritten row is byte for byte what a 0.88 write produces"
    );
    let transaction = connection.transaction().expect("transaction");
    compact_boundaries_record_an_empty_checkpoint(&transaction).expect("replay");
    transaction.commit().expect("commit");
    assert_eq!(
        stored_messages(&connection),
        after,
        "a replay finds nothing left in the old shape"
    );
}

/// A turn from before 0.88 records the level its opening message told the model; one whose
/// opening told none takes its session's level, and one on a session at a level Meka does not
/// know takes `read`. A turn that recorded its level keeps it, and a replay changes nothing.
/// Through `Store::open` and `load_turns`, because the level is required at read.
#[tokio::test]
async fn a_turn_from_before_0_88_records_the_level_its_opening_told_the_model() {
    let directory = tempfile::tempdir().expect("a directory for the store");
    let path = directory.path().join("meka.db");
    let sessions = [
        ("told", "workspace", Some("unrestricted")),
        ("quiet", "workspace", None),
        ("unknown", "elevated", None),
    ]
    .map(|(name, level, told)| (name, uuid::Uuid::new_v4().to_string(), level, told));
    let turns: Vec<String> = sessions
        .iter()
        .map(|_| uuid::Uuid::new_v4().to_string())
        .collect();
    {
        let mut connection = rusqlite::Connection::open(&path).expect("open");
        connection
            .execute_batch(BASELINE_0_42)
            .expect("the baseline builds");
        stopped_before(&mut connection, "turns_record_their_permission_level");
        for ((_, session, level, told), turn) in sessions.iter().zip(&turns) {
            plant_session(&connection, session);
            connection
                .execute(
                    "UPDATE sessions SET permission = ?1 WHERE id = ?2",
                    rusqlite::params![level, session],
                )
                .expect("the session's level");
            connection
                .execute(
                    "INSERT INTO turns (id, session_id, source, started_at) \
                         VALUES (?1, ?2, 'client', 'now')",
                    rusqlite::params![turn, session],
                )
                .expect("a turn");
            let opening = match told {
                Some(level) => serde_json::json!([
                    {"type": "turn_context", "text": format!(
                        "<context>\n[Permission context]\nLevel: {level}. Approvals: off.\n"
                    )},
                    {"type": "text", "text": "hi"},
                ]),
                None => serde_json::json!([{"type": "text", "text": "hi"}]),
            };
            connection
                .execute(
                    "INSERT INTO messages (session_id, kind, content, created_at, turn_id) \
                         VALUES (?1, 'user_blocks', ?2, 'now', ?3)",
                    rusqlite::params![session, opening.to_string(), turn],
                )
                .expect("the turn's opening");
            // A later message naming another level, the turn's own or one of no turn, is not
            // the turn's opening.
            let later = serde_json::json!([{"type": "turn_context", "text":
                "<context>\n[Permission context]\nLevel: none. Approvals: off.\n"}]);
            connection
                .execute(
                    "INSERT INTO messages (session_id, kind, content, created_at, turn_id) \
                         VALUES (?1, 'user_blocks', ?2, 'now', ?3)",
                    rusqlite::params![session, later.to_string(), told.map(|_| turn.as_str())],
                )
                .expect("a later message");
        }
    }

    let store = crate::Store::open(
        &path,
        &Context::default(),
        meka_base::clock::Clock::system(),
    )
    .await
    .expect("the store migrates on open");
    let mut levels = Vec::new();
    for (_, session, ..) in &sessions {
        let turns = store
            .turn_store()
            .load_turns(session.parse().expect("a uuid"))
            .await
            .expect("load");
        levels.extend(turns.into_iter().map(|turn| turn.permission));
    }
    use meka_base::permission::Permission;
    assert_eq!(levels, vec![
        Permission::Unrestricted,
        Permission::Workspace,
        Permission::Read
    ]);

    let mut connection = rusqlite::Connection::open(&path).expect("reopen");
    let stored = |connection: &rusqlite::Connection| -> Vec<(String, String)> {
        let mut statement = connection
            .prepare("SELECT id, permission FROM turns ORDER BY id")
            .expect("prepare");
        statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .expect("query")
            .collect::<rusqlite::Result<_>>()
            .expect("rows")
    };
    let after = stored(&connection);
    let transaction = connection.transaction().expect("transaction");
    transaction
        .execute("UPDATE sessions SET permission = 'none'", [])
        .expect("move every session's level");
    turns_record_their_permission_level(&transaction).expect("replay");
    transaction.commit().expect("commit");
    assert_eq!(
        stored(&connection),
        after,
        "a turn that records its level keeps it, whatever its session's is now"
    );
}

/// A turn's level is read from its own messages: the copies of older turns a compaction kept
/// under it, ahead of its opening, are passed over, and so is a message of its own that names
/// none, for the first of its own that does.
#[test]
fn a_turn_s_level_is_read_from_its_own_messages_past_the_copies_a_compaction_kept() {
    let mut connection = rusqlite::Connection::open_in_memory().expect("open");
    connection
        .execute_batch(BASELINE_0_42)
        .expect("the baseline builds");
    stopped_before(&mut connection, "turns_record_their_permission_level");
    let session = uuid::Uuid::new_v4().to_string();
    let (earlier, compacted) = (
        uuid::Uuid::new_v4().to_string(),
        uuid::Uuid::new_v4().to_string(),
    );
    plant_session(&connection, &session);
    for turn in [&earlier, &compacted] {
        connection
            .execute(
                "INSERT INTO turns (id, session_id, source, started_at) \
                     VALUES (?1, ?2, 'client', 'now')",
                rusqlite::params![turn, session],
            )
            .expect("a turn");
    }
    let context = |level: &str| {
        serde_json::json!([
            {"type": "turn_context", "text": format!(
                "<context>\n[Permission context]\nLevel: {level}. Approvals: off.\n"
            )},
            {"type": "text", "text": "hi"},
        ])
        .to_string()
    };
    let insert = |turn: &str, content: String, copy_of: Option<i64>| {
        connection
            .execute(
                "INSERT INTO messages (session_id, kind, content, created_at, turn_id, \
                     copy_of) VALUES (?1, 'user_blocks', ?2, 'now', ?3, ?4)",
                rusqlite::params![session, content, turn, copy_of],
            )
            .expect("a message");
        connection.last_insert_rowid()
    };
    let original = insert(&earlier, context("none"), None);
    insert(&compacted, context("none"), Some(original));
    insert(
        &compacted,
        serde_json::json!([{"type": "image", "source": {"type": "blob", "hash": "h"}}]).to_string(),
        None,
    );
    insert(&compacted, context("workspace"), None);
    let transaction = connection.transaction().expect("transaction");
    turns_record_their_permission_level(&transaction).expect("the step runs");
    let level: String = transaction
        .query_row(
            "SELECT permission FROM turns WHERE id = ?1",
            [&compacted],
            |row| row.get(0),
        )
        .expect("the turn's level");
    assert_eq!(level, "workspace");
}

/// A session from before 0.92 names no tool it called, and a replay of the step finds the
/// column it added.
#[tokio::test]
async fn a_session_from_before_0_92_names_no_tool_it_called() {
    let directory = tempfile::tempdir().expect("a directory for the store");
    let path = directory.path().join("meka.db");
    let session = uuid::Uuid::new_v4().to_string();
    {
        let mut connection = rusqlite::Connection::open(&path).expect("open");
        connection
            .execute_batch(BASELINE_0_42)
            .expect("the baseline builds");
        stopped_before(&mut connection, "sessions_record_the_tools_they_used");
        plant_session(&connection, &session);
    }

    let store = crate::Store::open(
        &path,
        &Context::default(),
        meka_base::clock::Clock::system(),
    )
    .await
    .expect("the store migrates on open");
    let stats = store
        .load_session_stats(session.parse().expect("a uuid"))
        .await
        .expect("load");
    assert!(stats.tools_used.is_empty(), "{:?}", stats.tools_used);
    drop(store);

    let mut connection = rusqlite::Connection::open(&path).expect("reopen");
    let transaction = connection.transaction().expect("transaction");
    sessions_record_the_tools_they_used(&transaction).expect("a replay");
    transaction.commit().expect("commit");
}

/// A format 25 archive's counters name no tool, so each session takes none, and one that
/// names some keeps them.
#[test]
fn a_format_25_archive_s_sessions_take_no_tools() {
    let tools = serde_json::json!([{"name": "file_read", "mcp": false}]);
    let mut archive = serde_json::json!({
        "format_version": ARCHIVE_FORMAT_0_92_DEVELOPMENT_2,
        "sessions": [
            {"stats": {"turns": 1}, "events": []},
            {"stats": {"turns": 1, "tools_used": tools.clone()}, "events": []},
        ],
    });
    assert!(bring_archive_forward(
        &mut archive,
        ARCHIVE_FORMAT_0_92_DEVELOPMENT_2 + 1
    ));
    assert_eq!(
        archive["sessions"][0]["stats"]["tools_used"],
        serde_json::json!([])
    );
    assert_eq!(archive["sessions"][1]["stats"]["tools_used"], tools);
}

/// A boundary from before 0.88 records the summary its message holds, up to the first section
/// compaction writes after it; a message without the prefix records none, a boundary that
/// records its summary keeps it, and a replay rewrites nothing. Through `Store::open` and
/// `load_events`, because the summary is required at decode.
#[tokio::test]
async fn a_boundary_from_before_0_88_records_the_summary_its_message_holds() {
    use meka_base::conversation::Event;

    let directory = tempfile::tempdir().expect("a directory for the store");
    let path = directory.path().join("meka.db");
    let session = uuid::Uuid::new_v4().to_string();
    let boundary = |text: &str, written: Option<&str>| {
        let mut event = serde_json::json!({"CompactBoundary": {
            "summary": {"role": "user", "content": [{"type": "text", "text": text}]},
            "replaced_count": 2,
            "loaded_tools_snapshot": [],
            "checklist_snapshot": {"next_id": 1, "items": []},
            "trigger": "manual",
            "source": "checkpoint",
            "memories_written": [],
            "kept_recent": true,
            "checkpoint": [],
        }});
        if let Some(written) = written {
            event["CompactBoundary"]["written_summary"] = written.into();
        }
        event.to_string()
    };
    let composed = "[Conversation summary from session compaction]\n\nWhat was done.\n\n\
                        [Checklist]\n\n1. [ ] more\n\n[Continue the work directly from the \
                        summary above. Do not acknowledge or recap this summary.]";
    {
        let mut connection = rusqlite::Connection::open(&path).expect("open");
        connection
            .execute_batch(BASELINE_0_42)
            .expect("the baseline builds");
        stopped_before(
            &mut connection,
            "compact_boundaries_record_their_written_summary",
        );
        plant_session(&connection, &session);
        for content in [
            boundary(composed, None),
            boundary("a message of another shape", None),
            boundary(composed, Some("as written\n\n[Checklist]")),
        ] {
            plant_message_of_kind(&connection, &session, "compact_boundary", &content);
        }
    }

    let store = crate::Store::open(
        &path,
        &Context::default(),
        meka_base::clock::Clock::system(),
    )
    .await
    .expect("the store migrates on open");
    let events = store
        .load_events(session.parse().expect("a uuid"))
        .await
        .expect("load");
    let written: Vec<&str> = events
        .iter()
        .map(|event| match event {
            Event::CompactBoundary { record, .. } => record.written_summary.as_str(),
            other => panic!("every row is a boundary: {other:?}"),
        })
        .collect();
    assert_eq!(written, vec![
        "What was done.",
        "",
        "as written\n\n[Checklist]"
    ]);

    let mut connection = rusqlite::Connection::open(&path).expect("reopen");
    let after = stored_messages(&connection);
    let transaction = connection.transaction().expect("transaction");
    compact_boundaries_record_their_written_summary(&transaction).expect("replay");
    transaction.commit().expect("commit");
    assert_eq!(
        stored_messages(&connection),
        after,
        "a replay finds nothing left in the old shape"
    );
}

/// A format 20 archive's boundaries record their summary only inside their message, so each
/// takes the summary that message holds, and a replay over the converted archive changes
/// nothing.
#[test]
fn a_format_20_archive_gives_each_boundary_the_summary_its_message_holds() {
    let mut document = serde_json::json!({
        "format_version": 20,
        "sessions": [{
            "id": "11111111-1111-4111-8111-111111111111",
            "permission": "read",
            "turns": [],
            "events": [{
                "at": "2020-01-01T00:00:00Z",
                "turn_id": null,
                "copy_of": null,
                "event": {"CompactBoundary": {
                    "summary": {"role": "user", "content": [{"type": "text", "text":
                        "[Conversation summary from session compaction]\n\nDone so far.\n\n\
                             [Post-compaction context]\n\nnow"}]},
                    "replaced_count": 2,
                    "loaded_tools_snapshot": [],
                    "checklist_snapshot": {"next_id": 1, "items": []},
                    "trigger": "manual",
                    "source": "checkpoint",
                    "memories_written": [],
                    "kept_recent": false,
                    "checkpoint": [],
                }},
            }],
        }],
    });
    let current = u64::from(crate::export::SESSION_EXPORT_FORMAT_VERSION);
    assert!(bring_archive_forward(&mut document, current));
    assert_eq!(
        document["sessions"][0]["events"][0]["event"]["CompactBoundary"]["written_summary"],
        "Done so far."
    );
    // A boundary that records its summary keeps it, whatever its message holds.
    document["sessions"][0]["events"][0]["event"]["CompactBoundary"]["written_summary"] =
        "as written".into();
    let converted = document.clone();
    record_written_summaries_0_88(&mut document);
    assert_eq!(document, converted, "a replay changes nothing");
}

/// A boundary from before 0.93 whose compaction kept an unanswered prompt alone says it kept
/// no recent turns, whether its copy is linked to its row or only says where it was said. One
/// that kept more, a reply alone, or nothing it shows keeps what it says, and so does one whose
/// lone linked copy shares its write with a row no step linked. A replay rewrites nothing.
#[tokio::test]
async fn a_boundary_from_before_0_93_that_kept_a_lone_prompt_kept_no_recent_turn() {
    let directory = tempfile::tempdir().expect("a directory for the store");
    let path = directory.path().join("meka.db");
    let session = uuid::Uuid::new_v4().to_string();
    let boundary = serde_json::json!({"CompactBoundary": {
        "summary": {"role": "user", "content": [{"type": "text", "text": "summary"}]},
        "replaced_count": 2,
        "loaded_tools_snapshot": [],
        "checklist_snapshot": {"next_id": 1, "items": []},
        "trigger": "reactive",
        "source": "checkpoint",
        "memories_written": [],
        "kept_recent": true,
        "checkpoint": [],
        "written_summary": "summary",
    }})
    .to_string();
    let words = r#"[{"type":"text","text":"words"}]"#;
    // Each row's kind, when it was written, and how it is a copy: linked to its row, saying
    // only where it was said, or neither.
    let rows = [
        ("compact_boundary", "t1", None),
        ("user_blocks", "t1", Some("copy_of")),
        ("user_blocks", "t2", None),
        ("compact_boundary", "t3", None),
        ("assistant", "t3", Some("copy_of")),
        ("user_blocks", "t3", Some("copy_of")),
        ("compact_boundary", "t4", None),
        ("assistant", "t4", Some("copy_of")),
        ("compact_boundary", "t5", None),
        ("user_blocks", "t6", None),
        ("compact_boundary", "t7", None),
        ("user_blocks", "t7", Some("copy_of")),
        ("user_blocks", "t7", None),
        ("compact_boundary", "t8", None),
        ("user_blocks", "t9", Some("said_at")),
    ];
    {
        let mut connection = rusqlite::Connection::open(&path).expect("open");
        connection
            .execute_batch(BASELINE_0_42)
            .expect("the baseline builds");
        stopped_before(
            &mut connection,
            "compact_boundaries_count_a_lone_prompt_as_no_recent_turn",
        );
        plant_session(&connection, &session);
        for (kind, written_at, copy) in rows {
            let content = if kind == "compact_boundary" {
                boundary.as_str()
            } else {
                words
            };
            connection
                .execute(
                    "INSERT INTO messages (session_id, kind, content, created_at, copy_of, \
                         said_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    rusqlite::params![
                        session,
                        kind,
                        content,
                        written_at,
                        (copy == Some("copy_of")).then_some(1),
                        (copy == Some("said_at")).then_some("t0"),
                    ],
                )
                .expect("a message to carry forward");
        }
    }

    crate::Store::open(
        &path,
        &Context::default(),
        meka_base::clock::Clock::system(),
    )
    .await
    .expect("the store migrates on open");
    let mut connection = rusqlite::Connection::open(&path).expect("reopen");
    let kept: Vec<serde_json::Value> = stored_messages(&connection)
        .into_iter()
        .filter(|(kind, _)| kind == "compact_boundary")
        .map(|(_, content)| {
            serde_json::from_str::<serde_json::Value>(&content).expect("json")
                ["CompactBoundary"]["kept_recent"]
                .clone()
        })
        .collect();
    assert_eq!(kept, [false, true, true, true, true, false]);

    let after = stored_messages(&connection);
    let transaction = connection.transaction().expect("transaction");
    compact_boundaries_count_a_lone_prompt_as_no_recent_turn(&transaction).expect("replay");
    transaction.commit().expect("commit");
    assert_eq!(
        stored_messages(&connection),
        after,
        "a replay rewrites nothing"
    );
}

/// A format 26 archive's boundary that kept an unanswered prompt alone says it kept no recent
/// turns, its copy linked or saying only where it was said, as the store's step reads it; one
/// that kept a reply too, or whose copy shares its write with a row no step linked, keeps what
/// it says. None is given an answer to whether a person asked for a tail, and a replay changes
/// nothing.
#[test]
fn a_format_26_archive_counts_a_lone_prompt_as_no_recent_turn() {
    let boundary = serde_json::json!({"CompactBoundary": {
        "summary": {"role": "user", "content": [{"type": "text", "text": "summary"}]},
        "replaced_count": 2,
        "loaded_tools_snapshot": [],
        "checklist_snapshot": {"next_id": 1, "items": []},
        "trigger": "reactive",
        "source": "checkpoint",
        "memories_written": [],
        "kept_recent": true,
        "checkpoint": [],
        "written_summary": "summary",
    }});
    let event = |inner: serde_json::Value, at: &str, copy_of: Option<u64>| serde_json::json!({"at": at, "turn_id": null, "copy_of": copy_of, "event": inner});
    let message = |role: &str| {
        serde_json::json!({"Append": {"role": role,
            "content": [{"type": "text", "text": "words"}]}})
    };
    let mut said_alone = event(message("user"), "2020-01-01T00:00:09Z", None);
    said_alone["said_at"] = "2020-01-01T00:00:00Z".into();
    let mut document = serde_json::json!({
        "format_version": 26,
        "sessions": [{
            "id": "11111111-1111-4111-8111-111111111111",
            "permission": "read",
            "turns": [],
            "events": [
                event(boundary.clone(), "2020-01-01T00:00:01Z", None),
                event(message("user"), "2020-01-01T00:00:01Z", Some(0)),
                event(message("user"), "2020-01-01T00:00:02Z", None),
                event(boundary.clone(), "2020-01-01T00:00:03Z", None),
                event(message("assistant"), "2020-01-01T00:00:03Z", Some(1)),
                event(message("user"), "2020-01-01T00:00:03Z", Some(2)),
                event(boundary.clone(), "2020-01-01T00:00:07Z", None),
                event(message("user"), "2020-01-01T00:00:07Z", Some(2)),
                event(message("user"), "2020-01-01T00:00:07Z", None),
                event(boundary, "2020-01-01T00:00:08Z", None),
                said_alone,
            ],
        }],
    });
    let current = u64::from(crate::export::SESSION_EXPORT_FORMAT_VERSION);
    assert!(bring_archive_forward(&mut document, current));
    let kept: Vec<&serde_json::Value> = [0, 3, 6, 9]
        .iter()
        .map(|at: &usize| {
            &document["sessions"][0]["events"][*at]["event"]["CompactBoundary"]["kept_recent"]
        })
        .collect();
    assert_eq!(kept, [false, true, true, false]);
    assert!(
        document["sessions"][0]["events"][0]["event"]["CompactBoundary"]
            .get("person_keeps_recent")
            .is_none(),
        "no answer is invented for a boundary that records none: {document}"
    );
    let converted = document.clone();
    count_lone_prompts_in_archive_0_93(&mut document);
    assert_eq!(document, converted, "a replay changes nothing");
}

/// A turn and a failed compaction from before 0.95 that recorded a spent login in the shell's
/// words take the refusal it names, for an account whose name holds a quote and a backtick
/// too, and read back as that refusal. A sentence naming two accounts, and any other, stays as
/// it was. A replay rewrites nothing.
#[tokio::test]
async fn a_failure_from_before_0_95_on_a_spent_login_records_its_refusal() {
    use meka_base::error::{RecordedFailure, RecordedRefusal};
    let directory = tempfile::tempdir().expect("a directory for the store");
    let path = directory.path().join("meka.db");
    let session = uuid::Uuid::new_v4();
    let spent = |account: &str| {
        format!("account '{account}' must sign in again; run `meka account login {account}`")
    };
    let odd = "it's `odd`";
    let mismatched = "account 'sub' must sign in again; run `meka account login other`";
    let provider = "the provider rejected or failed this turn";
    let details = [
        spent("sub"),
        spent(odd),
        mismatched.to_string(),
        provider.to_string(),
    ];
    {
        let mut connection = rusqlite::Connection::open(&path).expect("open");
        connection
            .execute_batch(BASELINE_0_42)
            .expect("the baseline builds");
        stopped_before(&mut connection, "failures_keep_their_refusal_typed");
        plant_session(&connection, &session.to_string());
        for (at, detail) in details.iter().enumerate() {
            connection
                .execute(
                    "INSERT INTO turns (id, session_id, source, started_at, ended_at, status, \
                         error_type, detail, permission) \
                         VALUES (?1, ?2, 'client', ?3, ?3, 'failed', 'invalid-body', ?4, 'read')",
                    rusqlite::params![
                        uuid::Uuid::new_v4().to_string(),
                        session.to_string(),
                        format!("2020-01-01T00:00:0{at}Z"),
                        detail,
                    ],
                )
                .expect("a turn to carry forward");
        }
        for error in [spent("sub").as_str(), provider] {
            let event = serde_json::json!({"CompactionFailed": {
                "trigger": "manual",
                "memories_written": [],
                "error": error,
            }});
            connection
                .execute(
                    "INSERT INTO messages (session_id, kind, content, created_at) \
                         VALUES (?1, 'compaction_failed', ?2, 'then')",
                    rusqlite::params![session.to_string(), event.to_string()],
                )
                .expect("a failed compaction to carry forward");
        }
    }

    let store = crate::Store::open(
        &path,
        &Context::default(),
        meka_base::clock::Clock::system(),
    )
    .await
    .expect("the store migrates on open");
    let refusal = |account: &str| {
        RecordedFailure::Refusal(RecordedRefusal::AccountLoginSpent {
            account: account.to_string(),
        })
    };
    let failures: Vec<Option<RecordedFailure>> = store
        .turn_store()
        .load_turns(session)
        .await
        .expect("turns")
        .into_iter()
        .map(|turn| turn.error.map(|error| error.failure))
        .collect();
    assert_eq!(failures, [
        Some(refusal("sub")),
        Some(refusal(odd)),
        Some(RecordedFailure::Sentence(mismatched.to_string())),
        Some(RecordedFailure::Sentence(provider.to_string())),
    ]);
    let compactions: Vec<Option<RecordedFailure>> = store
        .load_events(session)
        .await
        .expect("events")
        .into_iter()
        .filter_map(|event| match event {
            meka_base::conversation::Event::CompactionFailed(failure) => Some(failure.error),
            _ => None,
        })
        .collect();
    assert_eq!(compactions, [
        Some(refusal("sub")),
        Some(RecordedFailure::Sentence(provider.to_string())),
    ]);
    drop(store);

    let mut connection = rusqlite::Connection::open(&path).expect("reopen");
    let columns = |connection: &rusqlite::Connection| -> Vec<(Option<String>, Option<String>)> {
        connection
            .prepare("SELECT detail, refusal FROM turns ORDER BY started_at")
            .expect("prepare")
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .expect("query")
            .collect::<rusqlite::Result<_>>()
            .expect("rows")
    };
    assert_eq!(
        columns(&connection)[0],
        (
            None,
            Some(r#"{"refusal":"account_login_spent","account":"sub"}"#.to_string())
        ),
        "the sentence goes where the refusal comes"
    );
    let after = (columns(&connection), stored_messages(&connection));
    let transaction = connection.transaction().expect("transaction");
    failures_keep_their_refusal_typed(&transaction).expect("replay");
    transaction.commit().expect("commit");
    assert_eq!(
        (columns(&connection), stored_messages(&connection)),
        after,
        "a replay rewrites nothing"
    );
}

/// A format 28 archive's turn and failed compaction that recorded a spent login in the shell's
/// words take the refusal it names, in the shape an import reads; another sentence stays as it
/// was, and a replay changes nothing.
#[test]
fn a_format_28_archive_records_a_spent_login_as_its_refusal() {
    use meka_base::error::{RecordedFailure, RecordedRefusal};
    let spent = "account 'sub' must sign in again; run `meka account login sub`";
    let provider = "the provider rejected or failed this turn";
    let turn = |id: &str, detail: &str| {
        serde_json::json!({
            "id": id, "source": "client", "started_at": "2020-01-01T00:00:00Z",
            "ended_at": "2020-01-01T00:00:01Z", "status": "failed", "stop_reason": null,
            "error_type": "invalid-body", "detail": detail, "cancel_reason": null,
            "profile": null, "permission": "read",
            "usage": {"input_tokens": 0, "output_tokens": 0,
                      "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0},
        })
    };
    let failed = |error: &str| {
        serde_json::json!({
            "at": "2020-01-01T00:00:01Z", "turn_id": null, "copy_of": null,
            "event": {"CompactionFailed": {
                "trigger": "manual", "memories_written": [], "error": error,
            }},
        })
    };
    let mut document = serde_json::json!({
        "format_version": 28,
        "sessions": [{
            "id": "11111111-1111-4111-8111-111111111111",
            "permission": "read",
            "turns": [
                turn("22222222-2222-4222-8222-222222222222", spent),
                turn("33333333-3333-4333-8333-333333333333", provider),
            ],
            "events": [failed(spent), failed(provider)],
        }],
    });
    let current = u64::from(crate::export::SESSION_EXPORT_FORMAT_VERSION);
    assert!(bring_archive_forward(&mut document, current));
    let session = &document["sessions"][0];
    let refusal = RecordedRefusal::AccountLoginSpent {
        account: "sub".to_string(),
    };
    let turns: Vec<crate::export::ExportedTurn> =
        serde_json::from_value(session["turns"].clone()).expect("the turns an import reads");
    let recorded: Vec<(Option<String>, Option<RecordedRefusal>)> = turns
        .into_iter()
        .map(|turn| (turn.detail, turn.refusal))
        .collect();
    assert_eq!(recorded, [
        (None, Some(refusal.clone())),
        (Some(provider.to_string()), None),
    ]);
    let compactions: Vec<Option<RecordedFailure>> = session["events"]
        .as_array()
        .expect("events")
        .iter()
        .map(
            |event| match serde_json::from_value(event["event"].clone()).expect("an event") {
                meka_base::conversation::Event::CompactionFailed(failure) => failure.error,
                other => panic!("every event is a failed compaction: {other:?}"),
            },
        )
        .collect();
    assert_eq!(compactions, [
        Some(RecordedFailure::Refusal(refusal)),
        Some(RecordedFailure::Sentence(provider.to_string())),
    ]);
    let converted = document.clone();
    type_spent_logins_in_archive_0_95(&mut document);
    assert_eq!(document, converted, "a replay changes nothing");
}

/// A format 29 archive names a fire's schedule `job_id`, the one way it differs from 30: the
/// import door reads it with `schedule_id`, in an appended message and in a repair's alike,
/// and a replay changes nothing.
#[tokio::test]
async fn a_format_29_archive_names_a_fire_s_schedule_by_schedule_id() {
    use meka_base::conversation::{ContentBlock, Event, Message, Role};

    use crate::export::{
        SESSION_EXPORT_FORMAT_VERSION, build_session_export, parse_session_export,
    };
    fn as_format_29(value: &mut serde_json::Value) {
        match value {
            serde_json::Value::Object(object) => {
                if let Some(id) = object.remove("schedule_id") {
                    object.insert("job_id".to_string(), id);
                }
                object.values_mut().for_each(as_format_29);
            }
            serde_json::Value::Array(items) => items.iter_mut().for_each(as_format_29),
            _ => {}
        }
    }
    let store = crate::Store::for_test().await;
    let session = store
        .create_session(None, "p".to_string())
        .await
        .expect("a session");
    let fire = ContentBlock::Scheduled {
        schedule_id: "1a2b3c4d-0000-4000-8000-000000000000".to_string(),
        prompt: "check the news".to_string(),
        text: "[Schedule 1a2b3c4d fired now]\n\ncheck the news".to_string(),
    };
    let message = Message {
        role: Role::User,
        content: vec![fire.clone()],
        provider_fields: None,
    };
    for event in [Event::Append(message.clone()), Event::Repair {
        replaced_count: 1,
        messages: vec![message],
    }] {
        store
            .save_event(session, &event, None)
            .await
            .expect("an event");
    }
    let export = build_session_export(&store, session)
        .await
        .expect("an export");
    let mut document = serde_json::to_value(&export).expect("json");
    document["format_version"] = 29.into();
    as_format_29(&mut document);
    assert!(document.to_string().contains("\"job_id\""), "{document}");

    let read =
        parse_session_export(document.to_string().as_bytes()).expect("a format 29 archive reads");
    assert_eq!(read.format_version, SESSION_EXPORT_FORMAT_VERSION);
    let blocks: Vec<&ContentBlock> = read.sessions[0]
        .events
        .iter()
        .flat_map(|exported| match &exported.event {
            Event::Append(message) => message.content.iter().collect::<Vec<_>>(),
            Event::Repair { messages, .. } => messages
                .iter()
                .flat_map(|message| message.content.iter())
                .collect(),
            _ => Vec::new(),
        })
        .collect();
    assert_eq!(blocks, [&fire, &fire]);

    let current = u64::from(SESSION_EXPORT_FORMAT_VERSION);
    assert!(bring_archive_forward(&mut document, current));
    let once = document.clone();
    document["format_version"] = 29.into();
    assert!(bring_archive_forward(&mut document, current));
    assert_eq!(document, once, "a replay changes nothing");
}

/// A fire an archive from before 0.76 carried as text is typed by the 0.76 conversion and then
/// names its schedule `schedule_id`, as a block of a later archive does, and the archive reads.
#[test]
fn a_fire_typed_from_an_old_archive_s_text_names_its_schedule_by_schedule_id() {
    let fire = "[Scheduled job 1a2b3c4d fired 2026-10-15 14:02 +00:00]\n\ncheck the news";
    let mut document = serde_json::json!({
        "format_version": 10,
        "meka_version": "0.76.0",
        "exported_at": "now",
        "root_session_id": "11111111-1111-4111-8111-111111111111",
        "blobs": [],
        "sessions": [{
            "id": "11111111-1111-4111-8111-111111111111",
            "parent_id": null,
            "created_at": "2020-01-01T00:00:00Z",
            "updated_at": "2020-01-01T00:00:00Z",
            "working_directory": "/w",
            "permission": "read",
            "capabilities_json": null,
            "approvals": false,
            "additional_workspace_directories": [],
            "subagent_spec_json": null,
            "profile": "work",
            "stats": {
                "turns": 0,
                "input_tokens": 0,
                "output_tokens": 0,
                "cache_creation_input_tokens": 0,
                "cache_read_input_tokens": 0,
                "redactions": 0,
                "redacted_images": 0,
                "redacted_bytes": 0,
                "turn_position": {"prompt_index": 0, "turn_index": 0},
            },
            "turns": [],
            "events": [{
                "at": "2020-01-01T00:00:00Z",
                "turn_id": null,
                "event": {"Append": {"role": "user", "content": [
                    {"type": "text", "text": fire},
                ]}},
            }],
            "scratchpad_entries": {},
        }],
    });
    let current = u64::from(crate::export::SESSION_EXPORT_FORMAT_VERSION);
    assert!(bring_archive_forward(&mut document, current));
    assert_eq!(
        document["sessions"][0]["events"][0]["event"]["Append"]["content"],
        serde_json::json!([{
            "type": "scheduled",
            "schedule_id": "1a2b3c4d",
            "prompt": "check the news",
            "text": fire,
        }])
    );
    let export = crate::export::parse_session_export(document.to_string().as_bytes())
        .expect("a converted archive reads");
    assert!(matches!(
        &export.sessions[0].events[0].event,
        meka_base::conversation::Event::Append(message)
            if matches!(
                &message.content[0],
                meka_base::conversation::ContentBlock::Scheduled { schedule_id, .. }
                    if schedule_id == "1a2b3c4d"
            )
    ));
}

/// A format 19 archive's turns record no level, so each takes the one its opening event told
/// the model, else its session's, and a replay over the converted archive changes nothing. A
/// copy a compaction kept under a turn, and a message of results, are not its opening.
#[test]
fn a_format_19_archive_gives_each_turn_the_level_its_opening_told() {
    let session = "11111111-1111-4111-8111-111111111111";
    let told = "22222222-2222-4222-8222-222222222222";
    let quiet = "33333333-3333-4333-8333-333333333333";
    let kept = "44444444-4444-4444-8444-444444444444";
    let turn = |id: &str| {
        serde_json::json!({
            "id": id, "source": "client", "started_at": "2020-01-01T00:00:00Z",
            "ended_at": null, "status": null, "stop_reason": null, "error_type": null,
            "detail": null, "cancel_reason": null, "profile": null,
            "usage": {"input_tokens": 0, "output_tokens": 0,
                      "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0},
        })
    };
    let mut document = serde_json::json!({
        "format_version": 19,
        "sessions": [{
            "id": session,
            "permission": "unrestricted",
            "turns": [turn(told), turn(quiet), turn(kept)],
            "events": [{
                "at": "2020-01-01T00:00:00Z",
                "turn_id": told,
                "copy_of": null,
                "event": {"Append": {"role": "user", "content": [
                    {"type": "turn_context",
                     "text": "<context>\n[Permission context]\nLevel: workspace.\n"},
                    {"type": "text", "text": "hi"},
                ]}},
            }, {
                // Not a user message, which is all the store's step reads a level from.
                "at": "2020-01-01T00:00:01Z",
                "turn_id": quiet,
                "copy_of": null,
                "event": {"Append": {"role": "assistant", "content": [
                    {"type": "turn_context",
                     "text": "<context>\n[Permission context]\nLevel: none.\n"},
                ]}},
            }, {
                // Results, which the store keeps as rows of their own.
                "at": "2020-01-01T00:00:02Z",
                "turn_id": quiet,
                "copy_of": null,
                "event": {"Append": {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "t", "content": [], "is_error": false},
                    {"type": "turn_context",
                     "text": "<context>\n[Permission context]\nLevel: none.\n"},
                ]}},
            }, {
                // The first turn's opening, kept by the compaction that opened the third.
                "at": "2020-01-01T00:00:03Z",
                "turn_id": kept,
                "copy_of": 0,
                "event": {"Append": {"role": "user", "content": [
                    {"type": "turn_context",
                     "text": "<context>\n[Permission context]\nLevel: workspace.\n"},
                    {"type": "text", "text": "hi"},
                ]}},
            }, {
                "at": "2020-01-01T00:00:04Z",
                "turn_id": kept,
                "copy_of": null,
                "event": {"Append": {"role": "user", "content": [
                    {"type": "turn_context",
                     "text": "<context>\n[Permission context]\nLevel: read.\n"},
                    {"type": "text", "text": "again"},
                ]}},
            }],
        }],
    });
    let current = u64::from(crate::export::SESSION_EXPORT_FORMAT_VERSION);
    assert!(bring_archive_forward(&mut document, current));
    let levels: Vec<&str> = document["sessions"][0]["turns"]
        .as_array()
        .expect("turns")
        .iter()
        .map(|turn| turn["permission"].as_str().expect("a level"))
        .collect();
    assert_eq!(levels, vec!["workspace", "unrestricted", "read"]);
    // A turn that records its level keeps it, whatever its opening told the model.
    document["sessions"][0]["turns"][0]["permission"] = "none".into();
    let converted = document.clone();
    record_turn_levels_0_88(&mut document);
    assert_eq!(document, converted, "a replay changes nothing");
}

/// A format 15 archive's boundaries record nothing about their compaction, so each takes the
/// commonest record on the way in, and a replay over the converted archive is a no-op.
#[test]
fn a_format_15_archive_takes_the_record_its_boundaries_never_wrote() {
    let mut document = serde_json::json!({
        "format_version": 15,
        "meka_version": "0.83.0",
        "exported_at": "now",
        "root_session_id": "11111111-1111-4111-8111-111111111111",
        "blobs": [],
        "sessions": [{
            "id": "11111111-1111-4111-8111-111111111111",
            "parent_id": null,
            "created_at": "2020-01-01T00:00:00Z",
            "updated_at": "2020-01-01T00:00:00Z",
            "working_directory": "/w",
            "permission": "read",
            "capabilities_json": null,
            "approvals": false,
            "additional_workspace_directories": [],
            "subagent_spec_json": null,
            "profile": "work",
            "project": "",
            "stats": {
                "turns": 1,
                "input_tokens": 0,
                "output_tokens": 0,
                "cache_creation_input_tokens": 0,
                "cache_read_input_tokens": 0,
                "redactions": 0,
                "redacted_images": 0,
                "redacted_bytes": 0,
                "turn_position": {"prompt_index": 1, "turn_index": 1},
            },
            "turns": [],
            "events": [{
                "at": "2020-01-01T00:00:00Z",
                "event": {"CompactBoundary": {
                    "summary": {"role": "user", "content": [{"type": "text", "text": "s"}]},
                    "replaced_count": 2,
                    "loaded_tools_snapshot": [],
                    "checklist_snapshot": {"next_id": 1, "items": []},
                }},
                "turn_id": null,
            }],
            "scratchpad_entries": {},
        }],
    });
    let current = u64::from(crate::export::SESSION_EXPORT_FORMAT_VERSION);
    assert!(bring_archive_forward(&mut document, current));
    let boundary = &document["sessions"][0]["events"][0]["event"]["CompactBoundary"];
    assert_eq!(boundary["trigger"], "reactive");
    assert_eq!(boundary["source"], "checkpoint");
    assert_eq!(boundary["memories_written"], serde_json::json!([]));
    assert_eq!(boundary["kept_recent"], true);
    assert_eq!(boundary["checkpoint"], serde_json::json!([]));
    let export = crate::export::parse_session_export(document.to_string().as_bytes())
        .expect("a format 15 archive reads");
    assert_eq!(export.sessions[0].events.len(), 1);

    let once = document.clone();
    document["format_version"] = 15.into();
    assert!(bring_archive_forward(&mut document, current));
    assert_eq!(
        document, once,
        "a replay over a converted archive is a no-op"
    );
}

/// A format 16 archive is today's shape less an event it never wrote, so it imports as it
/// is, under the current version.
#[test]
fn a_format_16_archive_imports_as_it_is() {
    let mut document = serde_json::json!({
        "format_version": 16,
        "meka_version": "0.85.0",
        "exported_at": "now",
        "root_session_id": "11111111-1111-4111-8111-111111111111",
        "blobs": [],
        "sessions": [{
            "id": "11111111-1111-4111-8111-111111111111",
            "parent_id": null,
            "created_at": "2020-01-01T00:00:00Z",
            "updated_at": "2020-01-01T00:00:00Z",
            "working_directory": "/w",
            "permission": "read",
            "capabilities_json": null,
            "approvals": false,
            "additional_workspace_directories": [],
            "subagent_spec_json": null,
            "profile": "work",
            "project": "",
            "stats": {
                "turns": 1,
                "input_tokens": 0,
                "output_tokens": 0,
                "cache_creation_input_tokens": 0,
                "cache_read_input_tokens": 0,
                "redactions": 0,
                "redacted_images": 0,
                "redacted_bytes": 0,
                "turn_position": {"prompt_index": 1, "turn_index": 1},
            },
            "turns": [],
            "events": [{
                "at": "2020-01-01T00:00:00Z",
                "event": {"Repair": {"replaced_count": 1, "messages": []}},
                "turn_id": null,
            }],
            "scratchpad_entries": {},
        }],
    });
    let mut before = document["sessions"].clone();
    // An event copies none, which an archive before 0.87 does not say, and the session names
    // no tool it called.
    before[0]["events"][0]["copy_of"] = serde_json::Value::Null;
    before[0]["stats"]["tools_used"] = serde_json::json!([]);
    let current = u64::from(crate::export::SESSION_EXPORT_FORMAT_VERSION);
    assert!(bring_archive_forward(&mut document, current));
    assert_eq!(document["sessions"], before, "nothing to convert");
    assert_eq!(document["format_version"], current);
    let export = crate::export::parse_session_export(document.to_string().as_bytes())
        .expect("a format 16 archive reads");
    assert_eq!(export.sessions[0].events.len(), 1);
}

/// A format 17 archive's sealed reasoning names no endpoint, and the archive cannot say which
/// one sealed it, so it comes forward naming none and is sent nowhere.
/// A 0.86 archive says nothing of which events are copies a compaction kept, so they are
/// found as a store's are, the messages written with their boundary at its time and turn, and
/// each linked to the event before the boundary that holds what it holds.
#[test]
fn a_format_17_archive_s_kept_copies_are_linked() {
    let message = |role: &str, text: &str, at: &str| {
        serde_json::json!({
            "at": at,
            "turn_id": null,
            "event": {"Append": {"role": role, "content": [{"type": "text", "text": text}]}},
        })
    };
    let mut document = serde_json::json!({
        "format_version": 17,
        "sessions": [{
            "events": [
                message("user", "first", "t1"),
                message("assistant", "one", "t2"),
                {
                    "at": "t3",
                    "turn_id": null,
                    "event": {"CompactBoundary": {"kept_recent": true}},
                },
                message("assistant", "one", "t3"),
                message("user", "next", "t4"),
            ],
        }],
    });
    let current = u64::from(crate::export::SESSION_EXPORT_FORMAT_VERSION);
    assert!(bring_archive_forward(&mut document, current));
    let links: Vec<&serde_json::Value> = document["sessions"][0]["events"]
        .as_array()
        .expect("events")
        .iter()
        .map(|event| &event["copy_of"])
        .collect();
    let none = serde_json::Value::Null;
    assert_eq!(links, [&none, &none, &none, &serde_json::json!(1), &none]);
}

/// A 0.86 archive's sealed reasoning names no endpoint, since the archive does not say which
/// sealed it, and so is sent nowhere.
#[test]
fn a_format_17_archive_s_sealed_reasoning_names_no_endpoint() {
    let mut document = serde_json::json!({
        "format_version": 17,
        "meka_version": "0.86.0",
        "exported_at": "now",
        "root_session_id": "11111111-1111-4111-8111-111111111111",
        "blobs": [],
        "sessions": [{
            "id": "11111111-1111-4111-8111-111111111111",
            "parent_id": null,
            "created_at": "2020-01-01T00:00:00Z",
            "updated_at": "2020-01-01T00:00:00Z",
            "working_directory": "/w",
            "permission": "read",
            "capabilities_json": null,
            "approvals": false,
            "additional_workspace_directories": [],
            "subagent_spec_json": null,
            "profile": "work",
            "project": "",
            "stats": {
                "turns": 1,
                "input_tokens": 0,
                "output_tokens": 0,
                "cache_creation_input_tokens": 0,
                "cache_read_input_tokens": 0,
                "redactions": 0,
                "redacted_images": 0,
                "redacted_bytes": 0,
                "turn_position": {"prompt_index": 1, "turn_index": 1},
            },
            "turns": [],
            "events": [{
                "at": "2020-01-01T00:00:00Z",
                "event": {"Append": {"role": "assistant", "content": [{
                    "type": "thinking",
                    "thinking": "s",
                    "opaque": {"type": "sealed", "encrypted_content": "E", "id": "rs_1"},
                }]}},
                "turn_id": null,
            }],
            "scratchpad_entries": {},
        }],
    });
    let current = u64::from(crate::export::SESSION_EXPORT_FORMAT_VERSION);
    assert!(bring_archive_forward(&mut document, current));
    let opaque = &document["sessions"][0]["events"][0]["event"]["Append"]["content"][0]["opaque"];
    assert!(
        opaque["origin"].is_null() && opaque.get("origin").is_some(),
        "{opaque}"
    );
    let export = crate::export::parse_session_export(document.to_string().as_bytes())
        .expect("a format 17 archive reads");
    assert_eq!(export.sessions[0].events.len(), 1);
}

/// A row written before the memory columns loads by its priority, since priority 0 was the
/// inline band, and is verified as of its creation; the other three columns take their
/// empty defaults. A replay leaves a row the user has since moved alone, so the conversion is
/// tied to the column being added rather than to the step running.
#[test]
fn memories_written_before_load_take_it_from_their_priority() {
    let mut connection = rusqlite::Connection::open_in_memory().expect("open");
    let to_head = plan(&connection).expect("plan");
    apply(&mut connection, to_head, &Context::default()).expect("apply");
    // The shape the step converts from: the five columns gone and the version one short.
    connection
        .execute_batch(
            "ALTER TABLE schedules RENAME TO scheduled_jobs;
                 ALTER TABLE memories DROP COLUMN load;
                 ALTER TABLE memories DROP COLUMN reference_list;
                 ALTER TABLE memories DROP COLUMN source;
                 ALTER TABLE memories DROP COLUMN verified_at;
                 ALTER TABLE memories DROP COLUMN expires_at;",
        )
        .expect("the shape before the step");
    // Stamped at the step itself rather than one short of head, so the steps after it run
    // over the shape it leaves, as they do on a real upgrade from that release.
    let step = MIGRATIONS
        .iter()
        .position(|migration| {
            migration.name == "memories_carry_load_references_source_verification_and_expiry"
        })
        .expect("the step is in the ledger");
    connection
        .execute_batch(&format!("PRAGMA user_version = {step};"))
        .expect("stamped at the step");
    connection
        .execute_batch(
            "INSERT INTO memories (name, description, priority, created_at, updated_at)
                 VALUES ('rule', 'always', 0, '2024-01-01T00:00:00+00:00',
                         '2024-06-01T00:00:00+00:00'),
                        ('note', 'sometimes', 5, '2024-02-01T00:00:00+00:00',
                         '2024-06-01T00:00:00+00:00');",
        )
        .expect("two rows an older Meka wrote");

    let pending = plan(&connection).expect("plan");
    assert_eq!(pending.from as usize, step);
    apply(&mut connection, pending, &Context::default()).expect("the step runs");

    let row = |connection: &rusqlite::Connection,
               name: &str|
     -> (String, String, String, String, Option<String>) {
        connection
            .query_row(
                "SELECT load, reference_list, source, verified_at, expires_at
                     FROM memories WHERE name = ?1",
                [name],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .expect("the row")
    };
    assert_eq!(
        row(&connection, "rule"),
        (
            "inline".to_string(),
            "[]".to_string(),
            String::new(),
            "2024-01-01T00:00:00+00:00".to_string(),
            None
        )
    );
    assert_eq!(
        row(&connection, "note"),
        (
            "index".to_string(),
            "[]".to_string(),
            String::new(),
            "2024-02-01T00:00:00+00:00".to_string(),
            None
        )
    );

    // The user moves the rule out of the band and verifies the note; a replay changes neither.
    connection
        .execute_batch(
            "UPDATE memories SET load = 'index' WHERE name = 'rule';
                 UPDATE memories SET verified_at = '2025-01-01T00:00:00+00:00' WHERE name = 'note';",
        )
        .expect("moved by hand");
    let before = (row(&connection, "rule"), row(&connection, "note"));
    let transaction = connection.transaction().expect("transaction");
    memories_carry_load_references_source_verification_and_expiry(&transaction).expect("a replay");
    transaction.commit().expect("commit");
    assert_eq!(
        (row(&connection, "rule"), row(&connection, "note")),
        before,
        "a replay is a no-op"
    );
}

/// A store at head holding three sealed blocks that name no endpoint, as a build before 0.87
/// wrote them: one on a session served by a ChatGPT profile, one in a turn a ChatGPT profile
/// served on a session that runs elsewhere, and one nothing says was ChatGPT's. Stamped one
/// step short of naming them.
fn store_with_unnamed_sealed_reasoning() -> rusqlite::Connection {
    let mut connection = rusqlite::Connection::open_in_memory().expect("open");
    let to_head = plan(&connection).expect("plan");
    apply(&mut connection, to_head, &Context::default()).expect("apply");
    let sealed = |id: &str| {
        format!(
            r#"[{{"type":"thinking","thinking":"s","opaque":{{"type":"sealed","encrypted_content":"E","id":"{id}"}}}}]"#
        )
    };
    connection
        .execute_batch(&format!(
            "INSERT INTO sessions (id, created_at, updated_at, profile) VALUES
                     ('chatgpt', 'now', 'now', 'gpt'),
                     ('elsewhere', 'now', 'now', 'local');
                 INSERT INTO turns (id, session_id, source, started_at, profile) VALUES
                     ('served', 'elsewhere', 'client', 'now', 'gpt');
                 INSERT INTO messages (session_id, kind, content, created_at, turn_id) VALUES
                     ('chatgpt', 'assistant', '{own}', 'now', NULL),
                     ('elsewhere', 'assistant', '{served}', 'now', 'served'),
                     ('elsewhere', 'assistant', '{unknown}', 'now', NULL);
                 PRAGMA user_version = {short};",
            own = sealed("rs_own"),
            served = sealed("rs_served"),
            unknown = sealed("rs_unknown"),
            short = position_of("sealed_reasoning_names_its_endpoint"),
        ))
        .expect("the shape before the step");
    connection
}

/// The origin each sealed block in `connection` names, by its reasoning id.
fn sealed_origins(connection: &rusqlite::Connection) -> Vec<(String, serde_json::Value)> {
    let mut statement = connection
        .prepare("SELECT content FROM messages ORDER BY id")
        .expect("prepare");
    statement
        .query_map([], |row| row.get::<_, String>(0))
        .expect("query")
        .map(|content| {
            let value: serde_json::Value =
                serde_json::from_str(&content.expect("row")).expect("json");
            let opaque = &value[0]["opaque"];
            (
                opaque["id"].as_str().expect("id").to_string(),
                opaque.get("origin").cloned().unwrap_or_default(),
            )
        })
        .collect()
}

/// A block a ChatGPT profile's turn sealed names ChatGPT's endpoint, whether the session or the
/// turn records the profile, and one nothing ties to ChatGPT names none, which sends it
/// nowhere. A replay finds every block named and leaves it.
#[test]
fn sealed_reasoning_names_the_endpoint_its_profile_reached() {
    let mut connection = store_with_unnamed_sealed_reasoning();
    let context = Context::default()
        .sealing_chatgpt_reasoning_at(vec![("gpt".to_string(), "https://chatgpt.com".to_string())]);
    let steps = plan(&connection).expect("plan");
    apply(&mut connection, steps, &context).expect("apply");
    let named = sealed_origins(&connection);
    let chatgpt = serde_json::json!("https://chatgpt.com");
    assert_eq!(named, [
        ("rs_own".to_string(), chatgpt.clone()),
        ("rs_served".to_string(), chatgpt),
        ("rs_unknown".to_string(), serde_json::Value::Null),
    ]);

    connection
        .execute_batch(&format!(
            "PRAGMA user_version = {};",
            position_of("sealed_reasoning_names_its_endpoint")
        ))
        .expect("rewind the stamp");
    let replay = plan(&connection).expect("plan");
    apply(&mut connection, replay, &Context::default()).expect("replay");
    assert_eq!(sealed_origins(&connection), named, "a replay is a no-op");
}

/// Naming an endpoint from a profile needs the profiles, so a store with blocks to name is
/// refused, and left as it was, while `config.toml` cannot be read.
#[test]
fn sealed_reasoning_is_not_named_while_the_config_cannot_be_read() {
    let mut connection = store_with_unnamed_sealed_reasoning();
    let steps = plan(&connection).expect("plan");
    let refused =
        apply(&mut connection, steps, &Context::on_unreadable_config()).expect_err("refused");
    assert!(refused.to_string().contains("config.toml"), "{refused}");
    let named: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM messages WHERE content LIKE '%\"origin\"%'",
            [],
            |row| row.get(0),
        )
        .expect("count");
    assert_eq!(named, 0, "nothing named");
    let version: i64 = connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .expect("version");
    assert_eq!(
        version,
        i64::try_from(position_of("sealed_reasoning_names_its_endpoint")).expect("fits")
    );
}

/// The copies a compaction kept before the link existed are the messages right after its
/// boundary written in the one write with it, the boundary's time and turn, which a later row,
/// even one repeating a kept message word for word, never shares; each is linked to the row
/// before the boundary that holds what it holds, one whose row a sweep took stays a row of its
/// own, and one that matches only an older row leaves the others on theirs. A replay, over a
/// store whose column exists, links nothing again.
#[test]
fn copies_written_before_the_link_are_linked_to_the_rows_they_copy() {
    let mut connection = rusqlite::Connection::open_in_memory().expect("open");
    let to_head = plan(&connection).expect("plan");
    apply(&mut connection, to_head, &Context::default()).expect("apply");
    connection
        .execute_batch("DROP INDEX idx_messages_copies; ALTER TABLE messages DROP COLUMN copy_of;")
        .expect("the shape before the step");
    let assistant = |text: &str| format!(r#"[{{"type":"text","text":"{text}"}}]"#);
    let boundary = r#"{"CompactBoundary":{"kept_recent":true}}"#.to_string();
    let rows: Vec<(&str, &str, String, &str, Option<&str>)> = vec![
        ("kept", "user", "second".to_string(), "t1", None),
        ("kept", "assistant", assistant("two"), "t2", None),
        (
            "kept",
            "compact_boundary",
            boundary.clone(),
            "t5",
            Some("turn"),
        ),
        ("kept", "user", "second".to_string(), "t5", Some("turn")),
        ("kept", "assistant", assistant("two"), "t5", Some("turn")),
        ("kept", "user", "second".to_string(), "t6", None),
        ("kept", "assistant", assistant("two"), "t6", None),
        (
            "other",
            "compact_boundary",
            boundary.clone(),
            "t7",
            Some("turn"),
        ),
        (
            "other",
            "user",
            "same time, another turn".to_string(),
            "t7",
            None,
        ),
        (
            "swept",
            "compact_boundary",
            boundary.clone(),
            "t9",
            Some("turn"),
        ),
        (
            "swept",
            "user",
            "its row is gone".to_string(),
            "t9",
            Some("turn"),
        ),
        ("older", "user", "yes".to_string(), "t1", None),
        ("older", "assistant", assistant("noted"), "t2", None),
        ("older", "user", "go on".to_string(), "t3", None),
        ("older", "compact_boundary", boundary, "t5", Some("turn")),
        ("older", "assistant", assistant("noted"), "t5", Some("turn")),
        ("older", "user", "go on".to_string(), "t5", Some("turn")),
        ("older", "user", "yes".to_string(), "t5", Some("turn")),
    ];
    connection
        .execute_batch(
            "INSERT INTO sessions (id, created_at, updated_at) VALUES
                     ('kept', 'now', 'now'), ('other', 'now', 'now'), ('swept', 'now', 'now'),
                     ('older', 'now', 'now');
                 INSERT INTO turns (id, session_id, source, started_at)
                     VALUES ('turn', 'kept', 'client', 'now');",
        )
        .expect("sessions");
    for (session, kind, content, created_at, turn_id) in &rows {
        connection
            .execute(
                "INSERT INTO messages (session_id, kind, content, created_at, turn_id) \
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![session, kind, content, created_at, turn_id],
            )
            .expect("a row");
    }
    let rewind = |connection: &rusqlite::Connection| {
        connection
            .execute_batch(&format!(
                "PRAGMA user_version = {};",
                position_of("messages_mark_the_copies_compactions_kept")
            ))
            .expect("rewind the stamp");
    };
    rewind(&connection);
    let steps = plan(&connection).expect("plan");
    apply(&mut connection, steps, &Context::default()).expect("apply");
    let links = |connection: &rusqlite::Connection| -> Vec<Option<i64>> {
        connection
            .prepare("SELECT copy_of FROM messages ORDER BY id")
            .expect("prepare")
            .query_map([], |row| row.get::<_, Option<i64>>(0))
            .expect("query")
            .map(|link| link.expect("row"))
            .collect()
    };
    // The last of `older`'s copies repeats a row from before the others' and has none of its
    // own after them, so it pairs with nothing, and the two before it keep their rows.
    let expected = [
        None,
        None,
        None,
        Some(1),
        Some(2),
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        Some(13),
        Some(14),
        None,
    ];
    assert_eq!(links(&connection), expected);

    connection
        .execute_batch("UPDATE messages SET copy_of = NULL WHERE id = 4")
        .expect("a sweep releases a copy");
    rewind(&connection);
    let replay = plan(&connection).expect("plan");
    apply(&mut connection, replay, &Context::default()).expect("replay");
    let mut released = expected;
    released[3] = None;
    assert_eq!(links(&connection), released, "a replay links nothing again");
}

/// A sealed block is named only where it is a thinking block's reasoning; a tool call's
/// arguments shaped like one are the model's, and left as sent.
#[test]
fn the_sealed_origin_names_thinking_alone() {
    let mut message = serde_json::json!([
        {"type": "thinking", "thinking": "s",
         "opaque": {"type": "sealed", "encrypted_content": "E"}},
        {"type": "tool_use", "id": "t1", "name": "remember",
         "input": {"type": "sealed", "encrypted_content": "theirs"}},
    ]);
    assert!(name_sealed_origin_0_87(
        &mut message,
        &serde_json::json!("https://chatgpt.com")
    ));
    assert_eq!(message[0]["opaque"]["origin"], "https://chatgpt.com");
    assert!(message[1]["input"].get("origin").is_none(), "{message}");
}

/// Where `name` sits in the ledger, which is the `user_version` a store stopped ahead of it
/// carries.
fn position_of(name: &str) -> usize {
    MIGRATIONS
        .iter()
        .position(|migration| migration.name == name)
        .unwrap_or_else(|| panic!("no ledger entry named {name}"))
}

/// The shape the project step converts from: a store at head with `sessions.project` gone and
/// `memories` under its old constraint, stamped one step short.
fn store_before_projects() -> rusqlite::Connection {
    let mut connection = rusqlite::Connection::open_in_memory().expect("open");
    let to_head = plan(&connection).expect("plan");
    apply(&mut connection, to_head, &Context::default()).expect("apply");
    connection
        .execute_batch(
            "ALTER TABLE schedules RENAME TO scheduled_jobs;
                 ALTER TABLE sessions DROP COLUMN project;
                 DROP TABLE projects;
                 CREATE TABLE memories_old (
                     id INTEGER PRIMARY KEY,
                     name TEXT NOT NULL UNIQUE COLLATE NOCASE,
                     description TEXT NOT NULL,
                     tags TEXT NOT NULL DEFAULT '',
                     body TEXT NOT NULL DEFAULT '',
                     priority INTEGER NOT NULL DEFAULT 5,
                     created_at TEXT NOT NULL,
                     updated_at TEXT NOT NULL,
                     read_count INTEGER NOT NULL DEFAULT 0,
                     load TEXT NOT NULL DEFAULT 'index',
                     reference_list TEXT NOT NULL DEFAULT '[]',
                     source TEXT NOT NULL DEFAULT '',
                     verified_at TEXT NOT NULL DEFAULT '',
                     expires_at TEXT
                 );
                 DROP TABLE memories;
                 ALTER TABLE memories_old RENAME TO memories;",
        )
        .expect("the shape before the step");
    connection
        .execute_batch(&format!(
            "PRAGMA user_version = {};",
            position_of("projects_are_rows_named_by_sessions_and_memories")
        ))
        .expect("one step short of head");
    connection
}

/// Every memory row as the test reads it back, by id, so a rebuild that dropped a column's
/// value or renumbered a row shows up in one comparison.
#[derive(Debug, Clone, PartialEq, Eq)]
struct MemoryRow {
    id: i64,
    name: String,
    project: String,
    description: String,
    tags: String,
    body: String,
    priority: i64,
    created_at: String,
    updated_at: String,
    read_count: i64,
    load: String,
    reference_list: String,
    source: String,
    verified_at: String,
    expires_at: Option<String>,
}

fn memory_rows(connection: &rusqlite::Connection) -> Vec<MemoryRow> {
    let mut statement = connection
        .prepare(
            "SELECT id, name, project, description, tags, body, priority, created_at,
                        updated_at, read_count, load, reference_list, source, verified_at,
                        expires_at
                 FROM memories ORDER BY id",
        )
        .expect("prepare");
    let rows = statement
        .query_map([], |row| {
            Ok(MemoryRow {
                id: row.get(0)?,
                name: row.get(1)?,
                project: row.get(2)?,
                description: row.get(3)?,
                tags: row.get(4)?,
                body: row.get(5)?,
                priority: row.get(6)?,
                created_at: row.get(7)?,
                updated_at: row.get(8)?,
                read_count: row.get(9)?,
                load: row.get(10)?,
                reference_list: row.get(11)?,
                source: row.get(12)?,
                verified_at: row.get(13)?,
                expires_at: row.get(14)?,
            })
        })
        .expect("query");
    rows.collect::<rusqlite::Result<_>>().expect("rows")
}

/// The rebuild carries every column of every row across with its id, a row written before the
/// step is global, and the constraint it exists to move lets two projects hold one name while
/// one project still cannot. A replay over the rebuilt store changes nothing.
#[test]
fn memories_written_before_projects_are_global_and_keep_every_column() {
    let mut connection = store_before_projects();
    connection
        .execute_batch(
            "INSERT INTO memories (id, name, description, tags, body, priority, created_at,
                                       updated_at, read_count, load, reference_list, source,
                                       verified_at, expires_at)
                 VALUES (7, 'rule', 'always', 'a b', 'the body', 0, '2024-01-01T00:00:00+00:00',
                         '2024-06-01T00:00:00+00:00', 3, 'inline', '[\"note\"]', 'user',
                         '2024-07-01T00:00:00+00:00', '2030-01-01T00:00:00+00:00'),
                        (9, 'note', 'sometimes', '', '', 5, '2024-02-01T00:00:00+00:00',
                         '2024-06-01T00:00:00+00:00', 0, 'index', '[]', '',
                         '2024-02-01T00:00:00+00:00', NULL);
                 INSERT INTO sessions (id, created_at, updated_at, working_directory)
                 VALUES ('s1', '2024-01-01T00:00:00+00:00', '2024-01-01T00:00:00+00:00', '/w');",
        )
        .expect("rows an older Meka wrote");

    let pending = plan(&connection).expect("plan");
    assert_eq!(
        pending.from as usize,
        position_of("projects_are_rows_named_by_sessions_and_memories")
    );
    apply(&mut connection, pending, &Context::default()).expect("the step runs");

    let rows = memory_rows(&connection);
    assert_eq!(rows, vec![
        MemoryRow {
            id: 7,
            name: "rule".to_string(),
            project: String::new(),
            description: "always".to_string(),
            tags: "a b".to_string(),
            body: "the body".to_string(),
            priority: 0,
            created_at: "2024-01-01T00:00:00+00:00".to_string(),
            updated_at: "2024-06-01T00:00:00+00:00".to_string(),
            read_count: 3,
            load: "inline".to_string(),
            reference_list: "[\"note\"]".to_string(),
            source: "user".to_string(),
            verified_at: "2024-07-01T00:00:00+00:00".to_string(),
            expires_at: Some("2030-01-01T00:00:00+00:00".to_string()),
        },
        MemoryRow {
            id: 9,
            name: "note".to_string(),
            project: String::new(),
            description: "sometimes".to_string(),
            tags: String::new(),
            body: String::new(),
            priority: 5,
            created_at: "2024-02-01T00:00:00+00:00".to_string(),
            updated_at: "2024-06-01T00:00:00+00:00".to_string(),
            read_count: 0,
            load: "index".to_string(),
            reference_list: "[]".to_string(),
            source: String::new(),
            verified_at: "2024-02-01T00:00:00+00:00".to_string(),
            expires_at: None,
        },
    ]);
    let session_project: String = connection
        .query_row("SELECT project FROM sessions WHERE id = 's1'", [], |row| {
            row.get(0)
        })
        .expect("the session row");
    assert_eq!(session_project, "");
    assert!(
        project_rows(&connection).is_empty(),
        "no row named a project, so the table starts empty"
    );

    // The constraint moved: one name in two projects is fine, twice in one project is not,
    // and case still does not distinguish names within a tier.
    connection
        .execute_batch(
            "INSERT INTO memories (name, project, description, created_at, updated_at)
                 VALUES ('rule', 'webdev', 'd', '2024-01-01T00:00:00+00:00', '2024-01-01T00:00:00+00:00'),
                        ('rule', 'movie', 'd', '2024-01-01T00:00:00+00:00', '2024-01-01T00:00:00+00:00');",
        )
        .expect("one name per project");
    let duplicate = connection.execute_batch(
        "INSERT INTO memories (name, project, description, created_at, updated_at)
             VALUES ('RULE', 'webdev', 'd', '2024-01-01T00:00:00+00:00', '2024-01-01T00:00:00+00:00')",
    );
    assert!(duplicate.is_err(), "a name is unique within its project");

    // The index came back with the rows: the FTS table addresses the rebuilt table and finds
    // the planted body, and the write after the open is indexed through the triggers
    // `reconcile_index` restores.
    crate::memory::reconcile_index(&connection).expect("reconcile");
    let hits: i64 = connection
        .query_row(
            "SELECT count(*) FROM memories_fts WHERE memories_fts MATCH 'body'",
            [],
            |row| row.get(0),
        )
        .expect("search");
    assert_eq!(hits, 1, "the rebuilt index finds the planted body");
    connection
        .execute_batch(
            "INSERT INTO memories (name, project, description, body, created_at, updated_at)
                 VALUES ('later', '', 'd', 'zebra crossing', '2024-01-01T00:00:00+00:00',
                         '2024-01-01T00:00:00+00:00')",
        )
        .expect("a write after the open");
    let hits: i64 = connection
        .query_row(
            "SELECT count(*) FROM memories_fts WHERE memories_fts MATCH 'zebra'",
            [],
            |row| row.get(0),
        )
        .expect("search");
    assert_eq!(hits, 1, "the triggers index a write after the rebuild");

    // A replay leaves the rows alone and gives every name the rows carry a project row,
    // dated by the oldest row on it; a second replay keeps the rows it finds.
    let before = memory_rows(&connection);
    for pass in 1..=2 {
        let transaction = connection.transaction().expect("transaction");
        projects_are_rows_named_by_sessions_and_memories(&transaction).expect("a replay");
        transaction.commit().expect("commit");
        assert_eq!(memory_rows(&connection), before, "replay {pass} is a no-op");
        assert_eq!(
            project_rows(&connection),
            [
                ("movie".to_string(), "2024-01-01T00:00:00+00:00".to_string()),
                (
                    "webdev".to_string(),
                    "2024-01-01T00:00:00+00:00".to_string()
                ),
            ],
            "replay {pass} backfills the projects the rows name"
        );
    }
}

/// Every project row, by name, with when it was added.
fn project_rows(connection: &rusqlite::Connection) -> Vec<(String, String)> {
    let mut statement = connection
        .prepare("SELECT name, created_at FROM projects ORDER BY name ASC")
        .expect("prepare");
    let rows = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .expect("query");
    rows.collect::<rusqlite::Result<Vec<_>>>().expect("rows")
}

/// A `.dump` round trip loses `user_version`, so a store already in the project shape is
/// classified and every step after the floor replays over it; the rows and the constraint
/// come through untouched.
#[test]
fn a_project_shaped_store_that_lost_its_version_replays_to_head_unchanged() {
    let mut connection = rusqlite::Connection::open_in_memory().expect("open");
    let to_head = plan(&connection).expect("plan");
    apply(&mut connection, to_head, &Context::default()).expect("apply");
    connection
        .execute_batch(
            "INSERT INTO memories (name, project, description, created_at, updated_at)
                 VALUES ('rule', 'webdev', 'd', '2024-01-01T00:00:00+00:00', '2024-01-01T00:00:00+00:00'),
                        ('rule', '', 'd', '2024-01-01T00:00:00+00:00', '2024-01-01T00:00:00+00:00');
                 PRAGMA user_version = 0;",
        )
        .expect("a dumped and restored store");
    let before = memory_rows(&connection);
    let pending = plan(&connection).expect("an unversioned store classifies");
    assert!(pending.classified);
    apply(&mut connection, pending, &Context::default()).expect("the replay runs");
    assert_eq!(memory_rows(&connection), before);
    assert!(
        !plan(&connection).expect("plan").has_work(),
        "the replayed store is stamped at head"
    );
    assert_eq!(
        schema_fingerprint(&connection).expect("fingerprint"),
        HEAD_SCHEMA_FINGERPRINT
    );
}

/// The step records a drive's verbatim path and a share's as 0.97 holds a directory: without the
/// prefix, every component kept.
#[cfg(windows)]
#[test]
fn a_verbatim_path_is_recorded_without_its_prefix() {
    let recorded = |path: &str| {
        super::without_verbatim_prefix_0_97(std::path::PathBuf::from(path))
            .to_str()
            .map(str::to_string)
    };
    assert_eq!(
        recorded(r"\\?\C:\Users\a b\ws").as_deref(),
        Some(r"C:\Users\a b\ws")
    );
    assert_eq!(
        recorded(r"\\?\UNC\server\share\ws\sub").as_deref(),
        Some(r"\\server\share\ws\sub")
    );
    assert_eq!(
        recorded(r"\\server\share\ws").as_deref(),
        Some(r"\\server\share\ws")
    );
}

/// The step rewrites a working directory and a workspace directory recorded in another spelling
/// of a directory that is there, here through a `..`, to the canonical one; leaves a canonical
/// one, one spelled through a link above it or at it, one that is gone, a relative one and a list
/// it cannot read as recorded, and every other column with them; and a second run changes nothing.
#[cfg(unix)]
#[test]
fn recorded_directories_take_their_canonical_spelling_and_replay_as_a_no_op() {
    let temp = tempfile::tempdir().expect("tempdir");
    let base = std::fs::canonicalize(temp.path()).expect("canonical");
    let real = base.join("real");
    for directory in ["project", "extra"] {
        std::fs::create_dir_all(real.join(directory)).expect("a directory");
    }
    std::os::unix::fs::symlink(&real, base.join("link")).expect("a link above them");
    std::os::unix::fs::symlink(real.join("extra"), base.join("direct")).expect("a link at one");
    let spelled = |path: std::path::PathBuf| path.display().to_string();
    let (respelled, respelled_extra, direct) = (
        spelled(real.join("extra").join("..").join("project")),
        spelled(real.join("project").join("..").join("extra")),
        spelled(base.join("direct")),
    );
    let (linked, linked_extra) = (
        spelled(base.join("link").join("project")),
        spelled(base.join("link").join("extra")),
    );
    let (project, extra, gone) = (
        spelled(real.join("project")),
        spelled(real.join("extra")),
        spelled(base.join("gone")),
    );
    let spec = format!(
        r#"{{"permission":"workspace","working_directory":"{respelled}","network":"host"}}"#
    );
    let mut connection = store_as_0_42_left_it();
    stopped_before(
        &mut connection,
        "recorded_directories_take_their_canonical_spelling",
    );
    /// A row as 0.96 recorded it: its id, working directory, workspace directories and spec.
    type Recorded096 = (&'static str, Option<String>, Option<String>, Option<String>);
    let rows: [Recorded096; 9] = [
        (
            "respelled",
            Some(respelled.clone()),
            Some(serde_json::json!([respelled_extra, gone, 7]).to_string()),
            Some(spec.clone()),
        ),
        (
            "linked",
            Some(linked.clone()),
            Some(serde_json::json!([linked_extra, direct]).to_string()),
            None,
        ),
        (
            "canonical",
            Some(project.clone()),
            Some(serde_json::json!([extra]).to_string()),
            None,
        ),
        ("gone", Some(gone.clone()), None, None),
        // One column converts and the other stands: neither write takes the other's value away.
        (
            "only-its-list",
            Some(gone.clone()),
            Some(serde_json::json!([respelled_extra]).to_string()),
            None,
        ),
        (
            "only-its-directory",
            Some(respelled.clone()),
            Some(serde_json::json!([gone]).to_string()),
            None,
        ),
        ("relative", Some(".".to_string()), None, None),
        ("unreadable", None, Some("not json".to_string()), None),
        ("nothing", None, None, None),
    ];
    for (id, directory, roots, spec) in &rows {
        connection
            .execute(
                "INSERT INTO sessions (id, created_at, updated_at, working_directory, \
                     additional_workspace_directories_json, subagent_spec_json) \
                     VALUES (?1, 'then', 'then', ?2, ?3, ?4)",
                rusqlite::params![id, directory, roots, spec],
            )
            .expect("a row as 0.96 recorded it");
    }
    let recorded = |connection: &rusqlite::Connection| {
        connection
            .prepare(
                "SELECT id, working_directory, additional_workspace_directories_json, \
                     subagent_spec_json, updated_at FROM sessions ORDER BY id",
            )
            .expect("prepare")
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, String>(4)?,
                ))
            })
            .expect("query")
            .collect::<rusqlite::Result<Vec<_>>>()
            .expect("rows")
    };
    let mut expected: Vec<_> = rows
        .iter()
        .map(|(id, directory, roots, spec)| {
            (
                id.to_string(),
                directory.clone(),
                roots.clone(),
                spec.clone(),
                "then".to_string(),
            )
        })
        .collect();
    expected.sort();
    if let Some(row) = expected.iter_mut().find(|row| row.0 == "respelled") {
        row.1 = Some(project.clone());
        row.2 = Some(serde_json::json!([extra, gone, 7]).to_string());
    }
    if let Some(row) = expected.iter_mut().find(|row| row.0 == "only-its-list") {
        row.2 = Some(serde_json::json!([extra]).to_string());
    }
    if let Some(row) = expected
        .iter_mut()
        .find(|row| row.0 == "only-its-directory")
    {
        row.1 = Some(project.clone());
    }
    let transaction = connection.transaction().expect("transaction");
    recorded_directories_take_their_canonical_spelling(&transaction).expect("the step");
    assert_eq!(recorded(&transaction), expected);
    recorded_directories_take_their_canonical_spelling(&transaction).expect("a replay");
    transaction.commit().expect("commit");
    assert_eq!(recorded(&connection), expected);
}

/// A recorded spelling that names a link is left as recorded however it ends: a trailing
/// separator, or a `.` after it, asks the filesystem for the directory the link leads to, and the
/// step asks of the name instead, so it does not record where the link leads now.
#[cfg(unix)]
#[test]
fn a_link_spelled_with_a_trailing_separator_or_a_dot_is_left_as_recorded() {
    let temp = tempfile::tempdir().expect("tempdir");
    let base = std::fs::canonicalize(temp.path()).expect("canonical");
    std::fs::create_dir(base.join("elsewhere")).expect("where the link leads");
    std::os::unix::fs::symlink(base.join("elsewhere"), base.join("link")).expect("the link");
    let plain = base.join("link").display().to_string();
    let spellings = [plain.clone(), format!("{plain}/"), format!("{plain}/.")];

    let mut connection = store_as_0_42_left_it();
    stopped_before(
        &mut connection,
        "recorded_directories_take_their_canonical_spelling",
    );
    for (id, spelling) in spellings.iter().enumerate() {
        connection
            .execute(
                "INSERT INTO sessions (id, created_at, updated_at, working_directory, \
                     additional_workspace_directories_json) VALUES (?1, 'then', 'then', ?2, ?3)",
                rusqlite::params![
                    id.to_string(),
                    spelling,
                    serde_json::json!([spelling]).to_string()
                ],
            )
            .expect("a row as 0.96 recorded it");
    }
    let transaction = connection.transaction().expect("transaction");
    recorded_directories_take_their_canonical_spelling(&transaction).expect("the step");
    for (id, spelling) in spellings.iter().enumerate() {
        let recorded: (String, String) = transaction
            .query_row(
                "SELECT working_directory, additional_workspace_directories_json FROM sessions \
                 WHERE id = ?1",
                [id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("the row");
        assert_eq!(
            recorded,
            (spelling.clone(), serde_json::json!([spelling]).to_string()),
            "the link spelled '{spelling}' was followed"
        );
    }
}

/// Each term `subagent_specs_name_every_term` gives a spec that lacks it, with the value it
/// writes, stated apart from the step so a test of its outcome checks the step.
fn every_term_absent() -> Vec<(&'static str, serde_json::Value)> {
    vec![
        ("enabled_permissions", serde_json::json!([])),
        ("denied_servers", serde_json::json!([])),
        ("denied_tools", serde_json::json!([])),
        ("memory", serde_json::json!("none")),
        ("instructions", serde_json::json!("none")),
        ("inherited_scratchpad", serde_json::json!([])),
        ("remaining_depth", serde_json::json!(0)),
        ("absolute_depth", serde_json::json!(0)),
    ]
}

/// Each session's recorded answers, as `capabilities_json`, by id.
fn answers_by_id(connection: &rusqlite::Connection) -> Vec<(String, Option<String>)> {
    connection
        .prepare("SELECT id, capabilities_json FROM sessions ORDER BY id")
        .expect("prepare")
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .expect("query")
        .collect::<rusqlite::Result<_>>()
        .expect("rows")
}

/// A session's recorded answers take each flag they lack, with the value the reader before
/// 0.97 read its absence as: a row 0.77 wrote takes `answers_prompts_on_return` and
/// `supports_elicitation` off, and a row that names nothing takes approvals on and the rest off.
/// A whole row is left byte for byte, as are a row with none and one that is no JSON object,
/// which the reader refuses as it is; a second run writes nothing.
#[test]
fn session_answers_name_every_flag_a_row_lacks() {
    let mut connection = store_as_0_42_left_it();
    stopped_before(&mut connection, "session_answers_name_every_flag");
    let whole = r#"{"supports_reasoning_stream":false,"supports_permission_prompts":true,"answers_prompts_on_return":true,"supports_elicitation":true}"#;
    for (id, answers) in [
        (
            "a-older",
            Some(r#"{"supports_reasoning_stream":true,"supports_permission_prompts":false}"#),
        ),
        ("b-bare", Some("{}")),
        ("c-whole", Some(whole)),
        ("d-none", None),
        ("e-damaged", Some("not json")),
    ] {
        plant_session(&connection, id);
        connection
            .execute(
                "UPDATE sessions SET capabilities_json = ?1 WHERE id = ?2",
                rusqlite::params![answers, id],
            )
            .expect("the answers as recorded");
    }
    let transaction = connection.transaction().expect("transaction");
    session_answers_name_every_flag(&transaction).expect("the step");
    transaction.commit().expect("commit");
    let once = answers_by_id(&connection);
    let read = |answers: &Option<String>| {
        serde_json::from_str::<serde_json::Value>(answers.as_deref().expect("answers"))
            .expect("json")
    };
    assert_eq!(
        read(&once[0].1),
        serde_json::json!({
            "supports_reasoning_stream": true,
            "supports_permission_prompts": false,
            "answers_prompts_on_return": false,
            "supports_elicitation": false,
        })
    );
    assert_eq!(
        read(&once[1].1),
        serde_json::json!({
            "supports_reasoning_stream": false,
            "supports_permission_prompts": true,
            "answers_prompts_on_return": false,
            "supports_elicitation": false,
        })
    );
    assert_eq!(
        once[2].1.as_deref(),
        Some(whole),
        "a whole row is left as it is"
    );
    assert_eq!(once[3].1, None);
    assert_eq!(once[4].1.as_deref(), Some("not json"));

    let transaction = connection.transaction().expect("transaction");
    session_answers_name_every_flag(&transaction).expect("a replay");
    transaction.commit().expect("commit");
    assert_eq!(answers_by_id(&connection), once, "a replay is a no-op");
}

/// Each sub-agent's spec, by id.
fn specs_by_id(connection: &rusqlite::Connection) -> Vec<(String, Option<String>)> {
    connection
        .prepare("SELECT id, subagent_spec_json FROM sessions ORDER BY id")
        .expect("prepare")
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .expect("query")
        .collect::<rusqlite::Result<_>>()
        .expect("rows")
}

/// A sub-agent's spec takes each term it lacks with the value the reader before 0.97 read its
/// absence as, and keeps every term it names, whatever its value. A whole spec is left byte for
/// byte, as is one that is no JSON object, which the reader refuses as it is; a second run
/// writes nothing.
#[test]
fn subagent_specs_name_every_term_a_spec_lacks() {
    let mut connection = store_as_0_42_left_it();
    stopped_before(&mut connection, "subagent_specs_name_every_term");
    let whole = r#"{"permission":"read","enabled_permissions":["none","read"],"denied_servers":["s"],"denied_tools":["t"],"allowed_servers":null,"allowed_tools":["file_read"],"memory":"read","instructions":"inherit","inherited_scratchpad":["log"],"remaining_depth":2,"absolute_depth":1,"network":"none"}"#;
    for (id, spec) in [
        (
            "a-older",
            Some(
                r#"{"permission":"read","denied_tools":["t"],"network":"host","allowed_servers":null,"allowed_tools":null}"#,
            ),
        ),
        (
            "b-partial",
            Some(
                r#"{"permission":"workspace","memory":"read","remaining_depth":2,"network":"none","allowed_servers":null,"allowed_tools":null}"#,
            ),
        ),
        ("c-whole", Some(whole)),
        ("d-root", None),
        ("e-damaged", Some("[1]")),
    ] {
        plant_session(&connection, id);
        connection
            .execute(
                "UPDATE sessions SET subagent_spec_json = ?1 WHERE id = ?2",
                rusqlite::params![spec, id],
            )
            .expect("the spec as recorded");
    }
    let transaction = connection.transaction().expect("transaction");
    subagent_specs_name_every_term(&transaction).expect("the step");
    transaction.commit().expect("commit");
    let once = specs_by_id(&connection);
    let read = |spec: &Option<String>| {
        serde_json::from_str::<serde_json::Value>(spec.as_deref().expect("a spec")).expect("json")
    };
    let with_terms = |named: serde_json::Value| {
        let mut whole = named;
        if let Some(fields) = whole.as_object_mut() {
            for (term, absent) in every_term_absent() {
                fields.entry(term).or_insert(absent);
            }
        }
        whole
    };
    assert_eq!(
        read(&once[0].1),
        with_terms(serde_json::json!({
            "permission": "read", "denied_tools": ["t"], "network": "host",
            "allowed_servers": null, "allowed_tools": null,
        }))
    );
    assert_eq!(
        read(&once[1].1),
        with_terms(serde_json::json!({
            "permission": "workspace", "memory": "read", "remaining_depth": 2,
            "network": "none", "allowed_servers": null, "allowed_tools": null,
        })),
        "a term a spec names keeps its value"
    );
    assert_eq!(
        once[2].1.as_deref(),
        Some(whole),
        "a whole spec is left as it is"
    );
    assert_eq!(once[3].1, None);
    assert_eq!(once[4].1.as_deref(), Some("[1]"));

    let transaction = connection.transaction().expect("transaction");
    subagent_specs_name_every_term(&transaction).expect("a replay");
    transaction.commit().expect("commit");
    assert_eq!(specs_by_id(&connection), once, "a replay is a no-op");
}

/// An image a redaction names without its `item` takes `null`, an input image block, as the
/// reader before 0.97 read the absence; an `item` it names is kept, a row of any other kind is
/// left alone, and a second run writes nothing.
#[test]
fn redacted_images_name_their_item_where_a_redaction_names_none() {
    let mut connection = store_as_0_42_left_it();
    stopped_before(&mut connection, "redacted_images_name_their_item");
    plant_session(&connection, "s");
    let redaction =
        r#"{"Redact":{"images":[{"from_end":1,"block":0},{"from_end":2,"block":1,"item":3}]}}"#;
    let whole = r#"{"Redact":{"images":[{"from_end":1,"block":0,"item":null}]}}"#;
    let elsewhere = r#"[{"type":"text","text":"{\"Redact\":{\"images\":[{}]}}"}]"#;
    plant_message_of_kind(&connection, "s", "redact", redaction);
    plant_message_of_kind(&connection, "s", "redact", whole);
    plant_message_of_kind(&connection, "s", "user_blocks", elsewhere);
    let rows = |connection: &rusqlite::Connection| -> Vec<String> {
        connection
            .prepare("SELECT content FROM messages ORDER BY id")
            .expect("prepare")
            .query_map([], |row| row.get(0))
            .expect("query")
            .collect::<rusqlite::Result<_>>()
            .expect("rows")
    };
    let transaction = connection.transaction().expect("transaction");
    redacted_images_name_their_item(&transaction).expect("the step");
    transaction.commit().expect("commit");
    let once = rows(&connection);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&once[0]).expect("json"),
        serde_json::json!({"Redact": {"images": [
            {"from_end": 1, "block": 0, "item": null},
            {"from_end": 2, "block": 1, "item": 3},
        ]}})
    );
    assert_eq!(once[1], whole, "a whole redaction is left as it is");
    assert_eq!(once[2], elsewhere, "a row of another kind is left alone");

    let transaction = connection.transaction().expect("transaction");
    redacted_images_name_their_item(&transaction).expect("a replay");
    transaction.commit().expect("commit");
    assert_eq!(rows(&connection), once, "a replay is a no-op");
}

/// A tool gate that names no arguments takes `null`, as the reader before 0.97 read the
/// absence; one that names its arguments is kept, a shell gate and a schedule with no gate are
/// left alone, and a second run writes nothing.
#[test]
fn tool_gates_name_their_arguments_where_a_gate_names_none() {
    let mut connection = store_as_0_42_left_it();
    stopped_before(&mut connection, "tool_gates_name_their_arguments");
    plant_session(&connection, "s");
    let bare = r#"{"tool":{"name":"web_fetch"},"when":"changed"}"#;
    let whole = r#"{"tool":{"name":"web_fetch","arguments":{"url":"u"}},"when":"changed"}"#;
    let shell = r#"{"shell":{"command":"true"},"when":"succeeded"}"#;
    for (id, kind, spec) in [
        ("a", Some("tool"), Some(bare)),
        ("b", Some("tool"), Some(whole)),
        ("c", Some("shell"), Some(shell)),
        ("d", None, None),
    ] {
        connection
            .execute(
                "INSERT INTO schedules (id, session_id, kind, spec, prompt, gate_kind, \
                 gate_spec_json, created_at, next_fire_at) \
                 VALUES (?1, 's', 'every', '1h', 'p', ?2, ?3, 'now', 'later')",
                rusqlite::params![id, kind, spec],
            )
            .expect("a schedule");
    }
    let specs = |connection: &rusqlite::Connection| -> Vec<Option<String>> {
        connection
            .prepare("SELECT gate_spec_json FROM schedules ORDER BY id")
            .expect("prepare")
            .query_map([], |row| row.get(0))
            .expect("query")
            .collect::<rusqlite::Result<_>>()
            .expect("rows")
    };
    let transaction = connection.transaction().expect("transaction");
    tool_gates_name_their_arguments(&transaction).expect("the step");
    transaction.commit().expect("commit");
    let once = specs(&connection);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(once[0].as_deref().expect("a spec"))
            .expect("json"),
        serde_json::json!({"tool": {"name": "web_fetch", "arguments": null}, "when": "changed"})
    );
    assert_eq!(
        once[1].as_deref(),
        Some(whole),
        "a whole gate is left as it is"
    );
    assert_eq!(once[2].as_deref(), Some(shell));
    assert_eq!(once[3], None);

    let transaction = connection.transaction().expect("transaction");
    tool_gates_name_their_arguments(&transaction).expect("a replay");
    transaction.commit().expect("commit");
    assert_eq!(specs(&connection), once, "a replay is a no-op");
}

/// An archive's session, turn and event that lack a key 0.97 reads them with take `null`, the
/// value the reader before 0.97 read the absence as; a key one names keeps its value, and a
/// second pass changes nothing.
#[test]
fn an_archive_names_every_key_the_reader_requires() {
    let mut document = serde_json::json!({"sessions": [{
        "id": "s",
        "permission": "read",
        "turns": [
            {"id": "t1", "status": "canceled"},
            {"id": "t2", "ended_at": "e", "status": "succeeded", "stop_reason": "end_turn",
             "error_type": null, "detail": null, "refusal": null, "cancel_reason": null,
             "profile": "fallback"},
        ],
        "events": [{"at": "a", "event": "Unsign"}, {"at": "b", "event": "Unsign",
                    "turn_id": "t1", "copy_of": 0}],
    }]});
    name_every_key_in_archive_0_97(&mut document);
    let session = &document["sessions"][0];
    for key in [
        "parent_id",
        "working_directory",
        "capabilities_json",
        "subagent_spec_json",
    ] {
        assert_eq!(session[key], serde_json::Value::Null, "{key}");
    }
    assert_eq!(session["permission"], "read", "a key named keeps its value");
    let first = &session["turns"][0];
    for key in [
        "ended_at",
        "stop_reason",
        "error_type",
        "detail",
        "refusal",
        "cancel_reason",
        "profile",
    ] {
        assert!(
            first.get(key).is_some_and(serde_json::Value::is_null),
            "{key}"
        );
    }
    assert_eq!(first["status"], "canceled");
    assert_eq!(session["turns"][1]["profile"], "fallback");
    let event = &session["events"][0];
    assert!(event.get("turn_id").is_some_and(serde_json::Value::is_null));
    assert!(event.get("copy_of").is_some_and(serde_json::Value::is_null));
    assert_eq!(session["events"][1]["copy_of"], 0);
    let once = document.clone();
    name_every_key_in_archive_0_97(&mut document);
    assert_eq!(document, once, "a replay is a no-op");
}

/// An archive's session whose answers lack a flag takes it as the ledger gives a store's, a
/// whole one is left byte for byte, and a second pass changes nothing.
#[test]
fn an_archive_s_answers_name_every_flag() {
    let whole = r#"{"supports_reasoning_stream":false,"supports_permission_prompts":true,"answers_prompts_on_return":true,"supports_elicitation":true}"#;
    let mut document = serde_json::json!({"sessions": [
        {"capabilities_json": r#"{"supports_reasoning_stream":true}"#},
        {"capabilities_json": whole},
        {"capabilities_json": null},
    ]});
    name_every_flag_in_archive_0_97(&mut document);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(
            document["sessions"][0]["capabilities_json"]
                .as_str()
                .expect("answers")
        )
        .expect("json"),
        serde_json::json!({
            "supports_reasoning_stream": true,
            "supports_permission_prompts": true,
            "answers_prompts_on_return": false,
            "supports_elicitation": false,
        })
    );
    assert_eq!(document["sessions"][1]["capabilities_json"], whole);
    assert_eq!(
        document["sessions"][2]["capabilities_json"],
        serde_json::Value::Null
    );
    let once = document.clone();
    name_every_flag_in_archive_0_97(&mut document);
    assert_eq!(document, once, "a replay is a no-op");
}

/// An archive's sub-agent whose spec lacks a term takes it as the ledger gives a store's, a
/// term it names keeps its value, and a second pass changes nothing.
#[test]
fn an_archive_s_specs_name_every_term() {
    let mut document = serde_json::json!({"sessions": [
        {"subagent_spec_json": r#"{"permission":"read","memory":"read","network":"host"}"#},
        {"subagent_spec_json": null},
    ]});
    name_every_term_in_archive_0_97(&mut document);
    let mut expected =
        serde_json::json!({"permission": "read", "memory": "read", "network": "host"});
    if let Some(fields) = expected.as_object_mut() {
        for (term, absent) in every_term_absent() {
            fields.entry(term).or_insert(absent);
        }
    }
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(
            document["sessions"][0]["subagent_spec_json"]
                .as_str()
                .expect("spec")
        )
        .expect("json"),
        expected
    );
    assert_eq!(
        document["sessions"][1]["subagent_spec_json"],
        serde_json::Value::Null
    );
    let once = document.clone();
    name_every_term_in_archive_0_97(&mut document);
    assert_eq!(document, once, "a replay is a no-op");
}

/// An archive's redaction names each image's `item` as the ledger gives a store's, an `item` it
/// names is kept, and a second pass changes nothing.
#[test]
fn an_archive_s_redactions_name_every_item() {
    let mut document = serde_json::json!({"sessions": [{"events": [
        {"at": "a", "event": {"Redact": {"images": [
            {"from_end": 1, "block": 0},
            {"from_end": 2, "block": 1, "item": 3},
        ]}}},
        {"at": "b", "event": "Unsign"},
    ]}]});
    name_redacted_items_in_archive_0_97(&mut document);
    assert_eq!(
        document["sessions"][0]["events"][0]["event"],
        serde_json::json!({"Redact": {"images": [
            {"from_end": 1, "block": 0, "item": null},
            {"from_end": 2, "block": 1, "item": 3},
        ]}})
    );
    assert_eq!(document["sessions"][0]["events"][1]["event"], "Unsign");
    let once = document.clone();
    name_redacted_items_in_archive_0_97(&mut document);
    assert_eq!(document, once, "a replay is a no-op");
}

/// A session of an archive 0.59 through 0.64 wrote that names no profile adopts the importing
/// installation's default, and keeps the empty name where there is none; a profile one names
/// is kept, and a session of a later archive, or one at this build's version, keeps what it
/// recorded, the empty name included. Settling a settled name again changes nothing.
#[test]
fn an_archive_from_before_profiles_were_recorded_takes_the_default() {
    for (from, recorded, default, settled) in [
        (Some(ARCHIVE_FORMAT_0_59), "", Some("d"), "d"),
        (Some(ARCHIVE_FORMAT_0_64), "", Some("d"), "d"),
        (Some(ARCHIVE_FORMAT_0_64), "", None, ""),
        (Some(ARCHIVE_FORMAT_0_64), "work", Some("d"), "work"),
        (Some(ARCHIVE_FORMAT_0_66), "", Some("d"), ""),
        (None, "", Some("d"), ""),
    ] {
        let once = archive_profile_0_65(from, recorded, default);
        assert_eq!(once, settled, "{from:?} {recorded:?} {default:?}");
        assert_eq!(
            archive_profile_0_65(from, &once, default),
            once,
            "a replay is a no-op"
        );
    }
}

/// An archive 0.97's development builds wrote is brought forward as any older one is: a session
/// whose recorded answers lack a flag and a sub-agent whose spec lacks a term come out whole,
/// where an archive at this build's version holding either is no archive this build wrote.
#[test]
fn a_0_97_development_archive_takes_every_flag_and_term() {
    let session = |id: &str, parent: Option<&str>, answers: Option<&str>, spec: Option<&str>| {
        serde_json::json!({
            "id": id,
            "parent_id": parent,
            "created_at": "2020-01-01T00:00:00Z",
            "updated_at": "2020-01-01T00:00:00Z",
            "working_directory": "/w",
            "permission": "read",
            "approvals": false,
            "capabilities_json": answers,
            "additional_workspace_directories": [],
            "subagent_spec_json": spec,
            "profile": "work",
            "stats": {
                "turns": 0,
                "turn_position": null,
                "input_tokens": 0,
                "output_tokens": 0,
                "cache_creation_input_tokens": 0,
                "cache_read_input_tokens": 0,
                "redactions": 0,
                "redacted_images": 0,
                "redacted_bytes": 0,
                "tools_used": [],
            },
            "turns": [],
            "events": [],
            "scratchpad_entries": {},
        })
    };
    let root = "11111111-1111-4111-8111-111111111111";
    let child = "22222222-2222-4222-8222-222222222222";
    let short =
        r#"{"permission":"read","network":"host","allowed_servers":null,"allowed_tools":null}"#;
    let document = serde_json::json!({
        "format_version": ARCHIVE_FORMAT_0_97_DEVELOPMENT,
        "meka_version": "0.97.0-dev",
        "exported_at": "2020-01-01T00:00:00Z",
        "root_session_id": root,
        "blobs": [],
        "sessions": [
            session(root, None, Some(r#"{"supports_reasoning_stream":true}"#), None),
            session(child, Some(root), None, Some(short)),
        ],
    });
    let export = crate::export::parse_session_export(document.to_string().as_bytes())
        .expect("a 0.97 development archive reads");
    let answers = export.sessions[0]
        .capabilities_json
        .as_deref()
        .expect("answers");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(answers).expect("json"),
        serde_json::json!({
            "supports_reasoning_stream": true,
            "supports_permission_prompts": true,
            "answers_prompts_on_return": false,
            "supports_elicitation": false,
        })
    );
    let spec = export.sessions[1]
        .subagent_spec_json
        .as_deref()
        .expect("a spec");
    let spec: serde_json::Value = serde_json::from_str(spec).expect("json");
    for (term, absent) in every_term_absent() {
        assert_eq!(spec[term], absent, "{term}");
    }
}

/// An archive 0.97 wrote holds nothing this build reads another way, so it is read as it is, under
/// this build's version.
#[test]
fn a_0_97_archive_is_read_as_it_is() {
    let document = serde_json::json!({
        "format_version": ARCHIVE_FORMAT_0_97,
        "meka_version": "0.97.3",
        "exported_at": "2020-01-01T00:00:00Z",
        "root_session_id": "11111111-1111-4111-8111-111111111111",
        "blobs": [],
        "sessions": [],
    });
    let export = crate::export::parse_session_export(document.to_string().as_bytes())
        .expect("a 0.97 archive reads");
    assert_eq!(
        export.format_version,
        crate::export::SESSION_EXPORT_FORMAT_VERSION
    );
    assert_eq!(export.brought_from, Some(ARCHIVE_FORMAT_0_97));
}

/// A reply recorded before 0.100 takes its stop's explanation from where its wire left it, read
/// as the wires read one: Claude's from the `stop_details` its stop kept, a generateContent
/// candidate's from the `finishMessage` among its message's fields, which moves into the stop's
/// details, and a blocked prompt's from the `promptFeedback` its response kept. An explanation
/// a stop names already is kept; what gives none, a blank one or no string leaves the stop as it
/// is; a message field of that name under a lower-case stop word is another wire's and stays;
/// the rounds a compaction's record keeps, on a boundary and on one that failed, are converted
/// as a reply's own row is, and a repair's copy of a message keeps its field; no other row is
/// written, and a second run writes nothing.
#[test]
fn stops_record_their_explanation_from_where_each_wire_left_it() {
    let mut connection = store_as_0_42_left_it();
    stopped_before(&mut connection, "stops_record_their_explanation");
    plant_session(&connection, "s");
    type Row = (Option<&'static str>, Option<&'static str>);
    let converted: [Row; 4] = [
        (
            Some(
                r#"{"stop":{"reason":"refusal","word":"refusal","details":{"stop_details":{"type":"refusal","category":"cyber","explanation":"Flagged.\n"}}},"model":"m"}"#,
            ),
            None,
        ),
        (
            Some(r#"{"stop":{"reason":"content_filter","word":"SAFETY"}}"#),
            Some(r#"{"finishMessage":" The reply was flagged. ","safetyRatings":[1]}"#),
        ),
        (
            Some(r#"{"stop":{"reason":"unknown","word":"OTHER","explanation":"kept"}}"#),
            Some(r#"{"finishMessage":7}"#),
        ),
        (
            Some(
                r#"{"stop":{"reason":"content_filter","word":"PROHIBITED_CONTENT"},"provider_fields":{"promptFeedback":{"blockReason":"PROHIBITED_CONTENT","blockReasonMessage":"Blocked."}}}"#,
            ),
            None,
        ),
    ];
    let untouched: [Row; 9] = [
        (
            Some(
                r#"{"stop":{"reason":"refusal","explanation":"kept","details":{"stop_details":{"explanation":"other"}}}}"#,
            ),
            None,
        ),
        (
            Some(
                r#"{"stop":{"reason":"refusal","details":{"stop_details":{"type":"refusal","category":null,"explanation":null}}}}"#,
            ),
            None,
        ),
        (
            Some(
                r#"{"stop":{"reason":"refusal","details":{"stop_details":{"explanation":"  "}}}}"#,
            ),
            None,
        ),
        (
            Some(r#"{"stop":{"reason":"refusal","details":{"stop_details":{"explanation":7}}}}"#),
            None,
        ),
        (
            Some(r#"{"stop":{"reason":"end_turn","word":"end_turn"}}"#),
            None,
        ),
        (
            Some(
                r#"{"cut":"failed","provider_fields":{"stop_details":{"explanation":"elsewhere"}}}"#,
            ),
            Some(r#"{"finishMessage":"no stop took it"}"#),
        ),
        (
            Some(r#"{"stop":{"reason":"content_filter","word":"content_filter"}}"#),
            Some(r#"{"finishMessage":"a gateway's"}"#),
        ),
        (
            Some(
                r#"{"stop":{"reason":"content_filter","word":"content_filter"},"provider_fields":{"promptFeedback":{"blockReasonMessage":"a gateway's"}}}"#,
            ),
            None,
        ),
        (None, Some(r#"{"finishMessage":"a row with no record"}"#)),
    ];
    for (reply, fields) in converted.iter().chain(&untouched) {
        connection
            .execute(
                "INSERT INTO messages (session_id, kind, content, created_at, reply, \
                 provider_fields) VALUES ('s', 'assistant', '[]', 'now', ?1, ?2)",
                rusqlite::params![reply, fields],
            )
            .expect("a reply to carry forward");
    }
    let rows = |connection: &rusqlite::Connection| -> Vec<(Option<String>, Option<String>)> {
        connection
            .prepare("SELECT reply, provider_fields FROM messages ORDER BY id")
            .expect("prepare")
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .expect("query")
            .collect::<rusqlite::Result<_>>()
            .expect("rows")
    };
    let declined_round = serde_json::json!({
        "role": "assistant", "content": [],
        "reply": {"stop": {"reason": "refusal", "word": "refusal",
            "details": {"stop_details": {"explanation": "Flagged."}}}},
    });
    let filtered_round = serde_json::json!({
        "role": "assistant", "content": [{"type": "text", "text": "{\"finishMessage\":1}"}],
        "provider_fields": {"finishMessage": "Filtered."},
        "reply": {"stop": {"reason": "content_filter", "word": "SAFETY"}},
    });
    let summary =
        serde_json::json!({"role": "user", "content": [{"type": "summary", "text": "s"}]});
    let boundary = serde_json::json!({"CompactBoundary": {
        "summary": summary, "replaced_count": 1,
        "checkpoint": [declined_round], "summarizer": [filtered_round],
    }});
    let failed = serde_json::json!({"CompactionFailed": {
        "trigger": "manual", "summarizer": [declined_round, declined_round],
    }});
    let repair = serde_json::json!({"Repair": {"replaced_count": 1, "messages": [
        {"role": "assistant", "content": [], "provider_fields": {"finishMessage": "Filtered."}},
    ]}});
    for (kind, content) in [
        ("compact_boundary", &boundary),
        ("compaction_failed", &failed),
        ("repair", &repair),
    ] {
        plant_message_of_kind(&connection, "s", kind, &content.to_string());
    }
    let events = |connection: &rusqlite::Connection| -> Vec<serde_json::Value> {
        connection
            .prepare("SELECT content FROM messages WHERE kind != 'assistant' ORDER BY id")
            .expect("prepare")
            .query_map([], |row| row.get::<_, String>(0))
            .expect("query")
            .map(|content| serde_json::from_str(&content.expect("content")).expect("json"))
            .collect()
    };
    let transaction = connection.transaction().expect("transaction");
    stops_record_their_explanation(&transaction).expect("the step");
    transaction.commit().expect("commit");
    let once = rows(&connection);
    let explained = serde_json::json!({
        "role": "assistant", "content": [],
        "reply": {"stop": {"reason": "refusal", "word": "refusal", "explanation": "Flagged.",
            "details": {"stop_details": {"explanation": "Flagged."}}}},
    });
    let moved = serde_json::json!({
        "role": "assistant", "content": [{"type": "text", "text": "{\"finishMessage\":1}"}],
        "reply": {"stop": {"reason": "content_filter", "word": "SAFETY",
            "explanation": "Filtered.", "details": {"finishMessage": "Filtered."}}},
    });
    let converted_events = events(&connection);
    assert_eq!(converted_events, [
        serde_json::json!({"CompactBoundary": {
            "summary": summary, "replaced_count": 1,
            "checkpoint": [explained], "summarizer": [moved],
        }}),
        serde_json::json!({"CompactionFailed": {
            "trigger": "manual", "summarizer": [explained, explained],
        }}),
        repair,
    ]);
    let json = |text: &Option<String>| -> Option<serde_json::Value> {
        text.as_deref()
            .map(|text| serde_json::from_str(text).expect("json"))
    };
    assert_eq!(
        json(&once[0].0),
        Some(serde_json::json!({
            "stop": {
                "reason": "refusal",
                "word": "refusal",
                "explanation": "Flagged.",
                "details": {"stop_details": {
                    "type": "refusal", "category": "cyber", "explanation": "Flagged.\n",
                }},
            },
            "model": "m",
        }))
    );
    assert_eq!(once[0].1, None);
    assert_eq!(
        json(&once[1].0),
        Some(serde_json::json!({"stop": {
            "reason": "content_filter",
            "word": "SAFETY",
            "explanation": "The reply was flagged.",
            "details": {"finishMessage": " The reply was flagged. "},
        }}))
    );
    assert_eq!(
        json(&once[1].1),
        Some(serde_json::json!({"safetyRatings": [1]}))
    );
    assert_eq!(
        json(&once[2].0),
        Some(serde_json::json!({"stop": {
            "reason": "unknown",
            "word": "OTHER",
            "explanation": "kept",
            "details": {"finishMessage": 7},
        }}))
    );
    assert_eq!(once[2].1, None, "a message with no field left has none");
    assert_eq!(
        json(&once[3].0),
        Some(serde_json::json!({
            "stop": {
                "reason": "content_filter",
                "word": "PROHIBITED_CONTENT",
                "explanation": "Blocked.",
            },
            "provider_fields": {"promptFeedback": {
                "blockReason": "PROHIBITED_CONTENT", "blockReasonMessage": "Blocked.",
            }},
        }))
    );
    for (row, (reply, fields)) in once[converted.len()..].iter().zip(untouched) {
        assert_eq!(
            (row.0.as_deref(), row.1.as_deref()),
            (reply, fields),
            "left as it is"
        );
    }

    let transaction = connection.transaction().expect("transaction");
    stops_record_their_explanation(&transaction).expect("a replay");
    transaction.commit().expect("commit");
    assert_eq!(rows(&connection), once, "a replay is a no-op");
    assert_eq!(events(&connection), converted_events, "a replay is a no-op");
}

/// An archive 0.98 or 0.99 wrote is brought forward with each reply's stop taking its
/// explanation, and a candidate's `finishMessage`, as the ledger gives a store's; an event with
/// no record is left alone, and a second pass changes nothing.
#[test]
fn an_archive_s_stops_take_their_explanation() {
    let declined = serde_json::json!({"stop": {
        "reason": "refusal",
        "word": "refusal",
        "details": {"stop_details": {
            "type": "refusal", "category": "cyber", "explanation": "Flagged.",
        }},
    }});
    let filtered = serde_json::json!({"stop": {"reason": "content_filter", "word": "SAFETY"}});
    let mut document = serde_json::json!({
        "format_version": ARCHIVE_FORMAT_0_99,
        "sessions": [{"events": [
            {"at": "a", "event": {"Append": {"role": "assistant", "content": []}},
             "reply": declined},
            {"at": "b", "event": {"Append": {"role": "user", "content": []}}, "reply": null},
            {"at": "c", "event": "Unsign"},
            {"at": "d", "event": {"Append": {"role": "assistant", "content": [],
                "provider_fields": {"finishMessage": "Filtered.", "index": 0}}},
             "reply": filtered},
            {"at": "e", "event": {"Append": {"role": "assistant", "content": [],
                "provider_fields": {"finishMessage": "Filtered."}}},
             "reply": filtered},
            {"at": "f", "event": {"CompactBoundary": {
                "summary": {"role": "user", "content": []}, "replaced_count": 1,
                "summarizer": [{"role": "assistant", "content": [],
                    "provider_fields": {"finishMessage": "Filtered."}, "reply": filtered}],
            }}},
        ]}],
    });
    let current = u64::from(crate::export::SESSION_EXPORT_FORMAT_VERSION);
    assert!(bring_archive_forward(&mut document, current));
    assert_eq!(document["format_version"], current);
    let events = &document["sessions"][0]["events"];
    assert_eq!(events[0]["reply"]["stop"]["explanation"], "Flagged.");
    assert_eq!(
        events[0]["reply"]["stop"]["details"], declined["stop"]["details"],
        "the details stay as the provider sent them"
    );
    assert!(events[1]["reply"].is_null());
    assert_eq!(events[2].get("reply"), None);
    let taken = serde_json::json!({
        "reason": "content_filter",
        "word": "SAFETY",
        "explanation": "Filtered.",
        "details": {"finishMessage": "Filtered."},
    });
    assert_eq!(events[3]["reply"]["stop"], taken);
    assert_eq!(
        events[3]["event"]["Append"]["provider_fields"],
        serde_json::json!({"index": 0})
    );
    assert_eq!(events[4]["reply"]["stop"], taken);
    assert_eq!(
        events[4]["event"]["Append"].get("provider_fields"),
        None,
        "a message with no field left has none"
    );
    assert_eq!(
        events[5]["event"]["CompactBoundary"]["summarizer"],
        serde_json::json!([{"role": "assistant", "content": [], "reply": {"stop": taken}}]),
        "a compaction's rounds are converted as a reply's own event is"
    );
    let once = document.clone();
    explain_stops_in_archive_0_100(&mut document);
    assert_eq!(document, once, "a replay is a no-op");
}
