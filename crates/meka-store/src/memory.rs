//! The memory store: the `memories` table, its FTS5 index, and the ranked retrieval over both.
//!
//! **The table is the source of truth**, not a mirror of anything on disk. See
//! `docs/book/src/usage/memory.md` for the user-facing consequence, which is that `meka memory
//! export` replaces `grep`.
//!
//! # What SQLite holds, so this module does not
//!
//! - **The FTS index is external-content** (`content='memories'`), so three triggers keep it in
//!   step and there is no sync function to get wrong. It stays derived and disposable: `INSERT INTO
//!   memories_fts(memories_fts) VALUES('rebuild')` repairs it from the table.
//! - **`name` is `UNIQUE COLLATE NOCASE`**, which is the case-collision check.
//! - **Omit-to-keep is in the upsert**, not in a Rust branch. See [`MemoryStore::write`].
//! - **A transaction is the read-modify-write lock**, across processes, so no write door needs an
//!   `flock`. The one in-process mutex left is [`MemoryStore::lock_duplicate_check`], which guards
//!   an advisory read-then-report rather than the write.
//!
//! # Four traps
//!
//! **`bm25()` returns a negative number, and more negative is better.** [`Ranking::score`] negates
//! before multiplying by the importance weights; without that the multiplication orders the results
//! backwards, and it does so silently.
//!
//! **A model-supplied query is not FTS5 syntax.** `*`, `"`, `NEAR` and `OR` are all operators, so a
//! query containing them would either error or quietly mean something else. [`Terms`] tokenizes on
//! the Rust side and re-emits each token as a quoted string literal.
//!
//! **Never `INSERT OR REPLACE` into `memories`, and never `UPDATE` its `id`.** Both are a
//! delete-then-insert that can change the rowid, which unanchors every row of the external-content
//! index; `ON CONFLICT DO UPDATE` is the only upsert shape allowed here. A column added to
//! `memories` and left out of the three triggers desyncs the index just as silently, and FTS5's own
//! `integrity-check` will *not* tell you: on an external-content table it verifies the index's
//! internal structure and never compares it to the content. [`MemoryStore::integrity_check`]
//! therefore counts documents as well, [`repair_a_desynced_index`] runs that comparison at every
//! open, `meka memory verify` runs it by hand, and `rebuild_index` is the only real repair.
//!
//! **`sqlite_master.sql` is not the text you submitted.** SQLite strips `IF NOT EXISTS` and drops
//! the trailing `;`, so comparing a build's own literal against the stored one to detect drift
//! answers "drifted" every time, and the repair then runs on every process start. See
//! [`canonical_trigger_sql`].

use std::{
    sync::Arc,
    time::{Duration, SystemTime},
};

use meka_base::{
    entry::{DEFAULT_PRIORITY, MAX_PRIORITY},
    error::{MekaError, Result},
    memory::Memory,
};
use rusqlite::OptionalExtension;

use super::connection::Connection;

/// Column indices in `memories_fts`, in declaration order. Named because `snippet()` and `bm25()`
/// take positional column arguments and a bare `3` at a call site is unreadable and unsearchable.
const COLUMN_BODY: i64 = 3;

/// `bm25` weights, one per indexed column: name, description, tags, body.
///
/// A hit on the *name* is close to an exact-recall event (the model half-remembered what it
/// called the note), so it outranks everything. The description is the one line the model wrote to
/// stand on its own in the index, which makes it a better signal than prose buried in a body.
const WEIGHT_NAME: f64 = 10.0;
const WEIGHT_DESCRIPTION: f64 = 3.0;
const WEIGHT_TAGS: f64 = 2.0;
const WEIGHT_BODY: f64 = 1.0;

/// How many BM25-ranked candidates are pulled back before the importance weights re-order them.
///
/// Two-stage retrieval: relevance alone picks the pool, then [`Ranking::score`] applies priority,
/// usage and freshness within it. The weights span roughly 0.5x to 6x, which reorders neighbors
/// but will not lift the thousandth-best match to the top, so a pool this size costs a little work
/// and buys the whole practical effect. Anything dropped here was dropped for having no textual
/// relevance, which is the one criterion the model's query actually stated.
const CANDIDATE_POOL: usize = 200;

/// Priority at or below which a memory is a standing directive and does not decay. Read with
/// [`FRESHNESS_HALF_LIFE_DAYS`].
const STANDING_PRIORITY_MAX: u8 = 1;

/// How far the declared priority can move a score, as a multiplier span above 1.0. A priority-0
/// memory is worth `1.0 + PRIORITY_WEIGHT_SPAN` times a priority-9 one at equal relevance.
const PRIORITY_WEIGHT_SPAN: f64 = 2.0;

/// Read count at which the usage bonus saturates. Logarithmic, so the first few recalls move the
/// needle and the hundredth does not.
const USAGE_SATURATION_READS: f64 = 20.0;

/// Half-life of a non-standing memory's freshness, in days.
///
/// Deliberately long, and deliberately *not applied to standing directives at all*. A two-year-old
/// priority-0 rule is exactly as binding as a new one, while a two-year-old priority-8 note
/// probably is not, so decay is keyed on what the memory claims to be rather than applied flat.
/// This is the one place the design departs from the usual recency term, and it is the difference
/// between a memory store and a feed.
const FRESHNESS_HALF_LIFE_DAYS: f64 = 365.0;

/// Floor on the freshness multiplier. An old memory is demoted, never buried: it is still the
/// answer when nothing newer matches.
const FRESHNESS_FLOOR: f64 = 0.5;

/// How many characters the prefix tier may trim from a query term on its second attempt, and the
/// shortest a term may be trimmed to. See [`Terms::trimmed_prefix_match_expressions`].
const PREFIX_TRIM_CHARS: usize = 5;
const PREFIX_MIN_CHARS: usize = 4;

/// Distinct terms one search may carry.
///
/// The substring tier builds one `OR` clause per term against four columns, and SQLite caps an
/// expression tree at depth 1000; the full-text tiers OR the same terms into one `MATCH`. Far more
/// than any real question needs (the tool asks for synonyms, not for a document) and low enough
/// that pasting five paragraphs in as a "query" degrades to searching its first hundred words
/// rather than erroring.
const MAX_TERMS: usize = 100;

/// How much of a body [`MemoryStore::substring_search`] carries as its excerpt. FTS5's `snippet()`
/// is only available under a `MATCH`, and this scan is what runs when there is none.
const SUBSTRING_EXCERPT_CHARS: usize = 160;

/// A window of `chars` characters from `body` containing the first of `terms` that appears in it.
///
/// The renderer presents this under a preamble saying the text contains the search term, so an
/// excerpt that does not is a statement the tool makes and the body contradicts. Taking the body's
/// opening satisfied that only when the match happened to be near the start, and reliably failed
/// for the case this tier exists for: a long CJK body, which `unicode61` tokenizes as a single
/// token so `MATCH` cannot reach it, where the match sits wherever the author put it.
///
/// A quarter of the window leads the match, so what comes back reads as an excerpt rather than as
/// a fragment starting mid-word. When no term is in the body (the row matched on its name,
/// description or tags) the opening is the honest answer and there is nothing to center on.
///
/// Case-insensitively, and specifically *ASCII* case-insensitively, because that is what SQLite's
/// `LIKE` did to select this row. Anything else would look for a match the query never made.
fn excerpt_around_a_match(body: &str, terms: &[String], chars: usize) -> String {
    // The first term that hits, not the earliest hit among all of them: both satisfy the contract,
    // and only one of them stops scanning.
    //
    // Every term is tried, with no cap. `Terms::parse` preserves query order across all `queries`
    // entries, so three phrasings ending in the one non-ASCII word put that word past any small
    // ceiling, and a row whose body is entirely CJK reaches this tier precisely because no
    // full-text tier can see it, matches on `LIKE`, and would then get an excerpt from the body's
    // opening under a preamble asserting it contained the term. The cost is bounded by
    // `MAX_TERMS`, and a false statement is the wrong thing to spend it on.
    let found = terms
        .iter()
        .find_map(|term| find_ignoring_ascii_case(body, term));
    let lead = chars / 4;
    let start = match found {
        Some(offset) => body[..offset].chars().count().saturating_sub(lead),
        None => 0,
    };
    body.chars().skip(start).take(chars).collect()
}

/// Byte offset of the first ASCII-case-insensitive occurrence of `needle`, at a character
/// boundary.
///
/// Byte-wise rather than lowercasing the haystack, because the haystack is a whole memory body and
/// this runs once per candidate row: a store of 200 KB notes would otherwise allocate a second copy
/// of each one to answer a question about a 160-character window. The boundary check is what keeps
/// the offset sliceable: an ASCII needle cannot match inside a multi-byte character, but a
/// non-ASCII one can start part-way through.
fn find_ignoring_ascii_case(haystack: &str, needle: &str) -> Option<usize> {
    let (hay, need) = (haystack.as_bytes(), needle.as_bytes());
    if need.is_empty() || need.len() > hay.len() {
        return None;
    }
    (0..=hay.len() - need.len()).find(|&start| {
        haystack.is_char_boundary(start)
            && hay
                .get(start..start + need.len())
                .is_some_and(|window| window.eq_ignore_ascii_case(need))
    })
}

/// Bring the memory search index into line with this build, on every open.
///
/// The `memories` table, its `idx_memories_priority_created_at` index and the `memories_fts`
/// virtual table are *not* created here. They are created by [`crate::migrations`], which
/// owns the `CREATE` for every table the agent reads, so that one ledger describes that schema and
/// an older store is carried forward by the same code path a new one is built by. This function is
/// what is left, and it is a different kind of operation: reconciliation of a derived index against
/// the table it is derived from, which is why it sits on the open path rather than in the ledger or
/// in a command the user has to remember to run.
///
/// Two steps, both of which name no release and hold no knowledge of a past shape.
/// [`sync_triggers`] asks whether this database's FTS triggers are the ones this build requires and
/// replaces them if not, rebuilding the index because whatever the old ones did or failed to do is
/// already in it. [`repair_a_desynced_index`] then probes for a drift the trigger comparison cannot
/// see, and is skipped when that rebuild just ran, since it would only re-ask a question one pass
/// of the table has already answered.
///
/// The triggers are created by [`sync_triggers`] and nowhere else, which is also why the ledger's
/// baseline creates the tables but not the triggers. A `CREATE TRIGGER IF NOT EXISTS` pass ahead of
/// it looks harmless and is the opposite: a trigger that had gone *missing* is silently put back
/// before `sync_triggers` reads `sqlite_master`, so the comparison matches, no rebuild runs, and
/// every write that landed while it was absent stays out of the index for good.
/// [`repair_a_desynced_index`] cannot see that either, because a missed *update* leaves the
/// document counts equal.
///
/// Letting [`sync_triggers`] own creation costs nothing on a fresh database: it finds none of the
/// three, takes the replacement path, and creates all three plus a rebuild of an empty table inside
/// one transaction, which is better than three autocommit statements anyway.
pub(crate) fn reconcile_index(connection: &rusqlite::Connection) -> rusqlite::Result<()> {
    if sync_triggers(connection)? {
        return Ok(());
    }
    repair_a_desynced_index(connection)
}

/// A store at head with its index reconciled, exactly as `initialize_schema` leaves one.
///
/// Test-only, and routed through [`crate::migrations`] rather than a local copy of the
/// DDL: a memory test that built its own tables could pass against a schema production does not
/// produce, which is the whole failure mode the single ledger exists to remove.
#[cfg(test)]
fn create_tables(connection: &mut rusqlite::Connection) -> rusqlite::Result<()> {
    crate::migrations::create_for_test(connection).expect("the schema ledger builds a fresh store");
    reconcile_index(connection)
}

/// The three triggers that uphold the external-content contract, and the single place their text
/// lives, so [`sync_triggers`] compares against exactly what it will write. Nothing else creates
/// them, including the schema ledger that creates the tables they hang off.
///
/// Every mutation of `memories` must be mirrored, and a delete must be told the *old* values so
/// FTS can find the posting list to remove. A column added to the table and not added to all three
/// of these desyncs the index in silence.
const TRIGGER_DEFINITIONS: [(&str, &str); 3] = [
    (
        "memories_after_insert",
        "CREATE TRIGGER IF NOT EXISTS memories_after_insert AFTER INSERT ON memories BEGIN
             INSERT INTO memories_fts(rowid, name, description, tags, body)
             VALUES (new.id, new.name, new.description, new.tags, new.body);
         END;",
    ),
    (
        "memories_after_delete",
        "CREATE TRIGGER IF NOT EXISTS memories_after_delete AFTER DELETE ON memories BEGIN
             INSERT INTO memories_fts(memories_fts, rowid, name, description, tags, body)
             VALUES ('delete', old.id, old.name, old.description, old.tags, old.body);
         END;",
    ),
    (
        // Gated on the indexed columns actually changing. `record_read` bumps `read_count` on
        // every `memory_read`, and an ungated trigger would answer that by deleting and
        // re-inserting all four columns: two full posting-list rewrites of a body that has not
        // changed, on the one operation a large memory performs most often.
        //
        // Every indexed column has to appear in the `WHEN` or an edit to the one left out stops
        // reaching the index. `id` is deliberately absent: it is the `content_rowid`, and the
        // module header forbids updating it at all.
        //
        // `name` is compared `COLLATE BINARY` because `IS NOT` otherwise inherits the column's
        // `NOCASE` and a case-only rename would not fire. That is defense in depth rather than a
        // live guarantee, and worth saying so: `unicode61` folds case when it tokenizes, so
        // `Policy` and `policy` produce identical index entries and skipping the re-index for a
        // case-only change is currently unobservable through search or `integrity-check`. It stays
        // because the comparison should follow the *content*, not the tokenizer's opinion of it:
        // a future tokenizer change, or a case-sensitive column added beside this one, would make
        // the difference real, and nothing would fail in between.
        "memories_after_update",
        "CREATE TRIGGER IF NOT EXISTS memories_after_update AFTER UPDATE ON memories
         WHEN old.name COLLATE BINARY IS NOT new.name COLLATE BINARY
           OR old.description IS NOT new.description
           OR old.tags        IS NOT new.tags
           OR old.body        IS NOT new.body
         BEGIN
             INSERT INTO memories_fts(memories_fts, rowid, name, description, tags, body)
             VALUES ('delete', old.id, old.name, old.description, old.tags, old.body);
             INSERT INTO memories_fts(rowid, name, description, tags, body)
             VALUES (new.id, new.name, new.description, new.tags, new.body);
         END;",
    ),
];

/// One trigger definition reduced to the form SQLite will hand back, so this build's text and the
/// stored text can be compared at all.
///
/// **`sqlite_master.sql` is not the statement as submitted.** SQLite removes `IF NOT EXISTS` and
/// drops the trailing `;`, so comparing a [`TRIGGER_DEFINITIONS`] literal against it directly never
/// matches, in no database state whatsoever. That makes [`sync_triggers`]'s early return dead code
/// and turns every process open into three dropped triggers, three recreated ones and a full
/// `'rebuild'` of the index: measured on a 20,000-memory store, 306 ms for `meka memory get
/// <name>`, a point lookup, against 3 ms for a command that never opens the store.
pub(super) fn canonical_trigger_sql(sql: &str) -> String {
    // Whitespace is collapsed as well: this file's indentation is not something a definition should
    // be considered stale over.
    sql.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace("CREATE TRIGGER IF NOT EXISTS ", "CREATE TRIGGER ")
        .trim_end_matches(';')
        .trim_end()
        .to_string()
}

/// Replace the FTS triggers when a previous build left different ones behind. Reports whether it
/// rebuilt the index, so the caller can skip a probe that just became redundant.
///
/// The reconciliation `CREATE TRIGGER IF NOT EXISTS` cannot do, without the window that dropping
/// them unconditionally opens: six DDL statements are six auto-commit transactions, so a
/// drop-and-recreate on every open leaves every other connection a gap in which a write never
/// reaches the index, and a `SIGKILL` mid-sequence leaves the triggers gone for good. The
/// lost-update class of that is the one [`MemoryStore::integrity_check`] cannot see.
///
/// Three properties, all load-bearing:
///
/// - **It compares first and writes nothing when the definitions already match**, which is every
///   open after the first. A store that is already correct is never briefly wrong, and a process
///   start costs one `sqlite_master` read rather than six DDL transactions. Comparing needs
///   [`canonical_trigger_sql`], because the stored text is not the submitted text; without it this
///   property reads as true and is false on every run.
/// - **The replacement is one transaction.** SQLite's DDL is transactional, so a concurrent
///   connection sees the old set or the new set and never a partial one, and a crash rolls back.
/// - **The rebuild is inside that transaction.** A rebuild issued after the commit leaves, on a
///   crash in between, triggers that match over an index built by the superseded ones, so every
///   later open takes the early return and search answers from stale text for good. Nothing detects
///   that: the document counts still agree, FTS5's `integrity-check` passes, and `meka memory
///   verify` reports the store sound.
///
/// The `sqlite_master` read sits outside the transaction, which is safe because
/// [`crate::Store::initialize_schema`] holds an exclusive OS file lock across all
/// schema work: no second Meka process can be between this check and its replacement.
fn sync_triggers(connection: &rusqlite::Connection) -> rusqlite::Result<bool> {
    let existing: std::collections::HashMap<String, String> = {
        let mut statement = connection.prepare(
            "SELECT name, sql FROM sqlite_master WHERE type = 'trigger' AND tbl_name = 'memories'",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                canonical_trigger_sql(&row.get::<_, String>(1)?),
            ))
        })?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    // Every trigger on the table is compared, not only the three by this build's names: one an
    // earlier build left under another name would otherwise stay beside the new set and feed the
    // index twice.
    if existing.len() == TRIGGER_DEFINITIONS.len()
        && TRIGGER_DEFINITIONS
            .iter()
            .all(|(name, sql)| existing.get(*name) == Some(&canonical_trigger_sql(sql)))
    {
        return Ok(false);
    }

    tracing::info!("replacing the memory search index triggers with this build's definitions");
    // `Immediate`, matching [`MemoryStore::write`] and for the same reason it gives: a deferred
    // transaction takes its write lock on the first write rather than at `BEGIN`, and under WAL
    // that upgrade can return `SQLITE_BUSY` without consulting the busy handler at all. This one
    // drops three triggers and rebuilds the whole index, so the process it would lose to is a
    // `meka serve` mid-write, not another process's schema work, which the schema `flock`
    // already excludes. Rare path, clean rollback, and no reason to differ from its sibling.
    let transaction =
        rusqlite::Transaction::new_unchecked(connection, rusqlite::TransactionBehavior::Immediate)?;
    for name in existing.keys() {
        transaction.execute_batch(&format!("DROP TRIGGER IF EXISTS {name};"))?;
    }
    for (_, sql) in TRIGGER_DEFINITIONS {
        transaction.execute_batch(sql)?;
    }
    // The index cannot be trusted once a definition has changed: whatever the old triggers did, or
    // failed to do, is already in it. A rebuild is one pass over the table and the only thing that
    // makes the new definitions true of the rows already there, and it commits with them, or not
    // at all.
    transaction.execute_batch("INSERT INTO memories_fts(memories_fts) VALUES('rebuild');")?;
    transaction.commit()?;
    Ok(true)
}

/// How many documents the table holds and how many the index believes it holds, read together.
///
/// One statement, so both counts come from one snapshot. As two `query_row` calls in autocommit
/// mode they would straddle any concurrent commit, which is a spurious disagreement on a healthy
/// store, and this number decides whether to rebuild.
fn document_counts(connection: &rusqlite::Connection) -> rusqlite::Result<(i64, i64)> {
    connection.query_row(
        // `memories_fts_docsize` holds one row per *indexed* document, so it counts what the index
        // believes; `memories` is what is true.
        "SELECT (SELECT count(*) FROM memories), (SELECT count(*) FROM memories_fts_docsize)",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
}

/// Rebuild the index at open when it does not hold one document per stored memory.
///
/// The index is derived and disposable, so a disagreement has exactly one correct response and no
/// reason to wait for a human to run `meka memory verify`. This catches the case [`sync_triggers`]
/// cannot: a `memories_fts` dropped and recreated empty by a partial restore, which is otherwise
/// silent and permanent: search simply stops finding things.
///
/// Cheap enough to run unconditionally: measured at 20,000 memories, the two counts are 0.27 ms and
/// 0.11 ms, against 280 ms for the rebuild that only a genuinely broken store pays.
///
/// It cannot see a *changed* document whose update trigger did not fire, because the counts still
/// agree. Nothing can, short of rebuilding; see [`MemoryStore::integrity_check`].
fn repair_a_desynced_index(connection: &rusqlite::Connection) -> rusqlite::Result<()> {
    let (stored, indexed) = document_counts(connection)?;
    if stored == indexed {
        return Ok(());
    }
    tracing::warn!(
        "the memory search index holds {indexed} documents but the store holds {stored}; rebuilding it"
    );
    connection.execute_batch("INSERT INTO memories_fts(memories_fts) VALUES('rebuild');")
}

/// A model-supplied query, reduced to tokens that cannot be FTS5 syntax.
///
/// Splitting on anything non-alphanumeric already strips every operator character; quoting each
/// token on the way back out is what stops a *word* like `or` or `near` being read as one.
/// Which tier of the search ladder answered. Reported rather than kept internal: a prefix or a
/// substring answer is a guess about what the caller meant, and a reader that cannot tell it
/// from an exact hit reports the guess as a recalled fact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchTier {
    Exact,
    Prefix,
    Substring,
}

/// What a search for words found, for every reader of memories to render in its own way.
#[derive(Debug)]
pub struct Found {
    pub tier: SearchTier,
    pub results: SearchResults,
    /// The terms the index could not split into words that were scanned for and found.
    pub scanned: Vec<String>,
    /// The terms scanned for and found nowhere.
    pub missed: Vec<String>,
    /// Whether the query also held words the index could split, beside the scanned terms.
    pub beside_words: bool,
    /// Every searchable word of the query, for a reader that tries spellings when nothing
    /// matched.
    pub words: Vec<String>,
}

/// The most hits a search answers with, and the window each half of a mixed-script query is
/// asked for before the merge is cut to the limit.
pub const MAX_SEARCH_LIMIT: usize = 25;

impl MemoryStore {
    /// The ladder every reader of memories climbs, so the agent's tool and the HTTP listing find
    /// the same memories for the same words. Four tiers, tried in order: exact handles word
    /// endings through the stemmer, prefix handles a truncation or a trailing typo, a trimmed
    /// prefix handles a query that is the longer derived form, and a substring scan handles text
    /// the tokenizer does not split into words at all. A term of a script written without spaces
    /// takes the scan every time rather than as a last resort, so a query mixing scripts is
    /// answered for both halves. `None` when `queries` hold no searchable words.
    pub async fn find(
        &self,
        queries: &[String],
        filter: &MemoryFilter,
        limit: usize,
    ) -> Result<Option<Found>> {
        let terms = Terms::parse(queries);
        if terms.is_empty() {
            return Ok(None);
        }
        let (indexable, unspaced) = terms.split_by_script();
        // Alone, the tiers answer with `limit` hits. When the halves of a mixed query are merged,
        // each side is asked for the widest window ever shown, so a memory past `limit` on words
        // alone still meets its substring hit and rises; the cut to `limit` comes after.
        let window = if unspaced.is_empty() {
            limit
        } else {
            MAX_SEARCH_LIMIT
        };
        let mut tier = SearchTier::Exact;
        let mut results = SearchResults::default();
        if !indexable.is_empty() {
            results = self
                .search(indexable.match_expression(), filter, window)
                .await?;
            if results.hits.is_empty() {
                tier = SearchTier::Prefix;
                results = self
                    .search(indexable.prefix_match_expression(), filter, window)
                    .await?;
            }
            // Still the prefix tier, in the other direction: longest prefix first, stopping at
            // the first that answers, so the most specific query that can find anything does.
            if results.hits.is_empty() {
                for expression in indexable.trimmed_prefix_match_expressions() {
                    results = self.search(expression, filter, window).await?;
                    if !results.hits.is_empty() {
                        break;
                    }
                }
            }
        }
        // The scanned terms that found something and those that found nothing, named apart so a
        // reader is never told a term matched when no memory holds it.
        let mut scanned: Vec<String> = Vec::new();
        let mut missed: Vec<String> = Vec::new();
        if !indexable.is_empty() && results.hits.is_empty() {
            // Every term takes the scan, the indexable ones included: the last resort for text
            // the tokenizer joined into one token, an identifier or a path as much as a sentence
            // of Chinese.
            tier = SearchTier::Substring;
            results = self.substring_search(terms.words(), filter, limit).await?;
        } else {
            // One scan per term, so the result can say which terms it answered for. With no
            // indexable half this is the whole answer rather than a fallback, so the tier stays
            // the one whose preamble does not say the words matched nothing.
            for term in &unspaced {
                let found = self
                    .substring_search(std::slice::from_ref(term), filter, window)
                    .await?;
                if found.hits.is_empty() {
                    missed.push(term.clone());
                } else {
                    scanned.push(term.clone());
                    results = results.merge(found, window);
                }
            }
            results.hits.truncate(limit);
        }
        Ok(Some(Found {
            tier,
            results,
            scanned,
            missed,
            beside_words: !indexable.is_empty(),
            words: terms.words().to_vec(),
        }))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Terms(Vec<String>);

impl Terms {
    /// Tokenize one or more phrasings into a single term set. Duplicate tokens collapse, so
    /// supplying "terse", "terseness" and "be terse" does not triple-count the shared word.
    ///
    /// Capped at [`MAX_TERMS`]. The tool tells the model that supplying synonyms costs nothing,
    /// which is true of a handful and not of a thousand: the substring tier builds one `OR` clause
    /// per term, and a few pasted paragraphs pushed the expression past SQLite's depth limit so the
    /// model got a raw `Expression tree is too large (maximum depth 1000)` back from what it had
    /// been encouraged to do.
    pub fn parse(queries: &[String]) -> Self {
        let mut terms: Vec<String> = Vec::new();
        for query in queries {
            for token in query.split(|character: char| {
                !character.is_alphanumeric() && character != '_' && character != '\''
            }) {
                if terms.len() >= MAX_TERMS {
                    return Self(terms);
                }
                let token = token.trim_matches('\'');
                if token.is_empty() {
                    continue;
                }
                let lowered = token.to_lowercase();
                if !terms.contains(&lowered) {
                    terms.push(lowered);
                }
            }
        }
        Self(terms)
    }

    /// Whether the query reduced to no terms at all.
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The `MATCH` expression for exact (stemmed) matching: every term OR'd.
    ///
    /// OR rather than AND because the caller is encouraged to pass several phrasings of the same
    /// question, and requiring all of them would return nothing whenever one guess was wrong.
    /// Ranking is what separates a document matching four terms from one matching one.
    pub fn match_expression(&self) -> String {
        self.render(false)
    }

    /// The same, with each term prefix-expanded (`"pref"*`), for the typo-and-truncation retry.
    pub(crate) fn prefix_match_expression(&self) -> String {
        self.render(true)
    }

    /// Prefix expressions with each term shortened by one more character each time, longest first.
    ///
    /// The plain prefix tier only works in one direction: `Tok*` reaches `Tokyo` because the
    /// stored word is the longer one. The symmetric case is just as ordinary: `deployment`
    /// searched against a memory tagged `deploy` whose body says `Deploys` is missed by every
    /// other tier, because SQLite's porter strips `-s`, `-ing` and `-ed` but not `-ment`,
    /// `deployment*` does not match `deploy` with the star on the wrong end, `LIKE '%deployment%'`
    /// cannot match a shorter word, and the edit distance is 4 against a threshold of 3.
    ///
    /// Progressive rather than one fixed cut, because the ending's length is not fixed either:
    /// `deployment` needs four characters off and `deployments` five. Longest prefix first, so the
    /// most specific query that can answer is the one that does. Bounded by [`PREFIX_TRIM_CHARS`],
    /// past which a prefix stops being a near-miss and starts being a different word, and floored
    /// at [`PREFIX_MIN_CHARS`] so a short term is never reduced to noise.
    pub(crate) fn trimmed_prefix_match_expressions(&self) -> Vec<String> {
        let mut expressions = Vec::new();
        for trim in 1..=PREFIX_TRIM_CHARS {
            let trimmed: Vec<String> = self
                .0
                .iter()
                .map(|term| {
                    let keep = term
                        .chars()
                        .count()
                        .saturating_sub(trim)
                        .max(PREFIX_MIN_CHARS);
                    term.chars().take(keep).collect()
                })
                .collect();
            // Every term already at the floor: shortening further changes nothing, and repeating
            // the same query is a round trip that cannot answer differently.
            if trimmed == self.0
                || expressions
                    .last()
                    .is_some_and(|last| *last == Terms(trimmed.clone()).render(true))
            {
                continue;
            }
            expressions.push(Terms(trimmed).render(true));
        }
        expressions
    }

    fn render(&self, prefix: bool) -> String {
        self.0
            .iter()
            .map(|term| {
                // FTS5 escapes a double quote inside a string literal by doubling it. Tokens
                // cannot contain one after `parse`, but the escape stays: the invariant lives in
                // another function, and a future tokenizer change should not become an injection.
                let quoted = format!("\"{}\"", term.replace('"', "\"\""));
                if prefix { format!("{quoted}*") } else { quoted }
            })
            .collect::<Vec<_>>()
            .join(" OR ")
    }

    /// The terms as plain words, for the edit-distance fallback that runs when FTS finds nothing.
    pub fn words(&self) -> &[String] {
        &self.0
    }

    /// The terms the index can answer for, and apart from them the ones it cannot: a term holding
    /// a character of a script written without spaces is matched as a literal substring, since
    /// `unicode61` makes a run of such text one token and a word inside it is unfindable by
    /// `MATCH`. Split rather than sent through every tier, so a query mixing scripts is answered
    /// for both halves instead of for the half the index happens to know.
    pub(crate) fn split_by_script(&self) -> (Terms, Vec<String>) {
        let (unspaced, indexable): (Vec<String>, Vec<String>) = self
            .0
            .iter()
            .cloned()
            .partition(|term| term.chars().any(meka_base::text::is_unspaced_script));
        (Terms(indexable), unspaced)
    }
}

/// One search result, before the caller decides how much of it to render.
#[derive(Debug, Clone)]
pub struct Hit {
    pub name: String,
    /// The project whose tier the memory is in; empty for the global tier.
    pub project: String,
    pub description: String,
    pub body: String,
    /// An excerpt of the body around the match, or its opening when the match was in the
    /// description or the name.
    pub excerpt: String,
    pub priority: u8,
    pub created: SystemTime,
    pub read_count: u32,
    /// When the fact was last verified, which is what freshness decays from.
    pub verified: SystemTime,
    /// When the memory expires, if an expiry was set.
    pub expires: Option<SystemTime>,
    /// The composed [`Ranking::score`]. Higher is better, unlike the raw `bm25` it derives from.
    pub score: f64,
    /// How many parts of the query found this memory: one from the tier that answered, one more
    /// for each scanned term a merge brought in. What [`SearchResults::merge`] orders by first.
    pub(crate) found_by: u32,
}

/// What one search found: the ranked hits the caller asked for, and how many there were before the
/// cut.
///
/// `matched` is separate from `hits.len()` so a truncated result can say so. It is itself bounded
/// by [`CANDIDATE_POOL`], which `pool_exhausted` reports: at that point "200" is the size of the
/// window rather than a count of the store, and stating it as a total would be a second, quieter
/// version of the same lie.
#[derive(Debug, Default)]
pub struct SearchResults {
    pub hits: Vec<Hit>,
    pub matched: usize,
    pub pool_exhausted: bool,
}

/// Which tiers a reader sees, and the predicate every read, update and delete by name carries.
///
/// One definition so no door sees a tier another hides: a session on a project sees the global
/// tier and its own, a session with no project sees the global tier alone, and the operator sees
/// the tier a flag or query parameter names, or everything. The default is the narrowest view, so
/// a door that forgets to say which it is hides a tier rather than leaking one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum MemoryView {
    /// The global tier alone: a session with no project, or the operator asking for it.
    #[default]
    Global,
    /// The global tier and one project's: what a session on that project sees.
    Session(String),
    /// One project's tier alone: the operator's project filter.
    Project(String),
    /// Every tier: the operator with no filter.
    All,
}

impl MemoryView {
    /// What a session on `project` sees; `None` or empty is a session with no project.
    pub fn for_session(project: Option<&str>) -> Self {
        match project {
            Some(project) if !project.is_empty() => Self::Session(project.to_string()),
            _ => Self::Global,
        }
    }

    /// The tiers an operator's `--project` flag or `?project=` parameter names: every tier without
    /// it, the global tier for an empty value, one project's for a name.
    pub fn for_operator(project: Option<&str>) -> Self {
        match project {
            None => Self::All,
            Some("") => Self::Global,
            Some(project) => Self::Project(project.to_string()),
        }
    }

    /// The project a write through this view creates a memory in when it names no tier: the
    /// view's own project, or global for a view on no project.
    pub fn project(&self) -> &str {
        match self {
            Self::Session(project) | Self::Project(project) => project,
            Self::Global | Self::All => "",
        }
    }

    /// The tiers whose memories can cite the one in `project`: every tier for a global memory,
    /// the global tier and the project's own for a project's, since a reference is a bare name
    /// read within the citer's view.
    pub fn citing(project: &str) -> Self {
        if project.is_empty() {
            Self::All
        } else {
            Self::Session(project.to_string())
        }
    }

    /// Whether a memory in `project` (empty for the global tier) is within the view.
    pub(crate) fn sees(&self, project: &str) -> bool {
        match self {
            Self::All => true,
            Self::Global => project.is_empty(),
            Self::Session(own) => project.is_empty() || project == own,
            Self::Project(own) => project == own,
        }
    }

    /// The `AND ...` tail selecting the rows within the view and the parameter it binds, numbered
    /// `position`; `table` as in [`MemoryFilter::clause`]. Empty for [`Self::All`].
    fn clause(&self, table: &str, position: usize) -> (String, Vec<String>) {
        match self {
            Self::All => (String::new(), Vec::new()),
            Self::Global => (format!(" AND {table}project = ''"), Vec::new()),
            Self::Session(project) => (
                format!(" AND ({table}project = '' OR {table}project = ?{position})"),
                vec![project.clone()],
            ),
            Self::Project(project) => (format!(" AND {table}project = ?{position}"), vec![
                project.clone(),
            ]),
        }
    }
}

/// What a listing or a search is narrowed to, the same three questions at every door:
/// `memory_search`'s filters, `meka memory list`'s flags and `GET /v1/memories`'s query parameters,
/// within the tiers the caller sees.
///
/// One definition so the doors cannot disagree about what "referencing" or "unverified" selects,
/// and so a search with words and a listing without them read the same rows.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MemoryFilter {
    /// The tiers the caller sees. Not a filter in [`Self::is_empty`]'s sense: a view narrows what
    /// exists for the caller, where the questions below pick rows out of it.
    pub view: MemoryView,
    /// Memories whose references name this, matched whole and without regard to case.
    pub referencing: Option<String>,
    /// Memories not verified within this long of now.
    pub unverified_for: Option<Duration>,
    /// Memories whose expiry has passed.
    pub expired: bool,
}

impl MemoryFilter {
    /// Whether the filter selects everything.
    pub fn is_empty(&self) -> bool {
        self.referencing.is_none() && self.unverified_for.is_none() && !self.expired
    }

    /// The `AND ...` tail of a `WHERE` clause and the parameters it binds, numbered from
    /// `first`; `table` is the alias prefix the statement uses for `memories`, `"m."` or `""`.
    /// Empty for an empty filter.
    ///
    /// Stamps are compared as the RFC 3339 text the columns hold, which orders correctly because
    /// every stamp Meka writes is UTC with the same field widths; the parameters are strings so
    /// the closure that binds them stays `Send`.
    fn clause(&self, table: &str, first: usize, now: SystemTime) -> (String, Vec<String>) {
        let (mut clause, mut parameters) = self.view.clause(table, first);
        if let Some(target) = &self.referencing {
            clause.push_str(" AND ");
            clause.push_str(&Self::referencing_sql(table, first + parameters.len()));
            parameters.push(target.clone());
        }
        if let Some(window) = self.unverified_for {
            clause.push_str(&format!(
                " AND {table}verified_at < ?{}",
                first + parameters.len()
            ));
            parameters.push(meka_base::memory::render_stamp(
                now.checked_sub(window).unwrap_or(SystemTime::UNIX_EPOCH),
            ));
        }
        if self.expired {
            clause.push_str(&format!(
                " AND {table}expires_at IS NOT NULL AND {table}expires_at <= ?{}",
                first + parameters.len()
            ));
            parameters.push(meka_base::memory::render_stamp(now));
        }
        (clause, parameters)
    }

    /// The condition selecting rows whose reference list names parameter `position`.
    ///
    /// `json_each` over the row's own column, so the match is against each reference whole;
    /// `NOCASE` because memory names are matched without regard to case everywhere else and a
    /// listing that shows one row too many is harmless where one too few is not.
    fn referencing_sql(table: &str, position: usize) -> String {
        format!(
            "EXISTS (SELECT 1 FROM json_each({table}reference_list) \
             WHERE json_each.value = ?{position} COLLATE NOCASE)"
        )
    }
}

impl SearchResults {
    /// These results and `other`'s as one ranked list, at most `limit` long. A memory in both is
    /// listed once and ordered first, ahead of any found by one side alone, whatever the scores
    /// say: a word hit's score is a bm25 magnitude and a scan hit's is flat, so adding them would
    /// let a strong name match outrank a memory that holds every part of the query. Among
    /// memories found by the same number of parts, the added [`Ranking::score`]s order them.
    ///
    /// `matched` stays a lower bound: neither side's unseen matches can be told apart from the
    /// other's, so the larger count, or the shown union when that is larger, is what is certainly
    /// true. The pool is exhausted when either side's was.
    pub(crate) fn merge(mut self, other: SearchResults, limit: usize) -> SearchResults {
        let matched = self.matched.max(other.matched);
        for hit in other.hits {
            // Keyed on the tier as well as the name: under a view over every tier, two projects
            // may each hold a memory of one name, and those are two hits.
            match self
                .hits
                .iter_mut()
                .find(|known| known.name == hit.name && known.project == hit.project)
            {
                Some(known) => {
                    known.found_by += hit.found_by;
                    known.score += hit.score;
                }
                None => self.hits.push(hit),
            }
        }
        self.hits.sort_by(|left, right| {
            right
                .found_by
                .cmp(&left.found_by)
                .then(right.score.total_cmp(&left.score))
        });
        self.matched = matched.max(self.hits.len());
        self.pool_exhausted = self.pool_exhausted || other.pool_exhausted;
        self.hits.truncate(limit);
        self
    }
}

/// The three multipliers that turn textual relevance into "which of these did you actually mean".
///
/// Split out from the query so each factor is separately testable and so the weights live in one
/// readable place rather than inside a SQL string.
pub(crate) struct Ranking;

impl Ranking {
    /// `relevance x priority x usage x freshness`, all of them positive and increasing-is-better.
    /// `age` is how long since the fact was last verified, so a re-verified old note ranks as
    /// fresh and a note nobody has checked decays from the day it was written.
    ///
    /// `bm25` is negated on the way in. FTS5 returns a *negative* number whose magnitude grows with
    /// relevance, so multiplying it by a positive weight ranks the least relevant result first, and
    /// nothing about the output looks wrong.
    pub(crate) fn score(bm25: f64, priority: u8, read_count: u32, age: Duration) -> f64 {
        let relevance = -bm25;
        relevance
            * Self::priority_weight(priority)
            * Self::usage_weight(read_count)
            * Self::freshness(priority, age)
    }

    /// What the agent said this was worth when it wrote it. Spans `1.0 ..= 1.0 + span`.
    fn priority_weight(priority: u8) -> f64 {
        let inverted = f64::from(MAX_PRIORITY.saturating_sub(priority)) / f64::from(MAX_PRIORITY);
        1.0 + PRIORITY_WEIGHT_SPAN * inverted
    }

    /// What the agent has since *done* with it. Spans `1.0 ..= 2.0`.
    ///
    /// The counterweight to a priority chosen once and never revised. Priorities drift toward 0
    /// over a long-lived instance until the index stops ranking anything; a memory opened forty
    /// times is important whatever it was labeled two years ago, and that is a fact Meka owns
    /// rather than one it has to guess.
    fn usage_weight(read_count: u32) -> f64 {
        if read_count == 0 {
            return 1.0;
        }
        let saturation = (1.0 + USAGE_SATURATION_READS).ln();
        1.0 + (f64::from(read_count) + 1.0).ln().min(saturation) / saturation
    }

    /// How much an old observation is still worth. `1.0` for a standing directive; otherwise a
    /// gentle half-life floored at [`FRESHNESS_FLOOR`].
    fn freshness(priority: u8, age: Duration) -> f64 {
        if priority <= STANDING_PRIORITY_MAX {
            return 1.0;
        }
        let days = age.as_secs_f64() / 86_400.0;
        (0.5_f64.powf(days / FRESHNESS_HALF_LIFE_DAYS)).max(FRESHNESS_FLOOR)
    }
}

/// What [`MemoryStore::write`] is being asked to store. `None` means "leave whatever is there".
///
/// `Default` exists for a test that sets a few fields; every production door names them all.
#[derive(Debug, Clone, Default)]
pub struct WriteRequest {
    pub name: String,
    /// The tiers the writer sees, which decides what an unnamed tier means and which memory of
    /// the name it may move; see [`resolve_write_tier`].
    pub view: MemoryView,
    /// The tier the memory is to be in, empty for global. `None` keeps the stored tier, or for a
    /// creating write takes the view's own project.
    pub project: Option<String>,
    /// `None` means "keep what is stored", exactly as it does for the optional fields below.
    ///
    /// Required only when the write creates the memory, which [`MemoryStore::write`] checks inside
    /// its own transaction. As a plain `String`, a caller refining a stored note would have to
    /// resend the description, and the only copy an agent can see is the index's, elided to 500
    /// characters: refining the body of a memory whose description ran to 900 characters would
    /// rewrite it as 503 ending in `...`, silently, on a call that did not mean to touch it.
    pub description: Option<String>,
    pub tags: Option<Vec<String>>,
    pub body: Option<String>,
    pub priority: Option<u8>,
    pub load: Option<meka_base::memory::Load>,
    pub references: Option<Vec<String>>,
    pub source: Option<String>,
    /// Outer `None` keeps the stored expiry; `Some(None)` clears it.
    pub expires_at: Option<Option<SystemTime>>,
    /// Whether this write verifies the fact holds, which is the one thing that moves
    /// `verified_at` on an existing row. A creating write stamps it regardless, since a new note
    /// is as verified as it will ever be.
    pub verified: bool,
}

/// A memory as a door hands it to [`MemoryStore::put`], each field as the caller received it:
/// checked and normalized there, once, for every door. `None` means "leave whatever is there", as
/// in [`WriteRequest`].
#[derive(Debug, Clone, Default)]
pub struct MemoryWrite {
    pub name: String,
    /// The tiers the writer sees; see [`WriteRequest::view`].
    pub view: MemoryView,
    /// The tier the memory is to be in, empty for global, which must be a project the store has.
    pub project: Option<String>,
    pub description: Option<String>,
    pub tags: Option<Vec<String>>,
    pub body: Option<String>,
    pub priority: Option<u8>,
    pub load: Option<meka_base::memory::Load>,
    pub references: Option<Vec<String>>,
    pub source: Option<String>,
    /// RFC 3339, or `YYYY-MM-DD` for the whole of that day; a blank clears the expiry.
    pub expires: Option<String>,
    pub verified: bool,
    pub if_exists: IfExists,
}

/// What [`MemoryStore::put`] does with a name a memory it would update or move already holds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum IfExists {
    /// Update it, or move it into the tier the write names.
    #[default]
    Replace,
    /// Refuse, as [`MekaError::MemoryExists`].
    Refuse,
}

/// What [`MemoryStore::write_body`] found when it went to save.
///
/// Three answers rather than a `bool`, because "nothing was written" has two causes and the caller
/// has to say which: the note is gone, or its text moved while the editor was open. Collapsing them
/// would report a lost update as a deletion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BodyWrite {
    Saved,
    /// No memory by that name any more.
    Gone,
    /// The stored body is no longer the one the caller started from.
    ChangedUnderneath,
}

/// Read one `memories` row in the column order every query here selects.
///
/// One function so the order lives in one place: a `SELECT` that reorders its columns and a reader
/// that does not is a silent field swap, and every one of these columns is a string or a number
/// that would survive being put in the wrong slot.
///
/// **This returns what is stored, byte for byte.** Sanitizing here instead is silent data loss:
/// `meka memory edit` reads a body, hands it to `$EDITOR` and writes back what comes out, so a
/// read that strips format characters makes an edit to one unrelated word destroy every
/// zero-width joiner in the note (the one holding an emoji sequence together, the one a Persian
/// word needs), and `meka memory show` then displays the already-stripped text, so nothing
/// reveals the loss.
///
/// Sanitization belongs at the render boundary instead, and the rule is that a path which
/// *displays* text sanitizes while a path which *round-trips* it does not. See
/// [`meka_base::memory::render_for_model`].
fn row_to_memory(row: &rusqlite::Row<'_>) -> rusqlite::Result<Memory> {
    let tags: String = row.get(2)?;
    let load: String = row.get(8)?;
    let references: String = row.get(9)?;
    let expires_at: Option<String> = row.get(12)?;
    Ok(Memory {
        name: row.get(0)?,
        project: row.get(13)?,
        description: row.get(1)?,
        tags: tags
            .split_whitespace()
            .map(keepable_tag)
            .filter(|tag| !tag.is_empty())
            .collect::<Vec<_>>(),
        priority: clamp_priority(row.get(3)?),
        created_at: stamp_or_epoch(&row.get::<_, String>(4)?),
        updated_at: stamp_or_epoch(&row.get::<_, String>(5)?),
        read_count: clamp_read_count(row.get(6)?),
        body: row.get(7)?,
        load: load.parse().unwrap_or_default(),
        references: keepable_references(&references),
        source: row.get(10)?,
        verified_at: stamp_or_epoch(&row.get::<_, String>(11)?),
        expires_at: expires_at
            .as_deref()
            .and_then(meka_base::memory::parse_stamp),
    })
}

/// Every column of a `memories` row, in the order [`row_to_memory`] reads them.
///
/// One constant so a statement cannot select the columns in another order: every one of them is
/// a string or a number that would survive being put in the wrong slot.
const MEMORY_COLUMNS: &str = "name, description, tags, priority, created_at, updated_at, \
                              read_count, body, load, reference_list, source, verified_at, \
                              expires_at, project";

/// The references a stored row holds, or none when the column is not the JSON array of one-line
/// strings every write door stores.
///
/// All-or-nothing per element, by the write door's own rule, for the reason [`keepable_tag`]
/// gives: a reference that fails [`meka_base::memory::validate_reference`] is dropped whole rather
/// than trimmed into a different, plausible pointer.
fn keepable_references(stored: &str) -> Vec<String> {
    let Ok(serde_json::Value::Array(values)) = serde_json::from_str::<serde_json::Value>(stored)
    else {
        return Vec::new();
    };
    values
        .into_iter()
        .filter_map(|value| match value {
            serde_json::Value::String(reference)
                if meka_base::memory::validate_reference(&reference).is_ok() =>
            {
                Some(reference)
            }
            _ => None,
        })
        .collect()
}

/// The JSON array a write stores a reference list as.
fn references_column(references: &[String]) -> String {
    serde_json::Value::Array(
        references
            .iter()
            .map(|reference| serde_json::Value::String(reference.clone()))
            .collect(),
    )
    .to_string()
}

/// Reduce a stored tag to the characters a tag is allowed to hold.
///
/// The same shape as [`clamp_priority`] and [`clamp_read_count`], and against the same threat: a
/// row that reached this table without going through Meka's write doors. Unlike the others, tags
/// are *rendered*, into the tag histogram and the world-state diff, both of which reach the
/// model's context and the operator's terminal. `split_whitespace` already stops a newline, but an
/// ANSI escape, a bidi override or a zero-width character is not whitespace and goes through
/// untouched.
///
/// All-or-nothing, against the write door's own rule. Filtering character by character is worse
/// than refusing, because for the most likely input it does not remove an odd character; it
/// silently produces a *different, entirely plausible* tag. A stored `Infra` comes back as `nfra`:
/// still a valid tag, still rendered without complaint, and wrong. `Q3-2026` becomes `3-2026`.
/// Nothing in the histogram or the diff marks a tag as altered, so the corruption is invisible at
/// every surface that displays it.
///
/// The predicate is [`meka_base::memory::validate_tag`] itself rather than a second character list,
/// so what a read keeps is exactly what a write would have accepted, one rule in one place. That
/// also settles the uppercase case the same way the write door does: `validate_tag` *refuses*
/// `Infra` rather than lowercasing it, so a read that folded case would be inventing a third
/// policy. The tag drops, and the caller filters the empty string out, which keeps a nameless entry
/// out of the tag histogram (`most common tags  (3)`) and a stray separator out of the diff's
/// `[deploy, ]`.
fn keepable_tag(stored: &str) -> String {
    if meka_base::memory::validate_tag(stored).is_ok() {
        stored.to_string()
    } else {
        String::new()
    }
}

/// Clamp a stored priority into the band. Stored values come from Meka's own validated write door,
/// so this is a guard against a hand-edited database rather than an expected path.
fn clamp_priority(stored: i64) -> u8 {
    stored.clamp(0, i64::from(MAX_PRIORITY)) as u8
}

fn clamp_read_count(stored: i64) -> u32 {
    stored.clamp(0, i64::from(u32::MAX)) as u32
}

/// Parse a stored RFC 3339 stamp, falling back to the epoch.
///
/// Every stamp this reads was written by [`meka_base::memory::render_stamp`], so the fallback is
/// unreachable through Meka's own doors. It exists because the alternative is failing a whole
/// query over one malformed cell in a database somebody edited by hand, and an epoch date renders
/// as an obviously wrong age rather than as a plausible one.
fn stamp_or_epoch(raw: &str) -> SystemTime {
    meka_base::memory::parse_stamp(raw).unwrap_or(SystemTime::UNIX_EPOCH)
}

/// Handle on the memory tables, sharing the one database `Store` owns.
///
/// A handle rather than a second database file: Meka has one database, and a second would be a new
/// thing to back up, lock, and explain for the sake of two tables. Cloneable and cheap; the
/// underlying connection is shared, and a transaction is what serializes concurrent writers.
pub struct MemoryStore {
    /// `None` for a store with no database behind it: `meka tool list`, which prints the
    /// catalog without running anything, and test fixtures that never touch the store. Reads
    /// answer empty; writes report that there is nowhere to write.
    connection: Option<Arc<Connection>>,
    /// Whether the subsystem is switched on at all, from `[memory] enabled`.
    ///
    /// Deliberately separate from [`Self::connection`], because they answer different questions.
    /// A store with no database is an *empty* store and its `memory_*` tools still belong in the
    /// registry; conflating the two makes `meka tool list` hide tools a real session would have.
    /// A *disabled* store is one whose tools are not registered and whose `[Memory]` section
    /// never renders, but which the CLI and the HTTP API still read and write, because those are
    /// the operator rather than the agent.
    enabled: bool,
    /// `[memory] inline_max_bytes`: what the bodies of the in-force inline memories may total.
    ///
    /// Enforced inside [`Self::write`] and [`Self::write_body`], the two statements every door's
    /// write goes through, so no door can leave the tier larger than the band renders whole.
    inline_max_bytes: usize,
    /// Serializes `memory_write`'s near-duplicate check against the write that follows it. See
    /// [`Self::lock_duplicate_check`].
    duplicate_check: tokio::sync::Mutex<()>,
    /// What stamps a write and decides which memories have expired.
    clock: meka_base::clock::Clock,
}

/// What a guarded write statement decided, inside its transaction.
///
/// A refusal is returned rather than raised so the closure's `rusqlite` errors keep their type;
/// the transaction is dropped uncommitted on that path, which is what makes "refused" mean
/// "nothing landed".
enum Guarded<T> {
    Committed(T),
    Refused(String),
}

/// What [`MemoryStore::write`]'s transaction decided: the memory written, a refusal by a rule every
/// write keeps (a tier, the budget), or one by a check [`MemoryStore::put`] adds, already typed.
/// Nothing lands on either refusal.
enum Upserted {
    Written(Memory),
    Refused(String),
    Declined(MekaError),
}

/// The bytes the in-force inline bodies total as the band of a session sees them: the UTF-8 bytes
/// of the stored body of every `inline` row whose expiry has not passed, in the global tier and
/// in `project`'s. For the global tier itself the project counted is the one with the most, since
/// a global memory is in every project's band and the budget holds only if it holds in the
/// fullest. Stamps compare as text for the reason [`MemoryFilter::clause`] gives.
fn inline_bytes_in_force(
    connection: &rusqlite::Connection,
    now: &str,
    project: &str,
) -> rusqlite::Result<usize> {
    let inline = meka_base::memory::Load::Inline.name();
    let total: i64 = if project.is_empty() {
        connection.query_row(
            "SELECT (SELECT COALESCE(SUM(LENGTH(CAST(body AS BLOB))), 0) FROM memories
                     WHERE load = ?1 AND (expires_at IS NULL OR expires_at > ?2)
                       AND project = '')
                  + (SELECT COALESCE(MAX(total), 0) FROM
                        (SELECT SUM(LENGTH(CAST(body AS BLOB))) AS total FROM memories
                         WHERE load = ?1 AND (expires_at IS NULL OR expires_at > ?2)
                           AND project != ''
                         GROUP BY project))",
            rusqlite::params![inline, now],
            |row| row.get(0),
        )?
    } else {
        connection.query_row(
            "SELECT COALESCE(SUM(LENGTH(CAST(body AS BLOB))), 0) FROM memories
             WHERE load = ?1 AND (expires_at IS NULL OR expires_at > ?2)
               AND (project = '' OR project = ?3)",
            rusqlite::params![inline, now, project],
            |row| row.get(0),
        )?
    };
    Ok(usize::try_from(total).unwrap_or(0))
}

/// The project whose in-force inline bodies total the most, or `None` when no project has one:
/// the project a global write's budget was measured with.
fn largest_inline_project(
    connection: &rusqlite::Connection,
    now: &str,
) -> rusqlite::Result<Option<String>> {
    connection
        .query_row(
            "SELECT project FROM memories
             WHERE load = ?1 AND (expires_at IS NULL OR expires_at > ?2) AND project != ''
             GROUP BY project
             ORDER BY SUM(LENGTH(CAST(body AS BLOB))) DESC, project ASC
             LIMIT 1",
            rusqlite::params![meka_base::memory::Load::Inline.name(), now],
            |row| row.get(0),
        )
        .optional()
}

/// Whether the write this transaction holds may commit, or the refusal it gets.
///
/// Refused only when the tier ends over the budget *and* larger than it was: a write that trims an
/// overfull tier, or leaves its size alone, always lands, or a store the budget was lowered under
/// could never be brought back within it one memory at a time.
fn inline_budget_refusal(
    connection: &rusqlite::Connection,
    now: &str,
    before: usize,
    max_bytes: usize,
    project: &str,
    view: &MemoryView,
) -> rusqlite::Result<Option<String>> {
    let after = inline_bytes_in_force(connection, now, project)?;
    if after <= max_bytes || after <= before {
        return Ok(None);
    }
    // The band the total was measured for: the project's own, or for a global write the fullest
    // project's, so the names below are the ones that band shows.
    let measured = if project.is_empty() {
        largest_inline_project(connection, now)?
    } else {
        Some(project.to_string())
    };
    // Named only within the writer's view: a memory it cannot read is not one it can shorten.
    let (visible, view_parameters) = view.clause("", 5);
    let mut statement = connection.prepare(&format!(
        "SELECT name, LENGTH(CAST(body AS BLOB)) FROM memories
         WHERE load = ?1 AND (expires_at IS NULL OR expires_at > ?2)
           AND (project = '' OR project = ?4) {visible}
         ORDER BY LENGTH(CAST(body AS BLOB)) DESC, name ASC
         LIMIT ?3"
    ))?;
    let mut bound: Vec<rusqlite::types::Value> = vec![
        meka_base::memory::Load::Inline.name().to_string().into(),
        now.to_string().into(),
        i64::try_from(meka_base::memory::INLINE_REFUSAL_NAMES)
            .unwrap_or(i64::MAX)
            .into(),
        measured.clone().unwrap_or_default().into(),
    ];
    bound.extend(
        view_parameters
            .into_iter()
            .map(rusqlite::types::Value::from),
    );
    let largest = statement
        .query_map(rusqlite::params_from_iter(bound), |row| {
            Ok((
                row.get::<_, String>(0)?,
                usize::try_from(row.get::<_, i64>(1)?).unwrap_or(0),
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(Some(meka_base::memory::render_inline_budget_refusal(
        after,
        max_bytes,
        &largest,
        measured.as_deref(),
    )))
}

impl MemoryStore {
    /// `enabled` is `[memory] enabled`, and it gates *tool registration* only. The connection is
    /// attached either way, because that switch decides whether an agent keeps memories, not
    /// whether the operator can reach what is already stored: `meka memory list` and
    /// `GET /v1/memories` both work on a disabled installation, and a backup you cannot take
    /// because you turned the feature off is a trap rather than a safeguard.
    pub(crate) fn new(
        connection: Arc<Connection>,
        enabled: bool,
        inline_max_bytes: usize,
        clock: meka_base::clock::Clock,
    ) -> Arc<Self> {
        Arc::new(Self {
            connection: Some(connection),
            enabled,
            inline_max_bytes,
            duplicate_check: tokio::sync::Mutex::new(()),
            clock,
        })
    }

    /// What this store reads as now, in the shape the memory stamps take.
    fn now(&self) -> SystemTime {
        SystemTime::from(self.clock.now())
    }

    /// A store with no database: empty at every read, and refusing every write with a message that
    /// names the cause rather than reporting silent success.
    pub fn detached() -> Arc<Self> {
        Arc::new(Self {
            connection: None,
            enabled: true,
            inline_max_bytes: meka_base::config::MEMORY_INLINE_MAX_BYTES_DEFAULT,
            duplicate_check: tokio::sync::Mutex::new(()),
            // Nothing is written and every read answers empty, so no reading of it decides
            // anything.
            clock: meka_base::clock::Clock::system(),
        })
    }

    /// A disabled store with no database behind it either. For tests and for callers that have
    /// neither; production hands [`Self::new`] a `false` instead, so the operator
    /// doors keep working.
    pub fn disabled() -> Arc<Self> {
        Arc::new(Self {
            connection: None,
            enabled: false,
            inline_max_bytes: meka_base::config::MEMORY_INLINE_MAX_BYTES_DEFAULT,
            duplicate_check: tokio::sync::Mutex::new(()),
            // Nothing is written and every read answers empty, so no reading of it decides
            // anything.
            clock: meka_base::clock::Clock::system(),
        })
    }

    /// Whether the subsystem is switched on. See the field docs on [`Self::enabled`].
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// What the in-force inline bodies may total; see [`Self::inline_max_bytes`].
    pub fn inline_max_bytes(&self) -> usize {
        self.inline_max_bytes
    }

    /// The same database under a different inline budget, which is what a store looks like after
    /// `[memory] inline_max_bytes` is lowered beneath what it already holds.
    #[cfg(any(test, feature = "testing"))]
    pub fn with_inline_max_bytes_for_test(&self, inline_max_bytes: usize) -> Arc<Self> {
        Arc::new(Self {
            connection: self.connection.clone(),
            enabled: self.enabled,
            inline_max_bytes,
            duplicate_check: tokio::sync::Mutex::new(()),
            clock: self.clock.clone(),
        })
    }

    /// Serialize a `memory_write`'s near-duplicate check against the write that follows it.
    ///
    /// Deliberately *not* a write lock. [`Self::write`] is one immediate transaction, and SQLite
    /// serializes writers across processes, so nothing about correctness needs this. What
    /// needs it is the advisory check, which is a read followed by a report: a model emits several
    /// tool calls in one message and Meka runs them concurrently, so without this two
    /// `memory_write`s in one turn both query the store before either lands, each sees no
    /// duplicate, and the check that exists to catch exactly this says nothing. Observed live.
    ///
    /// That shape is not rare. A compaction checkpoint saves several memories at once, which is
    /// precisely when near-copies are most likely.
    ///
    /// Held by the caller across its whole check-then-write; an in-process mutex is enough because
    /// the check only exists in the tool, and the concurrency it guards against is one model's
    /// batched tool calls inside one process.
    pub async fn lock_duplicate_check(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.duplicate_check.lock().await
    }

    /// A standalone in-memory store, for tests and for callers that want one without a session
    /// database. Schema is created eagerly, so the handle is usable on return.
    ///
    /// Built by [`crate::migrations`], the same ledger `initialize_schema` runs, so this
    /// store is the shape a real one is rather than a second opinion about it. A fresh
    /// `:memory:` database is unversioned and empty, so the ledger classifies it as new and runs
    /// every step.
    #[cfg(any(test, feature = "testing"))]
    pub async fn for_test() -> Result<Arc<Self>> {
        let connection = Connection::open_in_memory().await.map_err(|error| {
            MekaError::Database(format!("failed to open the memory store: {error}"))
        })?;
        connection
            .call(|connection| -> std::result::Result<_, MekaError> {
                let plan = crate::migrations::plan(connection)?;
                // Nothing to carry forward: this store is created empty by this very call, so the
                // step that gives existing sessions a provider has no rows to give one to.
                crate::migrations::apply(connection, plan, &crate::migrations::Context::default())?;
                reconcile_index(connection).map_err(|error| {
                    MekaError::Database(format!("failed to reconcile the memory index: {error}"))
                })
            })
            .await
            .map_err(|error| match error {
                super::connection::Error::Error(inner) => inner,
                closed @ super::connection::Error::ConnectionClosed => {
                    MekaError::Database(format!("failed to create the memory tables: {closed}"))
                }
            })?;
        Ok(Arc::new(Self {
            connection: Some(Arc::new(connection)),
            enabled: true,
            inline_max_bytes: meka_base::config::MEMORY_INLINE_MAX_BYTES_DEFAULT,
            duplicate_check: tokio::sync::Mutex::new(()),
            clock: meka_base::clock::Clock::system(),
        }))
    }

    /// The connection, or the error a write reports when there is none.
    ///
    /// Reads short-circuit to an empty result instead of calling this: an empty store and a store
    /// with no database answer a question the same way, and there is nothing for the caller to do
    /// about the difference. A *write* that quietly did nothing is the failure worth naming.
    fn writable(&self) -> Result<&Connection> {
        self.connection.as_deref().ok_or_else(|| {
            MekaError::Database(if self.enabled {
                "no memory database is open in this process".to_string()
            } else {
                "memory is disabled in this configuration".to_string()
            })
        })
    }

    /// How many memories the view holds.
    pub async fn count(&self, view: &MemoryView) -> Result<u64> {
        let Some(connection) = self.connection.as_deref() else {
            return Ok(0);
        };
        let view = view.clone();
        connection
            .call(move |connection| -> rusqlite::Result<_> {
                let (clause, parameters) = view.clause("", 1);
                connection.query_row(
                    &format!("SELECT count(*) FROM memories WHERE 1 = 1 {clause}"),
                    rusqlite::params_from_iter(parameters),
                    |row| row.get::<_, i64>(0),
                )
            })
            .await
            .map(|count| u64::try_from(count).unwrap_or(0))
            .map_err(|error| MekaError::Database(format!("failed to count memories: {error}")))
    }

    /// Every memory within the view, ordered as the `[Memory]` index renders them: priority
    /// ascending, then most recently created, then by name so the result is total and stable.
    ///
    /// Bodies are loaded only for the inline band ([`meka_base::memory::Load::Inline`]), which is
    /// the only tier that renders one in full. Carrying every body would put the whole
    /// store in resident memory for the sake of a handful of entries, and the rest are reachable
    /// through [`Self::get`] and [`Self::search`].
    pub async fn index(&self, view: &MemoryView) -> Result<Vec<Memory>> {
        let Some(connection) = self.connection.as_deref() else {
            return Ok(Vec::new());
        };
        let inline = meka_base::memory::Load::Inline.name().to_string();
        let (clause, view_parameters) = view.clause("", 2);
        connection
            .call(move |connection| -> rusqlite::Result<_> {
                let mut statement = connection.prepare(&format!(
                    "SELECT name, description, tags, priority, created_at, updated_at, read_count,
                            CASE WHEN load = ?1 THEN body ELSE NULL END,
                            load, reference_list, source, verified_at, expires_at, project
                     FROM memories
                     WHERE 1 {clause}
                     ORDER BY priority ASC, created_at DESC, name ASC"
                ))?;
                let mut bound = vec![inline];
                bound.extend(view_parameters);
                let rows = statement.query_map(rusqlite::params_from_iter(bound), row_to_memory)?;
                rows.collect::<rusqlite::Result<Vec<_>>>()
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to read memories: {error}")))
    }

    /// The memories a filter selects, in index order and without their bodies, for a listing.
    ///
    /// Beside [`Self::index`] rather than folded into it: the index is every memory with the
    /// inline bodies, read once per turn, and a listing is what an operator or a hygiene pass
    /// asked for, which is usually a few rows out of the store.
    pub async fn list(&self, filter: &MemoryFilter) -> Result<Vec<Memory>> {
        let Some(connection) = self.connection.as_deref() else {
            return Ok(Vec::new());
        };
        let (clause, parameters) = filter.clause("", 1, self.now());
        connection
            .call(move |connection| -> rusqlite::Result<_> {
                let mut statement = connection.prepare(&format!(
                    "SELECT name, description, tags, priority, created_at, updated_at, read_count,
                            NULL, load, reference_list, source, verified_at, expires_at, project
                     FROM memories
                     WHERE 1 {clause}
                     ORDER BY priority ASC, created_at DESC, name ASC"
                ))?;
                let rows =
                    statement.query_map(rusqlite::params_from_iter(parameters), row_to_memory)?;
                rows.collect::<rusqlite::Result<Vec<_>>>()
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to list memories: {error}")))
    }

    /// The memories within the view whose references name `target`, in index order: name and
    /// description, which is what a reader needs to name them and what a sweep needs to decide
    /// which to revisit.
    pub async fn referenced_by(
        &self,
        target: &str,
        view: &MemoryView,
    ) -> Result<Vec<(String, String)>> {
        let Some(connection) = self.connection.as_deref() else {
            return Ok(Vec::new());
        };
        let target = target.to_string();
        let (clause, view_parameters) = view.clause("", 2);
        connection
            .call(move |connection| -> rusqlite::Result<_> {
                let mut statement = connection.prepare(&format!(
                    "SELECT name, description FROM memories
                     WHERE {} {clause}
                     ORDER BY priority ASC, created_at DESC, name ASC",
                    MemoryFilter::referencing_sql("", 1)
                ))?;
                let mut bound = vec![target];
                bound.extend(view_parameters);
                let rows = statement.query_map(rusqlite::params_from_iter(bound), |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })?;
                rows.collect::<rusqlite::Result<Vec<_>>>()
            })
            .await
            .map_err(|error| {
                MekaError::Database(format!("failed to read memory references: {error}"))
            })
    }

    /// The memories a filter alone selects, bodies included, as search results in index order:
    /// what `memory_search` answers when it was given a filter and no words.
    ///
    /// Not re-ranked. Every row matched the filter equally, so the importance order the index
    /// uses is the one a reader expects, and a hygiene pass reads the list top to bottom.
    pub async fn filtered(&self, filter: &MemoryFilter, limit: usize) -> Result<SearchResults> {
        let Some(connection) = self.connection.as_deref() else {
            return Ok(SearchResults::default());
        };
        let (clause, parameters) = filter.clause("", 1, self.now());
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        connection
            .call(move |connection| -> rusqlite::Result<_> {
                let matched: i64 = connection.query_row(
                    &format!("SELECT count(*) FROM memories WHERE 1 {clause}"),
                    rusqlite::params_from_iter(parameters.iter()),
                    |row| row.get(0),
                )?;
                let mut statement = connection.prepare(&format!(
                    "SELECT name, description, body, priority, created_at, read_count,
                            verified_at, expires_at, project
                     FROM memories
                     WHERE 1 {clause}
                     ORDER BY priority ASC, created_at DESC, name ASC
                     LIMIT ?{}",
                    parameters.len() + 1
                ))?;
                let bound: Vec<&dyn rusqlite::ToSql> = parameters
                    .iter()
                    .map(|parameter| parameter as &dyn rusqlite::ToSql)
                    .chain(std::iter::once(&limit as &dyn rusqlite::ToSql))
                    .collect();
                let rows = statement.query_map(bound.as_slice(), |row| {
                    let body: String = row.get(2)?;
                    Ok(Hit {
                        name: row.get(0)?,
                        project: row.get(8)?,
                        description: row.get(1)?,
                        // The opening, since nothing was matched: what a listing's excerpt is.
                        excerpt: body.chars().take(SUBSTRING_EXCERPT_CHARS).collect(),
                        body,
                        priority: clamp_priority(row.get(3)?),
                        created: stamp_or_epoch(&row.get::<_, String>(4)?),
                        read_count: clamp_read_count(row.get(5)?),
                        verified: stamp_or_epoch(&row.get::<_, String>(6)?),
                        expires: row
                            .get::<_, Option<String>>(7)?
                            .as_deref()
                            .and_then(meka_base::memory::parse_stamp),
                        score: 0.0,
                        found_by: 1,
                    })
                })?;
                let hits = rows.collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(SearchResults {
                    hits,
                    matched: usize::try_from(matched).unwrap_or(usize::MAX),
                    pool_exhausted: false,
                })
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to list memories: {error}")))
    }

    /// Insert a row straight at the column, past every write door.
    ///
    /// Exists so a test can produce the state the read guards are for: a name, description or tag
    /// that Meka's own doors would have refused, which is what a row written by something other
    /// than this build looks like. Nothing in Meka can create one, so without this the guards would
    /// be unreachable from the test suite and rest on their comments alone.
    #[cfg(any(test, feature = "testing"))]
    pub async fn plant_row_for_test(&self, name: &str, description: &str) -> Result<()> {
        let Some(connection) = self.connection.as_deref() else {
            return Err(MekaError::Database(
                "memory store has no database".to_string(),
            ));
        };
        let name = name.to_string();
        let description = description.to_string();
        connection
            .call(move |connection| -> rusqlite::Result<_> {
                connection.execute(
                    "INSERT INTO memories (name, description, created_at, updated_at, verified_at) \
                     VALUES (?1, ?2, '2024-01-01T00:00:00+00:00', '2024-01-01T00:00:00+00:00', \
                             '2024-01-01T00:00:00+00:00')",
                    rusqlite::params![name, description],
                )?;
                Ok(())
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to plant a row: {error}")))
    }

    /// Overwrite a row's reference list straight at the column, past every write door, so the
    /// read guard for a list no door would store is reachable from the suite.
    #[cfg(test)]
    pub(crate) async fn plant_references_for_test(&self, name: &str, raw: &str) -> Result<()> {
        let Some(connection) = self.connection.as_deref() else {
            return Err(MekaError::Database(
                "memory store has no database".to_string(),
            ));
        };
        let (name, raw) = (name.to_string(), raw.to_string());
        connection
            .call(move |connection| -> rusqlite::Result<_> {
                connection.execute(
                    "UPDATE memories SET reference_list = ?2 WHERE name = ?1",
                    rusqlite::params![name, raw],
                )?;
                Ok(())
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to plant references: {error}")))
    }

    /// Rename a row straight at the column.
    ///
    /// No Meka door renames a memory, which is exactly why this exists: `memories_after_update`'s
    /// `WHEN` carries a `COLLATE BINARY` on `name` so a case-only rename fires against a
    /// `NOCASE` column, and without a seam that guarantee is unreachable from the suite and
    /// rests on its comment.
    #[cfg(test)]
    pub(crate) async fn rename_for_test(&self, from: &str, to: &str) -> Result<()> {
        let Some(connection) = self.connection.as_deref() else {
            return Err(MekaError::Database(
                "memory store has no database".to_string(),
            ));
        };
        let (from, to) = (from.to_string(), to.to_string());
        connection
            .call(move |connection| -> rusqlite::Result<_> {
                connection.execute(
                    "UPDATE memories SET name = ?2 WHERE name = ?1",
                    rusqlite::params![from, to],
                )?;
                Ok(())
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to rename: {error}")))
    }

    /// One memory by name within the view, body included. `None` when there is none.
    ///
    /// The lookup is case-insensitive because the column is: `NOTE` and `note` were never allowed
    /// to be two memories of one tier, and this is the same rule read from the other side. A
    /// session's view holds a name at most once, since a global name is never also a project's;
    /// the operator's whole-store view can hold it in several projects, and then nothing is
    /// returned but the refusal naming them.
    pub async fn get(&self, name: &str, view: &MemoryView) -> Result<Option<Memory>> {
        let Some(connection) = self.connection.as_deref() else {
            return Ok(None);
        };
        let (clause, view_parameters) = view.clause("", 2);
        let mut bound = vec![name.to_string()];
        bound.extend(view_parameters);
        let found = connection
            .call(move |connection| -> rusqlite::Result<_> {
                let mut statement = connection.prepare(&format!(
                    "SELECT {MEMORY_COLUMNS} FROM memories WHERE name = ?1 {clause}
                     ORDER BY project ASC"
                ))?;
                let rows = statement.query_map(rusqlite::params_from_iter(bound), row_to_memory)?;
                rows.collect::<rusqlite::Result<Vec<_>>>()
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to read memory: {error}")))?;
        the_one_memory(name, found)
    }

    /// Create or update one memory. Returns what landed, so a caller can report it rather than
    /// echo its own argument back.
    ///
    /// `tags`, `body` and `priority` of `None` mean "leave whatever is there", and that rule lives
    /// in the statement rather than in a branch here: the parameter is `COALESCE`d against a
    /// default on the insert path and against the existing column on the update path. `created_at`
    /// is absent from the `DO UPDATE` clause entirely, which is what makes "stamped once at
    /// create" a property of the SQL instead of something every caller has to remember.
    ///
    /// Which tier the write lands in, and whether the name is free there, is
    /// [`resolve_write_tier`]'s answer over every tier of the store, asked inside the transaction
    /// so it cannot go stale before the upsert that depends on it; a move it decides is one
    /// `UPDATE` ahead of the upsert in the same transaction, so a re-filed memory is never in two
    /// tiers or none.
    ///
    /// A write that would leave the in-force inline bodies of the tier over `[memory]
    /// inline_max_bytes`, and larger than they were, is refused inside the same transaction with
    /// [`MekaError::InvalidRequest`], so nothing of it lands; see [`inline_budget_refusal`].
    ///
    /// Three of this subsystem's defects were omit-to-keep bugs. None of them is expressible here.
    pub async fn write(&self, request: WriteRequest) -> Result<Memory> {
        self.upsert(request, None).await
    }

    /// Create or update one memory as a door hands it: the one write the tools, the shell and HTTP
    /// converge on, so each rule is asked once.
    ///
    /// The name is checked by the write rule; a description that is given must say something,
    /// since one that renders as nothing leaves an index line nobody can read; a priority past
    /// [`meka_base::entry::MAX_PRIORITY`] is refused; the description, tags, references and source
    /// are normalized as an export writes them, and the expiry parsed. Then, inside
    /// [`Self::write`]'s own transaction, so neither can go stale before the upsert: a project the
    /// store does not have is refused, and so, under [`IfExists::Refuse`], is a name a memory the
    /// write would update or move already holds. A refusal of the write itself (a tier, the
    /// budget) is [`MekaError::Usage`].
    pub async fn put(&self, write: MemoryWrite) -> Result<Memory> {
        use meka_base::memory;
        memory::validate_memory_name(&write.name).map_err(MekaError::Usage)?;
        if write
            .description
            .as_deref()
            .is_some_and(|description| !memory::description_says_something(description))
        {
            return Err(MekaError::Usage("description cannot be empty".to_string()));
        }
        if write
            .priority
            .is_some_and(|priority| priority > meka_base::entry::MAX_PRIORITY)
        {
            return Err(MekaError::Usage(format!(
                "priority must be between {} and {}",
                meka_base::entry::MIN_PRIORITY,
                meka_base::entry::MAX_PRIORITY
            )));
        }
        let tags = write
            .tags
            .as_deref()
            .map(memory::normalize_tags)
            .transpose()
            .map_err(MekaError::Usage)?;
        let references = write
            .references
            .as_deref()
            .map(memory::normalize_references)
            .transpose()
            .map_err(MekaError::Usage)?;
        let source = write
            .source
            .as_deref()
            .map(memory::normalize_source)
            .transpose()
            .map_err(MekaError::Usage)?;
        let expires_at = match write.expires.as_deref() {
            None => None,
            Some(raw) if meka_base::text::is_blank(raw) => Some(None),
            Some(raw) => Some(Some(memory::parse_expiry(raw).map_err(MekaError::Usage)?)),
        };
        let request = WriteRequest {
            name: write.name,
            view: write.view,
            project: write.project,
            description: write
                .description
                .as_deref()
                .map(meka_base::entry::normalize_description),
            tags,
            body: write.body,
            priority: write.priority,
            load: write.load,
            references,
            source,
            expires_at,
            verified: write.verified,
        };
        self.upsert(request, Some(write.if_exists))
            .await
            .map_err(|error| match error {
                MekaError::InvalidRequest(refusal) => MekaError::Usage(refusal),
                error => error,
            })
    }

    /// [`Self::write`]'s transaction, with [`Self::put`]'s two checks when `admitting` says what a
    /// taken name gets: the project ahead of the tier, the name once the tier is resolved.
    async fn upsert(&self, request: WriteRequest, admitting: Option<IfExists>) -> Result<Memory> {
        let now = meka_base::memory::render_stamp(self.now());
        let name = request.name.clone();
        let inline_max_bytes = self.inline_max_bytes;
        let written = self
            .writable()?
            .call(move |connection| -> rusqlite::Result<_> {
                // IMMEDIATE. A deferred transaction takes a read snapshot first and upgrades on the
                // write; under WAL, if another connection committed in between, SQLite returns
                // `SQLITE_BUSY` *without invoking the busy handler*, so the 5s `busy_timeout` set
                // in `Store` is inert on exactly this path and concurrent cross-process `meka
                // memory add` runs fail outright with "database is locked". Taking the write lock
                // up front is what lets the handler wait.
                let transaction = connection
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                // Every tier, not the view's: whether a name is free is a property of the whole
                // store, since a global name and a project name may never coincide.
                let holders: Vec<String> = {
                    let mut statement = transaction.prepare(
                        "SELECT project FROM memories WHERE name = ?1 ORDER BY project ASC",
                    )?;
                    let rows =
                        statement.query_map(rusqlite::params![request.name], |row| row.get(0))?;
                    rows.collect::<rusqlite::Result<_>>()?
                };
                if admitting.is_some()
                    && let Some(refusal) = unknown_project(&transaction, &request)?
                {
                    return Ok(Upserted::Declined(refusal));
                }
                let tier = match resolve_write_tier(
                    &request.name,
                    &request.view,
                    request.project.as_deref(),
                    &holders,
                ) {
                    Ok(tier) => tier,
                    Err(refusal) => return Ok(Upserted::Refused(refusal)),
                };
                if admitting == Some(IfExists::Refuse)
                    && let Some(refusal) = already_held(&request.name, &tier, &holders)
                {
                    return Ok(Upserted::Declined(refusal));
                }
                // A creating write must carry a description; an updating one may omit it and
                // keep what is stored. A move lands on the moved row, so it is an update.
                let creating = tier.moved_from.is_none() && !holders.contains(&tier.project);
                if creating && request.description.is_none() {
                    // A sentinel the caller maps back to a plain refusal, not a `rusqlite`
                    // variant that renders as one.
                    //
                    // Not `InvalidParameterName`, whose `Display` is "Invalid parameter name:
                    // {name}". Wrapped by `MekaError::Database`, the model would receive
                    // `database error: failed to write memory: Invalid parameter name: no memory
                    // named 'x' exists...`, a user-input mistake dressed as a database fault, with
                    // a prefix inviting a retry under a different `name`.
                    return Err(rusqlite::Error::QueryReturnedNoRows);
                }
                // Measured ahead of the upsert and judged after it, inside the one transaction, so
                // the verdict is about this write alone and a refusal rolls the upsert back with
                // the transaction.
                let inline_bytes_before = inline_bytes_in_force(&transaction, &now, &tier.project)?;
                if let Some(from) = &tier.moved_from {
                    transaction.execute(
                        "UPDATE memories SET project = ?3 WHERE name = ?1 AND project = ?2",
                        rusqlite::params![request.name, from, tier.project],
                    )?;
                }
                transaction.execute(
                    // `COALESCE(?2, '')` in the VALUES clause, not a bare `?2`: SQLite checks
                    // `NOT NULL` while attempting the insert, before it notices the uniqueness
                    // conflict that would route to DO UPDATE, so an omitted description would fail
                    // the constraint instead of reaching the `COALESCE` below. The `''` is never
                    // stored, because the only path that inserts rather than updates is one the
                    // existence check above already required a description for.
                    //
                    // `verified_at` takes the row's own stamp on insert and moves on update only
                    // when the request says it verifies the fact; `expires_at` takes the request's
                    // value on insert and on update only when one was given, since `NULL` is both
                    // "clear it" and "not mentioned" and the flag tells them apart.
                    "INSERT INTO memories
                         (name, project, description, tags, body, priority, created_at,
                          updated_at, load, reference_list, source, verified_at, expires_at)
                     VALUES (?1, ?15, COALESCE(?2, ''), COALESCE(?3, ''), COALESCE(?4, ''),
                             COALESCE(?5, ?7), ?6, ?6,
                             COALESCE(?8, ?9), COALESCE(?10, '[]'), COALESCE(?11, ''), ?6, ?12)
                     ON CONFLICT(project, name) DO UPDATE SET
                         description    = COALESCE(?2, memories.description),
                         tags           = COALESCE(?3, memories.tags),
                         body           = COALESCE(?4, memories.body),
                         priority       = COALESCE(?5, memories.priority),
                         updated_at     = excluded.updated_at,
                         load           = COALESCE(?8, memories.load),
                         reference_list = COALESCE(?10, memories.reference_list),
                         source         = COALESCE(?11, memories.source),
                         verified_at    = CASE WHEN ?14 THEN excluded.updated_at
                                               ELSE memories.verified_at END,
                         expires_at     = CASE WHEN ?13 THEN ?12 ELSE memories.expires_at END",
                    rusqlite::params![
                        request.name,
                        request.description,
                        request.tags.as_ref().map(|tags| tags.join(" ")),
                        request.body,
                        request.priority.map(i64::from),
                        now,
                        i64::from(DEFAULT_PRIORITY),
                        request.load.map(|load| load.name()),
                        meka_base::memory::Load::default().name(),
                        request.references.as_deref().map(references_column),
                        request.source,
                        request
                            .expires_at
                            .flatten()
                            .map(meka_base::memory::render_stamp),
                        request.expires_at.is_some(),
                        request.verified,
                        tier.project,
                    ],
                )?;
                if let Some(refusal) = inline_budget_refusal(
                    &transaction,
                    &now,
                    inline_bytes_before,
                    inline_max_bytes,
                    &tier.project,
                    &request.view,
                )? {
                    return Ok(Upserted::Refused(refusal));
                }
                let written = transaction.query_row(
                    &format!(
                        "SELECT {MEMORY_COLUMNS} FROM memories WHERE name = ?1 AND project = ?2"
                    ),
                    rusqlite::params![request.name, tier.project],
                    row_to_memory,
                )?;
                transaction.commit()?;
                Ok(Upserted::Written(written))
            })
            .await
            .map_err(|error| match error {
                // The sentinel the transaction raises when an omitted description would have to
                // create the row. Mapped back here, at the boundary that owns the vocabulary, so
                // the caller sees a refusal it can act on rather than a database fault.
                super::connection::Error::Error(rusqlite::Error::QueryReturnedNoRows) => {
                    MekaError::InvalidRequest(format!(
                        "no memory named '{name}' exists, so a description is required to create it"
                    ))
                }
                error => MekaError::Database(format!("failed to write memory: {error}")),
            })?;
        match written {
            Upserted::Written(written) => Ok(written),
            Upserted::Refused(refusal) => Err(MekaError::InvalidRequest(refusal)),
            Upserted::Declined(refusal) => Err(refusal),
        }
    }

    /// Write every memory of an export snapshot, as `meka memory import` hands them, in one
    /// transaction: nothing lands unless everything does.
    ///
    /// The rules every write door applies are applied here, over the whole import and before the
    /// commit: a project the store does not have, a name the store holds in the same tier, which
    /// `force` alone overwrites, a name a global memory and a project memory would then share,
    /// and the inline budget, measured as [`Self::write`] measures it. `created_at`, `verified_at`
    /// and `read_count` are the file's, which is what makes an import a restore; `updated_at` is
    /// now, since the row is written now.
    pub async fn import(
        &self,
        entries: Vec<meka_base::memory::ImportedMemory>,
        force: bool,
    ) -> Result<usize> {
        let now = meka_base::memory::render_stamp(self.now());
        let inline_max_bytes = self.inline_max_bytes;
        let written = self
            .writable()?
            .call(move |connection| -> rusqlite::Result<_> {
                let transaction = connection
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                let projects = super::projects::names_in(&transaction)?;
                let inline_bytes_before = inline_bytes_in_force(&transaction, &now, "")?;
                for entry in &entries {
                    if !entry.project.is_empty() && !projects.contains(&entry.project) {
                        return Ok(Guarded::Refused(format!(
                            "{}; add it with `meka project add {}` first",
                            meka_base::text::unknown_name("project", &entry.project, &projects),
                            entry.project
                        )));
                    }
                    let holders: Vec<String> = {
                        let mut statement = transaction.prepare(
                            "SELECT project FROM memories WHERE name = ?1 ORDER BY project ASC",
                        )?;
                        let rows =
                            statement.query_map(rusqlite::params![entry.name], |row| row.get(0))?;
                        rows.collect::<rusqlite::Result<_>>()?
                    };
                    if let Some(refusal) = import_refusal(entry, &holders, force) {
                        return Ok(Guarded::Refused(refusal));
                    }
                    // The conflict arm is reached only under `force`: without it the check above
                    // refused a name the tier holds.
                    transaction.execute(
                        "INSERT INTO memories
                             (name, project, description, tags, body, priority, created_at,
                              updated_at, read_count, load, reference_list, source, verified_at,
                              expires_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
                         ON CONFLICT(project, name) DO UPDATE SET
                             description    = excluded.description,
                             tags           = excluded.tags,
                             body           = excluded.body,
                             priority       = excluded.priority,
                             created_at     = excluded.created_at,
                             updated_at     = excluded.updated_at,
                             read_count     = excluded.read_count,
                             load           = excluded.load,
                             reference_list = excluded.reference_list,
                             source         = excluded.source,
                             verified_at    = excluded.verified_at,
                             expires_at     = excluded.expires_at",
                        rusqlite::params![
                            entry.name,
                            entry.project,
                            entry.description,
                            entry.tags.join(" "),
                            entry.body,
                            i64::from(entry.priority),
                            meka_base::memory::render_stamp(entry.created_at),
                            now,
                            i64::from(entry.read_count),
                            entry.load.name(),
                            references_column(&entry.references),
                            entry.source,
                            meka_base::memory::render_stamp(entry.verified_at),
                            entry.expires_at.map(meka_base::memory::render_stamp),
                        ],
                    )?;
                }
                // The global band is the widest: it counts the global bodies and the fullest
                // project's, so if it holds, every session's band holds.
                let inline_bytes_after = inline_bytes_in_force(&transaction, &now, "")?;
                if inline_bytes_after > inline_max_bytes && inline_bytes_after > inline_bytes_before
                {
                    return Ok(Guarded::Refused(format!(
                        "the import would leave the inline memories at {} against the {} inline \
                         budget (`[memory] inline_max_bytes`); raise the budget or set `load: \
                         index` on some of the export's inline memories",
                        meka_base::text::format_size(inline_bytes_after),
                        meka_base::text::format_size(inline_max_bytes)
                    )));
                }
                transaction.commit()?;
                Ok(Guarded::Committed(entries.len()))
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to import memories: {error}")))?;
        match written {
            Guarded::Committed(count) => Ok(count),
            Guarded::Refused(refusal) => Err(MekaError::Usage(refusal)),
        }
    }

    /// Replace one memory's body and nothing else, provided it still holds `expected`.
    ///
    /// Separate from [`Self::write`] because `meka memory edit` reads a body, hands it to
    /// `$EDITOR`, and comes back whenever the user saves, minutes later, on a store an agent may
    /// have written to meanwhile. Going back through `write` would send the *description* read
    /// before the editor opened, so an edit to the body would silently revert a description the
    /// agent changed in between.
    ///
    /// One `UPDATE` naming one column protects every *other* column, and leaves the body itself an
    /// unlocked read-modify-write across a window bounded only by how long somebody leaves an
    /// editor open: the agent's appended line would be replaced by the pre-editor text plus the
    /// human's, with both commands reporting success and nothing said.
    ///
    /// So the `WHERE` carries the body that was read, which makes this a compare-and-swap and the
    /// lost update unrepresentable. Deliberately not a lock: an editor may stay open for an hour,
    /// and a store the agent cannot write to for an hour is a worse failure than a refused save.
    ///
    /// A refusal is only the safer answer if the caller keeps what it could not write. The user
    /// does not still have their text in the editor's buffer: `meka memory edit` waits for the
    /// editor to *exit*. A CLI that deletes its scratch file before calling this therefore destroys
    /// the user's work on a refused save, not the agent's. See `cli::memory::run_edit`,
    /// which keeps the file and names it.
    pub async fn write_body(
        &self,
        name: &str,
        view: &MemoryView,
        expected: &str,
        body: String,
        verified: bool,
    ) -> Result<BodyWrite> {
        let name = name.to_string();
        let expected = expected.to_string();
        let now = meka_base::memory::render_stamp(self.now());
        let inline_max_bytes = self.inline_max_bytes;
        let view = view.clone();
        let outcome = self
            .writable()?
            .call(move |connection| -> rusqlite::Result<_> {
                // Immediate for the reason `write` gives, and a transaction at all so the budget
                // can be judged after the update and the update taken back with it.
                let transaction = connection
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                // Resolved inside the transaction, so "gone" describes the store this attempt
                // ran against; the tier decides which band the budget is measured for.
                let project = match projects_holding(&transaction, &name, &view)?.as_slice() {
                    [] => return Ok(Guarded::Committed(BodyWrite::Gone)),
                    [one] => one.clone(),
                    several => {
                        return Ok(Guarded::Refused(meka_base::text::ambiguous_project_name(
                            "memory", &name, several,
                        )));
                    }
                };
                let inline_bytes_before = inline_bytes_in_force(&transaction, &now, &project)?;
                let updated = transaction.execute(
                    "UPDATE memories SET body = ?2, updated_at = ?3,
                         verified_at = CASE WHEN ?5 THEN ?3 ELSE verified_at END
                     WHERE name = ?1 AND project = ?6 AND body = ?4",
                    rusqlite::params![name, body, now, expected, verified, project],
                )?;
                if updated > 0 {
                    if let Some(refusal) = inline_budget_refusal(
                        &transaction,
                        &now,
                        inline_bytes_before,
                        inline_max_bytes,
                        &project,
                        &view,
                    )? {
                        return Ok(Guarded::Refused(refusal));
                    }
                    transaction.commit()?;
                    return Ok(Guarded::Committed(BodyWrite::Saved));
                }
                // The row is there and the update matched nothing, so the text moved.
                Ok(Guarded::Committed(BodyWrite::ChangedUnderneath))
            })
            .await
            .map_err(|error| {
                MekaError::Database(format!("failed to write memory body: {error}"))
            })?;
        match outcome {
            Guarded::Committed(outcome) => Ok(outcome),
            Guarded::Refused(refusal) => Err(MekaError::InvalidRequest(refusal)),
        }
    }

    /// Delete one memory within the view, returning the row removed. `None` when there was none
    /// by that name.
    ///
    /// The row comes back from the `DELETE` itself, so what a caller reports as removed is what
    /// the statement removed. The triggers take its FTS rows and the row itself carries its own
    /// read counts away, so there is nothing else to clean up and no orphan class to prune; a
    /// second table keyed by name would leave both. A name the operator's view holds in several
    /// projects is refused ahead of the statement, so nothing is removed on a name no one row
    /// was meant by.
    pub async fn delete(&self, name: &str, view: &MemoryView) -> Result<Option<Memory>> {
        let name = name.to_string();
        let view = view.clone();
        let outcome = self
            .writable()?
            .call(move |connection| -> rusqlite::Result<_> {
                let transaction = connection
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                let project = match projects_holding(&transaction, &name, &view)?.as_slice() {
                    [] => return Ok(Guarded::Committed(None)),
                    [one] => one.clone(),
                    several => {
                        return Ok(Guarded::Refused(meka_base::text::ambiguous_project_name(
                            "memory", &name, several,
                        )));
                    }
                };
                let removed = transaction
                    .query_row(
                        &format!(
                            "DELETE FROM memories WHERE name = ?1 AND project = ?2
                             RETURNING {MEMORY_COLUMNS}"
                        ),
                        rusqlite::params![name, project],
                        row_to_memory,
                    )
                    .optional()?;
                transaction.commit()?;
                Ok(Guarded::Committed(removed))
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to delete memory: {error}")))?;
        match outcome {
            Guarded::Committed(removed) => Ok(removed),
            Guarded::Refused(refusal) => Err(MekaError::InvalidRequest(refusal)),
        }
    }

    /// Run one `MATCH` expression and return the pool re-ranked by [`Ranking::score`], best first.
    ///
    /// `limit` is applied *after* re-ranking, so the importance weights decide what the caller
    /// sees rather than merely reordering what BM25 already chose.
    pub async fn search(
        &self,
        match_expression: String,
        filter: &MemoryFilter,
        limit: usize,
    ) -> Result<SearchResults> {
        let Some(connection) = self.connection.as_deref() else {
            return Ok(SearchResults::default());
        };
        if match_expression.is_empty() {
            return Ok(SearchResults::default());
        }
        let now = self.now();
        let (clause, filter_parameters) = filter.clause("m.", 8, now);
        let pool = i64::try_from(CANDIDATE_POOL).unwrap_or(i64::MAX);
        let mut hits = connection
            .call(move |connection| -> rusqlite::Result<_> {
                let mut statement = connection.prepare(&format!(
                    // `snippet()` and `bm25()` read the *index*; every stored column comes from
                    // `memories` through the rowid the index is anchored to. One join, rather than
                    // metadata columns duplicated into a mirror.
                    "SELECT m.name, m.description, m.body, m.priority, m.created_at,
                            m.read_count, m.verified_at, m.expires_at,
                            snippet(memories_fts, ?2, '', '', '…', 24),
                            bm25(memories_fts, ?3, ?4, ?5, ?6), m.project
                     FROM memories_fts f
                     JOIN memories m ON m.id = f.rowid
                     WHERE memories_fts MATCH ?1 {clause}
                     ORDER BY bm25(memories_fts, ?3, ?4, ?5, ?6)
                     LIMIT ?7"
                ))?;
                let fixed: [&dyn rusqlite::ToSql; 7] = [
                    &match_expression,
                    &COLUMN_BODY,
                    &WEIGHT_NAME,
                    &WEIGHT_DESCRIPTION,
                    &WEIGHT_TAGS,
                    &WEIGHT_BODY,
                    &pool,
                ];
                let bound: Vec<&dyn rusqlite::ToSql> = fixed
                    .into_iter()
                    .chain(
                        filter_parameters
                            .iter()
                            .map(|parameter| parameter as &dyn rusqlite::ToSql),
                    )
                    .collect();
                let rows = statement.query_map(bound.as_slice(), |row| {
                    Ok(Hit {
                        name: row.get(0)?,
                        project: row.get(10)?,
                        description: row.get(1)?,
                        body: row.get(2)?,
                        priority: clamp_priority(row.get(3)?),
                        created: stamp_or_epoch(&row.get::<_, String>(4)?),
                        read_count: clamp_read_count(row.get(5)?),
                        verified: stamp_or_epoch(&row.get::<_, String>(6)?),
                        expires: row
                            .get::<_, Option<String>>(7)?
                            .as_deref()
                            .and_then(meka_base::memory::parse_stamp),
                        excerpt: row.get(8)?,
                        score: row.get::<_, f64>(9)?,
                        found_by: 1,
                    })
                })?;
                rows.collect::<rusqlite::Result<Vec<_>>>()
            })
            .await
            .map_err(|error| {
                MekaError::Database(format!("failed to search the memory index: {error}"))
            })?;

        for hit in hits.iter_mut() {
            let age = now.duration_since(hit.verified).unwrap_or(Duration::ZERO);
            hit.score = Ranking::score(hit.score, hit.priority, hit.read_count, age);
        }
        // `total_cmp` rather than `partial_cmp`: a NaN from a degenerate bm25 would make the
        // comparator inconsistent and `sort_by` is allowed to panic on that.
        hits.sort_by(|left, right| right.score.total_cmp(&left.score));
        // Counted before the cut, because the caller has to be able to say how much it is *not*
        // showing. Reporting the truncated length as the total reads as "this is everything that
        // matched", which turns a full store into a confidently incomplete answer, the same
        // failure the `[Memory]` index's "N more" line exists to prevent.
        let matched = hits.len();
        let pool_exhausted = matched >= CANDIDATE_POOL;
        hits.truncate(limit);
        Ok(SearchResults {
            hits,
            matched,
            pool_exhausted,
        })
    }

    /// Find memories containing any of `terms` as a literal substring, ranked like a search.
    ///
    /// The tokenizer's blind spot, closed. `unicode61` splits only on non-alphanumerics, so a
    /// contiguous CJK run is one token: a memory whose body says `办公室在深圳南山区的科技园` is
    /// not found by `深圳` at the exact tier, nor at the prefix tier (the run does not *start*
    /// with it), nor by edit distance, so without this tier any script the tokenizer does not
    /// segment is unsearchable.
    ///
    /// A `LIKE` scan rather than a second tokenizer: it runs only after full-text matching found
    /// nothing at all, so its cost is paid on a query that was otherwise going to answer "no
    /// memories matched", and unlike choosing a different tokenizer it cannot change what the
    /// exact tier does.
    pub(crate) async fn substring_search(
        &self,
        terms: &[String],
        filter: &MemoryFilter,
        limit: usize,
    ) -> Result<SearchResults> {
        let Some(connection) = self.connection.as_deref() else {
            return Ok(SearchResults::default());
        };
        if terms.is_empty() {
            return Ok(SearchResults::default());
        }
        let now = self.now();
        // `escape` because a term may hold `%` or `_`, which `LIKE` reads as wildcards: `50%` would
        // otherwise match everything. `LIKE` is already case-insensitive for ASCII, which is the
        // one thing this scan does not have to reproduce.
        let patterns: Vec<String> = terms
            .iter()
            .map(|term| {
                format!(
                    "%{}%",
                    term.replace('\\', "\\\\")
                        .replace('%', "\\%")
                        .replace('_', "\\_")
                )
            })
            .collect();
        let clause = (0..patterns.len())
            .map(|position| {
                let parameter = position + 1;
                format!(
                    "name LIKE ?{parameter} ESCAPE '\\' OR description LIKE ?{parameter} ESCAPE \
                     '\\' OR tags LIKE ?{parameter} ESCAPE '\\' OR body LIKE ?{parameter} \
                     ESCAPE '\\'"
                )
            })
            .collect::<Vec<_>>()
            .join(" OR ");
        let pool = i64::try_from(CANDIDATE_POOL).unwrap_or(i64::MAX);
        let (filter_clause, filter_parameters) = filter.clause("", patterns.len() + 1, now);
        // The raw terms, not the `LIKE` patterns: the excerpt has to find in the body what SQLite
        // matched, and the patterns carry `%` wrappers and backslash escapes it never sees.
        let excerpt_terms: Vec<String> = terms.to_vec();
        let mut hits = connection
            .call(move |connection| -> rusqlite::Result<_> {
                let mut statement = connection.prepare(&format!(
                    // Straight at the content table: no `MATCH`, so the index is not involved.
                    //
                    // Ordered before the cut, unlike the `MATCH` tiers, which cut by `bm25`. Every
                    // row here matched literally, so there is no relevance to grade and the
                    // importance weights *are* the ranking; applied after an arbitrary window, a
                    // store of filler notes hides the priority-0 standing directive that is the
                    // only real answer behind old p9 rows labeled "most relevant first".
                    "SELECT name, description, body, priority, created_at, read_count,
                            verified_at, expires_at, project
                     FROM memories
                     WHERE ({clause}) {filter_clause}
                     ORDER BY priority ASC, created_at DESC, name ASC
                     LIMIT ?{}",
                    patterns.len() + filter_parameters.len() + 1
                ))?;
                let parameters: Vec<&dyn rusqlite::ToSql> = patterns
                    .iter()
                    .chain(filter_parameters.iter())
                    .map(|pattern| pattern as &dyn rusqlite::ToSql)
                    .chain(std::iter::once(&pool as &dyn rusqlite::ToSql))
                    .collect();
                let rows = statement.query_map(parameters.as_slice(), |row| {
                    let body: String = row.get(2)?;
                    Ok(Hit {
                        name: row.get(0)?,
                        project: row.get(8)?,
                        description: row.get(1)?,
                        // There is no `snippet()` outside a `MATCH`, so the window is chosen
                        // here. It has to contain the match: the renderer presents this under a
                        // preamble saying the text contains the search term, and the body's
                        // *opening* satisfies that only by accident, reliably failing for the
                        // case this tier exists for (a long CJK body, which `unicode61` makes
                        // one token, so `MATCH` never sees it and the literal scan is the only
                        // thing that finds it), where the match is as likely to be at the end as
                        // anywhere.
                        excerpt: excerpt_around_a_match(
                            &body,
                            &excerpt_terms,
                            SUBSTRING_EXCERPT_CHARS,
                        ),
                        body,
                        priority: clamp_priority(row.get(3)?),
                        created: stamp_or_epoch(&row.get::<_, String>(4)?),
                        read_count: clamp_read_count(row.get(5)?),
                        verified: stamp_or_epoch(&row.get::<_, String>(6)?),
                        expires: row
                            .get::<_, Option<String>>(7)?
                            .as_deref()
                            .and_then(meka_base::memory::parse_stamp),
                        // No bm25 here: every row matched literally, so there is no relevance to
                        // grade and the importance weights decide the order on their own. Written
                        // in bm25's own sign convention (negative, more-negative-is-better), so
                        // `Ranking::score` negates it to 1.0 exactly as it does a MATCH hit.
                        score: -1.0,
                        found_by: 1,
                    })
                })?;
                rows.collect::<rusqlite::Result<Vec<_>>>()
            })
            .await
            .map_err(|error| {
                MekaError::Database(format!("failed to scan the memory index: {error}"))
            })?;

        for hit in hits.iter_mut() {
            let age = now.duration_since(hit.verified).unwrap_or(Duration::ZERO);
            hit.score = Ranking::score(hit.score, hit.priority, hit.read_count, age);
        }
        hits.sort_by(|left, right| right.score.total_cmp(&left.score));
        let matched = hits.len();
        let pool_exhausted = matched >= CANDIDATE_POOL;
        hits.truncate(limit);
        Ok(SearchResults {
            hits,
            matched,
            pool_exhausted,
        })
    }

    /// Note that the agent opened this memory. Feeds [`Ranking::usage_weight`].
    ///
    /// Only `memory_read` calls this. A search hit is weaker evidence (the model saw a line, not
    /// the note), and an operator reading through the HTTP API is not the agent recalling
    /// anything, so neither should move the ranking the agent gets.
    ///
    /// One statement against the row itself. A second table keyed by name produces two separate
    /// defects: counters outliving the memory they describe, and counters destroyed when a memory
    /// is briefly unreadable. Neither is expressible here.
    pub async fn record_read(&self, name: &str, view: &MemoryView) -> Result<()> {
        let (clause, view_parameters) = view.clause("", 2);
        let mut bound = vec![name.to_string()];
        bound.extend(view_parameters);
        self.writable()?
            .call(move |connection| -> rusqlite::Result<_> {
                connection.execute(
                    &format!(
                        "UPDATE memories SET read_count = read_count + 1 WHERE name = ?1 {clause}"
                    ),
                    rusqlite::params_from_iter(bound),
                )?;
                Ok(())
            })
            .await
            .map_err(|error| {
                MekaError::Database(format!("failed to record a memory read: {error}"))
            })?;
        Ok(())
    }

    /// Rows in the FTS index's shadow storage. Test-only, and the one way to observe that a
    /// `read_count` bump did *no* index work rather than deleting and re-inserting the same terms,
    /// which is correct but costs two full posting-list rewrites of an unchanged body.
    #[cfg(test)]
    pub(crate) async fn index_segment_count(&self) -> Result<i64> {
        self.writable()?
            .call(|connection| -> rusqlite::Result<_> {
                connection.query_row("SELECT count(*) FROM memories_fts_data", [], |row| {
                    row.get(0)
                })
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to size the index: {error}")))
    }

    /// Check the FTS index, and report what the check cannot see.
    ///
    /// Two things, because FTS5's own command is weaker than it reads. On an external-content
    /// table `INSERT INTO memories_fts(memories_fts) VALUES('integrity-check')` verifies the
    /// index's *internal structure* and nothing else: measured against SQLite 3.53 and 3.54, a row
    /// present in the index and absent from the table passes, and so does a body changed under the
    /// index. So the count comparison below is what actually catches a trigger that stopped firing.
    ///
    /// What neither can see is a *changed* document whose update trigger did not fire: the
    /// counts still match, and only searching for the new text reveals it. That is why the caller
    /// is told to rebuild rather than reassured: [`Self::rebuild_index`] is one pass over the
    /// table and is the only certainty available.
    pub async fn integrity_check(&self) -> Result<()> {
        self.writable()?
            .call(|connection| -> rusqlite::Result<_> {
                connection.execute_batch(
                    "INSERT INTO memories_fts(memories_fts) VALUES('integrity-check');",
                )?;
                let (stored, indexed) = document_counts(connection)?;
                if stored != indexed {
                    return Err(rusqlite::Error::SqliteFailure(
                        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT),
                        Some(format!(
                            "the search index holds {indexed} documents but the store holds \
                             {stored}"
                        )),
                    ));
                }
                Ok(())
            })
            .await
            .map_err(|error| {
                MekaError::Database(format!("the memory search index is out of step: {error}"))
            })
    }

    /// Regenerate the FTS index from the table it mirrors.
    ///
    /// What makes the index disposable in practice rather than in principle: `integrity_check`
    /// can say the two disagree, and this is the answer. Cheap enough to run by hand at any size:
    /// it is one pass over `memories`.
    pub async fn rebuild_index(&self) -> Result<()> {
        self.writable()?
            .call(|connection| -> rusqlite::Result<_> {
                connection
                    .execute_batch("INSERT INTO memories_fts(memories_fts) VALUES('rebuild');")
            })
            .await
            .map_err(|error| {
                MekaError::Database(format!("failed to rebuild the memory index: {error}"))
            })
    }

    /// Every memory within the view with its body, for `meka memory export`. Ordered by project
    /// and then by name, so two exports of an unchanged store produce identical files and one is
    /// git-able.
    pub async fn export_all(&self, view: &MemoryView) -> Result<Vec<Memory>> {
        let Some(connection) = self.connection.as_deref() else {
            return Ok(Vec::new());
        };
        let (clause, view_parameters) = view.clause("", 1);
        connection
            .call(move |connection| -> rusqlite::Result<_> {
                let mut statement = connection.prepare(&format!(
                    "SELECT {MEMORY_COLUMNS} FROM memories WHERE 1 {clause}
                     ORDER BY project ASC, name ASC"
                ))?;
                let rows = statement
                    .query_map(rusqlite::params_from_iter(view_parameters), row_to_memory)?;
                rows.collect::<rusqlite::Result<Vec<_>>>()
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to read memories: {error}")))
    }
}

/// The one memory `found` holds for `name`, or the refusal when the operator's view holds the
/// name in several projects.
fn the_one_memory(name: &str, mut found: Vec<Memory>) -> Result<Option<Memory>> {
    if found.len() > 1 {
        let projects: Vec<String> = found.iter().map(|memory| memory.project.clone()).collect();
        return Err(MekaError::InvalidRequest(
            meka_base::text::ambiguous_project_name("memory", name, &projects),
        ));
    }
    Ok(found.pop())
}

/// The projects whose tier holds `name` within the view, sorted; empty for global.
fn projects_holding(
    connection: &rusqlite::Connection,
    name: &str,
    view: &MemoryView,
) -> rusqlite::Result<Vec<String>> {
    let (clause, view_parameters) = view.clause("", 2);
    let mut bound = vec![name.to_string()];
    bound.extend(view_parameters);
    let mut statement = connection.prepare(&format!(
        "SELECT project FROM memories WHERE name = ?1 {clause} ORDER BY project ASC"
    ))?;
    let rows = statement.query_map(rusqlite::params_from_iter(bound), |row| row.get(0))?;
    rows.collect()
}

/// Where a write lands and what it moves first.
#[derive(Debug, Clone, PartialEq, Eq)]
struct WriteTier {
    /// The project of the row the write lands on; empty for the global tier.
    project: String,
    /// The project a row of the same name is moved out of ahead of the upsert, when the write
    /// re-files a visible memory into the tier it named.
    moved_from: Option<String>,
}

/// The tier a write lands in, from the view it is made through, the tier it named (`None` keeps
/// the stored one) and the tiers already holding the name, or the refusal.
///
/// The rules, in the order they are asked. A tier the name is already in is an update. An
/// unnamed tier keeps the tier of the one visible row, and with none creates in the view's own.
/// A name a global memory and a project memory would then share is refused, since every session
/// on that project would see the name twice, except that naming the tier moves the one visible
/// holder into it, which is how a memory is re-filed; another project's copy of the name is no
/// collision for a project write. A name held in several projects is refused for a global write,
/// and for an unnamed write through the operator's view, because no one row is meant. A holder
/// the writer's view cannot see is named only as another project's: a refusal is text the model
/// reads, and a name outside its view is not one it can act on; the operator's view sees every
/// tier, so it is told every name.
fn resolve_write_tier(
    name: &str,
    view: &MemoryView,
    named: Option<&str>,
    holders: &[String],
) -> std::result::Result<WriteTier, String> {
    let visible: Vec<&String> = holders.iter().filter(|holder| view.sees(holder)).collect();
    let (project, explicit) = match named {
        Some(project) => (project.to_string(), true),
        None => match visible.as_slice() {
            [one] => {
                return Ok(WriteTier {
                    project: (*one).clone(),
                    moved_from: None,
                });
            }
            [] => (view.project().to_string(), false),
            several => {
                let several: Vec<String> = several.iter().map(|holder| (*holder).clone()).collect();
                return Err(meka_base::text::ambiguous_project_name(
                    "memory", name, &several,
                ));
            }
        },
    };
    if holders.contains(&project) {
        return Ok(WriteTier {
            project,
            moved_from: None,
        });
    }
    let colliding: Vec<&String> = holders
        .iter()
        .filter(|holder| project.is_empty() || holder.is_empty())
        .collect();
    match colliding.as_slice() {
        [] => Ok(WriteTier {
            project,
            moved_from: None,
        }),
        [one] if explicit && view.sees(one) => Ok(WriteTier {
            project,
            moved_from: Some((*one).clone()),
        }),
        [one] if one.is_empty() => Err(format!("'{name}' is a global memory; choose another name")),
        // One project holder the view sees was moved by the arm above or kept by the unnamed
        // branch, so the one left is outside the view.
        [_] => Err(format!(
            "'{name}' is a memory of another project; choose another name"
        )),
        several if several.iter().all(|holder| view.sees(holder)) => Err(format!(
            "'{name}' is a memory of projects {}; choose another name",
            several
                .iter()
                .map(|holder| format!("'{holder}'"))
                .collect::<Vec<_>>()
                .join(", ")
        )),
        _ => Err(format!(
            "'{name}' is a memory of other projects; choose another name"
        )),
    }
}

/// The project a write for [`MemoryStore::put`] names, when the store does not have it: asked
/// inside the write's transaction and ahead of its tier, which would otherwise create the tier.
fn unknown_project(
    connection: &rusqlite::Connection,
    request: &WriteRequest,
) -> rusqlite::Result<Option<MekaError>> {
    let Some(project) = request
        .project
        .as_deref()
        .filter(|project| !project.is_empty())
    else {
        return Ok(None);
    };
    let known = super::projects::names_in(connection)?;
    if known.iter().any(|existing| existing == project) {
        return Ok(None);
    }
    Ok(Some(MekaError::UnknownProject {
        name: project.to_string(),
        known,
    }))
}

/// Under [`IfExists::Refuse`], the refusal of a write that would not create its memory, asked of
/// the tier [`resolve_write_tier`] resolved it to: one that lands on a row the tier holds, held
/// there, or one that moves a row into the tier it named, held where the row is.
fn already_held(name: &str, tier: &WriteTier, holders: &[String]) -> Option<MekaError> {
    match &tier.moved_from {
        Some(from) => Some(MekaError::MemoryExists {
            name: name.to_string(),
            held_in: from.clone(),
            moving_into: Some(tier.project.clone()),
        }),
        None if holders.contains(&tier.project) => Some(MekaError::MemoryExists {
            name: name.to_string(),
            held_in: tier.project.clone(),
            moving_into: None,
        }),
        None => None,
    }
}

/// Why an imported memory may not land beside what the store holds under its name, if it may not:
/// the tier already has it, which only `force` overwrites, or the other kind of tier has it, which
/// nothing may, since a global name and a project name never coincide.
fn import_refusal(
    entry: &meka_base::memory::ImportedMemory,
    holders: &[String],
    force: bool,
) -> Option<String> {
    let name = &entry.name;
    if holders.contains(&entry.project) {
        if force {
            return None;
        }
        let tier = if entry.project.is_empty() {
            "the global tier".to_string()
        } else {
            format!("project '{}'", entry.project)
        };
        return Some(format!(
            "'{name}' already exists in {tier}; pass `--force` to overwrite it"
        ));
    }
    let across: Vec<&String> = holders
        .iter()
        .filter(|holder| entry.project.is_empty() || holder.is_empty())
        .collect();
    match across.as_slice() {
        [] => None,
        [global] if global.is_empty() => Some(format!(
            "'{name}' is a global memory, and a project memory may not share its name; rename \
             one first"
        )),
        projects => Some(format!(
            "'{name}' is a memory of project{} {}, and a global memory may not share its name; \
             rename one first",
            if projects.len() == 1 { "" } else { "s" },
            projects
                .iter()
                .map(|project| format!("'{project}'"))
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

#[cfg(test)]
mod tests;
