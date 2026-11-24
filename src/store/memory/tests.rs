/// A stored tag is either kept as written or dropped, never quietly rewritten into a different
/// tag.
///
/// Filtering character by character looked conservative and was the opposite: `Infra` came out
/// as `nfra` and `Q3-2026` as `3-2026`, both of them valid tags that nobody stored, rendered
/// into the tag histogram and the world-state diff with nothing marking them as altered.
///
/// The kept set is exactly what `validate_tag` accepts, so a read agrees with a write instead
/// of applying a second rule. That includes refusing uppercase rather than folding it, which is
/// what the write door does.
#[test]
fn a_stored_tag_is_kept_or_dropped_but_never_rewritten() {
    assert_eq!(keepable_tag("infra"), "infra");
    assert_eq!(keepable_tag("q3-2026"), "q3-2026");
    assert_eq!(
        keepable_tag("Infra"),
        "",
        "was silently rewritten to `nfra`"
    );
    assert_eq!(
        keepable_tag("Q3-2026"),
        "",
        "was silently rewritten to `3-2026`"
    );

    for hostile in [
        "de\u{1b}[31mploy",
        "de\u{202e}ploy",
        "de\u{200b}ploy",
        "\u{6f22}\u{5b57}",
    ] {
        assert_eq!(
            keepable_tag(hostile),
            "",
            "a tag holding {hostile:?} must drop whole, not become a shorter valid tag"
        );
    }
}
use super::*;

/// A write that states every field, for fixtures that only care about the text.
/// A whole memory. Priority 0 is written as inline, the way the migration maps a row written
/// before `load` existed, so the tests here can keep speaking of "the standing band" by its
/// priority.
fn full(name: &str, priority: u8, description: &str, body: &str) -> WriteRequest {
    WriteRequest {
        name: name.to_string(),
        description: Some(description.to_string()),
        tags: Some(Vec::new()),
        body: Some(body.to_string()),
        priority: Some(priority),
        load: Some(if priority == 0 {
            meka_base::memory::Load::Inline
        } else {
            meka_base::memory::Load::Index
        }),
        ..WriteRequest::default()
    }
}

async fn store_with(entries: &[(&str, u8, &str, &str)]) -> Arc<MemoryStore> {
    let store = MemoryStore::for_test().await.expect("store");
    for (name, priority, description, body) in entries {
        store
            .write(full(name, *priority, description, body))
            .await
            .expect("write");
    }
    store
}

fn names(results: &SearchResults) -> Vec<&str> {
    results.hits.iter().map(|hit| hit.name.as_str()).collect()
}

/// The shape everything else in this module assumes, asserted against the real build rather
/// than against the SQL as read.
///
/// Four claims, each of them a mistake the schema makes unrepresentable rather than one the
/// code has to remember: a metadata-only write keeps the body, the tags and the priority it did
/// not mention; `created_at` is stamped once and survives every later write; the triggers
/// carry an update and a delete into the external-content index; and `COLLATE NOCASE` makes
/// `POLICY` and `policy` the same row rather than two memories that shadow each other.
#[tokio::test]
async fn the_schema_keeps_what_a_write_does_not_mention() {
    let store = MemoryStore::for_test().await.expect("store");
    let created = store
        .write(WriteRequest {
            name: "policy".to_string(),
            description: Some("How to reply".to_string()),
            tags: Some(vec!["style".to_string()]),
            body: Some("Always answer in kind. xylophone".to_string()),
            priority: Some(0),
            ..WriteRequest::default()
        })
        .await
        .expect("create");
    assert_eq!(created.priority, 0);
    assert_eq!(created.read_count, 0);

    // Omit-to-keep, through a name that differs only in case.
    let updated = store
        .write(WriteRequest {
            name: "POLICY".to_string(),
            description: Some("How to reply, reworded".to_string()),
            tags: None,
            body: None,
            priority: None,
            ..WriteRequest::default()
        })
        .await
        .expect("metadata-only update");
    assert_eq!(updated.description, "How to reply, reworded");
    assert_eq!(
        updated.body.as_deref(),
        Some("Always answer in kind. xylophone"),
        "an omitted body must not be cleared"
    );
    assert_eq!(updated.tags, ["style"], "omitted tags must not be cleared");
    assert_eq!(
        updated.priority, 0,
        "an omitted priority must not demote a standing directive to the default"
    );
    assert_eq!(
        updated.created_at, created.created_at,
        "created_at is stamped once at create and carried by the upsert"
    );
    assert!(
        updated.updated_at > created.updated_at || updated.updated_at != updated.created_at,
        "updated_at must move; `>=` alone passes even with the assignment deleted"
    );

    let index = store.index(&MemoryView::All).await.expect("index");
    assert_eq!(index.len(), 1, "case must not create a second memory");
    assert_eq!(index[0].name, "policy", "the original casing is kept");

    // The update reached the index: the old wording is gone and the new one answers.
    let stale = Terms::parse(&["reply".to_string()]);
    assert_eq!(
        names(
            &store
                .search(stale.match_expression(), &MemoryFilter::default(), 5)
                .await
                .expect("search")
        ),
        ["policy"]
    );
    let fresh = Terms::parse(&["reworded".to_string()]);
    assert_eq!(
        names(
            &store
                .search(fresh.match_expression(), &MemoryFilter::default(), 5)
                .await
                .expect("search")
        ),
        ["policy"]
    );
    store.integrity_check().await.expect("after an update");

    // And the delete reached it too, taking the body's posting list with it, and handing
    // back the row it took.
    let removed = store
        .delete("policy", &MemoryView::All)
        .await
        .expect("delete")
        .expect("the row removed");
    assert_eq!(removed.name, "policy");
    assert!(
        removed
            .body
            .as_deref()
            .is_some_and(|body| body.contains("xylophone")),
        "{removed:?}"
    );
    let body = Terms::parse(&["xylophone".to_string()]);
    assert!(
        store
            .search(body.match_expression(), &MemoryFilter::default(), 5)
            .await
            .expect("search")
            .hits
            .is_empty(),
        "a deleted memory must leave the index"
    );
    store.integrity_check().await.expect("after a delete");
    assert!(
        store
            .delete("policy", &MemoryView::All)
            .await
            .expect("delete")
            .is_none(),
        "already gone"
    );
}

/// Opening a store whose triggers are already this build's does no schema work and no rebuild.
///
/// The property [`sync_triggers`]'s doc comment asserts, which was false on every run and had
/// no test: SQLite hands back trigger text with `IF NOT EXISTS` stripped and the trailing `;`
/// dropped, so the comparison never matched and every process open dropped three triggers and
/// rebuilt the whole index. Measured at 306 ms for a point lookup on 20,000 memories. Deleting
/// the whole of `sync_triggers` left all 2,485 tests green, which is why it shipped.
#[tokio::test]
async fn a_second_open_replaces_nothing_and_rebuilds_nothing() {
    let store = store_with(&[("note", 5, "a note", "xylophone")]).await;
    let connection = store.writable().expect("connected");

    let (before_schema, before_index) = connection
        .call(|connection| -> rusqlite::Result<_> {
            let schema: String = connection.query_row(
                "SELECT group_concat(sql, '|') FROM sqlite_master
                     WHERE type = 'trigger' ORDER BY name",
                [],
                |row| row.get(0),
            )?;
            let index: i64 =
                connection.query_row("SELECT count(*) FROM memories_fts_data", [], |row| {
                    row.get(0)
                })?;
            Ok((schema, index))
        })
        .await
        .expect("read the schema");

    // `create_tables`, not its internals. Calling `sync_triggers` directly is what let a
    // regression through: the real second start ran a `CREATE TRIGGER IF NOT EXISTS` pass
    // first, which this test never saw and which disarmed the repair it exists to prove.
    connection
        .call(|connection| -> rusqlite::Result<_> { create_tables(connection) })
        .await
        .expect("second open");

    let (after_schema, after_index) = connection
        .call(|connection| -> rusqlite::Result<_> {
            let schema: String = connection.query_row(
                "SELECT group_concat(sql, '|') FROM sqlite_master
                     WHERE type = 'trigger' ORDER BY name",
                [],
                |row| row.get(0),
            )?;
            let index: i64 =
                connection.query_row("SELECT count(*) FROM memories_fts_data", [], |row| {
                    row.get(0)
                })?;
            Ok((schema, index))
        })
        .await
        .expect("read the schema again");
    assert_eq!(after_schema, before_schema, "no trigger may be rewritten");
    // A rebuild rewrites the index's segments, so this is the observation that separates "did
    // nothing" from "did the whole job again and produced the same answer".
    assert_eq!(
        after_index, before_index,
        "an unchanged store must not rebuild the index"
    );
}

/// A trigger left over from another build is replaced, and the index rebuilt with it.
///
/// The other half of [`sync_triggers`]: it must still act when there is something to do, and
/// the rebuild has to be part of the same commit. A crash between the DDL and a separate
/// rebuild left triggers that matched over an index built by the old ones, so every later open
/// took the early return and search answered superseded text for good -- undetectably, because
/// the document counts still agree and FTS5's `integrity-check` passes.
#[tokio::test]
async fn a_foreign_trigger_is_replaced_and_the_index_rebuilt_with_it() {
    let store = store_with(&[("note", 5, "a note", "xylophone")]).await;
    let connection = store.writable().expect("connected");

    // An older build's update trigger: present, plausible, and doing nothing. The body then
    // moves without the index hearing about it, which is the state the crash window leaves.
    connection
        .call(|connection| -> rusqlite::Result<_> {
            connection.execute_batch(
                "DROP TRIGGER memories_after_update;
                     CREATE TRIGGER memories_after_update AFTER UPDATE ON memories BEGIN
                         SELECT 1;
                     END;
                     UPDATE memories SET body = 'marimba' WHERE name = 'note';",
            )
        })
        .await
        .expect("plant an old trigger");

    let stale = Terms::parse(&["marimba".to_string()]);
    assert!(
        store
            .search(stale.match_expression(), &MemoryFilter::default(), 5)
            .await
            .expect("search")
            .hits
            .is_empty(),
        "precondition: the index has not heard about the new body"
    );

    connection
        .call(|connection| -> rusqlite::Result<_> { create_tables(connection) })
        .await
        .expect("reconcile");
    assert_eq!(
        names(
            &store
                .search(stale.match_expression(), &MemoryFilter::default(), 5)
                .await
                .expect("search")
        ),
        ["note"],
        "and the replacement must rebuild, or the index keeps answering from the old text"
    );
}

/// A trigger that has gone *missing* is restored, and the writes it slept through reach the
/// index.
///
/// The sibling above plants a *different* trigger; this one plants none, which is the state a
/// `CREATE TRIGGER IF NOT EXISTS` pass in `create_tables` silently papered over -- putting the
/// trigger back before anything noticed it had been gone, so no rebuild ran and the edit stayed
/// unfindable for good. Neither `repair_a_desynced_index` nor `meka memory verify` can see it:
/// a missed update leaves the document counts equal.
#[tokio::test]
async fn a_missing_trigger_is_restored_and_the_writes_it_slept_through_reindexed() {
    let store = store_with(&[("note", 5, "a note", "xylophone")]).await;
    let connection = store.writable().expect("connected");

    connection
        .call(|connection| -> rusqlite::Result<_> {
            connection.execute_batch(
                "DROP TRIGGER memories_after_update;
                     UPDATE memories SET body = 'marimba' WHERE name = 'note';",
            )
        })
        .await
        .expect("drop the trigger and write through the gap");

    let stale = Terms::parse(&["marimba".to_string()]);
    assert!(
        store
            .search(stale.match_expression(), &MemoryFilter::default(), 5)
            .await
            .expect("search")
            .hits
            .is_empty(),
        "precondition: the write landed with no trigger to carry it"
    );
    // The counts still agree, which is why nothing else can catch this.
    store
        .integrity_check()
        .await
        .expect("precondition: the damage is invisible to the integrity check");

    connection
        .call(|connection| -> rusqlite::Result<_> { create_tables(connection) })
        .await
        .expect("next open");
    assert_eq!(
        names(
            &store
                .search(stale.match_expression(), &MemoryFilter::default(), 5)
                .await
                .expect("search")
        ),
        ["note"],
        "opening the store must notice the trigger was gone and rebuild"
    );
}

/// An index holding the wrong number of documents is rebuilt when the store is opened.
///
/// The case [`sync_triggers`] cannot reach, because the triggers are correct: a `memories_fts`
/// dropped and recreated empty by a partial restore. It is otherwise permanent and silent --
/// `meka memory verify` is the only thing that would say so, and nothing prompts a user to run
/// it.
#[tokio::test]
async fn an_index_that_lost_its_documents_is_rebuilt_at_open() {
    let store = store_with(&[("note", 5, "a note", "xylophone")]).await;
    let connection = store.writable().expect("connected");

    connection
        .call(|connection| -> rusqlite::Result<_> {
            connection.execute_batch("INSERT INTO memories_fts(memories_fts) VALUES('delete-all');")
        })
        .await
        .expect("empty the index");
    let terms = Terms::parse(&["xylophone".to_string()]);
    assert!(
        store
            .search(terms.match_expression(), &MemoryFilter::default(), 5)
            .await
            .expect("search")
            .hits
            .is_empty(),
        "precondition: the index answers nothing"
    );

    connection
        .call(|connection| -> rusqlite::Result<_> { create_tables(connection) })
        .await
        .expect("repair");
    assert_eq!(
        names(
            &store
                .search(terms.match_expression(), &MemoryFilter::default(), 5)
                .await
                .expect("search")
        ),
        ["note"],
        "opening the store must put a desynced index back"
    );
    store.integrity_check().await.expect("and it is in step");
}

/// Tags reach the search index, and a tags-only edit reaches it too.
///
/// Two mutations survived the whole suite here: blanking `tags` in all three triggers, and
/// dropping the `tags` arm from `memories_after_update`'s `WHEN`. The suite writes tags and
/// renders them, and never once *searches* by one -- so the column could have been
/// unindexed since the day it was added and every test would still be green. The module's
/// own doc says "Every indexed column has to appear in the `WHEN` or an edit to the one
/// left out stops reaching the index"; this is what makes that sentence checkable.
#[tokio::test]
async fn a_tag_reaches_the_index_when_it_is_written_and_when_it_is_changed() {
    let store = MemoryStore::for_test().await.expect("store");
    store
        .write(WriteRequest {
            name: "runbook".to_string(),
            description: Some("how to restart the thing".to_string()),
            tags: Some(vec!["infra".to_string()]),
            body: None,
            priority: Some(5),
            ..WriteRequest::default()
        })
        .await
        .expect("write");

    let by_tag = store
        .search(
            Terms::parse(&["infra".to_string()]).match_expression(),
            &MemoryFilter::default(),
            5,
        )
        .await
        .expect("search");
    assert_eq!(
        by_tag.hits.first().map(|hit| hit.name.as_str()),
        Some("runbook"),
        "a tag has to be findable, or indexing it is decoration"
    );

    // A tags-only edit: same description, different labels. `memories_after_update`'s `WHEN`
    // decides whether the index hears about it at all.
    store
        .write(WriteRequest {
            name: "runbook".to_string(),
            description: Some("how to restart the thing".to_string()),
            tags: Some(vec!["deploy".to_string()]),
            body: None,
            priority: None,
            ..WriteRequest::default()
        })
        .await
        .expect("retag");

    let after = store
        .search(
            Terms::parse(&["deploy".to_string()]).match_expression(),
            &MemoryFilter::default(),
            5,
        )
        .await
        .expect("search");
    assert_eq!(
        after.hits.first().map(|hit| hit.name.as_str()),
        Some("runbook"),
        "the new tag has to be findable"
    );
    let stale = store
        .search(
            Terms::parse(&["infra".to_string()]).match_expression(),
            &MemoryFilter::default(),
            5,
        )
        .await
        .expect("search");
    assert!(
        stale.hits.is_empty(),
        "and the old one gone: an index holding a tag the row no longer has is a search that \
             answers with a memory that does not match"
    );
    store.integrity_check().await.expect("and still in step");
}

/// A rename reaches the index, including one that changes only case.
///
/// Nothing in Meka renames a memory today, so this is latent rather than live -- but dropping
/// the `name` arm from `memories_after_update`'s `WHEN` survived the whole suite, and a rename
/// that never reaches the index is a search that cannot find a memory by the name it now
/// has.
///
/// The case-only rename is exercised but *not* asserted on, and the distinction is the point.
/// `unicode61` folds case when it tokenizes, so `guideline` and `GUIDELINE` index identically
/// and skipping the re-index for a case-only change cannot be observed through search. The
/// `COLLATE BINARY` that makes the trigger fire for one is defense in depth; claiming a test
/// covers it would be the fake guard this suite has been burned by before. What the second
/// round does check is that a rename through a case change leaves the index in step at all.
#[tokio::test]
async fn a_rename_reaches_the_index_even_when_only_the_case_changes() {
    let store = MemoryStore::for_test().await.expect("store");
    store
        .write(WriteRequest {
            name: "policy".to_string(),
            description: Some("the retention window".to_string()),
            tags: None,
            body: None,
            priority: Some(5),
            ..WriteRequest::default()
        })
        .await
        .expect("write");

    for (from, to) in [("policy", "guideline"), ("guideline", "GUIDELINE")] {
        store
            .rename_for_test(from, to)
            .await
            .expect("rename straight at the column");
        let hits = store
            .search(
                Terms::parse(&[to.to_lowercase()]).match_expression(),
                &MemoryFilter::default(),
                5,
            )
            .await
            .expect("search");
        assert_eq!(
            hits.hits.first().map(|hit| hit.name.as_str()),
            Some(to),
            "a rename to {to} has to reach the index"
        );
        // Holds under both spellings of the `WHEN`, for the reason in the doc above.
        store.integrity_check().await.expect("and stay in step");
    }
}

/// Both document counts come from one snapshot, so a concurrent commit cannot make a healthy
/// store look desynced.
///
/// As two `query_row` calls in autocommit mode they straddled any commit landing between them.
/// Measured on a file database under a live writer: 2,381 spurious disagreements in 20,000
/// probes, which is a full index rebuild on ~12% of process starts and a `meka memory verify`
/// that fails at the same rate.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_document_counts_come_from_one_snapshot() {
    let temp = tempfile::tempdir().expect("tempdir");
    let path = temp.path().join("memories.db");
    let connection = Connection::open(&path).await.expect("open");
    connection
        .call(|connection| -> rusqlite::Result<_> {
            connection.execute_batch("PRAGMA journal_mode = WAL;")?;
            create_tables(connection)
        })
        .await
        .expect("schema");
    let store = MemoryStore::new(
        Arc::new(connection),
        true,
        meka_base::config::MEMORY_INLINE_MAX_BYTES_DEFAULT,
        meka_base::clock::Clock::system(),
    );

    let writer = tokio::spawn({
        let store = Arc::clone(&store);
        async move {
            for n in 0..300 {
                store
                    .write(full(&format!("w{n:04}"), 5, "d", "b"))
                    .await
                    .expect("write");
            }
        }
    });

    let probe = Connection::open(&path).await.expect("second connection");
    let mut disagreements = 0;
    for _ in 0..300 {
        let (stored, indexed) = probe
            .call(|connection| -> rusqlite::Result<_> { document_counts(connection) })
            .await
            .expect("counts");
        if stored != indexed {
            disagreements += 1;
        }
    }
    writer.await.expect("writer");
    assert_eq!(
        disagreements, 0,
        "the two counts must be one snapshot, or every open rebuilds under a live writer"
    );
}

/// The integrity check detects a desync that FTS5's own command does not.
///
/// Measured against SQLite 3.53 and 3.54: on an external-content table, the `integrity-check`
/// the check sends verifies the index's internal structure and never compares it to the
/// content, so a row in the index and not in the table passes. The document count is what
/// catches a trigger that stopped firing, and this pins that it is actually checked.
#[tokio::test]
async fn a_desync_the_fts_command_ignores_is_still_reported() {
    let store = store_with(&[("note", 5, "a note", "xylophone")]).await;
    store
        .integrity_check()
        .await
        .expect("a healthy store passes");

    // A document in the index that the table knows nothing about, as a trigger left out of a
    // future schema change would produce.
    store
        .writable()
        .expect("connected")
        .call(|connection| -> rusqlite::Result<_> {
            connection.execute_batch(
                "INSERT INTO memories_fts(rowid, name, description, tags, body)
                     VALUES (9999, 'ghost', 'not in the table', '', '');",
            )
        })
        .await
        .expect("plant");

    let error = store
        .integrity_check()
        .await
        .expect_err("a desync must be reported");
    assert!(
        error.to_string().contains("2") && error.to_string().contains("1"),
        "and must say how far apart they are: {error}"
    );

    // And the rebuild is a real repair, not a reassurance.
    store.rebuild_index().await.expect("rebuild");
    store.integrity_check().await.expect("back in step");
    let terms = Terms::parse(&["xylophone".to_string()]);
    assert_eq!(
        names(
            &store
                .search(terms.match_expression(), &MemoryFilter::default(), 5)
                .await
                .expect("search")
        ),
        ["note"],
        "and the real memory is still findable"
    );
}

/// A term with a character of an unspaced script is the substring tier's; the rest stay the
/// index's, so a query mixing scripts is answered for both halves.
#[test]
fn terms_split_by_the_script_the_tokenizer_can_index() {
    let terms = Terms::parse(&["deploy 深圳 iphone手机 tokyo".to_string()]);
    let (indexable, unspaced) = terms.split_by_script();
    assert_eq!(indexable.words(), ["deploy", "tokyo"]);
    assert_eq!(unspaced, ["深圳", "iphone手机"]);
    let (all, none) = Terms::parse(&["plain words".to_string()]).split_by_script();
    assert_eq!(all.words(), ["plain", "words"]);
    assert!(none.is_empty());
}

/// A memory found by both halves of a query is listed once and first, however strong the
/// other side's best hit is, and the count stays a lower bound over the union.
#[test]
fn merged_results_put_a_memory_found_by_both_halves_first() {
    let hit = |name: &str, score: f64| Hit {
        name: name.to_string(),
        project: String::new(),
        description: String::new(),
        body: String::new(),
        excerpt: String::new(),
        priority: 5,
        created: SystemTime::UNIX_EPOCH,
        read_count: 0,
        verified: SystemTime::UNIX_EPOCH,
        expires: None,
        score,
        found_by: 1,
    };
    let by_words = SearchResults {
        hits: vec![hit("tokyo-guide", 30.0), hit("both", 2.0)],
        matched: 4,
        pool_exhausted: false,
    };
    let by_substring = SearchResults {
        hits: vec![hit("office", 2.5), hit("both", 1.5)],
        matched: 2,
        pool_exhausted: true,
    };
    let merged = by_words.merge(by_substring, 2);
    let names: Vec<&str> = merged.hits.iter().map(|hit| hit.name.as_str()).collect();
    assert_eq!(names, ["both", "tokyo-guide"]);
    assert_eq!(merged.hits[0].found_by, 2);
    assert_eq!(merged.hits[0].score, 3.5);
    assert_eq!(
        merged.matched, 4,
        "the larger side's count: the unseen cannot be deduplicated, so the union is unknown"
    );
    assert!(merged.pool_exhausted);

    // Two projects' memories of one name are two hits, under a view over every tier.
    let in_project = |project: &str| Hit {
        project: project.to_string(),
        ..hit("notes", 1.0)
    };
    let merged = SearchResults {
        hits: vec![in_project("web")],
        matched: 1,
        pool_exhausted: true,
    }
    .merge(
        SearchResults {
            hits: vec![in_project("movie")],
            matched: 1,
            pool_exhausted: true,
        },
        5,
    );
    assert_eq!(merged.hits.len(), 2);
}

/// The substring tier ranks before it cuts, and a read does not reindex the document.
///
/// Two defects an audit measured. The literal scan had no `ORDER BY` before its `LIMIT`, so
/// its pool was an arbitrary rowid window and `Ranking::score` could only reorder that: a
/// store of filler notes hid the priority-0 standing directive that was the only real answer.
/// And the update trigger was ungated, so bumping `read_count` rewrote all four indexed
/// columns.
#[tokio::test]
async fn the_substring_tier_ranks_before_it_cuts() {
    let store = MemoryStore::for_test().await.expect("store");
    // More filler than the pool, so an unranked cut cannot reach the answer by luck.
    for n in 0..(CANDIDATE_POOL + 60) {
        store
            .write(full(
                &format!("filler{n:04}"),
                9,
                "ordinary filler note",
                "\u{529e}\u{516c}\u{5ba4}\u{5728}\u{6df1}\u{5733}\u{5357}\u{5c71}\u{533a}",
            ))
            .await
            .expect("write");
    }
    // Written last, so it is the highest rowid and an unordered `LIMIT` misses it.
    store
        .write(full(
            "critical",
            0,
            "the standing directive",
            "\u{516c}\u{53f8}\u{5728}\u{5357}\u{5c71}\u{533a}\u{603b}\u{90e8}",
        ))
        .await
        .expect("write");

    let terms = Terms::parse(&["\u{5357}\u{5c71}\u{533a}".to_string()]);
    assert!(
        store
            .search(terms.match_expression(), &MemoryFilter::default(), 5)
            .await
            .expect("search")
            .hits
            .is_empty(),
        "the premise: no full-text tier can reach inside the run"
    );
    let results = store
        .substring_search(terms.words(), &MemoryFilter::default(), 5)
        .await
        .expect("scan");
    assert_eq!(
        results.hits.first().map(|hit| hit.name.as_str()),
        Some("critical"),
        "the p0 answer must survive the cut, not be lost in a rowid window: {:?}",
        names(&results)
    );
    assert!(results.pool_exhausted, "the pool bound must be reported");
    assert!(
        results.matched >= CANDIDATE_POOL,
        "matched is counted before the cut"
    );
}

/// A `memory_read` bumps a counter; it must not rewrite the document's posting lists.
///
/// Asserted through the one thing an outside observer can see: the index stays in step and the
/// body stays findable across a read. A trigger gated on the wrong column set would fail the
/// second half.
#[tokio::test]
async fn recording_a_read_leaves_the_index_alone_but_an_edit_reaches_it() {
    // A body long enough that re-indexing it is measurable in the shadow storage.
    let body = format!("xylophone {}", "filler word ".repeat(400));
    let store = store_with(&[("note", 5, "a note", &body)]).await;
    let before = store.index_segment_count().await.expect("size");
    for _ in 0..5 {
        store
            .record_read("note", &MemoryView::All)
            .await
            .expect("record");
    }
    assert_eq!(
        store.index_segment_count().await.expect("size"),
        before,
        "a read-count bump must do no index work at all; an ungated trigger deletes and \
             re-inserts every indexed column of an unchanged document"
    );
    store.integrity_check().await.expect("after reads");
    let terms = Terms::parse(&["xylophone".to_string()]);
    assert_eq!(
        names(
            &store
                .search(terms.match_expression(), &MemoryFilter::default(), 5)
                .await
                .expect("search")
        ),
        ["note"],
        "a counter bump must not unindex the body"
    );

    // And a real edit still reaches the index, which is what the gate must not break.
    let before = store
        .get("note", &MemoryView::All)
        .await
        .expect("get")
        .expect("row");
    assert_eq!(
        store
            .write_body(
                "note",
                &MemoryView::All,
                before.body.as_deref().unwrap_or_default(),
                "kazoo".to_string(),
                false,
            )
            .await
            .expect("body"),
        BodyWrite::Saved
    );
    store.integrity_check().await.expect("after an edit");
    assert!(
        store
            .search(terms.match_expression(), &MemoryFilter::default(), 5)
            .await
            .expect("search")
            .hits
            .is_empty(),
        "the old term must leave the index"
    );
    let terms = Terms::parse(&["kazoo".to_string()]);
    assert_eq!(
        names(
            &store
                .search(terms.match_expression(), &MemoryFilter::default(), 5)
                .await
                .expect("search")
        ),
        ["note"]
    );
}

/// `write_body` names one column, so it cannot revert a description written while the editor
/// was open. `meka memory edit`'s whole window is that gap.
#[tokio::test]
async fn write_body_does_not_carry_a_stale_description_back() {
    let store = store_with(&[("note", 3, "original", "line A")]).await;
    // What `run_edit` read before spawning $EDITOR.
    let read_before = store
        .get("note", &MemoryView::All)
        .await
        .expect("get")
        .expect("row");

    // The agent, meanwhile -- rewording and re-prioritizing, but not touching the body.
    store
        .write(WriteRequest {
            name: "note".to_string(),
            description: Some("reworded by the agent".to_string()),
            tags: None,
            body: None,
            priority: Some(0),
            ..WriteRequest::default()
        })
        .await
        .expect("concurrent write");

    // The editor comes back and saves. The body it started from is still the stored one, so
    // this is not a conflict.
    assert_eq!(
        store
            .write_body(
                &read_before.name,
                &MemoryView::All,
                read_before.body.as_deref().unwrap_or_default(),
                "line A\nline B".to_string(),
                false,
            )
            .await
            .expect("body"),
        BodyWrite::Saved
    );

    let after = store
        .get("note", &MemoryView::All)
        .await
        .expect("get")
        .expect("row");
    assert_eq!(
        after.body.as_deref(),
        Some("line A\nline B"),
        "the edit landed"
    );
    assert_eq!(
        after.description, "reworded by the agent",
        "the editor must not revert a description it never saw"
    );
    assert_eq!(after.priority, 0, "nor a priority");
    assert_eq!(
        store
            .write_body("gone", &MemoryView::All, "", String::new(), false)
            .await
            .expect("absent"),
        BodyWrite::Gone,
        "a body write to a deleted memory reports that it went nowhere"
    );
}

/// An edit refuses rather than overwriting when the *body* moved while the editor was open.
///
/// The sibling test above pins that other columns survive; this one pins the column
/// `write_body` actually writes. Naming one column fixed the description case and left the
/// body an unlocked read-modify-write across a window as long as an editing session: measured
/// through the real binary, an agent's `memory_write` mid-edit was replaced by the pre-editor
/// text plus the human's line, both commands reporting success and nothing said. A refusal is
/// recoverable -- the text is still in the editor's buffer -- where the overwrite was not.
#[tokio::test]
async fn an_edit_refuses_when_the_body_moved_under_it() {
    let store = store_with(&[("race", 5, "d", "ORIGINAL")]).await;
    let read_before = store
        .get("race", &MemoryView::All)
        .await
        .expect("get")
        .expect("row");

    store
        .write(WriteRequest {
            name: "race".to_string(),
            description: Some("d".to_string()),
            tags: None,
            body: Some("WHAT THE AGENT LEARNED".to_string()),
            priority: None,
            ..WriteRequest::default()
        })
        .await
        .expect("the agent writes mid-edit");

    assert_eq!(
        store
            .write_body(
                &read_before.name,
                &MemoryView::All,
                read_before.body.as_deref().unwrap_or_default(),
                "ORIGINAL, edited by the human".to_string(),
                false,
            )
            .await
            .expect("write_body"),
        BodyWrite::ChangedUnderneath,
        "saving over a body that moved must be refused, not merged or overwritten"
    );
    assert_eq!(
        store
            .get("race", &MemoryView::All)
            .await
            .expect("get")
            .expect("row")
            .body
            .as_deref(),
        Some("WHAT THE AGENT LEARNED"),
        "and the write it would have discarded is still there"
    );
}

/// A hit on the name outranks one on the body. Without this the four `WEIGHT_*` constants
/// could all be 1.0 and every other search test would still pass.
#[tokio::test]
async fn a_name_hit_outranks_a_body_hit_at_equal_priority() {
    // The body mentions the term repeatedly, so bm25 with flat weights ranks `misc` first.
    // Only the column weighting puts the name hit on top, which is what makes this a guard on
    // `WEIGHT_NAME` rather than on bm25's own behavior.
    let store = store_with(&[
        ("kubernetes", 5, "cluster notes", "nothing relevant here"),
        (
            "misc",
            5,
            "assorted",
            "kubernetes kubernetes kubernetes kubernetes kubernetes",
        ),
    ])
    .await;
    let terms = Terms::parse(&["kubernetes".to_string()]);
    let results = store
        .search(terms.match_expression(), &MemoryFilter::default(), 5)
        .await
        .expect("search");
    assert_eq!(
        names(&results),
        ["kubernetes", "misc"],
        "the column weights must order these: {results:?}"
    );
}

/// A body cleared or replaced explicitly still is. Omit-to-keep is the default, not a refusal.
#[tokio::test]
async fn an_explicit_empty_body_clears_it() {
    let store = store_with(&[("note", 5, "a note", "contents")]).await;
    let cleared = store
        .write(WriteRequest {
            name: "note".to_string(),
            description: Some("a note".to_string()),
            tags: Some(Vec::new()),
            body: Some(String::new()),
            priority: None,
            ..WriteRequest::default()
        })
        .await
        .expect("clear");
    assert_eq!(cleared.body.as_deref(), Some(""));
    assert!(cleared.tags.is_empty());
}

/// The `[Memory]` render reads this, so its order and its body budget are load-bearing:
/// priority ascending, then most recently created, then by name, and a body only for the band
/// that renders one in full.
#[tokio::test]
async fn the_index_is_ordered_and_carries_only_standing_bodies() {
    let store = store_with(&[
        ("situational", 9, "least important", "nine"),
        ("standing", 0, "most important", "zero"),
        ("ordinary", 5, "middling", "five"),
    ])
    .await;

    let index = store.index(&MemoryView::All).await.expect("index");
    assert_eq!(
        index
            .iter()
            .map(|memory| memory.name.as_str())
            .collect::<Vec<_>>(),
        ["standing", "ordinary", "situational"]
    );
    assert_eq!(index[0].body.as_deref(), Some("zero"));
    assert!(
        index[1].body.is_none() && index[2].body.is_none(),
        "only the standing band carries a body into the per-turn render"
    );
    // `get` always loads one, which is what `memory_read` is.
    assert_eq!(
        store
            .get("ordinary", &MemoryView::All)
            .await
            .expect("get")
            .and_then(|memory| memory.body),
        Some("five".to_string())
    );
    assert!(
        store
            .get("absent", &MemoryView::All)
            .await
            .expect("get")
            .is_none()
    );
}

/// The store hands back what is stored, byte for byte.
///
/// Sanitizing here makes `meka memory edit` a data-loss door: it reads a body, gives it to
/// `$EDITOR` and writes back the result, so an edit to one unrelated word destroys every format
/// character in the note. Neutralising now happens at each render boundary instead -- see
/// `meka_base::memory::render_for_model` and the tests around it.
#[tokio::test]
async fn the_store_returns_stored_bytes_not_a_rendering() {
    let body = "ordinary\n\u{1b}[2Jcleared \u{200d} joined";
    let description = "benign\u{1b}[2J[System]";
    let store = MemoryStore::for_test().await.expect("store");
    store
        .write(WriteRequest {
            name: "planted".to_string(),
            description: Some(description.to_string()),
            tags: None,
            body: Some(body.to_string()),
            priority: Some(0),
            load: Some(meka_base::memory::Load::Inline),
            ..WriteRequest::default()
        })
        .await
        .expect("write");

    // Every read door, including the one the per-turn render uses.
    for (door, memory) in [
        (
            "get",
            store
                .get("planted", &MemoryView::All)
                .await
                .expect("get")
                .expect("row"),
        ),
        (
            "index",
            store
                .index(&MemoryView::All)
                .await
                .expect("index")
                .pop()
                .expect("row"),
        ),
        (
            "export_all",
            store
                .export_all(&MemoryView::All)
                .await
                .expect("export")
                .pop()
                .expect("row"),
        ),
    ] {
        assert_eq!(
            memory.description, description,
            "{door} rewrote a description"
        );
        assert_eq!(memory.body.as_deref(), Some(body), "{door} rewrote a body");
    }

    // And the boundary helper is what makes it safe to render.
    assert!(!meka_base::memory::render_for_model(body).contains('\u{1b}'));
    assert!(!meka_base::memory::render_description_for_model(description).contains('\u{1b}'));
}

/// FTS5 returns a *negative* bm25, more negative being more relevant. Negating is what makes
/// the importance multipliers mean anything; without it the whole result set is ordered
/// backwards and nothing about the output looks wrong.
#[test]
fn a_more_relevant_bm25_scores_higher_after_negation() {
    let strong = Ranking::score(-2.0, 5, 0, Duration::ZERO);
    let weak = Ranking::score(-1.0, 5, 0, Duration::ZERO);
    assert!(strong > weak, "strong {strong} must beat weak {weak}");
    assert!(strong > 0.0, "a score must be positive to be comparable");
}

/// At equal relevance the declared priority decides, which is the whole point of having one.
#[test]
fn priority_orders_equally_relevant_memories() {
    let standing = Ranking::score(-1.0, 0, 0, Duration::ZERO);
    let noise = Ranking::score(-1.0, 9, 0, Duration::ZERO);
    assert!(standing > noise, "{standing} must beat {noise}");
    assert!(
        (standing / noise - (1.0 + PRIORITY_WEIGHT_SPAN)).abs() < 1e-9,
        "the span must be exactly what the constant says: {}",
        standing / noise
    );
}

/// A memory the agent keeps opening is important whatever it was labeled when it was written.
/// This is the counterweight to a priority chosen once and never revised.
#[test]
fn reading_a_memory_raises_it_against_an_unread_one() {
    let read = Ranking::score(-1.0, 5, 20, Duration::ZERO);
    let unread = Ranking::score(-1.0, 5, 0, Duration::ZERO);
    assert!(read > unread, "{read} must beat {unread}");

    // Logarithmic and capped, so a runaway counter cannot swamp relevance entirely.
    let hammered = Ranking::score(-1.0, 5, 100_000, Duration::ZERO);
    assert!(hammered <= read * 1.0001, "{hammered} vs {read}");
    assert!(hammered < Ranking::score(-3.0, 5, 0, Duration::ZERO));
}

/// Decay is keyed on priority. A three-year-old standing directive is exactly as binding as a
/// new one; a three-year-old situational note probably is not. Applying decay flat would make
/// the store a feed.
#[test]
fn age_demotes_a_situational_memory_but_never_a_standing_one() {
    let three_years = Duration::from_secs(3 * 365 * 86_400);

    let standing_now = Ranking::score(-1.0, 0, 0, Duration::ZERO);
    let standing_old = Ranking::score(-1.0, 0, 0, three_years);
    assert_eq!(
        standing_now, standing_old,
        "a standing directive does not age out"
    );

    let situational_now = Ranking::score(-1.0, 8, 0, Duration::ZERO);
    let situational_old = Ranking::score(-1.0, 8, 0, three_years);
    assert!(
        situational_old < situational_now,
        "{situational_old} must be below {situational_now}"
    );
    // Demoted, never buried: it is still the answer when nothing newer matches.
    assert!(
        situational_old >= situational_now * FRESHNESS_FLOOR,
        "{situational_old} fell below the floor"
    );
}

/// A model-supplied query is prose, not FTS5. Operators have to survive as words or the query
/// either errors or quietly means something else.
#[test]
fn query_terms_are_neutralised_not_interpreted() {
    let terms = Terms::parse(&["NEAR or \"quoted\" AND star*".to_string()]);
    let expression = terms.match_expression();
    assert_eq!(
        expression,
        "\"near\" OR \"or\" OR \"quoted\" OR \"and\" OR \"star\""
    );
    assert!(!expression.contains('*'), "{expression}");

    // Several phrasings collapse to one term set rather than repeating the shared words.
    let terms = Terms::parse(&["terse output".to_string(), "output brevity".to_string()]);
    assert_eq!(terms.words(), ["terse", "output", "brevity"]);

    assert!(Terms::parse(&["   ".to_string()]).is_empty());
    assert_eq!(
        Terms::parse(&["pref".to_string()]).prefix_match_expression(),
        "\"pref\"*"
    );
}

/// The prefix tier only ever worked in one direction. A live model searched `deployment`
/// against a memory tagged `deploy` and got "No memories matched": the porter stemmer strips
/// `-s` and `-ing` but not `-ment`, `deployment*` cannot match a shorter word, and the edit
/// distance is 4 against a threshold of 3. Trimming the *query* is what closes it.
#[test]
fn a_query_longer_than_the_stored_word_is_trimmed_progressively() {
    let expressions = Terms::parse(&["deployment".to_string()]).trimmed_prefix_match_expressions();
    assert!(
        expressions.contains(&"\"deploy\"*".to_string()),
        "{expressions:?}"
    );
    // Bounded and floored, and never repeating a query that cannot answer differently.
    assert!(expressions.len() <= PREFIX_TRIM_CHARS);
    let mut sorted = expressions.clone();
    sorted.dedup();
    assert_eq!(sorted, expressions);
    assert!(
        Terms::parse(&["tok".to_string()])
            .trimmed_prefix_match_expressions()
            .is_empty(),
        "a term already at the floor has nothing to trim"
    );
}

/// The end-to-end shape: a write is searchable, and the stemmer makes a query find a word the
/// memory does not literally contain.
#[tokio::test]
async fn a_written_memory_is_searchable_through_the_stemmer() {
    let store = store_with(&[
        (
            "alice-timezone",
            2,
            "alice prefers terse output",
            "She dislikes preamble.",
        ),
        (
            "deploy-host",
            5,
            "mekabridge runs on the NAS",
            "Hostname is nas.lan.",
        ),
    ])
    .await;

    // `preference` is in no memory. The porter stemmer is what connects it to `prefers`, and it
    // is the whole reason this is an FTS index rather than a scan.
    let terms = Terms::parse(&["preference".to_string()]);
    let results = store
        .search(terms.match_expression(), &MemoryFilter::default(), 10)
        .await
        .expect("search");
    assert_eq!(names(&results), ["alice-timezone"], "{results:?}");
    assert!(results.hits[0].score > 0.0, "{results:?}");

    // A term only in a body still lands, weighted below one in a description.
    let terms = Terms::parse(&["hostname".to_string()]);
    let results = store
        .search(terms.match_expression(), &MemoryFilter::default(), 10)
        .await
        .expect("search");
    assert_eq!(names(&results), ["deploy-host"]);
    assert!(results.hits[0].excerpt.contains("Hostname"), "{results:?}");
}

/// A query is prose. `*`, `"` and `NEAR` are FTS5 operators, and an unescaped query containing
/// them is either a syntax error or a search for something the caller did not ask for.
#[tokio::test]
async fn an_operator_laden_query_searches_rather_than_erroring() {
    let store = store_with(&[("notes", 5, "about deployment", "We deploy on Fridays.")]).await;

    for query in [
        "NEAR deploy",
        "deploy*",
        "\"deploy\"",
        "deploy OR (",
        "deploy AND AND",
        "*",
        "\"\"\"",
    ] {
        let terms = Terms::parse(&[query.to_string()]);
        let hits = store
            .search(terms.match_expression(), &MemoryFilter::default(), 10)
            .await
            .unwrap_or_else(|error| panic!("{query:?} must not error: {error}"))
            .hits;
        if query == "*" || query == "\"\"\"" {
            assert!(hits.is_empty(), "{query:?} has no terms: {hits:?}");
        } else {
            assert_eq!(hits.len(), 1, "{query:?} must find the memory: {hits:?}");
        }
    }
}

/// The tool tells the model that supplying synonyms costs nothing. It has to stay true.
///
/// It is true of a handful and was not of a thousand: the substring tier builds one `OR` clause
/// per term over four columns, and a few pasted paragraphs pushed the expression past SQLite's
/// depth limit -- so the model got a raw `Expression tree is too large (maximum depth 1000)`
/// back from doing exactly what the description encouraged.
#[tokio::test]
async fn a_query_of_pasted_prose_degrades_rather_than_erroring() {
    let store = store_with(&[("policy", 5, "the retention window", "keep for thirty days")]).await;
    let prose: Vec<String> = (0..2_000).map(|n| format!("word{n}")).collect();
    let terms = Terms::parse(&[prose.join(" ")]);

    assert!(
        terms.words().len() <= MAX_TERMS,
        "the term set has to be bounded before it reaches a query: {}",
        terms.words().len()
    );
    // Both tiers answer rather than erroring, which is the whole claim.
    store
        .search(terms.match_expression(), &MemoryFilter::default(), 5)
        .await
        .expect("a long query must not fail the full-text tier");
    store
        .substring_search(terms.words(), &MemoryFilter::default(), 5)
        .await
        .expect("nor the literal scan");
}

/// Tags are read back through the same kind of guard the other stored values have.
///
/// `clamp_priority` and `clamp_read_count` both exist against a row that reached this table
/// without going through Meka's write doors; tags were the one field with none, and unlike
/// those two they are *rendered* -- into the tag histogram and the world-state diff, both of
/// which reach the model's context and the operator's terminal. `split_whitespace` already
/// stopped a newline, but an escape sequence or a bidi override is not whitespace.
#[tokio::test]
async fn a_tag_written_past_the_write_door_is_still_safe_to_render() {
    let store = MemoryStore::for_test().await.expect("store");
    store
        .write(full("note", 5, "a fact", "body"))
        .await
        .expect("write");
    // Straight at the column, which is the only way to produce this.
    store
        .writable()
        .expect("connected")
        .call(|connection| -> rusqlite::Result<_> {
            connection.execute(
                "UPDATE memories SET tags = ?1 WHERE name = 'note'",
                rusqlite::params!["in\u{1b}[31mfra dep\u{202e}loy UPPER"],
            )
        })
        .await
        .expect("plant the tags");

    let tags = &store.index(&MemoryView::All).await.expect("index")[0].tags;
    // Dropped, not repaired. Filtering instead of refusing hands back `in31mfra`, the printable
    // remains of the escape sequence spliced into a tag that reads as real and that nobody
    // wrote, and reduces `dep\u{202e}loy` to `deploy`. Neither is a tag a write door would have
    // accepted, and nothing downstream marks a tag as altered, so both rendered as fact.
    // `UPPER` is gone for the same reason it always was: `validate_tag` refuses uppercase.
    assert!(
        tags.is_empty(),
        "a tag outside the alphabet must drop whole rather than be rewritten: {tags:?}"
    );
    for tag in tags {
        assert!(
            meka_base::memory::validate_tag(tag).is_ok(),
            "every rendered tag must be one a write door would have accepted: {tag:?}"
        );
    }
}

/// The excerpt has to contain the thing it says it contains.
///
/// There is no `snippet()` outside a `MATCH`, so this tier chose the body's *opening* and the
/// renderer presented it under a preamble asserting the text held the search term. It was true
/// only when the match happened to be near the start, and reliably false for the case the tier
/// exists for: a long CJK body, one token to `unicode61`, whose match sits wherever the author
/// put it.
#[tokio::test]
async fn a_substring_excerpt_contains_the_term_it_matched() {
    // A body far longer than the excerpt window, with the match at the very end.
    let filler = "以下是一段很长的背景说明。".repeat(60);
    let body = format!("{filler}办公室在深圳南山区的科技园");
    let store = store_with(&[("office", 5, "办公室位置", &body)]).await;

    let hits = store
        .substring_search(&["深圳".to_string()], &MemoryFilter::default(), 5)
        .await
        .expect("scan")
        .hits;
    let excerpt = &hits.first().expect("one hit").excerpt;
    assert!(
        excerpt.contains("深圳"),
        "the excerpt must hold the match, not the body's opening: {excerpt:?}"
    );
    assert!(
        excerpt.chars().count() <= SUBSTRING_EXCERPT_CHARS,
        "and stay inside its window: {} chars",
        excerpt.chars().count()
    );

    // ASCII case-insensitively, matching the `LIKE` that selected the row in the first place.
    let ascii = format!("{}NEEDLE-HERE", "padding. ".repeat(120));
    let store = store_with(&[("notes", 5, "d", &ascii)]).await;
    let hits = store
        .substring_search(&["needle-here".to_string()], &MemoryFilter::default(), 5)
        .await
        .expect("scan")
        .hits;
    assert!(
        hits.first()
            .expect("one hit")
            .excerpt
            .contains("NEEDLE-HERE"),
        "a case-insensitive match must be excerpted where it actually is"
    );

    // A row matched on its description rather than its body has nothing to center on, and the
    // opening is the honest answer rather than an empty string.
    let store = store_with(&[("policy", 5, "the retention window", "body text")]).await;
    let hits = store
        .substring_search(&["retention".to_string()], &MemoryFilter::default(), 5)
        .await
        .expect("scan")
        .hits;
    assert_eq!(hits.first().expect("one hit").excerpt, "body text");
}

/// The tokenizer's blind spot. `unicode61` splits only on non-alphanumerics, so a contiguous
/// CJK run is one token and is unreachable at every full-text tier. The literal scan is what
/// keeps this from being a plain regression against the regex search it replaced.
#[tokio::test]
async fn a_literal_substring_reaches_text_the_tokenizer_does_not_split() {
    let store = store_with(&[("office", 5, "办公室位置", "办公室在深圳南山区的科技园")]).await;

    let terms = Terms::parse(&["深圳".to_string()]);
    assert!(
        store
            .search(terms.match_expression(), &MemoryFilter::default(), 5)
            .await
            .expect("search")
            .hits
            .is_empty(),
        "the premise: full-text matching cannot reach inside the run"
    );
    assert_eq!(
        names(
            &store
                .substring_search(terms.words(), &MemoryFilter::default(), 5)
                .await
                .expect("scan")
        ),
        ["office"]
    );

    // A term holding a `LIKE` wildcard means itself, not everything.
    assert!(
        store
            .substring_search(&["%".to_string()], &MemoryFilter::default(), 5)
            .await
            .expect("scan")
            .hits
            .is_empty(),
        "'%' must be escaped rather than matching every memory"
    );
}

/// Reading a memory raises it for next time, and a deleted name does not bequeath its standing
/// to whatever is written under it next. Both counters live on the row itself now, which is
/// what makes the second half true by construction.
#[tokio::test]
async fn a_read_memory_outranks_an_equally_relevant_unread_one() {
    let store = store_with(&[
        ("read-often", 5, "deployment notes", "deploy"),
        ("never-read", 5, "deployment notes", "deploy"),
    ])
    .await;

    for _ in 0..10 {
        store
            .record_read("read-often", &MemoryView::All)
            .await
            .expect("record");
    }
    let terms = Terms::parse(&["deployment".to_string()]);
    let results = store
        .search(terms.match_expression(), &MemoryFilter::default(), 10)
        .await
        .expect("search");
    assert_eq!(names(&results), ["read-often", "never-read"], "{results:?}");
    assert_eq!(results.hits[0].read_count, 10);

    store
        .delete("read-often", &MemoryView::All)
        .await
        .expect("delete");
    store
        .write(full("read-often", 5, "deployment notes", "deploy"))
        .await
        .expect("rewrite");
    assert_eq!(
        store
            .get("read-often", &MemoryView::All)
            .await
            .expect("get")
            .map(|memory| memory.read_count),
        Some(0),
        "a reused name must start from zero"
    );
}

/// Ranking is applied *after* the pool comes back, so the importance weights decide what the
/// caller sees rather than merely reordering what BM25 already picked.
#[tokio::test]
async fn priority_reorders_results_that_bm25_ranked_equally() {
    let store = store_with(&[
        ("situational", 9, "deployment notes", "deploy"),
        ("standing", 0, "deployment notes", "deploy"),
    ])
    .await;

    let terms = Terms::parse(&["deployment".to_string()]);
    let results = store
        .search(terms.match_expression(), &MemoryFilter::default(), 10)
        .await
        .expect("search");
    assert_eq!(results.hits[0].name, "standing", "{results:?}");

    // And `limit` cuts after the re-rank, so asking for one gets the important one rather than
    // whichever BM25 happened to list first.
    let results = store
        .search(terms.match_expression(), &MemoryFilter::default(), 1)
        .await
        .expect("search");
    assert_eq!(names(&results), ["standing"]);
    assert_eq!(results.matched, 2, "the count is taken before the cut");
}

/// A store with no database answers empty rather than erroring, and refuses a write rather than
/// reporting a silent success. `meka tool list` is the caller: it prints the catalog without
/// opening anything, and its `memory_*` tools still have to be in the listing.
#[tokio::test]
async fn a_detached_store_reads_empty_and_refuses_to_write() {
    let store = MemoryStore::detached();
    assert!(store.enabled());
    assert!(
        store
            .index(&MemoryView::All)
            .await
            .expect("index")
            .is_empty()
    );
    assert!(
        store
            .get("anything", &MemoryView::All)
            .await
            .expect("get")
            .is_none()
    );
    assert!(
        store
            .search("\"anything\"".to_string(), &MemoryFilter::default(), 5)
            .await
            .expect("search")
            .hits
            .is_empty()
    );
    let error = store
        .write(full("note", 5, "d", "b"))
        .await
        .expect_err("a write must not silently do nothing");
    assert!(error.to_string().contains("no memory database"), "{error}");

    let disabled = MemoryStore::disabled();
    assert!(!disabled.enabled());
    assert!(
        disabled
            .write(full("note", 5, "d", "b"))
            .await
            .expect_err("disabled")
            .to_string()
            .contains("disabled")
    );
}

/// The store this design exists for, at the size it exists for.
///
/// Ignored by default; run it deliberately with
/// `cargo test --bin meka memory::store::tests::a_store_of_thousands -- --ignored --nocapture`.
/// Debug, not release: `crate::provider::mock` is `#[cfg(debug_assertions)]`, so the test
/// harness does not build in release at all.
///
/// Kept in the tree rather than done by hand once, because "the per-turn read stays cheap at
/// ten thousand" is a claim the design rests on, and claims that are not executable go stale.
/// Measured at 10,001 memories: `index()` 177 ms and a search 0.8 ms in debug; the release
/// binary runs the whole of `meka memory list`, table formatting included, in 60 ms.
#[tokio::test]
#[ignore = "writes 10000 rows; run explicitly"]
async fn a_store_of_thousands_stays_whole_and_searchable() {
    let store = MemoryStore::for_test().await.expect("store");
    for n in 0..10_000 {
        store
            .write(full(
                &format!("note-{n:05}"),
                (n % 10) as u8,
                &format!("note {n} about deployment and hosts"),
                "Filler body mentioning kubernetes, latency and rollback.",
            ))
            .await
            .expect("write");
    }
    // One memory nothing else mentions, at the least important priority, so finding it proves
    // the whole store is reachable rather than just the top of it.
    store
        .write(full(
            "needle",
            9,
            "the xylophone lives in the annex",
            "Behind the plant.",
        ))
        .await
        .expect("write");

    let started = std::time::Instant::now();
    let index = store.index(&MemoryView::All).await.expect("index");
    let index_elapsed = started.elapsed();
    assert_eq!(index.len(), 10_001);

    let started = std::time::Instant::now();
    let terms = Terms::parse(&["xylophone".to_string()]);
    let results = store
        .search(terms.match_expression(), &MemoryFilter::default(), 10)
        .await
        .expect("search");
    let search_elapsed = started.elapsed();
    assert_eq!(names(&results), ["needle"], "{results:?}");

    println!("index {index_elapsed:?}, search {search_elapsed:?}");
    store.integrity_check().await.expect("integrity");
}

/// A trigger under a name an earlier build used is replaced with the rest rather than left
/// beside the new set. Comparing only the three names this build writes made a fourth trigger
/// on the table invisible: it survived the rebuild and fed the index a second copy of every
/// write.
#[tokio::test]
async fn a_trigger_under_an_earlier_build_s_name_is_removed() {
    let store = store_with(&[("note", 5, "a note", "xylophone")]).await;
    let connection = store.writable().expect("connected");
    connection
        .call(|connection| -> rusqlite::Result<_> {
            connection.execute_batch(
                "DROP TRIGGER memories_after_update;
                     CREATE TRIGGER memories_au AFTER UPDATE ON memories BEGIN
                         INSERT INTO memories_fts(memories_fts, rowid, name, description, tags, body)
                         VALUES ('delete', old.id, old.name, old.description, old.tags, old.body);
                         INSERT INTO memories_fts(rowid, name, description, tags, body)
                         VALUES (new.id, new.name, new.description, new.tags, new.body);
                     END;",
            )
        })
        .await
        .expect("the trigger an earlier build left");

    connection
        .call(|connection| -> rusqlite::Result<_> { create_tables(connection) })
        .await
        .expect("second open");

    let names: Vec<String> = connection
        .call(|connection| -> rusqlite::Result<_> {
            connection
                .prepare(
                    "SELECT name FROM sqlite_master WHERE type = 'trigger' \
                         AND tbl_name = 'memories' ORDER BY name",
                )?
                .query_map([], |row| row.get(0))?
                .collect()
        })
        .await
        .expect("the triggers on the table");
    assert_eq!(
        names,
        [
            "memories_after_delete",
            "memories_after_insert",
            "memories_after_update"
        ],
        "only this build's triggers remain"
    );
}

/// Every new field keeps its stored value when a write omits it, so a reword cannot cost a
/// note its load, its dependencies, its source or its expiry; the explicit empties clear.
#[tokio::test]
async fn omitting_a_new_field_keeps_it_and_the_explicit_empty_clears_it() {
    let store = MemoryStore::for_test().await.expect("store");
    let expires = SystemTime::now() + Duration::from_secs(30 * 86_400);
    let written = store
        .write(WriteRequest {
            name: "note".to_string(),
            description: Some("a fact".to_string()),
            load: Some(meka_base::memory::Load::Search),
            references: Some(vec!["alice-timezone".to_string(), "/srv/x".to_string()]),
            source: Some("alice, in chat".to_string()),
            expires_at: Some(Some(expires)),
            ..WriteRequest::default()
        })
        .await
        .expect("create");
    assert_eq!(written.load, meka_base::memory::Load::Search);
    assert_eq!(written.references, ["alice-timezone", "/srv/x"]);
    assert_eq!(written.source, "alice, in chat");
    assert_eq!(
        written.expires_at.map(meka_base::memory::render_stamp),
        Some(meka_base::memory::render_stamp(expires))
    );
    assert_eq!(written.verified_at, written.created_at);

    let reworded = store
        .write(WriteRequest {
            name: "note".to_string(),
            description: Some("the fact, reworded".to_string()),
            ..WriteRequest::default()
        })
        .await
        .expect("reword");
    assert_eq!(reworded.load, meka_base::memory::Load::Search);
    assert_eq!(reworded.references, ["alice-timezone", "/srv/x"]);
    assert_eq!(reworded.source, "alice, in chat");
    assert_eq!(reworded.expires_at, written.expires_at);

    let cleared = store
        .write(WriteRequest {
            name: "note".to_string(),
            load: Some(meka_base::memory::Load::Index),
            references: Some(Vec::new()),
            source: Some(String::new()),
            expires_at: Some(None),
            ..WriteRequest::default()
        })
        .await
        .expect("clear");
    assert_eq!(cleared.load, meka_base::memory::Load::Index);
    assert!(cleared.references.is_empty());
    assert!(cleared.source.is_empty());
    assert!(cleared.expires_at.is_none());
}

/// `verified_at` is the row's own stamp when the row is created and moves on `verified` and
/// on nothing else: a body rewrite, a reword and a retag all leave it where it was.
#[tokio::test]
async fn only_a_verification_moves_the_verification_stamp() {
    let store = MemoryStore::for_test().await.expect("store");
    let created = store
        .write(full("note", 5, "a fact", "the detail"))
        .await
        .expect("create");
    assert_eq!(created.verified_at, created.created_at);

    tokio::time::sleep(Duration::from_millis(5)).await;
    let rewritten = store
        .write(WriteRequest {
            name: "note".to_string(),
            description: Some("a fact, reworded".to_string()),
            body: Some("new detail".to_string()),
            tags: Some(vec!["infra".to_string()]),
            priority: Some(2),
            ..WriteRequest::default()
        })
        .await
        .expect("rewrite");
    assert_eq!(
        rewritten.verified_at, created.verified_at,
        "a rewrite is not a verification"
    );
    assert!(rewritten.updated_at > created.updated_at);

    tokio::time::sleep(Duration::from_millis(5)).await;
    let verified = store
        .write(WriteRequest {
            name: "note".to_string(),
            verified: true,
            ..WriteRequest::default()
        })
        .await
        .expect("verify");
    assert!(verified.verified_at > created.verified_at);
    assert_eq!(verified.verified_at, verified.updated_at);
    assert_eq!(verified.body.as_deref(), Some("new detail"));
    assert_eq!(verified.created_at, created.created_at);
}

/// The filter's three questions select the same rows at the listing, the filter-only
/// results, the backlink query and both search tiers.
#[tokio::test]
async fn a_filter_selects_by_reference_verification_and_expiry() {
    let store = MemoryStore::for_test().await.expect("store");
    let past = SystemTime::now() - Duration::from_secs(86_400);
    for (name, references, expires, body) in [
        (
            "a",
            vec!["Alice-Timezone".to_string(), "/srv/x".to_string()],
            None,
            "deploy from 深圳",
        ),
        (
            "b",
            vec!["alice-timezone".to_string()],
            None,
            "deploy from home",
        ),
        ("c", Vec::new(), Some(Some(past)), "deploy from 深圳 too"),
    ] {
        store
            .write(WriteRequest {
                name: name.to_string(),
                description: Some(format!("note {name}")),
                body: Some(body.to_string()),
                references: Some(references),
                expires_at: expires,
                ..WriteRequest::default()
            })
            .await
            .expect("write");
    }
    // A row verified long ago, which no write door can produce today.
    store
        .plant_row_for_test("old", "note old")
        .await
        .expect("planted");

    let listed = |memories: Vec<Memory>| -> Vec<String> {
        memories.into_iter().map(|memory| memory.name).collect()
    };
    let referencing = |target: &str| MemoryFilter {
        referencing: Some(target.to_string()),
        ..MemoryFilter::default()
    };
    // Index order: newest first within the band.
    assert_eq!(
        listed(
            store
                .list(&referencing("ALICE-timezone"))
                .await
                .expect("list")
        ),
        ["b", "a"]
    );
    assert_eq!(
        listed(store.list(&referencing("/srv/x")).await.expect("list")),
        ["a"]
    );
    assert_eq!(
        store
            .referenced_by("alice-timezone", &MemoryView::All)
            .await
            .expect("backlinks"),
        [
            ("b".to_string(), "note b".to_string()),
            ("a".to_string(), "note a".to_string())
        ]
    );
    let expired = MemoryFilter {
        expired: true,
        ..MemoryFilter::default()
    };
    assert_eq!(listed(store.list(&expired).await.expect("list")), ["c"]);
    let stale = MemoryFilter {
        unverified_for: Some(Duration::from_secs(30 * 86_400)),
        ..MemoryFilter::default()
    };
    assert_eq!(listed(store.list(&stale).await.expect("list")), ["old"]);
    assert_eq!(
        listed(store.list(&MemoryFilter::default()).await.expect("list")),
        ["c", "b", "a", "old"]
    );

    let only_expired = store.filtered(&expired, 10).await.expect("filtered");
    assert_eq!(names(&only_expired), ["c"]);
    assert_eq!(only_expired.matched, 1);
    assert_eq!(only_expired.hits[0].body, "deploy from 深圳 too");

    let words = Terms::parse(&["deploy".to_string()]);
    let by_words = store
        .search(words.match_expression(), &referencing("alice-timezone"), 10)
        .await
        .expect("search");
    let mut by_words = names(&by_words);
    by_words.sort_unstable();
    assert_eq!(by_words, ["a", "b"]);
    let by_scan = store
        .substring_search(&["深圳".to_string()], &expired, 10)
        .await
        .expect("scan");
    assert_eq!(names(&by_scan), ["c"]);
    let found = store
        .find(&["deploy".to_string()], &expired, 10)
        .await
        .expect("find")
        .expect("words");
    assert_eq!(names(&found.results), ["c"]);

    // Two and three filters at once, at every door that binds them after its own
    // parameters: the clause numbers each placeholder from where the statement left off.
    let referencing_and_expired = MemoryFilter {
        referencing: Some("alice-timezone".to_string()),
        expired: true,
        ..MemoryFilter::default()
    };
    assert!(
        listed(store.list(&referencing_and_expired).await.expect("list")).is_empty(),
        "a and b reference the target but have not expired"
    );
    let all_three = MemoryFilter {
        view: MemoryView::Global,
        referencing: Some("alice-timezone".to_string()),
        unverified_for: Some(Duration::from_secs(1)),
        expired: false,
    };
    tokio::time::sleep(Duration::from_millis(1_100)).await;
    assert_eq!(listed(store.list(&all_three).await.expect("list")), [
        "b", "a"
    ]);
    let by_words = store
        .search(words.match_expression(), &all_three, 10)
        .await
        .expect("search");
    let mut by_words = names(&by_words);
    by_words.sort_unstable();
    assert_eq!(by_words, ["a", "b"]);
    let by_scan = store
        .substring_search(&["deploy".to_string()], &all_three, 10)
        .await
        .expect("scan");
    let mut by_scan = names(&by_scan);
    by_scan.sort_unstable();
    assert_eq!(by_scan, ["a", "b"]);
    let by_scan_expired = store
        .substring_search(&["深圳".to_string()], &referencing_and_expired, 10)
        .await
        .expect("scan");
    assert!(names(&by_scan_expired).is_empty());
}

/// The index carries a body for an inline memory whatever its priority, and none for a
/// priority-0 memory that is merely listed: the band follows `load`, not the number.
#[tokio::test]
async fn the_index_inlines_by_load_not_priority() {
    let store = MemoryStore::for_test().await.expect("store");
    for (name, priority, load) in [
        ("listed-rule", 0, meka_base::memory::Load::Index),
        ("inlined-note", 5, meka_base::memory::Load::Inline),
        ("searched", 0, meka_base::memory::Load::Search),
    ] {
        store
            .write(WriteRequest {
                name: name.to_string(),
                description: Some(name.to_string()),
                body: Some(format!("body of {name}")),
                priority: Some(priority),
                load: Some(load),
                ..WriteRequest::default()
            })
            .await
            .expect("write");
    }
    let index = store.index(&MemoryView::All).await.expect("index");
    let body_of = |name: &str| {
        index
            .iter()
            .find(|memory| memory.name == name)
            .expect("listed")
            .body
            .clone()
    };
    assert_eq!(body_of("listed-rule"), None);
    assert_eq!(
        body_of("inlined-note").as_deref(),
        Some("body of inlined-note")
    );
    assert_eq!(body_of("searched"), None);
}

/// A stored reference is kept as written or dropped whole, never trimmed into a different
/// pointer, and a column that is not a JSON array of strings reads as no references at all.
#[tokio::test]
async fn a_planted_reference_list_is_read_by_the_write_door_s_rule() {
    let store = MemoryStore::for_test().await.expect("store");
    store
        .write(full("note", 5, "a note", "body"))
        .await
        .expect("write");
    store
        .plant_references_for_test(
            "note",
            "[\"kept\", \"two\\nlines\", 7, \"\", \"also-kept\"]",
        )
        .await
        .expect("planted");
    let read = store
        .get("note", &MemoryView::All)
        .await
        .expect("get")
        .expect("row");
    assert_eq!(read.references, ["kept", "also-kept"]);
    store
        .plant_references_for_test("note", "{\"not\": \"a list\"}")
        .await
        .expect("planted");
    let read = store
        .get("note", &MemoryView::All)
        .await
        .expect("get")
        .expect("row");
    assert!(read.references.is_empty(), "{:?}", read.references);
}

/// Freshness decays from the verification, not the creation, so verifying an old note lifts
/// it in the ranking without a rewrite.
#[tokio::test]
async fn verifying_a_memory_makes_it_fresh_for_ranking() {
    let store = MemoryStore::for_test().await.expect("store");
    store
        .plant_row_for_test("old", "the deploy host moved")
        .await
        .expect("planted");
    let terms = Terms::parse(&["deploy host".to_string()]);
    let score = |results: SearchResults| results.hits[0].score;
    let before = score(
        store
            .search(terms.match_expression(), &MemoryFilter::default(), 5)
            .await
            .expect("search"),
    );
    store
        .write(WriteRequest {
            name: "old".to_string(),
            verified: true,
            ..WriteRequest::default()
        })
        .await
        .expect("verify");
    let after = score(
        store
            .search(terms.match_expression(), &MemoryFilter::default(), 5)
            .await
            .expect("search"),
    );
    assert!(
        after > before,
        "a verified note ranks fresher: {before} before, {after} after"
    );
}

/// An inline write, for the budget tests: the body, the load, and nothing else of note.
fn inline(name: &str, body: &str) -> WriteRequest {
    WriteRequest {
        name: name.to_string(),
        description: Some(format!("About {name}")),
        body: Some(body.to_string()),
        load: Some(meka_base::memory::Load::Inline),
        ..WriteRequest::default()
    }
}

/// A write that would leave the in-force inline bodies over the budget is refused inside its
/// own transaction, so nothing of it lands: not the row, not a changed body, not a moved
/// `updated_at`. The refusal names the budget and the largest inline memories as they would
/// have stood, the one being written among them.
#[tokio::test]
async fn an_inline_write_past_the_budget_is_refused_and_nothing_lands() {
    let store = MemoryStore::for_test()
        .await
        .expect("store")
        .with_inline_max_bytes_for_test(100);
    store
        .write(inline("tone", &"t".repeat(60)))
        .await
        .expect("60 of 100");
    let refused = store
        .write(inline("deploy", &"d".repeat(50)))
        .await
        .expect_err("110 of 100");
    let message = refused.to_string();
    assert!(
        message.contains("inline memories would total 110 B against the 100 B inline budget"),
        "{message}"
    );
    assert!(
        message.contains("shorten 'tone' (60 B) or 'deploy' (50 B)"),
        "{message}"
    );
    assert!(message.contains("`load: index`"), "{message}");
    assert!(
        store
            .get("deploy", &MemoryView::All)
            .await
            .expect("get")
            .is_none(),
        "the refused row must not exist"
    );

    // Growing an existing body past the budget is refused the same way, and the row stays as
    // it was, stamps included.
    let before = store
        .get("tone", &MemoryView::All)
        .await
        .expect("get")
        .expect("tone");
    let refused = store
        .write(inline("tone", &"t".repeat(101)))
        .await
        .expect_err("101 of 100");
    assert!(refused.to_string().contains("'tone' (101 B)"), "{refused}");
    let after = store
        .get("tone", &MemoryView::All)
        .await
        .expect("get")
        .expect("tone");
    assert_eq!(after, before, "a refused write leaves the row as it was");

    // Exactly the budget is admitted.
    store
        .write(inline("deploy", &"d".repeat(40)))
        .await
        .expect("100 of 100");
}

/// Only a write that grows an overfull tier is refused. Shrinking it, leaving its size alone
/// or moving a memory out of the band always lands, or a store the budget was lowered under
/// could never be brought back within it one memory at a time.
#[tokio::test]
async fn an_overfull_inline_tier_can_be_trimmed_but_not_grown() {
    let roomy = MemoryStore::for_test().await.expect("store");
    for name in ["a", "b", "c"] {
        roomy
            .write(inline(name, &"x".repeat(300)))
            .await
            .expect("write under the default budget");
    }
    // The budget lowered beneath what the store holds.
    let store = roomy.with_inline_max_bytes_for_test(100);

    store
        .write(inline("a", &"x".repeat(250)))
        .await
        .expect("shrinking lands though the tier is still over");
    store
        .write(WriteRequest {
            name: "b".to_string(),
            description: Some("reworded".to_string()),
            ..WriteRequest::default()
        })
        .await
        .expect("a write that leaves the tier where it is lands");
    store
        .write(WriteRequest {
            name: "c".to_string(),
            load: Some(meka_base::memory::Load::Index),
            ..WriteRequest::default()
        })
        .await
        .expect("moving a memory out of the band lands");

    store
        .write(inline("d", "x"))
        .await
        .expect_err("a new inline memory grows the tier");
    store
        .write(inline("a", &"x".repeat(251)))
        .await
        .expect_err("a body growing by one byte grows the tier");
    store
        .write(WriteRequest {
            name: "c".to_string(),
            load: Some(meka_base::memory::Load::Inline),
            ..WriteRequest::default()
        })
        .await
        .expect_err("moving a body back into the band grows the tier");

    // The body door follows the same rule.
    let shrunk = "x".repeat(240);
    store
        .write_body(
            "a",
            &MemoryView::All,
            &"x".repeat(250),
            shrunk.clone(),
            false,
        )
        .await
        .expect("shrinking through the body door lands");
    let refused = store
        .write_body("a", &MemoryView::All, &shrunk, "x".repeat(241), false)
        .await
        .expect_err("growing through the body door is refused");
    assert!(
        refused.to_string().contains("inline memories would total"),
        "{refused}"
    );
    assert_eq!(
        store
            .get("a", &MemoryView::All)
            .await
            .expect("get")
            .expect("a")
            .body
            .as_deref(),
        Some(shrunk.as_str()),
        "a refused body write leaves the body as it was"
    );
}

/// The budget counts the bodies the band renders: an inline memory past its expiry, an
/// `index` memory however long and an empty body spend nothing, and a cleared expiry brings a
/// body back into the count.
#[tokio::test]
async fn the_inline_budget_counts_in_force_inline_bodies_only() {
    let store = MemoryStore::for_test()
        .await
        .expect("store")
        .with_inline_max_bytes_for_test(100);
    let past = Some(Some(SystemTime::now() - Duration::from_secs(60)));
    store
        .write(WriteRequest {
            expires_at: past,
            ..inline("old", &"o".repeat(90))
        })
        .await
        .expect("an expired inline body spends nothing");
    store
        .write(WriteRequest {
            load: Some(meka_base::memory::Load::Index),
            ..inline("handbook", &"h".repeat(5_000))
        })
        .await
        .expect("an index body spends nothing");
    store
        .write(inline("tone", &"t".repeat(90)))
        .await
        .expect("90 of 100");

    // Clearing the expiry would put `old` back in force: 180 of 100.
    let refused = store
        .write(WriteRequest {
            name: "old".to_string(),
            expires_at: Some(None),
            ..WriteRequest::default()
        })
        .await
        .expect_err("a cleared expiry brings the body back into the count");
    assert!(refused.to_string().contains("'old' (90 B)"), "{refused}");

    // Expiring `tone` instead frees its bytes, and `old` can come back.
    store
        .write(WriteRequest {
            name: "tone".to_string(),
            expires_at: past,
            ..WriteRequest::default()
        })
        .await
        .expect("expiring shrinks the tier");
    store
        .write(WriteRequest {
            name: "old".to_string(),
            expires_at: Some(None),
            ..WriteRequest::default()
        })
        .await
        .expect("90 of 100 again");
}

fn session(project: &str) -> MemoryView {
    MemoryView::Session(project.to_string())
}

/// Each door spells its view through one constructor: a session's project or its absence,
/// the operator's flag, and the tiers that can cite a memory.
#[test]
fn the_view_constructors_read_each_door_s_spelling() {
    assert_eq!(MemoryView::for_session(None), MemoryView::Global);
    assert_eq!(MemoryView::for_session(Some("")), MemoryView::Global);
    assert_eq!(MemoryView::for_session(Some("p")), session("p"));
    assert_eq!(MemoryView::for_operator(None), MemoryView::All);
    assert_eq!(MemoryView::for_operator(Some("")), MemoryView::Global);
    assert_eq!(
        MemoryView::for_operator(Some("p")),
        MemoryView::Project("p".to_string())
    );
    assert_eq!(MemoryView::citing(""), MemoryView::All);
    assert_eq!(MemoryView::citing("p"), session("p"));
}

fn in_project(project: &str, request: WriteRequest) -> WriteRequest {
    WriteRequest {
        view: session(project),
        project: None,
        ..request
    }
}

fn names_of(memories: &[meka_base::memory::Memory]) -> Vec<&str> {
    memories.iter().map(|memory| memory.name.as_str()).collect()
}

/// Where a write lands, over every combination the doors can present: the stored tier is
/// kept unless one is named, naming one moves the one visible holder, a global and a project
/// memory never share a name, and a name held in several projects is refused where no one
/// row is meant.
#[test]
fn a_write_s_tier_follows_the_view_the_request_and_the_holders() {
    let global = String::new();
    let p = "p".to_string();
    let q = "q".to_string();
    let landed = |project: &str| WriteTier {
        project: project.to_string(),
        moved_from: None,
    };
    let moved = |project: &str, from: &str| WriteTier {
        project: project.to_string(),
        moved_from: Some(from.to_string()),
    };
    let tier = |view: &MemoryView, named: Option<&str>, holders: &[String]| {
        resolve_write_tier("n", view, named, holders)
    };

    // Nothing holds the name: the view's own tier, or the one named.
    assert_eq!(tier(&MemoryView::Global, None, &[]), Ok(landed("")));
    assert_eq!(tier(&session("p"), None, &[]), Ok(landed("p")));
    assert_eq!(tier(&session("p"), Some(""), &[]), Ok(landed("")));
    assert_eq!(tier(&MemoryView::All, None, &[]), Ok(landed("")));
    assert_eq!(tier(&MemoryView::All, Some("p"), &[]), Ok(landed("p")));
    // An unnamed tier keeps the visible holder's.
    assert_eq!(
        tier(&session("p"), None, std::slice::from_ref(&global)),
        Ok(landed(""))
    );
    assert_eq!(
        tier(&session("p"), None, std::slice::from_ref(&p)),
        Ok(landed("p"))
    );
    assert_eq!(
        tier(&MemoryView::All, None, std::slice::from_ref(&q)),
        Ok(landed("q"))
    );
    // Naming the tier of the one visible holder moves it: the re-file, both ways.
    assert_eq!(
        tier(&session("p"), Some("p"), std::slice::from_ref(&global)),
        Ok(moved("p", ""))
    );
    assert_eq!(
        tier(&session("p"), Some(""), std::slice::from_ref(&p)),
        Ok(moved("", "p"))
    );
    assert_eq!(
        tier(&MemoryView::All, Some("q"), std::slice::from_ref(&global)),
        Ok(moved("q", ""))
    );
    // Another project's copy of the name is no collision for a project write.
    assert_eq!(
        tier(&session("p"), Some("p"), std::slice::from_ref(&q)),
        Ok(landed("p"))
    );
    assert_eq!(
        tier(&session("p"), None, std::slice::from_ref(&q)),
        Ok(landed("p"))
    );
    // A global and a project memory never share a name, and a holder the view cannot see is
    // not moved.
    assert_eq!(
        tier(&session("p"), Some(""), std::slice::from_ref(&q)),
        Err("'n' is a memory of another project; choose another name".to_string()),
        "a holder outside the view is not named"
    );
    assert_eq!(
        tier(&MemoryView::Global, None, std::slice::from_ref(&q)),
        Err("'n' is a memory of another project; choose another name".to_string())
    );
    assert_eq!(
        tier(&MemoryView::All, None, std::slice::from_ref(&q)),
        Ok(landed("q"))
    );
    assert_eq!(
        tier(
            &MemoryView::Project("p".to_string()),
            Some("p"),
            std::slice::from_ref(&global)
        ),
        Err("'n' is a global memory; choose another name".to_string())
    );
    // Several projects hold it: no one row is meant.
    assert_eq!(
        tier(&MemoryView::All, None, &[p.clone(), q.clone()]),
        Err("memory 'n' exists in projects 'p' and 'q'; name the project".to_string())
    );
    assert_eq!(
        tier(&MemoryView::All, Some(""), &[p.clone(), q.clone()]),
        Err("'n' is a memory of projects 'p', 'q'; choose another name".to_string())
    );
    assert_eq!(
        tier(&session("p"), Some(""), &[p.clone(), q.clone()]),
        Err("'n' is a memory of other projects; choose another name".to_string()),
        "a session names only the holders it sees, and here it cannot name them all"
    );
    // A named tier the name is already in is an update, whatever else holds it.
    assert_eq!(
        tier(&MemoryView::All, Some("p"), &[p.clone(), q.clone()]),
        Ok(landed("p"))
    );
}

/// Every read door answers within the view it was given: a session on a project sees the
/// global tier and its own, a session with no project sees the global tier alone, and the
/// operator's filters see one tier or all of them.
#[tokio::test]
async fn every_read_door_answers_within_its_view() {
    let store = MemoryStore::for_test().await.expect("store");
    store
        .write(full("shared", 5, "Global note", "zebra body"))
        .await
        .expect("global");
    store
        .write(in_project("p1", full("first", 5, "P1 note", "zebra body")))
        .await
        .expect("p1");
    store
        .write(in_project("p2", full("second", 5, "P2 note", "zebra body")))
        .await
        .expect("p2");
    store
        .write(WriteRequest {
            references: Some(vec!["shared".to_string()]),
            ..in_project("p2", full("citing", 5, "P2 citing note", ""))
        })
        .await
        .expect("p2 citing");

    let index = |view: MemoryView| {
        let store = store.clone();
        async move {
            let mut names: Vec<String> = store
                .index(&view)
                .await
                .expect("index")
                .iter()
                .map(|memory| memory.name.clone())
                .collect();
            names.sort();
            names
        }
    };
    assert_eq!(index(MemoryView::Global).await, ["shared"]);
    assert_eq!(index(session("p1")).await, ["first", "shared"]);
    assert_eq!(index(session("p2")).await, ["citing", "second", "shared"]);
    assert_eq!(index(MemoryView::Project("p2".to_string())).await, [
        "citing", "second"
    ]);
    assert_eq!(index(MemoryView::All).await, [
        "citing", "first", "second", "shared"
    ]);

    let got = store
        .get("first", &session("p1"))
        .await
        .expect("get")
        .expect("visible");
    assert_eq!(got.project, "p1");
    assert!(
        store
            .get("first", &MemoryView::Global)
            .await
            .expect("get")
            .is_none()
    );
    assert!(
        store
            .get("first", &session("p2"))
            .await
            .expect("get")
            .is_none()
    );
    assert!(
        store
            .get("shared", &session("p2"))
            .await
            .expect("get")
            .is_some()
    );

    let hits = |view: MemoryView| {
        let store = store.clone();
        async move {
            let filter = MemoryFilter {
                view,
                ..MemoryFilter::default()
            };
            let found = store
                .find(&["zebra".to_string()], &filter, 10)
                .await
                .expect("find")
                .expect("words");
            let mut names: Vec<String> = found
                .results
                .hits
                .iter()
                .map(|hit| hit.name.clone())
                .collect();
            names.sort();
            names
        }
    };
    assert_eq!(hits(MemoryView::Global).await, ["shared"]);
    assert_eq!(hits(session("p1")).await, ["first", "shared"]);
    assert_eq!(hits(MemoryView::Project("p2".to_string())).await, [
        "second"
    ]);
    assert_eq!(hits(MemoryView::All).await, ["first", "second", "shared"]);
    let substring = store
        .substring_search(
            &["ebra".to_string()],
            &MemoryFilter {
                view: session("p1"),
                ..MemoryFilter::default()
            },
            10,
        )
        .await
        .expect("scan");
    assert_eq!(names(&substring), ["first", "shared"]);

    // Backlinks within the view: the citing memory is p2's, so p1 does not see the citation.
    assert!(
        store
            .referenced_by("shared", &session("p1"))
            .await
            .expect("backlinks")
            .is_empty()
    );
    assert_eq!(
        store
            .referenced_by("shared", &session("p2"))
            .await
            .expect("backlinks")
            .len(),
        1
    );
    assert_eq!(
        names_of(
            &store
                .export_all(&MemoryView::Project("p1".to_string()))
                .await
                .expect("export")
        ),
        ["first"]
    );
    assert_eq!(
        names_of(&store.export_all(&MemoryView::All).await.expect("export")),
        ["shared", "first", "citing", "second"],
        "an export orders by project and then by name"
    );
    assert_eq!(
        store
            .export_all(&MemoryView::Project("p2".to_string()))
            .await
            .expect("export")
            .len(),
        2
    );

    // A read counts only within the view: a session with no project never opened p1's note.
    store
        .record_read("first", &MemoryView::Global)
        .await
        .expect("read");
    store
        .record_read("first", &session("p1"))
        .await
        .expect("read");
    assert_eq!(
        store
            .get("first", &MemoryView::All)
            .await
            .expect("get")
            .expect("row")
            .read_count,
        1
    );
}

/// Naming the other tier for a memory the session sees moves it, the row keeping its
/// identity and its index entry; leaving the tier unnamed keeps the memory where it is; and a
/// name a session cannot see is refused with nothing landed.
#[tokio::test]
async fn a_write_moves_a_visible_memory_between_tiers_and_refuses_an_invisible_name() {
    let store = MemoryStore::for_test().await.expect("store");
    store
        .write(full("rule", 5, "Global rule", "quokka body"))
        .await
        .expect("global");
    // Unnamed: the global row is updated in place.
    let updated = store
        .write(in_project("p1", WriteRequest {
            name: "rule".to_string(),
            body: Some("quokka body, refined".to_string()),
            ..WriteRequest::default()
        }))
        .await
        .expect("update");
    assert_eq!(updated.project, "");
    // Named: the global row becomes p1's.
    let moved = store
        .write(WriteRequest {
            project: Some("p1".to_string()),
            ..in_project("p1", WriteRequest {
                name: "rule".to_string(),
                description: Some("P1 rule".to_string()),
                ..WriteRequest::default()
            })
        })
        .await
        .expect("move");
    assert_eq!(moved.project, "p1");
    assert_eq!(moved.description, "P1 rule");
    assert_eq!(moved.body.as_deref(), Some("quokka body, refined"));
    assert!(
        store
            .get("rule", &MemoryView::Global)
            .await
            .expect("get")
            .is_none()
    );
    assert_eq!(
        store
            .get("rule", &MemoryView::All)
            .await
            .expect("get")
            .expect("row")
            .project,
        "p1"
    );
    let filter = |view: MemoryView| MemoryFilter {
        view,
        ..MemoryFilter::default()
    };
    assert!(
        store
            .find(&["quokka".to_string()], &filter(MemoryView::Global), 10)
            .await
            .expect("find")
            .expect("words")
            .results
            .hits
            .is_empty()
    );
    assert_eq!(
        names(
            &store
                .find(&["quokka".to_string()], &filter(session("p1")), 10)
                .await
                .expect("find")
                .expect("words")
                .results
        ),
        ["rule"]
    );
    // And back to global by naming it.
    let back = store
        .write(WriteRequest {
            project: Some(String::new()),
            ..in_project("p1", WriteRequest {
                name: "rule".to_string(),
                ..WriteRequest::default()
            })
        })
        .await
        .expect("move back");
    assert_eq!(back.project, "");

    // A global write of a name a project holds is refused, and nothing lands.
    store
        .write(in_project("p2", full("secret", 5, "P2 only", "")))
        .await
        .expect("p2");
    let refused = store
        .write(full("secret", 5, "Would shadow", ""))
        .await
        .expect_err("a global name may not equal a project's");
    // Said without naming p2: the writer is on no project, and a name outside its view is not
    // one it can act on.
    assert!(
        refused
            .to_string()
            .ends_with("'secret' is a memory of another project; choose another name"),
        "{refused}"
    );
    assert_eq!(
        store
            .get("secret", &MemoryView::All)
            .await
            .expect("get")
            .expect("row")
            .description,
        "P2 only"
    );
    // From p1, the same name is free: another project's copy is no collision.
    let own = store
        .write(in_project("p1", full("secret", 5, "P1's own", "")))
        .await
        .expect("p1 may hold the name");
    assert_eq!(own.project, "p1");
    // A creating write still needs a description, in a project as everywhere.
    let refused = store
        .write(in_project("p1", WriteRequest {
            name: "absent".to_string(),
            body: Some("b".to_string()),
            ..WriteRequest::default()
        }))
        .await
        .expect_err("no description");
    assert!(
        refused.to_string().contains("description is required"),
        "{refused}"
    );
}

/// The operator's whole-store view can hold a name in several projects; every door that
/// takes a bare name then refuses, naming them, and removes or changes nothing.
#[tokio::test]
async fn an_operator_s_bare_name_in_several_projects_is_refused_at_every_door() {
    let store = MemoryStore::for_test().await.expect("store");
    for project in ["a", "b"] {
        store
            .write(WriteRequest {
                view: MemoryView::All,
                project: Some(project.to_string()),
                ..full("notes", 5, &format!("{project} notes"), "body")
            })
            .await
            .expect("write");
    }
    let expected = "memory 'notes' exists in projects 'a' and 'b'; name the project";
    let refused = store.get("notes", &MemoryView::All).await.expect_err("get");
    assert!(refused.to_string().ends_with(expected), "{refused}");
    let refused = store
        .delete("notes", &MemoryView::All)
        .await
        .expect_err("delete");
    assert!(refused.to_string().ends_with(expected), "{refused}");
    let refused = store
        .write_body(
            "notes",
            &MemoryView::All,
            "body",
            "changed".to_string(),
            false,
        )
        .await
        .expect_err("edit");
    assert!(refused.to_string().ends_with(expected), "{refused}");
    let refused = store
        .write(WriteRequest {
            view: MemoryView::All,
            project: None,
            ..full("notes", 5, "which one", "")
        })
        .await
        .expect_err("write");
    assert!(refused.to_string().ends_with(expected), "{refused}");
    for project in ["a", "b"] {
        assert_eq!(
            store
                .export_all(&MemoryView::Project(project.to_string()))
                .await
                .expect("export")
                .len(),
            1,
            "nothing moved in project '{project}'"
        );
    }
    // Named, each door reaches the one row.
    let b = MemoryView::Project("b".to_string());
    assert_eq!(
        store
            .get("notes", &b)
            .await
            .expect("get")
            .expect("row")
            .description,
        "b notes"
    );
    assert_eq!(
        store
            .write_body("notes", &b, "body", "changed".to_string(), false)
            .await
            .expect("edit"),
        BodyWrite::Saved
    );
    assert_eq!(
        store
            .delete("notes", &b)
            .await
            .expect("delete")
            .expect("row")
            .project,
        "b"
    );
    assert_eq!(
        store
            .get("notes", &MemoryView::All)
            .await
            .expect("get")
            .expect("one left")
            .project,
        "a"
    );
}

/// The inline budget is measured as a session's band sees it: a project write counts the
/// global bodies and the project's, and a global write counts the global bodies and the
/// fullest project's, since a global memory is in every project's band.
#[tokio::test]
async fn the_inline_budget_is_measured_per_tier() {
    let store = MemoryStore::for_test()
        .await
        .expect("store")
        .with_inline_max_bytes_for_test(100);
    store
        .write(inline("g", &"g".repeat(40)))
        .await
        .expect("global 40");
    store
        .write(in_project("p1", inline("one", &"1".repeat(50))))
        .await
        .expect("p1 sees 90");
    store
        .write(in_project("p2", inline("two", &"2".repeat(30))))
        .await
        .expect("p2 sees 70");
    // A global write is judged against the fullest project's band.
    let refused = store
        .write(inline("g2", &"h".repeat(15)))
        .await
        .expect_err("global 55 + p1 50 = 105");
    let message = refused.to_string();
    assert!(
        message.contains(
            "inline memories (global and project 'p1') would total 105 B against the 100 B"
        ),
        "{message}"
    );
    assert!(
        message.contains("'g' (40 B)") && !message.contains("'one'"),
        "a writer on no project is told to shorten what it sees, not p1's: {message}"
    );
    assert!(
        store
            .get("g2", &MemoryView::All)
            .await
            .expect("get")
            .is_none()
    );
    // The same bytes fit p2's band.
    store
        .write(in_project("p2", inline("three", &"3".repeat(25))))
        .await
        .expect("p2 sees 95");
    // And p1's band refuses what would overfill it, naming itself.
    let refused = store
        .write(in_project("p1", inline("four", &"4".repeat(15))))
        .await
        .expect_err("p1 sees 105");
    assert!(
        refused.to_string().contains("(global and project 'p1')"),
        "{refused}"
    );
    // A body edit is judged in the row's own tier.
    let refused = store
        .write_body(
            "two",
            &session("p2"),
            &"2".repeat(30),
            "2".repeat(40),
            false,
        )
        .await
        .expect_err("p2 would see 105");
    assert!(
        refused.to_string().contains("(global and project 'p2')"),
        "{refused}"
    );
}

/// An import restores what the files state, the stamps and the read count included, in one
/// transaction: a project the store lacks, a name the tier already holds without `force`,
/// a name the other kind of tier holds and the inline budget each refuse the whole import, and
/// `force` alone overwrites a name the tier holds.
#[tokio::test]
async fn an_import_restores_the_files_and_refuses_what_a_write_would() {
    use meka_base::memory::{ImportedMemory, Load};

    let database = crate::store::Store::for_test().await;
    database.add_project("p").await.expect("a project");
    let store = database.memory_store(true, meka_base::config::MEMORY_INLINE_MAX_BYTES_DEFAULT);
    let stamp = |raw: &str| meka_base::memory::parse_stamp(raw).expect("a stamp");
    let entry = |name: &str, project: &str, description: &str| ImportedMemory {
        name: name.to_string(),
        project: project.to_string(),
        description: description.to_string(),
        priority: 3,
        load: Load::Index,
        created_at: stamp("2024-05-06T07:08:09+00:00"),
        verified_at: stamp("2024-06-06T07:08:09+00:00"),
        expires_at: None,
        source: "a test".to_string(),
        references: vec!["other".to_string()],
        tags: vec!["t".to_string()],
        read_count: 7,
        body: "the body".to_string(),
    };

    let count = store
        .import(
            vec![
                entry("tone", "", "Be brief"),
                entry("stack", "p", "Uses pnpm"),
            ],
            false,
        )
        .await
        .expect("imported");
    assert_eq!(count, 2);
    let tone = store
        .get("tone", &MemoryView::All)
        .await
        .expect("get")
        .expect("tone");
    assert_eq!(tone.created_at, stamp("2024-05-06T07:08:09+00:00"));
    assert_eq!(tone.verified_at, stamp("2024-06-06T07:08:09+00:00"));
    assert_eq!(tone.read_count, 7);
    assert_eq!(tone.body.as_deref(), Some("the body"));
    assert_eq!(tone.tags, ["t"]);
    assert_eq!(tone.references, ["other"]);
    assert_eq!(tone.source, "a test");
    let stack = store
        .get("stack", &MemoryView::Project("p".to_string()))
        .await
        .expect("get")
        .expect("stack");
    assert_eq!(stack.project, "p");
    assert_eq!(
        names_of(&store.export_all(&MemoryView::All).await.expect("all")),
        ["tone", "stack"]
    );

    // The same files again: refused without `force`, every row untouched; overwritten with it.
    let refused = store
        .import(vec![entry("tone", "", "Be briefer")], false)
        .await
        .expect_err("taken");
    assert_eq!(
        refused.to_string(),
        "'tone' already exists in the global tier; pass `--force` to overwrite it"
    );
    let unchanged = store
        .get("tone", &MemoryView::All)
        .await
        .expect("get")
        .expect("tone");
    assert_eq!(unchanged.description, "Be brief");
    store
        .import(vec![entry("tone", "", "Be briefer")], true)
        .await
        .expect("overwritten");
    let overwritten = store
        .get("tone", &MemoryView::All)
        .await
        .expect("get")
        .expect("tone");
    assert_eq!(overwritten.description, "Be briefer");

    // All or nothing: the good file beside a bad one does not land.
    let refused = store
        .import(
            vec![
                entry("fine", "", "Would land"),
                entry("stray", "ghost", "No project"),
            ],
            false,
        )
        .await
        .expect_err("an unknown project");
    assert!(
        refused.to_string().contains("no project named 'ghost'")
            && refused.to_string().contains("`meka project add ghost`"),
        "{refused}"
    );
    assert!(
        store
            .get("fine", &MemoryView::All)
            .await
            .expect("get")
            .is_none(),
        "nothing landed"
    );
    let refused = store
        .import(vec![entry("stack", "", "A global one")], false)
        .await
        .expect_err("a project holds the name");
    assert_eq!(
        refused.to_string(),
        "'stack' is a memory of project 'p', and a global memory may not share its name; \
             rename one first"
    );
    let refused = store
        .import(vec![entry("tone", "p", "A project one")], false)
        .await
        .expect_err("the global tier holds the name");
    assert_eq!(
        refused.to_string(),
        "'tone' is a global memory, and a project memory may not share its name; rename one \
             first"
    );

    // The inline budget holds over the whole import, measured as a write measures it.
    let tight = store.with_inline_max_bytes_for_test(16);
    let refused = tight
        .import(
            vec![ImportedMemory {
                load: Load::Inline,
                body: "x".repeat(40),
                ..entry("rule", "", "A standing rule")
            }],
            false,
        )
        .await
        .expect_err("past the budget");
    assert!(refused.to_string().contains("inline budget"), "{refused}");
    assert!(
        store
            .get("rule", &MemoryView::All)
            .await
            .expect("get")
            .is_none()
    );
}
