//! The search index over the conversation's words, for `meka session search`.
//!
//! A contentless FTS5 table, `messages_fts`, keyed by `messages.id`: it holds the inverted index
//! and nothing else, so it costs a fraction of the text it indexes, and a hit is a row id the
//! caller reads the words back from. What it indexes is what people said: the `Text` blocks of
//! user and assistant messages and a compaction's summary. Tool calls, tool results and thinking
//! are left out; `conversation_search` scans those within one session.
//!
//! Every insert into `messages` goes through [`insert_message`], which writes the index row in the
//! same transaction. A delete reaches the index through a trigger on `messages`, so a cascade from
//! `sessions` is covered. [`reconcile_index`] runs on every open and puts right whatever neither
//! did: the first open after the index was introduced, an index another build made to another
//! definition of the words, a door this module does not know about, a restore that lost the
//! index.

use std::{collections::HashMap, sync::LazyLock};

use meka_base::{
    conversation::{ContentBlock, Event, Message, Role},
    error::{MekaError, Result},
    text::is_unspaced_script,
};
use uuid::Uuid;

use super::{
    Store,
    memory::{Terms, canonical_trigger_sql},
    sessions::{
        COMPACT_BOUNDARY_KIND, SessionReach, SessionSummary, StoredMessage, decode_event_from_row,
    },
};

/// Characters an excerpt keeps, enough of a line to recognize the conversation by.
const EXCERPT_CHARS: usize = 160;
/// Characters of a query term an excerpt line is matched on when the whole term is not in it:
/// the index stems, so `compaction` finds a line saying `compacted`, and the excerpt has to too.
const EXCERPT_STEM_CHARS: usize = 5;

/// One session a search found, with the words it was found by.
#[derive(Debug, Clone)]
pub(crate) struct SessionMatch {
    pub(crate) session: SessionSummary,
    /// The line of the best-matching message that holds a query term, whitespace collapsed and
    /// cut to [`EXCERPT_CHARS`], marked `(summary)` when the message is a compaction's summary.
    /// `None` for a session found by its title alone.
    pub(crate) excerpt: Option<String>,
    /// The position of the message the excerpt was taken from, present beside it.
    pub(crate) excerpt_position: Option<i64>,
}

/// The definition of the words the index holds, bumped whenever [`indexed_words`] changes what a
/// row contributes. It travels in the delete trigger's text, which every open compares, so a
/// bumped number makes every store's trigger differ on its next open and the index is built
/// again. `the_definition_number_moves_with_the_words` pins the pair of this number and a digest
/// of what a fixture of rows yields, so a change to the words without a bump, or a bump without a
/// change, fails.
const INDEXED_WORDS_DEFINITION: u32 = 7;

/// The triggers the index needs, and the single place their text lives, so [`reconcile_index`]
/// compares against exactly what it will write. A delete reaches the index through the first,
/// which covers a cascade from `sessions`. An in-place rewrite of a row's content drops its entry
/// through the second, so the count check finds the row to index again from whatever door
/// rewrote it, a migration step included. An insert has no trigger because the words are Meka's
/// reading of the row, which SQL cannot make: [`insert_message`] is the insert. Every trigger on
/// `messages` is compared, so a trigger another feature adds to the table has to be added here,
/// or every open rebuilds the index.
static TRIGGER_DEFINITIONS: LazyLock<[(&str, String); 2]> = LazyLock::new(|| {
    [
        (
            "messages_after_delete",
            format!(
                "CREATE TRIGGER IF NOT EXISTS messages_after_delete AFTER DELETE ON messages BEGIN
                     /* indexed words, definition {INDEXED_WORDS_DEFINITION} */
                     DELETE FROM messages_fts WHERE rowid = old.id;
                 END;"
            ),
        ),
        (
            "messages_after_update",
            "CREATE TRIGGER IF NOT EXISTS messages_after_update \
             AFTER UPDATE OF kind, content ON messages BEGIN
                 DELETE FROM messages_fts WHERE rowid = old.id;
             END;"
                .to_string(),
        ),
    ]
});

/// Rows indexed per transaction when the index is filled: short enough that a `meka serve`
/// writing to the same store waits well under its busy timeout, long enough that the fill is not
/// one transaction per row.
const FILL_BATCH_ROWS: usize = 2_000;

/// The words a row contributes to the index: [`spoken_words_of_row`] with the scripts the
/// tokenizer cannot segment spaced out, so a Chinese word is found inside a sentence; none for a
/// copy a compaction kept, whose words the row it copies holds.
fn indexed_words(kind: &str, content: &str, copy_of: Option<i64>) -> String {
    if copy_of.is_some() {
        return String::new();
    }
    space_unspaced_scripts(&spoken_words_of_row(kind, content))
}

/// What the user or the model said in a row, and nothing Meka or a tool wrote. Empty for every
/// other kind of row, which is still indexed as an empty document so the index holds one row per
/// message and [`reconcile_index`] can compare counts.
fn spoken_words_of_row(kind: &str, content: &str) -> String {
    let row = StoredMessage {
        kind: kind.to_string(),
        content: content.to_string(),
        created_at: String::new(),
        turn_id: None,
        copy_of: None,
        said_turn_id: None,
        said_at: None,
        reply: None,
        provider_fields: None,
    };
    match decode_event_from_row(&row) {
        Ok(Some(Event::Append(message))) => spoken_words(&message),
        // The summary as it was written, without what compaction wrote around it in the message
        // the model reads: the messages it quotes are rows this index already holds, and a second
        // copy would rank the summary above the message itself; the checklist, the context and
        // the direction to carry on are Meka's.
        Ok(Some(Event::CompactBoundary { record, .. })) => record.written_summary,
        _ => String::new(),
    }
}

/// `text` with a space between every pair of adjacent characters of which at least one is from
/// an unspaced script and neither is a separator already, so the tokenizer sees one token per
/// character there and a query rendered by [`render_term`] matches by adjacency. Latin words and
/// punctuation pass through untouched. The one segmenter, for the memory index to share when it
/// is fed a projection of its own.
fn space_unspaced_scripts(text: &str) -> String {
    let mut spaced = String::with_capacity(text.len() + text.len() / 2);
    let mut previous: Option<char> = None;
    for character in text.chars() {
        if let Some(previous) = previous
            && (is_unspaced_script(character) || is_unspaced_script(previous))
            && character.is_alphanumeric()
            && previous.is_alphanumeric()
        {
            spaced.push(' ');
        }
        spaced.push(character);
        previous = Some(character);
    }
    spaced
}

/// One query term as the `MATCH` syntax the segmented index answers: a phrase whose tokens are
/// what [`space_unspaced_scripts`] makes of the term, so `深圳` becomes `"深 圳"` and matches only
/// where those characters are adjacent, and `iphone手机` becomes `"iphone 手 机"`. A Latin word
/// is the one-token phrase it always was. `prefix` stars the phrase, which FTS5 applies to its
/// last token: `"科 技"*` finds 科技园.
fn render_term(term: &str, prefix: bool) -> String {
    // FTS5 escapes a double quote inside a string literal by doubling it. `Terms::parse` cannot
    // hand one over, but the escape stays: the invariant lives in another function.
    let quoted = format!("\"{}\"", space_unspaced_scripts(term).replace('"', "\"\""));
    if prefix { format!("{quoted}*") } else { quoted }
}

/// The tiers a query is tried at, narrowest first: every term, every term as a prefix, any term,
/// any term as a prefix. A truncated second word is the common miss, and the second tier answers
/// it with the narrow set rather than the third with every session holding the first word.
/// Deduplicated, because one term makes each pair the same query, which cannot answer differently.
fn tiered_expressions(words: &[String]) -> Vec<String> {
    let join = |prefix: bool, operator: &str| {
        words
            .iter()
            .map(|word| render_term(word, prefix))
            .collect::<Vec<_>>()
            .join(operator)
    };
    let mut expressions: Vec<String> = Vec::new();
    for expression in [
        join(false, " AND "),
        join(true, " AND "),
        join(false, " OR "),
        join(true, " OR "),
    ] {
        if !expressions.contains(&expression) {
            expressions.push(expression);
        }
    }
    expressions
}

/// The words of a message the index holds: for a person's, what they sent and not what Meka put
/// beside it, by the one rule the title reads by ([`ContentBlock::spoken_words`]); for the
/// model's, its `Text` blocks through the block-to-text function the `conversation_search` tool
/// reads through, so what the index finds the tool can find.
fn spoken_words(message: &Message) -> String {
    message
        .shown_content()
        .iter()
        .filter_map(|block| match (&message.role, block) {
            (Role::User, block) => block.spoken_words().map(str::to_string),
            // The model's words, in its answer or in the field its provider keeps for declining.
            (
                Role::Assistant,
                ContentBlock::Text { text, .. } | ContentBlock::Refusal { text, .. },
            ) => Some(text.clone()),
            (Role::Assistant, _) => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The one door into `messages`: the row and its index entry, in the caller's transaction.
/// Answers the new row's id.
pub(super) fn insert_message(
    connection: &rusqlite::Connection,
    session_id: &str,
    row: &NewMessage<'_>,
) -> rusqlite::Result<i64> {
    // The writer names the turn: only the agent knows whether the turn open on the session is
    // the one it is running or one a dead process left open, so the store is told rather than
    // left to guess from the table.
    connection.execute(
        "INSERT INTO messages
             (session_id, kind, content, created_at, turn_id, copy_of, said_turn_id, said_at, reply,
              provider_fields)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        rusqlite::params![
            session_id,
            row.kind,
            row.content,
            row.created_at,
            row.turn_id,
            row.copy_of,
            row.said_turn_id,
            row.said_at,
            row.reply,
            row.provider_fields
        ],
    )?;
    let message_id = connection.last_insert_rowid();
    connection.execute(
        "INSERT INTO messages_fts (rowid, text) VALUES (?1, ?2)",
        rusqlite::params![
            message_id,
            indexed_words(row.kind, row.content, row.copy_of)
        ],
    )?;
    Ok(message_id)
}

/// A session's best match in one tier of a search: the row, its rank (lower is better), and when
/// the session was last updated, which orders sessions of equal rank, newest first.
struct SessionHit {
    session: String,
    row: i64,
    rank: f64,
    updated_at: String,
}

impl SessionHit {
    /// Whether this ranks at or ahead of `other`, which then goes after it.
    fn ranks_ahead_of(&self, other: &Self) -> bool {
        self.rank
            .total_cmp(&other.rank)
            .then_with(|| other.updated_at.cmp(&self.updated_at))
            .is_le()
    }
}

/// Make the copies of `originals` rows of their own, for a door about to delete those rows: each
/// copy is then the record history shows of what it copies, and the index takes its words. The
/// turn sweep is the one door that deletes part of a session it leaves standing, so the one that
/// calls this.
pub(super) fn release_copies_of(
    transaction: &rusqlite::Transaction<'_>,
    originals: &[i64],
) -> rusqlite::Result<()> {
    if originals.is_empty() {
        return Ok(());
    }
    let placeholders = vec!["?"; originals.len()].join(",");
    let copies: Vec<(i64, String, String)> = transaction
        .prepare(&format!(
            "SELECT id, kind, content FROM messages WHERE copy_of IN ({placeholders})"
        ))?
        .query_map(rusqlite::params_from_iter(originals.iter()), |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut release = transaction.prepare("UPDATE messages SET copy_of = NULL WHERE id = ?1")?;
    let mut forget = transaction.prepare("DELETE FROM messages_fts WHERE rowid = ?1")?;
    let mut index =
        transaction.prepare("INSERT INTO messages_fts (rowid, text) VALUES (?1, ?2)")?;
    for (id, kind, content) in copies {
        release.execute([id])?;
        forget.execute([id])?;
        index.execute(rusqlite::params![id, indexed_words(&kind, &content, None)])?;
    }
    Ok(())
}

/// A `messages` row as [`insert_message`] writes it.
pub(super) struct NewMessage<'a> {
    pub(super) kind: &'a str,
    pub(super) content: &'a str,
    pub(super) created_at: &'a str,
    /// The turn that writes the row, or none.
    pub(super) turn_id: Option<&'a str>,
    /// The row this one copies, for a copy a compaction kept after its boundary while the row it
    /// copies stands: the model reads the copy there, and every reader that shows history reads
    /// the row it copies instead.
    pub(super) copy_of: Option<i64>,
    /// For a copy a compaction kept, the turn that said it; see [`super::sessions::SaidStamp`].
    pub(super) said_turn_id: Option<&'a str>,
    /// For a copy a compaction kept, when it was said.
    pub(super) said_at: Option<&'a str>,
    /// For a reply, its [`meka_base::conversation::ReplyRecord`] as JSON.
    pub(super) reply: Option<&'a str>,
    /// For an appended message, its own fields as JSON.
    pub(super) provider_fields: Option<&'a str>,
}

/// Bring the index into line with the `messages` table and with this build's definition of the
/// words, on every open.
///
/// The table is created by the schema ledger; the triggers are created here and nowhere else, for
/// the reasons `crate::store::memory::reconcile_index` gives. Two questions, in order. Are the
/// triggers this build's, definition comment and all? If not, the index was built by another
/// build, or never: the triggers are replaced and the index emptied in one transaction, so a
/// crash between the two cannot leave matching triggers over an index built to the old
/// definition, and the fill that follows is [`repair_a_desynced_index`]'s, which the emptied
/// index now needs. Otherwise, does the index hold one row per message? If not, the rows without
/// an entry are indexed and the entries without a row dropped. The first open after the index was
/// introduced takes the first path, which is also why the ledger step leaves it empty: the words
/// are Meka's reading of a row, and a migration may not call Meka.
///
/// Cheap when nothing is wrong, which is every open but the first: one `sqlite_master` read and
/// two counts.
pub(crate) fn reconcile_index(connection: &rusqlite::Connection) -> rusqlite::Result<()> {
    let existing: HashMap<String, String> = {
        let mut statement = connection.prepare(
            "SELECT name, sql FROM sqlite_master WHERE type = 'trigger' AND tbl_name = 'messages'",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                canonical_trigger_sql(&row.get::<_, String>(1)?),
            ))
        })?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    let current = existing.len() == TRIGGER_DEFINITIONS.len()
        && TRIGGER_DEFINITIONS
            .iter()
            .all(|(name, sql)| existing.get(*name) == Some(&canonical_trigger_sql(sql)));
    if current {
        return repair_a_desynced_index(connection);
    }
    tracing::info!("building the session search index to this build's definition");
    // `Immediate`, like the memory index's rebuild: under WAL a deferred transaction's lock
    // upgrade can fail without consulting the busy handler, and this one writes.
    let transaction =
        rusqlite::Transaction::new_unchecked(connection, rusqlite::TransactionBehavior::Immediate)?;
    for name in existing.keys() {
        transaction.execute_batch(&format!("DROP TRIGGER IF EXISTS {name};"))?;
    }
    for (_, sql) in TRIGGER_DEFINITIONS.iter() {
        transaction.execute_batch(sql)?;
    }
    transaction.execute_batch("INSERT INTO messages_fts(messages_fts) VALUES('delete-all');")?;
    transaction.commit()?;
    repair_a_desynced_index(connection)
}

/// Index every message without an entry and drop every entry without a message, when the two
/// counts disagree: an index [`reconcile_index`] just emptied, a door this module does not know
/// about, a row rewritten in place, a restore that lost part of the index. Nothing to do on a
/// healthy store, which two counts establish.
///
/// The fill runs in batches of [`FILL_BATCH_ROWS`], each its own transaction, so a store of any
/// size never holds the write lock for longer than one batch and a `meka serve` mid-turn on the
/// same store keeps its writes; a crash between batches leaves the counts unequal, and the next
/// open finishes the job.
fn repair_a_desynced_index(connection: &rusqlite::Connection) -> rusqlite::Result<()> {
    let (stored, indexed): (i64, i64) = connection.query_row(
        // `messages_fts_docsize` holds one row per indexed document, so it counts what the index
        // believes; `messages` is what is true.
        "SELECT (SELECT count(*) FROM messages), (SELECT count(*) FROM messages_fts_docsize)",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if stored == indexed {
        return Ok(());
    }
    let transaction =
        rusqlite::Transaction::new_unchecked(connection, rusqlite::TransactionBehavior::Immediate)?;
    let stale: Vec<i64> = {
        let mut statement = transaction.prepare(
            "SELECT rowid FROM messages_fts WHERE rowid NOT IN (SELECT id FROM messages)",
        )?;
        let rows = statement.query_map([], |row| row.get(0))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    for rowid in &stale {
        transaction.execute("DELETE FROM messages_fts WHERE rowid = ?1", [rowid])?;
    }
    transaction.commit()?;
    let mut added = 0usize;
    let mut after = 0i64;
    loop {
        let transaction = rusqlite::Transaction::new_unchecked(
            connection,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        let (count, last) = index_rows(&transaction, after)?;
        transaction.commit()?;
        added += count;
        match last {
            Some(id) if count == FILL_BATCH_ROWS => after = id,
            _ => break,
        }
    }
    tracing::info!(
        "reconciled the session search index: indexed {added} message(s), dropped {stale} stale row(s)",
        stale = stale.len()
    );
    Ok(())
}

/// Index up to [`FILL_BATCH_ROWS`] messages past `after` that have no entry, in id order, and say
/// how many and the last id taken. The check is against the index's own row table by primary
/// key, so a batch costs its own rows and not a scan of everything indexed so far.
fn index_rows(
    transaction: &rusqlite::Transaction<'_>,
    after: i64,
) -> rusqlite::Result<(usize, Option<i64>)> {
    let mut select = transaction.prepare(
        "SELECT id, kind, content, copy_of FROM messages
         WHERE id > ?1 AND NOT EXISTS (SELECT 1 FROM messages_fts_docsize WHERE id = messages.id)
         ORDER BY id ASC
         LIMIT ?2",
    )?;
    let mut insert =
        transaction.prepare("INSERT INTO messages_fts (rowid, text) VALUES (?1, ?2)")?;
    let rows = select.query_map(rusqlite::params![after, FILL_BATCH_ROWS as i64], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, Option<i64>>(3)?,
        ))
    })?;
    let mut indexed = 0usize;
    let mut last = None;
    for row in rows {
        let (id, kind, content, copy_of) = row?;
        insert.execute(rusqlite::params![
            id,
            indexed_words(&kind, &content, copy_of)
        ])?;
        indexed += 1;
        last = Some(id);
    }
    Ok((indexed, last))
}

impl Store {
    /// Merge the index's segments so the words of deleted messages leave its storage, for the
    /// doors that delete in bulk. FTS5 keeps a deleted row out of every query at once but keeps
    /// its postings in the segments until a merge, and a copy of the store taken meanwhile
    /// carries them; the sweeps and `meka session remove` end with this so that copy does not.
    pub(crate) async fn optimize_search_index(&self) -> Result<()> {
        self.connection
            .call(|connection| {
                connection
                    .execute_batch("INSERT INTO messages_fts(messages_fts) VALUES('optimize');")
            })
            .await
            .map_err(|error| {
                MekaError::Database(format!(
                    "failed to optimize the session search index: {error}"
                ))
            })
    }

    /// [`reconcile_index`] on this store, for a test about what it repairs.
    #[cfg(test)]
    pub(crate) async fn reconcile_search_index_for_test(&self) {
        self.connection
            .call(|connection| reconcile_index(connection))
            .await
            .expect("the index reconciles");
    }

    /// How many messages the store holds and how many the index does, for a test about the two
    /// staying together.
    #[cfg(test)]
    pub(crate) async fn search_index_counts_for_test(&self) -> (i64, i64) {
        self.connection
            .call(|connection| {
                connection.query_row(
                    "SELECT (SELECT count(*) FROM messages), \
                            (SELECT count(*) FROM messages_fts_docsize)",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
            })
            .await
            .expect("the counts read")
    }

    /// The sessions whose words match `query`, best first, at most `limit` of them.
    ///
    /// A session whose set title holds every term comes first, newest first among those. The rest
    /// are ranked by their best-matching message, through the tiers the memory search uses: every
    /// term, then any term, then any term as a prefix, stopping at the first tier that finds
    /// anything. A message is a match only while the history shows it, so a row a rewind took
    /// back is passed over for the session's next best, which the session is ranked by. `reach`
    /// says which sessions are searched at all.
    pub(crate) async fn search_sessions(
        &self,
        query: &str,
        limit: usize,
        reach: SessionReach,
    ) -> Result<Vec<SessionMatch>> {
        let terms = Terms::parse(&[query.to_string()]);
        if terms.is_empty() {
            return Ok(Vec::new());
        }
        // Zero is every match, as it is on every other listing that takes a count.
        let limit = if limit == 0 { usize::MAX } else { limit };
        let words = terms.words().to_vec();
        let words_for_titles = words.clone();
        let expressions = tiered_expressions(&words);
        let titled = self
            .connection
            .call({
                let reach = reach.clone();
                move |connection| -> rusqlite::Result<_> {
                    let (within_reach, bound) = reach.sql_term();
                    // Bound only when the term names it: SQLite refuses a parameter the statement
                    // has no placeholder for.
                    let reach_parameters: Vec<(&str, &dyn rusqlite::ToSql)> = bound
                        .iter()
                        .map(|(name, value)| (*name, value as &dyn rusqlite::ToSql))
                        .collect();
                    // Matched here rather than in SQL: the set titles are few, `Terms::parse`
                    // folded the words with Unicode case rules, and SQLite's `lower()` folds ASCII
                    // alone.
                    let titled: Vec<String> = {
                        let mut statement = connection.prepare(&format!(
                            "SELECT s.id, s.title FROM sessions s
                         WHERE s.title IS NOT NULL AND {within_reach}
                         ORDER BY s.updated_at DESC, s.id DESC"
                        ))?;
                        let parameters = reach_parameters.clone();
                        let rows = statement.query_map(parameters.as_slice(), |row| {
                            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                        })?;
                        let mut titled = Vec::new();
                        for row in rows {
                            let (id, title) = row?;
                            let folded = title.to_lowercase();
                            if words_for_titles
                                .iter()
                                .all(|word| folded.contains(word.as_str()))
                            {
                                titled.push(id);
                                if titled.len() == limit {
                                    break;
                                }
                            }
                        }
                        titled
                    };
                    Ok(titled)
                }
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to search sessions: {error}")))?;
        // The tiers in turn, stopping at the first that finds a session with anything it still
        // says. A session ranks by the best match its history shows: a hit on a row a rewind took
        // is no match, so the session is ranked by its next best, which may put it behind
        // sessions its rewound hit ranked it ahead of.
        let mut ranked: Vec<(String, i64)> = Vec::new();
        for expression in expressions {
            let mut shown: Vec<SessionHit> = Vec::new();
            for hit in self.best_hits(expression.clone(), reach.clone()).await? {
                // Every session from here on ranks no better than its best hit, so once `limit`
                // sessions rank better than that, none of them can enter.
                if shown
                    .get(limit.saturating_sub(1))
                    .is_some_and(|last| last.rank < hit.rank)
                {
                    break;
                }
                let Some(id) = super::sessions::session_id_in(&hit.session) else {
                    continue;
                };
                let rewound = self.rewound(id).await?;
                let best = if super::sessions::is_rewound(&rewound, hit.row) {
                    self.hits_in_session(expression.clone(), id)
                        .await?
                        .into_iter()
                        .find(|(row, _)| !super::sessions::is_rewound(&rewound, *row))
                } else {
                    Some((hit.row, hit.rank))
                };
                if let Some((row, rank)) = best {
                    let hit = SessionHit { row, rank, ..hit };
                    let at = shown.partition_point(|other| other.ranks_ahead_of(&hit));
                    shown.insert(at, hit);
                }
            }
            if !shown.is_empty() {
                shown.truncate(limit);
                ranked = shown
                    .into_iter()
                    .map(|hit| (hit.session, hit.row))
                    .collect();
                break;
            }
        }

        let best_row: HashMap<&str, i64> = ranked
            .iter()
            .map(|(session, row)| (session.as_str(), *row))
            .collect();
        let mut order: Vec<(Uuid, Option<i64>)> = Vec::new();
        for id in &titled {
            if let Ok(id) = Uuid::parse_str(id) {
                order.push((id, best_row.get(id.to_string().as_str()).copied()));
            }
        }
        for (session, row) in &ranked {
            if titled.contains(session) {
                continue;
            }
            if let Ok(id) = Uuid::parse_str(session) {
                order.push((id, Some(*row)));
            }
        }
        order.truncate(limit);

        let mut matches = Vec::with_capacity(order.len());
        for (id, row) in order {
            // A session deleted between the two reads is simply not a result.
            let Some(session) = self.session_info(id).await? else {
                continue;
            };
            let excerpt = match row {
                Some(row) => self.excerpt_of(row, &words).await?,
                None => None,
            };
            let excerpt_position = row.filter(|_| excerpt.is_some());
            matches.push(SessionMatch {
                session,
                excerpt,
                excerpt_position,
            });
        }
        Ok(matches)
    }

    /// Each session within `reach` with a message matching `expression`, best first, with its
    /// best-matching message.
    async fn best_hits(&self, expression: String, reach: SessionReach) -> Result<Vec<SessionHit>> {
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                let (within_reach, bound) = reach.sql_term();
                // `MATERIALIZED`, because the planner otherwise flattens the subquery and `rank`
                // leaves the `MATCH` it is only defined under. Grouping by session takes the bare
                // `m.id` beside `min()`, which SQLite guarantees is the row of the minimum.
                let mut statement = connection.prepare(&format!(
                    "WITH hits AS MATERIALIZED (
                         SELECT rowid AS id, rank FROM messages_fts
                         WHERE messages_fts MATCH :expression
                     )
                     SELECT m.session_id, m.id, min(hits.rank), s.updated_at
                     FROM hits
                     JOIN messages m ON m.id = hits.id
                     JOIN sessions s ON s.id = m.session_id
                     WHERE {within_reach}
                     GROUP BY m.session_id
                     ORDER BY 3 ASC, s.updated_at DESC"
                ))?;
                let mut parameters: Vec<(&str, &dyn rusqlite::ToSql)> =
                    vec![(":expression", &expression)];
                parameters.extend(
                    bound
                        .iter()
                        .map(|(name, value)| (*name, value as &dyn rusqlite::ToSql)),
                );
                let rows = statement.query_map(parameters.as_slice(), |row| {
                    Ok(SessionHit {
                        session: row.get(0)?,
                        row: row.get(1)?,
                        rank: row.get(2)?,
                        updated_at: row.get(3)?,
                    })
                })?;
                rows.collect::<rusqlite::Result<_>>()
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to search sessions: {error}")))
    }

    /// The rows of session `session` matching `expression`, best first, each with its rank.
    async fn hits_in_session(&self, expression: String, session: Uuid) -> Result<Vec<(i64, f64)>> {
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                let mut statement = connection.prepare(
                    "WITH hits AS MATERIALIZED (
                         SELECT rowid AS id, rank FROM messages_fts
                         WHERE messages_fts MATCH ?1
                     )
                     SELECT m.id, hits.rank FROM hits JOIN messages m ON m.id = hits.id
                     WHERE m.session_id = ?2
                     ORDER BY hits.rank ASC",
                )?;
                let rows = statement
                    .query_map(rusqlite::params![expression, session.to_string()], |row| {
                        Ok((row.get::<_, i64>(0)?, row.get::<_, f64>(1)?))
                    })?;
                rows.collect::<rusqlite::Result<_>>()
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to search sessions: {error}")))
    }

    /// The line of message `row` a query term is in, cut to [`EXCERPT_CHARS`]; the first line
    /// when no line holds one, which stemming makes possible; marked `(summary)` when the row is
    /// a compaction's; `None` when the row is gone.
    async fn excerpt_of(&self, row: i64, words: &[String]) -> Result<Option<String>> {
        let text = self
            .connection
            .call(move |connection| -> rusqlite::Result<_> {
                let mut statement =
                    connection.prepare("SELECT kind, content FROM messages WHERE id = ?1")?;
                let mut rows = statement.query_map([row], |row| {
                    let kind: String = row.get(0)?;
                    let words = spoken_words_of_row(&kind, &row.get::<_, String>(1)?);
                    Ok((kind, words))
                })?;
                rows.next().transpose()
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to read a match: {error}")))?;
        // A summary reads like something a person said, and was not: it is named as what it is.
        Ok(text.and_then(|(kind, text)| {
            excerpt_line(&text, words).map(|line| {
                if kind == COMPACT_BOUNDARY_KIND {
                    format!("(summary) {line}")
                } else {
                    line
                }
            })
        }))
    }
}

/// The first line of `text` holding a query term, else one holding the head of a term, else the
/// first line with words; whitespace collapsed and cut to [`EXCERPT_CHARS`].
fn excerpt_line(text: &str, words: &[String]) -> Option<String> {
    let lines: Vec<&str> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    let holding = |needles: &[String]| {
        lines.iter().copied().find(|line| {
            let lowered = line.to_lowercase();
            needles
                .iter()
                .any(|needle| lowered.contains(needle.as_str()))
        })
    };
    let stems: Vec<String> = words
        .iter()
        .map(|word| word.chars().take(EXCERPT_STEM_CHARS).collect())
        .collect();
    let line = holding(words)
        .or_else(|| holding(&stems))
        .or_else(|| lines.first().copied())?;
    let collapsed = line.split_whitespace().collect::<Vec<_>>().join(" ");
    Some(if collapsed.chars().count() > EXCERPT_CHARS {
        let kept: String = collapsed.chars().take(EXCERPT_CHARS).collect();
        format!("{}…", kept.trim_end())
    } else {
        collapsed
    })
}

#[cfg(test)]
mod tests;
