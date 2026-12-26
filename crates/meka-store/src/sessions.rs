//! Sessions and their event logs: the `sessions` and `messages` tables.

use meka_base::permission::Permission;

use super::{projects::Decided, turns::latest_turn_from_row, *};

/// Raw row from the `messages` table, the on-disk shape of a single
/// [`meka_base::conversation::Event`]. Internal to the session module: only the encoder and decoder
/// helpers handle these directly. External consumers go through
/// [`Store::save_event_marking_inbox`] / [`Store::load_events`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct StoredMessage {
    pub(super) kind: String,
    pub(super) content: String,
    pub(super) created_at: String,
    pub(super) turn_id: Option<String>,
    /// The row this one copies; see [`super::search::NewMessage`].
    pub(super) copy_of: Option<i64>,
    /// For a copy a compaction kept, the turn that said it; see [`SaidStamp`].
    pub(super) said_turn_id: Option<String>,
    /// For a copy a compaction kept, when it was said; see [`SaidStamp`].
    pub(super) said_at: Option<String>,
    /// For a reply, its [`meka_base::conversation::ReplyRecord`] as JSON.
    pub(super) reply: Option<String>,
    /// For an appended message, its own fields
    /// ([`meka_base::conversation::Message::provider_fields`]) as JSON, beside the blocks
    /// `content` holds.
    pub(super) provider_fields: Option<String>,
}

impl StoredMessage {
    /// What the provider said about the reply the row `id` appends, when it recorded that. A
    /// record this build cannot read is warned about and read as none, as a row is.
    fn reply_record(&self, id: i64) -> Option<meka_base::conversation::ReplyRecord> {
        let reply = self.reply.as_deref()?;
        match serde_json::from_str(reply) {
            Ok(record) => Some(record),
            Err(error) => {
                tracing::warn!("failed to read the reply record of row {id}: {error}");
                None
            }
        }
    }

    /// Where the row was said, for a copy a compaction kept.
    fn said(&self) -> Option<SaidStamp> {
        self.said_at.as_ref().map(|at| SaidStamp {
            turn_id: self.said_turn_id.as_deref().and_then(session_id_in),
            created_at: at.clone(),
        })
    }
}

/// Where a message a compaction kept was said: the turn that said it and when. A copy carries it
/// beside its own row's turn and time, which are the turn that wrote it, a compaction's own or the
/// one the compaction ran inside, and when: the turn sweep dates a row by those, and the screen
/// marks where turns end by them, while what the conversation said is told by this, so a copy the
/// turn sweep leaves standing alone still says it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaidStamp {
    /// The turn that said it; `None` for one said outside a recorded turn.
    pub turn_id: Option<Uuid>,
    /// When it was said, RFC 3339.
    pub created_at: String,
}

/// Where a copy a compaction kept was said, as its row stores it: the turn's id and the time.
type StoredSaid = (Option<String>, String);

/// An event on its way to its row, with what the provider said about the reply it appends when it
/// appends one.
#[derive(Debug, Clone)]
pub struct RecordedEvent {
    pub event: meka_base::conversation::Event,
    pub reply: Option<meka_base::conversation::ReplyRecord>,
}

impl RecordedEvent {
    /// The append of `message`, a reply the provider said `record` about.
    pub fn reply(
        message: meka_base::conversation::Message,
        record: meka_base::conversation::ReplyRecord,
    ) -> Self {
        Self {
            event: meka_base::conversation::Event::Append(message),
            reply: Some(record),
        }
    }
}

impl From<meka_base::conversation::Event> for RecordedEvent {
    fn from(event: meka_base::conversation::Event) -> Self {
        Self { event, reply: None }
    }
}

/// The columns a reader of `messages` takes into a [`StoredMessage`] with its id, in the order
/// [`stored_row_with_id`] reads them.
const STORED_COLUMNS: &str = "id, kind, content, created_at, turn_id, copy_of, said_turn_id, \
     said_at, reply, provider_fields";

/// Which row a stored event is, when it was written, and under which turn, for a reader of the
/// whole log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventStamp {
    pub id: i64,
    pub created_at: String,
    /// The turn that added the row; `None` for a row no turn added, such as a rewind's repair.
    pub turn_id: Option<Uuid>,
    /// The row this one copies, for a copy a compaction kept while that row stands.
    pub copy_of: Option<i64>,
    /// Where a copy a compaction kept was said, standing alone or not.
    pub said: Option<SaidStamp>,
    /// What the provider said about the reply the row appends, when it recorded that.
    pub reply: Option<meka_base::conversation::ReplyRecord>,
}

/// One row of the log with its id, for a reader that walks the log in pages.
#[derive(Debug, Clone)]
pub struct LogRow {
    pub id: i64,
    /// The turn the row was written in, for a surface that marks where turns end; `None` for a row
    /// written outside a recorded turn.
    pub(crate) turn_id: Option<Uuid>,
    /// When the row was written, RFC 3339.
    pub(crate) created_at: String,
    /// Where it was said, for a copy a compaction kept: the turn and time history names it by once
    /// it stands alone.
    pub(crate) said: Option<SaidStamp>,
    pub event: meka_base::conversation::Event,
    /// What the provider said about the reply the row appends, when it recorded that.
    pub reply: Option<meka_base::conversation::ReplyRecord>,
}

/// What a row of the log is in the session's history, the one statement of it for every surface
/// that shows history: the screen, an editor's reload and the HTTP API.
pub enum Said<'a> {
    /// A message, where it was said.
    Message(&'a meka_base::conversation::Message),
    /// A compaction, where it happened.
    Compaction {
        record: &'a meka_base::conversation::CompactionRecord,
    },
    /// A compaction that failed or was stopped, where it ended.
    CompactionFailed {
        failure: &'a meka_base::conversation::FailedCompaction,
    },
    /// A rewind: the runs of history rows it took, and how many turns they held.
    Rewind {
        rows: &'a [std::ops::RangeInclusive<i64>],
        turns: usize,
    },
    /// A prompt a turn took back to join a message to it, at the runs of rows it held; the
    /// message it joined follows. A prompt a turn withdrew stays where it was said, so its repair
    /// says nothing.
    Join {
        rows: &'a [std::ops::RangeInclusive<i64>],
    },
    /// A row that rewrites the context and says nothing: any other repair, a redaction, an unsign.
    Nothing,
}

impl LogRow {
    /// What this row is in the session's history, `rewound` being the session's stretches
    /// ([`Store::rewound`]); see [`Said`]. Without them a rewind and a join say nothing, and the
    /// rows they took say what they hold.
    pub(crate) fn said<'a>(&'a self, rewound: &'a [Rewound]) -> Said<'a> {
        use meka_base::conversation::Event;
        if is_rewound(rewound, self.id) {
            return Said::Nothing;
        }
        if let Some(stretch) = rewound.iter().find(|stretch| stretch.at == self.id) {
            return match (stretch.joined, stretch.rows.is_empty()) {
                // A summary taken back so leaves its row standing, and the stretch holds nothing.
                (true, true) => Said::Nothing,
                (true, false) => Said::Join {
                    rows: &stretch.rows,
                },
                (false, _) => Said::Rewind {
                    rows: &stretch.rows,
                    turns: stretch.turns,
                },
            };
        }
        match &self.event {
            Event::Append(message) => Said::Message(message),
            Event::CompactBoundary { record, .. } => Said::Compaction { record },
            Event::CompactionFailed(failure) => Said::CompactionFailed { failure },
            // A rewind that took nothing says nothing, and every other repair, a redaction and an
            // unsign only rewrite the context.
            Event::Repair { .. } | Event::Redact { .. } | Event::Unsign => Said::Nothing,
        }
    }
}

/// Whether one of `stretches` took the row at `position` out of the session's history.
pub fn is_rewound(stretches: &[Rewound], position: i64) -> bool {
    stretches
        .iter()
        .flat_map(|stretch| &stretch.rows)
        .any(|rows| rows.contains(&position))
}

/// One entry of a session's history: a row of the log as [`Said`] says it, with where it sits.
#[derive(Debug, Clone)]
pub struct HistoryEntry {
    /// The row's position in the log, which never changes and orders the history.
    pub position: i64,
    /// The turn that said the entry: the one that wrote the row, or for a copy standing alone, the
    /// one its said stamp names; `None` for one said outside a recorded turn.
    pub turn_id: Option<Uuid>,
    /// The turn that wrote the row, whatever it says: `turn_id` but for a copy standing alone,
    /// which the turn that compacted wrote; `None` for a row written outside a recorded turn.
    pub written_in: Option<Uuid>,
    /// When the entry was said, RFC 3339: when the row was written, or for a copy standing alone,
    /// when its said stamp says.
    pub created_at: String,
    pub kind: HistoryKind,
}

/// What a [`HistoryEntry`] is.
#[derive(Debug, Clone)]
pub enum HistoryKind {
    /// A message, with what the provider said about it when it is a reply that recorded that.
    Message {
        message: meka_base::conversation::Message,
        reply: Option<Box<meka_base::conversation::ReplyRecord>>,
    },
    /// A compaction: its record, and which compaction it was, counting from 1.
    Compaction {
        record: meka_base::conversation::CompactionRecord,
        generation: u64,
    },
    /// A compaction that failed or was stopped, with what it did on the way.
    CompactionFailed {
        failure: meka_base::conversation::FailedCompaction,
    },
    /// A rewind, the runs of positions it took out of the history, and how many turns they held.
    Rewind {
        rows: Vec<std::ops::RangeInclusive<i64>>,
        turns: usize,
    },
    /// A prompt the turn took back to join a message to it, at the runs of positions it held; the
    /// message it joined follows.
    Join {
        rows: Vec<std::ops::RangeInclusive<i64>>,
    },
}

/// A message of a session's history, with what its provider said about it when it is a reply that
/// recorded that.
pub type HistoryReply = (
    meka_base::conversation::Message,
    Option<Box<meka_base::conversation::ReplyRecord>>,
);

/// Which way a page of history is read: below a position (from the end when `None`), or above one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryEdge {
    Before(Option<i64>),
    After(i64),
}

/// A page of history, oldest entry first, and whether more lies past it in the direction read.
#[derive(Debug, Clone, Default)]
pub struct HistoryPage {
    pub entries: Vec<HistoryEntry>,
    pub more: bool,
}

/// `rows` as history entries, oldest first: what a rewind took left out, the row that took a joined
/// prompt saying so, and each compaction numbered on from `compactions_before`, the compactions
/// below the first row.
pub(crate) fn history_entries(
    rows: Vec<LogRow>,
    rewound: &[Rewound],
    compactions_before: u64,
) -> Vec<HistoryEntry> {
    let mut generation = compactions_before;
    let mut entries = Vec::with_capacity(rows.len());
    for row in rows {
        if matches!(
            row.event,
            meka_base::conversation::Event::CompactBoundary { .. }
        ) {
            generation = generation.saturating_add(1);
        }
        let kind = match row.said(rewound) {
            Said::Message(message) => HistoryKind::Message {
                message: message.clone(),
                reply: row.reply.clone().map(Box::new),
            },
            Said::Compaction { record } => HistoryKind::Compaction {
                record: record.clone(),
                generation,
            },
            Said::CompactionFailed { failure } => HistoryKind::CompactionFailed {
                failure: failure.clone(),
            },
            Said::Rewind { rows, turns } => HistoryKind::Rewind {
                rows: rows.to_vec(),
                turns,
            },
            Said::Join { rows } => HistoryKind::Join {
                rows: rows.to_vec(),
            },
            Said::Nothing => continue,
        };
        // Said where a kept copy was said, which is the turn and time it stands for.
        let (turn_id, created_at) = match row.said {
            Some(said) => (said.turn_id, said.created_at),
            None => (row.turn_id, row.created_at),
        };
        entries.push(HistoryEntry {
            position: row.id,
            turn_id,
            written_in: row.turn_id,
            created_at,
            kind,
        });
    }
    entries
}

/// Where a row sits in the log: its id, and the turn that wrote it, `None` for a row written
/// between turns, and the turn it was said in, which a copy a compaction kept carries apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RowStamp {
    id: i64,
    turn_id: Option<Uuid>,
    said_in: Option<Uuid>,
}

/// Each session's rewound stretches, under the part of its log they were worked out from: its last
/// rewind's row, the row after it, which may join the prompt it took straight back, and how many
/// rows lie up to that one. Nothing past that row moves a stretch, so a turn appending to the
/// session leaves its entry standing; a new rewind moves the first, and a deletion (the turn
/// sweep, which also unlinks the copies of what it deletes) the count.
pub(crate) type RewoundCache =
    std::sync::Mutex<std::collections::HashMap<Uuid, (RewoundShape, Vec<Rewound>)>>;

/// The part of a session's log its stretches are worked out from; see [`RewoundCache`].
pub(crate) type RewoundShape = (i64, Option<i64>, i64);

/// How many sessions' stretches [`RewoundCache`] holds before it starts over, so a long-lived
/// process that reads many sessions, deleted ones included, holds no more than this many.
const REWOUND_CACHE_SESSIONS: usize = 1_024;

/// What a session's history no longer holds, which every surface that shows it leaves out: the
/// rows a rewind took, or a prompt a turn took back to join a message to it, with the row that
/// took them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rewound {
    /// The rows taken, as runs of the session's history, oldest first. A copy a compaction kept
    /// stands for the row its chain of copies starts from, so a kept turn taken leaves the history
    /// where it was said, before the compaction, as well as the context after it.
    pub(crate) rows: Vec<std::ops::RangeInclusive<i64>>,
    /// The row that took them, which the history says it at.
    pub(crate) at: i64,
    /// Whether the prompt taken came straight back with a message joined to it; a rewind
    /// otherwise.
    pub(crate) joined: bool,
    /// The turns a rewind took: the turns its rows were written in, or where none names one, the
    /// turns as the rewind counted them; `0` for a joined prompt.
    pub turns: usize,
}

/// The history rows `span` of a session's log `order` took: each row it holds, a copy a compaction
/// kept standing for the row its chain of copies in `copies` starts from, `copies` mapping a copy
/// to the row it copies. A link that does not point back down the log ends the chain, so a
/// hand-edited one cannot loop.
fn taken_rows(
    order: &[i64],
    copies: &std::collections::HashMap<i64, i64>,
    span: std::ops::Range<i64>,
) -> std::collections::BTreeSet<i64> {
    let mut rows = std::collections::BTreeSet::new();
    for &id in order.iter().filter(|id| span.contains(id)) {
        let mut at = id;
        while let Some(&original) = copies.get(&at).filter(|original| **original < at) {
            at = original;
        }
        rows.insert(at);
    }
    rows
}

/// `rows` as runs of `order`, a session's history rows: each the longest stretch of them that
/// holds `rows` alone.
fn runs_of(
    order: &[i64],
    rows: &std::collections::BTreeSet<i64>,
) -> Vec<std::ops::RangeInclusive<i64>> {
    let mut runs = Vec::new();
    let mut open: Option<(i64, i64)> = None;
    for &id in order {
        match (rows.contains(&id), open) {
            (true, Some((from, _))) => open = Some((from, id)),
            (true, None) => open = Some((id, id)),
            (false, Some((from, through))) => {
                runs.push(from..=through);
                open = None;
            }
            (false, None) => {}
        }
    }
    if let Some((from, through)) = open {
        runs.push(from..=through);
    }
    runs
}

/// Metadata for one session row, used by JSON session export to reconstruct a session and its
/// sub-agent tree. Omits the derived `title` and the `token_id` fingerprint (which is tied to the
/// exporting deployment and must not travel).
#[derive(Debug, Clone)]
pub struct SessionMetaRow {
    pub id: Uuid,
    pub parent_id: Option<Uuid>,
    pub(crate) created_at: String,
    pub updated_at: String,
    pub cwd: Option<PathBuf>,
    /// The level the row records, parsed once here; `None` for a row that records none or one
    /// Meka cannot read, which the read warns about.
    pub permission: Option<Permission>,
    /// Whether calls above the level are submitted for approval.
    pub approvals: bool,
    pub(crate) capabilities_json: Option<String>,
    /// Workspace roots beyond `cwd`. Empty for every non-ACP session, all of which are
    /// single-root.
    pub(crate) additional_roots: Vec<PathBuf>,
    /// The terms a sub-agent was spawned under, as stored JSON. `None` on every root session.
    pub(crate) subagent_spec_json: Option<String>,
    /// What the session runs on, so an export carries it and an import can restore it rather than
    /// landing every imported session on the empty profile no configuration can name.
    pub(crate) profile: String,
    /// The project the session is on; empty for none. Carried for the same reason the profile is.
    pub(crate) project: String,
    /// The title a user set, or `None` for a session labeled by its first words.
    pub title: Option<String>,
    /// When the session was pinned, or `None` for one that is not.
    pub(crate) pinned_at: Option<String>,
}
/// Per-surface overrides applied to the copy produced by [`Store::fork_session_locked`]. Each
/// `None` field inherits the source session's value.
///
/// `cwd` and `additional_roots` exist because ACP models `session/fork` as a session-*creation*
/// request: it carries its own workspace, which may legitimately differ from the source's.
/// `token_id` is never inherited (it fingerprints the bearer token that created a session, so the
/// forking caller's token is the only correct value); `None` simply leaves it NULL.
#[derive(Debug, Default, Clone)]
pub struct ForkOverrides {
    pub cwd: Option<std::path::PathBuf>,
    pub additional_roots: Option<Vec<PathBuf>>,
    pub token_id: Option<String>,
}
/// One session's worth of data for [`Store::import_sessions`]. IDs are already freshly
/// minted and parent links remapped by the caller; the records must be ordered parents-first so
/// the `parent_session_id` foreign key is satisfied on insert.
pub struct ImportSessionRecord {
    pub new_id: Uuid,
    pub(crate) new_parent_id: Option<Uuid>,
    pub(crate) created_at: String,
    pub(crate) cwd: Option<PathBuf>,
    /// The level the row starts at, which `plan_import` settles from the importing installation.
    pub permission: Permission,
    /// Whether calls above the level are submitted for approval.
    pub approvals: bool,
    pub(crate) capabilities_json: Option<String>,
    /// Workspace roots beyond `cwd`, carried across an export/import round trip.
    pub(crate) additional_roots: Vec<PathBuf>,
    /// A sub-agent's spawn terms, carried so an imported sub-agent is still followable. `None` for
    /// root sessions and for an archive that carries none; an imported sub-agent without it can
    /// be read and deleted but not resumed.
    pub(crate) subagent_spec_json: Option<String>,
    /// What the imported session runs on, which the planner settles: the profile the import
    /// chose, else the one the archive names, held to this installation's profiles.
    pub(crate) profile: String,
    /// The project the archive recorded, checked by the planner against the projects the store has
    /// as the profile is, so no row names one this installation lacks.
    pub(crate) project: String,
    /// The title the archive carried, already through [`normalize_title`].
    pub title: Option<String>,
    /// When the archived session was pinned, restored as it was written.
    pub(crate) pinned_at: Option<String>,
    pub stats: meka_base::stats::SessionStatsSnapshot,
    /// The session's turns, under the ids the archive's events were remapped to.
    pub turns: Vec<super::export::ExportedTurn>,
    /// The events in chronological order.
    pub events: Vec<ImportedEvent>,
    /// `(name, content)` scratchpad entries referenced by name from tool-call inputs.
    pub(crate) scratchpad_entries: Vec<(String, String)>,
}
/// One event of an imported session, as its archive carried it.
pub struct ImportedEvent {
    /// When the row was written, preserved verbatim.
    pub(crate) at: String,
    pub(crate) event: meka_base::conversation::Event,
    /// The turn that added the row, one of the record's `turns`, or none.
    pub(crate) turn_id: Option<Uuid>,
    /// The position among the record's events of the one this copies, for a copy a compaction
    /// kept; always an earlier one.
    pub(crate) copy_of: Option<usize>,
    /// Where a copy a compaction kept was said, its turn one of the record's `turns`.
    pub(crate) said: Option<SaidStamp>,
    /// What the provider said about the reply the event appends, as the archive recorded it.
    pub(crate) reply: Option<meka_base::conversation::ReplyRecord>,
}
/// A row's evidence that another session spawned it. See [`Store::spawn_terms`].
#[derive(Debug, Clone, Copy)]
pub struct SpawnTerms {
    /// The session that spawned it, when that row is in this store.
    ///
    /// `None` for a sub-agent whose parent link did not survive an export and re-import. The
    /// conversation is still a sub-agent's, which is what makes this an `Option` inside a type
    /// that only exists when the answer is yes, rather than the answer itself.
    pub parent: Option<Uuid>,
}
impl SpawnTerms {
    /// What `session_id` is, for the refusal a door builds by adding its own remedy: a sub-agent
    /// of its parent, or one whose parent is not in this store. The one spelling, so five doors
    /// cannot describe the same row five ways.
    pub fn describe(&self, session_id: Uuid) -> String {
        match self.parent {
            Some(parent) => format!("session '{session_id}' is a sub-agent of '{parent}'"),
            None => {
                format!("session '{session_id}' is a sub-agent whose parent is not in this store")
            }
        }
    }
}
/// What a profile rename moved, from [`Store::rename_profile`], for [`Store::undo_profile_move`]
/// to put back.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ProfileMove {
    /// The rows that recorded the old name.
    pub sessions: Vec<Uuid>,
    /// The sub-agents whose pinned spawn terms named it.
    pub(crate) pins: Vec<Uuid>,
    /// The name they were moved to.
    pub(crate) to: String,
}

/// What runs on one profile name, from [`Store::sessions_run_on_profile_name`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RunOnName {
    /// Root sessions recording it.
    pub roots: u64,
    /// The roots of the trees holding a sub-agent pinned to it.
    pub pinned_under: Vec<Uuid>,
}

/// The ids a `RETURNING` clause answers, each refused unless it is one Meka wrote.
pub(super) fn ids_returned(
    transaction: &rusqlite::Transaction<'_>,
    sql: &str,
    params: impl rusqlite::Params,
) -> rusqlite::Result<Vec<Uuid>> {
    transaction
        .prepare(sql)?
        .query_map(params, |row| {
            let id: String = row.get(0)?;
            Uuid::parse_str(&id)
                .map_err(|error| rusqlite::Error::InvalidParameterName(error.to_string()))
        })?
        .collect()
}

/// Whether a session row is whole: false while a fork or an import is still copying its rows in,
/// and for one a crash left half written, which the startup sweep removes. Every reader that
/// enumerates sessions asks it, so a copy is listed, searched, resumed as the last, found by a
/// prefix, counted, handed out among a session's sub-agents or judged by the turn sweep only once
/// whole; a reader that names an id needs no check, since a copy's id is the copier's alone until
/// it is whole, and its lock refuses anyone else meanwhile. The deleting doors take every row
/// instead: locking a tree to delete it, since the rows still being written go with it, deleting
/// every session, and taking back the unfinished copies themselves.
pub(crate) fn whole_session_sql(qualifier: &str) -> String {
    format!("{qualifier}incomplete = 0")
}

/// [`whole_session_sql`]'s negation, as the condition the sweep of unfinished copies re-applies
/// inside its delete, which takes a constant.
const UNFINISHED_COPY: &str = "incomplete <> 0";

/// Rows a fork or an import copies per transaction: a few milliseconds each with the search
/// index, so a writer in another process waits for one chunk, not for the copy.
const COPY_ROWS_PER_TRANSACTION: usize = 2_000;

/// A session's turn ids to its copy's.
type TurnIds = std::collections::HashMap<String, String>;

/// The rows of a copy in progress, taken back if its future is dropped partway, as a request whose
/// client went away drops it: neither its error path nor its last transaction then runs, and the
/// copy would wait unlisted for the next startup.
struct UnfinishedCopies {
    store: Store,
    ids: Vec<Uuid>,
}

impl UnfinishedCopies {
    fn new(store: Store, ids: Vec<Uuid>) -> Self {
        Self { store, ids }
    }

    /// The copy ran to its end, whole or failed; its ids, for the caller that takes a failed one
    /// back itself.
    fn settled(mut self) -> Vec<Uuid> {
        std::mem::take(&mut self.ids)
    }
}

impl Drop for UnfinishedCopies {
    fn drop(&mut self) {
        if self.ids.is_empty() {
            return;
        }
        let (store, ids) = (self.store.clone(), std::mem::take(&mut self.ids));
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn(async move { store.remove_unfinished_copies(ids).await });
            }
            Err(_) => tracing::warn!(
                "failed to take back an unfinished copy outside the runtime; the next startup \
                 removes it"
            ),
        }
    }
}

/// An imported session's events as the import writes them: when each was written, the event
/// prepared for its row, the turn that added it, and the position of the event it copies.
type PreparedRows = Vec<(String, PreparedEvent, Option<String>, Option<usize>)>;

/// "Is this row a sub-agent's conversation?", for a `WHERE` clause.
///
/// The SQL half of [`Store::spawn_terms`]; see that function for why both columns are
/// read. `qualifier` is the table alias with its dot (`"s."`) or empty for an unaliased query.
/// Interpolated rather than parameterized because it names columns, not values, and takes the
/// alias as an argument rather than being a `const` so a joined query cannot silently pick the
/// wrong table's columns.
pub(crate) fn spawned_session_sql(qualifier: &str) -> String {
    format!(
        "({qualifier}parent_session_id IS NOT NULL OR {qualifier}subagent_spec_json IS NOT NULL)"
    )
}
/// Whether a row with these two columns is a sub-agent's: the rule [`Store::spawn_terms`] reads a
/// row by, for a door that settles a session by it before its row exists.
pub(super) fn is_spawned(has_parent: bool, has_spawn_terms: bool) -> bool {
    has_parent || has_spawn_terms
}
/// How far a search over sessions reaches.
///
/// A session's own tools read its tree below `unrestricted` and the store at it; the operator's
/// surfaces read the store. One value for the question, so the SQL that keeps a row within reach is
/// written once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionReach {
    /// One session and its direct children.
    Tree(Uuid),
    /// Every session the listing's filter keeps.
    Store(SessionFilter),
}

impl SessionReach {
    /// The `WHERE` term keeping rows of the `sessions` alias `s` within reach, and the named
    /// parameters it binds.
    pub(super) fn sql_term(&self) -> (String, Vec<(&'static str, String)>) {
        let whole = whole_session_sql("s.");
        match self {
            Self::Tree(root) => (
                format!("(s.id = :root OR s.parent_session_id = :root) AND {whole}"),
                vec![(":root", root.to_string())],
            ),
            Self::Store(filter) => {
                let (mut clauses, parameters) = filter.sql_terms();
                clauses.insert(0, whole);
                (clauses.join(" AND "), parameters)
            }
        }
    }
}
#[derive(Debug, Clone)]
pub struct SessionSummary {
    pub id: Uuid,
    /// RFC 3339 timestamp the session row was first written. Surfaced alongside `updated_at`
    /// so re-attach can restore the original creation time rather than stamping a fresh
    /// `Utc::now()` on every reconstruction.
    pub created_at: String,
    pub updated_at: String,
    /// The title a user set, else [`meka_base::conversation::Conversation::title_within`], the
    /// first user message's words. One string, because every surface labels a session with it and
    /// none of them asks which it was.
    pub title: String,
    /// Whether `title` is one a person set, not the first words'.
    pub title_set: bool,
    /// Working directory captured at session creation. `None` when an archive omitted one or
    /// named one that is not a directory on the installation importing it; ACP-facing code falls
    /// back to the process cwd for display.
    pub cwd: Option<std::path::PathBuf>,
    /// The level the session runs at: written by every door that creates a row and by every
    /// surface that moves it, so a resume and a scheduled gate read the same answer. Parsed once,
    /// here, so no reader handles the column as text. `None` for a row no host wrote, or one whose
    /// value Meka cannot read (warned about at the read), which the scheduler treats as a level at
    /// which nothing runs and a host resumes at its configured default.
    pub permission: Option<Permission>,
    /// Whether a call above the level is submitted for approval rather than refused. Recorded
    /// beside the level, for the same readers.
    pub approvals: bool,
    /// The name of the profile this session runs on, and nothing else: a profile is an
    /// indivisible bundle, so the name is the whole binding.
    pub profile: String,
    /// The project the session is on, which decides the memory tier its writes land in and the
    /// tiers it sees; empty for a session on none.
    pub project: String,
    /// Who answers the session's prompts, as the runtime records them and reads them back
    /// (`meka_runtime::process::recorded_answers`), whose shape alone names the flags; NULL where
    /// nothing recorded them.
    pub capabilities_json: Option<String>,
    /// Workspace roots beyond `cwd`, from an ACP client's `additionalDirectories`. Empty whenever
    /// a session carries no extra roots, which is every non-ACP session.
    pub additional_roots: Vec<PathBuf>,
    /// The session this one was spawned from, for a sub-agent. `None` for a root session.
    /// Surfaced so a client listing with `include_children` can rebuild the spawn tree rather than
    /// receiving a flat list in which a sub-agent is indistinguishable from the agent that
    /// dispatched it.
    pub parent_id: Option<Uuid>,
    /// When the session was pinned (RFC 3339), or `None` for one that is not. A listing puts the
    /// pinned sessions first, newest pin on top.
    pub pinned_at: Option<String>,
    /// The latest turn, however it stands, or `None` for a session no turn has begun on.
    pub last_turn: Option<meka_base::turn::TurnRecord>,
    /// How many turns the session has on record, every host's: its rows of `turns`.
    pub turn_count: u64,
    /// What those turns spent, each its rounds and the compactions it ran.
    pub usage: meka_base::turn::TurnUsage,
}

impl SessionSummary {
    /// Where [`Store::list_sessions`] puts the row, the greatest first: the pinned ahead of the
    /// rest, newest pin on top, then the rest by when they last changed, a tie going to the
    /// greater id. The listing's `ORDER BY`, for its cursor and for a reader that keeps the rows
    /// it has read in the listing's order.
    pub fn listing_key(&self) -> (bool, &str, Uuid) {
        (
            self.pinned_at.is_some(),
            self.pinned_at.as_deref().unwrap_or(&self.updated_at),
            self.id,
        )
    }
}
/// What a sweep over many sessions did, so its caller can say what it left behind.
///
/// A bare count reads as "everything that matched was deleted", which makes the retention sweep
/// destructive: it announces `deleted 1 session(s)` in an unrelated terminal and says nothing about
/// the conversation an operator has open in another one. A sweep that spares something has to be
/// able to say so.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SessionSweep {
    pub deleted: u64,
    /// Sessions that matched but were left alone, because another Meka process has them open or
    /// because their lock could not be established either way.
    pub attached_elsewhere: u64,
}

impl SessionSweep {
    /// The sentence the retention sweep logs for the sessions it deleted.
    pub fn describe(&self, window: std::time::Duration) -> String {
        let deleted = self.deleted;
        let window = meka_base::text::format_duration_words(window);
        format!("deleted {deleted} session(s) not updated in {window} (`[session].retention`)")
    }
}

/// A stored conversation as a resume runs on it ([`Store::load_conversation`]), and the repair the
/// read made of the view, which the read leaves to its caller to write.
#[derive(Debug, Clone)]
pub struct LoadedConversation {
    /// The view, replayed and repaired.
    pub conversation: meka_base::conversation::Conversation,
    /// The repair that drops what a crash left unanswered, when the view held such a call: the
    /// last of the conversation's events, and not yet in the store. Memory holds the view after
    /// it, and a view in memory shorter than the store's would have every count taken on one land
    /// wrong on the other, a rewind's included, so the caller writes it.
    pub repair: Option<meka_base::conversation::Event>,
}

/// What a write of the conversation stamped beside its rows: the inbox items its message carries,
/// each as the stamp left it, and the background tasks whose report it carries, each as its
/// delivery left it.
#[derive(Debug, Default)]
pub struct Stamped {
    /// The items stamped appended.
    pub items: Vec<super::inbox::ChangedItem>,
    /// The tasks stamped delivered.
    pub tasks: Vec<meka_base::task::BackgroundTask>,
}

/// Where [`Store::save_compaction`] wrote each row, by what the row is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionRows {
    /// The boundary's position.
    pub boundary: i64,
    /// Each copy's position, in the order the kept messages were handed in.
    pub copies: Vec<i64>,
    /// The position of the repair that restates the view after the copies, written when the
    /// view had rewritten a message the compaction kept, so the model reads what it read.
    pub repair: Option<i64>,
}

/// The locks an owner holds on its session's sub-agents, each by its sub-agent's id, from where it
/// admits a delete of the tree until the delete runs ([`Store::lock_sub_agents`]). Dropped, they
/// are let go.
#[derive(Default)]
pub struct SubAgentLocks(Vec<(Uuid, FileLock)>);

/// What a turn sweep deleted, so its caller can say so at the level a configured deletion is
/// reported at, and tell the sessions whose history lost rows.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TurnSweep {
    /// Turn records removed: turns now gone whole.
    pub(crate) turns: u64,
    /// Message rows removed: those turns' rows, and rows no turn names.
    pub(crate) rows: u64,
    /// The sessions the rows were taken from.
    pub(crate) sessions: std::collections::BTreeSet<Uuid>,
}

impl TurnSweep {
    /// Whether the sweep found nothing to take, and so has nothing to report.
    pub fn is_empty(&self) -> bool {
        self.turns == 0 && self.rows == 0
    }

    /// The sessions the sweep took message rows from: those whose history changed.
    pub fn sessions(&self) -> &std::collections::BTreeSet<Uuid> {
        &self.sessions
    }

    /// The one sentence every door logs for a sweep that deleted something.
    pub fn describe(&self, window: std::time::Duration) -> String {
        let TurnSweep { turns, rows, .. } = self;
        let window = meka_base::text::format_duration_words(window);
        format!(
            "deleted {rows} row(s) of {turns} turn(s) older than {window} \
             (`[session].turn_retention`)"
        )
    }
}
/// What [`Store::list_sessions`] keeps. Every field narrows the listing, and none by default.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionFilter {
    /// Sub-agent sessions too; the default reads only root conversations.
    pub include_children: bool,
    /// Only sessions in this working directory, in the canonical spelling every session records.
    pub cwd: Option<PathBuf>,
    /// Only one session's direct children. Names sub-agents by definition, so `include_children`
    /// is moot beside it.
    pub parent: Option<Uuid>,
    /// Only sessions on this profile.
    pub profile: Option<String>,
    /// Only sessions on this project; empty names the sessions on none.
    pub project: Option<String>,
    /// Only pinned sessions, or only unpinned ones.
    pub pinned: Option<bool>,
    /// Only sessions changed after this instant, by the `updated_at` the row records.
    pub updated_since: Option<chrono::DateTime<chrono::Utc>>,
}

impl SessionFilter {
    /// The `WHERE` terms the filter keeps rows of the `sessions` alias `s` by, and the named
    /// parameters they bind: the one statement of them, for the listing and for a search.
    pub(super) fn sql_terms(&self) -> (Vec<String>, Vec<(&'static str, String)>) {
        let mut clauses: Vec<String> = Vec::new();
        let mut parameters: Vec<(&'static str, String)> = Vec::new();
        // A parent names sub-agents, so the root-only clause gives way to it. The shared rule, so
        // `--include-children` covers the same rows the refusal treats as children: keying on the
        // parent link alone would list an imported sub-agent among the root sessions and then
        // decline to run it.
        if let Some(parent) = self.parent {
            clauses.push("s.parent_session_id = :parent".to_string());
            parameters.push((":parent", parent.to_string()));
        } else if !self.include_children {
            clauses.push(format!("NOT {}", spawned_session_sql("s.")));
        }
        if let Some(cwd) = &self.cwd {
            clauses.push("s.working_directory = :cwd".to_string());
            parameters.push((":cwd", cwd.display().to_string()));
        }
        if let Some(profile) = &self.profile {
            clauses.push("s.profile = :profile".to_string());
            parameters.push((":profile", profile.clone()));
        }
        if let Some(project) = &self.project {
            clauses.push("s.project = :project".to_string());
            parameters.push((":project", project.clone()));
        }
        match self.pinned {
            Some(true) => clauses.push("s.pinned_at IS NOT NULL".to_string()),
            Some(false) => clauses.push("s.pinned_at IS NULL".to_string()),
            None => {}
        }
        // Compared as text: every writer renders `updated_at` with `to_rfc3339`, whose fixed width
        // and `+00:00` offset sort as the instants do, so this holds only while no writer renders
        // the column another way.
        if let Some(since) = self.updated_since {
            clauses.push("s.updated_at > :updated_since".to_string());
            parameters.push((":updated_since", since.to_rfc3339()));
        }
        (clauses, parameters)
    }
}

/// What a host may move on a session's row once it exists, for [`Store::update_session`]. `None`
/// leaves that column alone.
///
/// One shape for every writer, so the `updated_at` rule is stated once rather than once per
/// column: the timestamp moves with the fields that change what the session runs as, and not
/// with its label or its pin ([`Self::moves_updated_at`]). The profile is a name and nothing
/// else, because a profile is an indivisible bundle and the name is the whole binding.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SessionPatch {
    pub permission: Option<Permission>,
    pub approvals: Option<bool>,
    pub cwd: Option<PathBuf>,
    pub profile: Option<String>,
    /// The project to move the session onto; empty moves it off its project.
    pub project: Option<String>,
    /// The complete resulting list of roots beyond `cwd`, so `Some(vec![])` clears the column.
    /// Per the ACP spec a non-empty `additionalDirectories` "is the complete resulting
    /// additional-root list", while omitted or empty means none are activated.
    pub roots: Option<Vec<PathBuf>>,
    /// The title as [`normalize_title`] settled it: `Some(None)` clears it, so the session is
    /// labeled by its first words again.
    pub title: Option<Option<String>>,
    /// Pin or unpin. Pinning an already pinned session keeps its original `pinned_at`.
    pub pinned: Option<bool>,
}
impl SessionPatch {
    /// Whether the patch moves nothing.
    pub fn is_empty(&self) -> bool {
        !self.moves_updated_at() && self.title.is_none() && self.pinned.is_none()
    }

    /// Whether the patch names a field that changes what the session runs as.
    ///
    /// Only those move `updated_at`: the listing's order and `meka -r` key on it, so renaming or
    /// pinning a session from months ago must not make it the one a bare `-r` resumes.
    pub(crate) fn moves_updated_at(&self) -> bool {
        self.permission.is_some()
            || self.approvals.is_some()
            || self.cwd.is_some()
            || self.project.is_some()
            || self.profile.is_some()
            || self.roots.is_some()
    }
}
impl std::fmt::Display for SessionPatch {
    /// The columns the patch names, for a message about a write that failed.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut parts = Vec::new();
        if let Some(level) = self.permission {
            parts.push(format!("permission '{level}'"));
        }
        if let Some(approvals) = self.approvals {
            parts.push(format!(
                "approvals {}",
                if approvals { "on" } else { "off" }
            ));
        }
        if let Some(cwd) = &self.cwd {
            parts.push(format!("working directory '{}'", cwd.display()));
        }
        if let Some(profile) = &self.profile {
            parts.push(format!("profile '{profile}'"));
        }
        if let Some(project) = &self.project {
            parts.push(if project.is_empty() {
                "no project".to_string()
            } else {
                format!("project '{project}'")
            });
        }
        if let Some(roots) = &self.roots {
            parts.push(format!("{} additional root(s)", roots.len()));
        }
        match &self.title {
            Some(Some(title)) => parts.push(format!("title '{title}'")),
            Some(None) => parts.push("no title".to_string()),
            None => {}
        }
        if let Some(pinned) = self.pinned {
            parts.push(if pinned { "pinned" } else { "unpinned" }.to_string());
        }
        if parts.is_empty() {
            return formatter.write_str("nothing");
        }
        formatter.write_str(&parts.join(", "))
    }
}
/// Whether the caller of [`Store::fork_session_locked`] already holds the source session.
///
/// A copy of a conversation being written ends on a user message nothing answered, because a turn
/// persists its prompt before the provider replies, so the source has to stand still for the copy
/// and another process holding it is refused. `flock` is per open file description, though: a
/// probe from the very process that holds the source would refuse that process its own session. A
/// door whose host has the source open says so here instead of probing, and answers for it
/// standing still.
pub enum SourceLock {
    /// Nothing in this process holds the source: probe it, and refuse [`MekaError::SessionLocked`]
    /// when another process does.
    Probe,
    /// Nothing in this process holds the source, and the door has probed it already
    /// ([`Store::probe_fork_source`]), to read it standing still before the copy.
    Probed(ProbedSource),
    /// This process holds the source: the screen's own session, or one resident in `serve` or
    /// `acp`.
    HeldByCaller,
}

/// A fork's source a probe holds still: this process's sibling forks queued behind it
/// (`Store::probed_forks`) and the source's lock taken.
pub struct ProbedSource {
    queued: tokio::sync::OwnedMutexGuard<()>,
    lock: FileLock,
}
/// What the retention sweep may take: a root session whose tree nobody pinned, no schedule speaks
/// for and no open inbox item waits in, as a `WHERE` fragment over `sessions`.
///
/// A session expires as a tree. `parent_session_id` carries `ON DELETE CASCADE`, so deleting a
/// root takes every sub-agent under it, and every other door that acts on a tree (the cascade of
/// `session remove`, an export, `agent_delete`) treats root plus children as one unit; the sweep
/// selects roots alone and lets the cascade do what the caller would read as one deletion. A
/// sub-agent's `updated_at` moves only on its own turns, which run inside its root's, so the
/// root's recency stands for the tree's: an old child under a kept root is kept, and a child
/// under an expired root goes with it however it is dated.
///
/// A pin anywhere in the tree keeps it: a pin is the user saying keep this, and the cascade would
/// take a pinned child with an expiring root. So does a schedule anywhere in it, whatever
/// `updated_at` says: only turns bump that column ([`ScheduleStore::claim_occurrence`] and
/// [`ScheduleStore::complete_claim`] touch `schedules` alone), so a gated watcher that
/// evaluates every tick and rarely fires looks untouched for exactly as long as it is working.
/// Every door that plants a schedule refuses a sub-agent's session, so one stands on a root; the
/// tree walk that finds a pin finds it there all the same.
///
/// So does an inbox item still open (neither delivered nor withdrawn, as
/// [`InboxStore::list_open`] reads it) anywhere in the tree. It was accepted from a producer who
/// is told how it ends, and nothing moves `updated_at` while it waits for a process to open its
/// turn, for a retry or for a slot, or as a sub-agent's item waits for its parent's next call.
/// Taken with the cascade, its producer would hear the session deleted and never the item's end.
///
/// A constant because it is applied twice, in two statements, and the pair is only sound while
/// they agree: see [`Store::delete_the_unattached_among`].
///
/// [`ScheduleStore::claim_occurrence`]: crate::schedule::ScheduleStore::claim_occurrence
/// [`ScheduleStore::complete_claim`]: crate::schedule::ScheduleStore::complete_claim
/// [`InboxStore::list_open`]: crate::inbox::InboxStore::list_open
const EXPIRABLE: &str = "parent_session_id IS NULL \
     AND id NOT IN ( \
         WITH RECURSIVE tree(id, root) AS ( \
             SELECT id, id FROM sessions WHERE parent_session_id IS NULL \
             UNION ALL \
             SELECT s.id, tree.root FROM sessions s JOIN tree ON s.parent_session_id = tree.id \
         ) \
         SELECT root FROM tree \
          WHERE id IN (SELECT id FROM sessions WHERE pinned_at IS NOT NULL) \
             OR id IN (SELECT session_id FROM schedules) \
             OR id IN (SELECT session_id FROM inbox_items \
                        WHERE delivered_at IS NULL AND withdrawn_at IS NULL) \
     )";
/// How many sessions a prefix scan fetches before it stops counting.
///
/// A resolution needs at most two: one match resolves, and any second makes it ambiguous. The rest
/// exist so the refusal can name what collided. Reported as "at least" when the scan hits it, since
/// past this point the count is the cap rather than the truth.
pub(crate) const PREFIX_MATCH_CAP: usize = 17;
/// The `kind` a `messages` row carries for `Event::CompactBoundary`, distinct from every role an
/// `Event::Append` is stored under.
pub(super) const COMPACT_BOUNDARY_KIND: &str = "compact_boundary";
/// The `kind` for a `Role::User` message that is not a round's results: a turn's opening, whose
/// context block comes first, a nudge, a summary. Its blocks are stored as JSON, as an assistant
/// message's are. Mirrors [`COMPACT_BOUNDARY_KIND`].
pub(super) const USER_BLOCKS_KIND: &str = "user_blocks";
/// The `kind` for `Event::Repair` rows, mirroring [`COMPACT_BOUNDARY_KIND`]. The superseded
/// messages keep their own rows, so `meka session export` still shows what was replaced.
pub(super) const REPAIR_KIND: &str = "repair";
/// The `kind` for `Event::Redact` rows, mirroring [`REPAIR_KIND`]: the images it names keep
/// their rows, and the replay puts the placeholder over them.
pub(super) const REDACT_KIND: &str = "redact";
/// The `kind` for `Event::Unsign` rows, mirroring [`REDACT_KIND`]: the messages it changes keep
/// their rows, and the replay takes their Claude thinking out.
pub(super) const UNSIGN_KIND: &str = "unsign";
/// The `kind` for `Event::CompactionFailed` rows: a compaction that ended without replacing the
/// window, which changes nothing in the view.
pub(super) const COMPACTION_FAILED_KIND: &str = "compaction_failed";
/// The `messages` row a session's title is read from, as a `WHERE` over `messages` correlated to
/// `sessions s`: the first user message that carries words. A `user_blocks` row is a JSON array
/// of blocks and is passed over while none of them carries a person's words, a `text` block, an
/// `inbox` item's body, a `scheduled` fire's prompt or an `invocation`, which always names what it
/// invoked ([`meka_base::conversation::ContentBlock::spoken_words`] spelled in SQL), so an image
/// sent alone does not leave the session unlabeled once words follow. Blank text is not words; a
/// note Meka wrote is a block of its own type and never selected. A compaction summary
/// is under its own kind and is never selected either. This is
/// [`meka_base::conversation::Conversation::title_within`]'s rule over the log, and
/// [`title_of_first_user_row`] then applies that function to the row it selects, so the two cannot
/// pick different rows.
static TITLE_ROW_WHERE_SQL: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    // What `Conversation::title_within` takes as words, over one SQL expression holding the text.
    let is_words = |text: &str| format!("trim({text}, ' ' || char(9, 10, 11, 12, 13)) <> ''");
    format!(
        "session_id = s.id
         AND kind = 'user_blocks'
         AND json_valid(messages.content)
         AND EXISTS (SELECT 1 FROM json_each(messages.content)
                     WHERE ({kind} = 'text' AND {text_words})
                        OR ({kind} = 'inbox' AND {body_words})
                        OR ({kind} = 'scheduled' AND {prompt_words})
                        OR {kind} = 'invocation')",
        kind = "json_extract(CASE WHEN json_each.type = 'object' THEN json_each.value END, \
                '$.type')",
        text_words = is_words("json_extract(json_each.value, '$.text')"),
        body_words = is_words("json_extract(json_each.value, '$.body')"),
        prompt_words = is_words("json_extract(json_each.value, '$.prompt')"),
    )
});
/// Characters a title a user sets may hold: what every wire keeps of a derived one, so a surface
/// that fits the one fits the other.
const TITLE_MAX_CHARS: usize = meka_base::conversation::TITLE_CHARS;

/// A title as every door that sets one accepts it: control characters dropped, since a title
/// reaches terminals and nothing in one is meant to be obeyed; whitespace runs collapsed to one
/// space, so the label is one line; empty after that means "clear", which is `None`; longer
/// than [`TITLE_MAX_CHARS`] is refused rather than cut, because the user typed it and would not
/// see where it was shortened.
pub fn normalize_title(raw: &str) -> Result<Option<String>> {
    let title = raw
        .chars()
        .filter(|character| !character.is_control() || character.is_whitespace())
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if title.is_empty() {
        return Ok(None);
    }
    if title.chars().count() > TITLE_MAX_CHARS {
        return Err(MekaError::Usage(format!(
            "a session title is at most {TITLE_MAX_CHARS} characters"
        )));
    }
    Ok(Some(title))
}

/// The title every surface shows: the one a user set, else the first words a user said, cut to
/// `chars`, from the row [`TITLE_ROW_WHERE_SQL`] selected.
fn effective_title(set: Option<String>, session: &str, content: String, chars: usize) -> String {
    set.unwrap_or_else(|| title_of_first_user_row(session, &content, chars))
}

/// A session's title from the `user_blocks` row [`TITLE_ROW_WHERE_SQL`] selects, its blocks as
/// JSON, cut to `chars`, through the one definition in
/// [`meka_base::conversation::Conversation::title_within`]. Empty when no row was selected.
pub(super) fn title_of_first_user_row(session: &str, content: &str, chars: usize) -> String {
    use meka_base::conversation::{ContentBlock, Conversation, Event, Message, Role};
    if content.is_empty() {
        return String::new();
    }
    let content = match serde_json::from_str::<Vec<ContentBlock>>(content) {
        Ok(blocks) => blocks,
        Err(error) => {
            tracing::warn!(
                "failed to decode the first user message of session {session} for its title: \
                 {error}"
            );
            return String::new();
        }
    };
    Conversation::from_events(vec![Event::Append(Message {
        role: Role::User,
        content,
        provider_fields: None,
    })])
    .title_within(chars)
}
/// An event as the `messages` table takes it: its images taken out into blobs and its references
/// read. Built on the caller's thread rather than the database's, since decoding and hashing the
/// images is the expensive half and the one database thread serves every writer.
/// [`Self::from_event`] is the only way to build one and [`insert_event`] the only door that
/// writes one, so a row can carry image bytes inline only by bypassing both.
pub(super) struct PreparedEvent {
    event: meka_base::conversation::Event,
    blobs: Vec<super::blobs::NewBlob>,
    references: Vec<String>,
    copy_of: Option<i64>,
    /// Where a copy a compaction kept was said: what the row it copies says, as
    /// [`link_kept_copies`] reads it.
    said: Option<StoredSaid>,
    /// A copy a compaction kept, whose row [`link_kept_copies`] finds in the transaction that
    /// writes it.
    kept: bool,
    /// What the provider said about the reply the event appends, for its row.
    reply: Option<meka_base::conversation::ReplyRecord>,
}

impl PreparedEvent {
    pub(super) fn from_event(event: &meka_base::conversation::Event) -> Self {
        let (event, blobs) = super::blobs::externalize_images(event);
        let references = super::blobs::blob_references(&event);
        Self {
            event,
            blobs,
            references,
            copy_of: None,
            said: None,
            kept: false,
            reply: None,
        }
    }

    /// `recorded` on its way to its row.
    pub(super) fn from_recorded(recorded: &RecordedEvent) -> Self {
        Self {
            reply: recorded.reply.clone(),
            ..Self::from_event(&recorded.event)
        }
    }

    /// The row as a copy a compaction kept, written after its boundary.
    pub(super) fn kept(mut self) -> Self {
        self.kept = true;
        self
    }

    /// The row as a copy a compaction kept of row `copy_of`, when it names one.
    pub(super) fn copy_of(mut self, copy_of: Option<i64>) -> Self {
        self.copy_of = copy_of;
        self
    }

    /// The row as a message said at `said`, for a copy a compaction kept.
    pub(super) fn said(mut self, said: Option<&SaidStamp>) -> Self {
        self.said = said.map(|said| {
            (
                said.turn_id.map(|turn| turn.to_string()),
                said.created_at.clone(),
            )
        });
        self
    }

    /// The blob hashes the row will reference, for a check ahead of the write.
    pub(super) fn references(&self) -> &[String] {
        &self.references
    }

    /// The blobs the event carried inline, for a writer that stores them ahead of its rows so a
    /// check between the two sees them; the door then finds none left to store.
    pub(super) fn take_blobs(&mut self) -> Vec<super::blobs::NewBlob> {
        std::mem::take(&mut self.blobs)
    }
}

/// The one door into `messages`: a prepared event becomes a row with its blobs stored and its
/// references linked, in the caller's transaction, naming the turn that writes it or none. Every
/// writer goes through here (a turn's save, the batch, a rewind, a withdrawal, an import); a fork
/// copies rows that already came through it.
pub(super) fn insert_event(
    transaction: &rusqlite::Transaction<'_>,
    session_id: &str,
    prepared: &PreparedEvent,
    created_at: &str,
    turn_id: Option<&str>,
) -> rusqlite::Result<i64> {
    let (kind, content) = encode_event_for_db(&prepared.event)
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
    let reply = prepared
        .reply
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
    let provider_fields = match &prepared.event {
        meka_base::conversation::Event::Append(message) => message.provider_fields.as_ref(),
        _ => None,
    }
    .map(serde_json::to_string)
    .transpose()
    .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
    super::blobs::insert_blobs(transaction, &prepared.blobs, created_at)?;
    let message_id =
        super::search::insert_message(transaction, session_id, &super::search::NewMessage {
            kind: &kind,
            content: &content,
            created_at,
            turn_id,
            copy_of: prepared.copy_of,
            said_turn_id: prepared.said.as_ref().and_then(|(turn, _)| turn.as_deref()),
            said_at: prepared.said.as_ref().map(|(_, at)| at.as_str()),
            reply: reply.as_deref(),
            provider_fields: provider_fields.as_deref(),
        })?;
    super::blobs::link_message_blobs(transaction, message_id, &prepared.references)?;
    Ok(message_id)
}

/// Name, on each of `prepared`'s copies a compaction kept, the row it copies: the alignment that
/// pairs the most copies with messages of the view the compaction replaces holding what they hold,
/// in order, each with the latest message it can take, and each message the row it is shown as, so
/// a message the view rewrote on its way to the model (thinking it took out, an image it replaced,
/// a retry's degraded copy) pairs with the row it was said in. Called ahead of the batch's own
/// boundary. A copy the view does not hold names none and is a row of its own, so history keeps
/// what it says (a message whose own save failed). Messages are told apart by what they hold alone,
/// so where the same words were said earlier, a copy the view does not hold can pair with the older
/// message and draw the copies before it onto older rows too. History then shows each row once, so
/// words said again and never saved show only where they were first said, and a turn sweep that
/// takes the older rows and leaves the newer shows a kept message twice.
///
/// Each copy that names a row then holds what that row holds, with what its provider said about
/// it, so a copy that outlives the row is a faithful record of it. Where the view had rewritten a
/// copied message, a repair after the copies restates the view, which is what the model goes on
/// reading.
fn link_kept_copies(
    transaction: &rusqlite::Transaction<'_>,
    session_id: &str,
    prepared: &mut Vec<PreparedEvent>,
) -> rusqlite::Result<()> {
    use meka_base::conversation::Event;
    if !prepared.iter().any(|event| event.kept) {
        return Ok(());
    }
    let mut originals: std::collections::HashMap<
        i64,
        (Event, Option<meka_base::conversation::ReplyRecord>),
    > = std::collections::HashMap::new();
    // Each row with whether it holds a message, and where it was said: its own turn and time, or
    // for a copy an earlier compaction kept, where that copy says, so a copy of a copy says what
    // the first row did. A row this build cannot decode holds nothing a copy could, and every load
    // of the view warns about it.
    let events: Vec<((i64, bool, StoredSaid), Event)> = transaction
        .prepare(&format!(
            "SELECT {STORED_COLUMNS} FROM messages WHERE session_id = ?1 {VIEW_FLOOR_SQL} \
             ORDER BY id"
        ))?
        .query_map(
            rusqlite::params![session_id, COMPACT_BOUNDARY_KIND],
            stored_row_with_id,
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .into_iter()
        .filter_map(|(id, row)| {
            let event = match decode_event_from_row(&row) {
                Ok(Some(event)) => event,
                Ok(None) | Err(_) => return None,
            };
            let holds_a_message = matches!(event, Event::Append(_));
            if holds_a_message {
                originals.insert(id, (event.clone(), row.reply_record(id)));
            }
            let said = match row.said_at {
                Some(at) => (row.said_turn_id, at),
                None => (row.turn_id, row.created_at),
            };
            Some(((id, holds_a_message, said), event))
        })
        .collect();
    let view = meka_base::conversation::materialize_annotated(&events);
    // A summary is its boundary's, and a message a repair put back in place of others is the
    // repair's: neither is a row a copy could stand for.
    let shown: Vec<&(i64, bool, StoredSaid)> = view
        .stamps
        .iter()
        .filter(|(_, holds_a_message, _)| *holds_a_message)
        .collect();
    let rows: Vec<(String, String)> = view
        .messages
        .iter()
        .zip(&view.stamps)
        .filter(|(_, (_, holds_a_message, _))| *holds_a_message)
        .map(|(message, _)| encode_message_for_db(message))
        .collect::<std::result::Result<_, _>>()
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
    let mut copies: Vec<&mut PreparedEvent> =
        prepared.iter_mut().filter(|event| event.kept).collect();
    let held: Vec<(String, String)> = copies
        .iter()
        .map(|copy| encode_event_for_db(&copy.event))
        .collect::<std::result::Result<_, _>>()
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
    let rows: Vec<&(String, String)> = rows.iter().collect();
    let held: Vec<&(String, String)> = held.iter().collect();
    for (copy, row) in copies.iter_mut().zip(align_in_order(&held, &rows)) {
        let source = row.and_then(|row| shown.get(row));
        copy.copy_of = source.map(|(id, ..)| *id);
        copy.said = source.map(|(_, _, said)| said.clone());
    }
    // The view each copy was made from, and whether any copy now holds something else.
    let mut view = Vec::with_capacity(copies.len());
    let mut rewritten = false;
    for copy in &mut copies {
        if let Event::Append(message) = &copy.event {
            view.push(message.clone());
        }
        let Some((original, reply)) = copy.copy_of.and_then(|id| originals.get(&id)) else {
            continue;
        };
        if encode_event_for_db(original).ok() != encode_event_for_db(&copy.event).ok() {
            rewritten = true;
        }
        let mut restored = PreparedEvent {
            copy_of: copy.copy_of,
            said: copy.said.take(),
            kept: true,
            reply: reply.clone(),
            ..PreparedEvent::from_event(original)
        };
        // The view's images, which the repair after the copies references, stored with the copy.
        restored.blobs.append(&mut copy.blobs);
        **copy = restored;
    }
    if rewritten && let Some(last) = prepared.iter().rposition(|event| event.kept) {
        let repair = PreparedEvent::from_event(&Event::Repair {
            replaced_count: view.len(),
            messages: view,
        });
        prepared.insert(last + 1, repair);
    }
    Ok(())
}

/// For each of `copies`, the position in `rows` it pairs with in the longest alignment that keeps
/// both orders, each pairing with the latest row it can, or `None`.
fn align_in_order<T: PartialEq>(copies: &[T], rows: &[T]) -> Vec<Option<usize>> {
    let width = rows.len() + 1;
    // `longest[i * width + j]`: the most pairs between the first `i` copies and the first `j` rows.
    let mut longest = vec![0_u32; (copies.len() + 1) * width];
    let at = |longest: &[u32], i: usize, j: usize| longest.get(i * width + j).copied().unwrap_or(0);
    for (i, copy) in copies.iter().enumerate() {
        for (j, row) in rows.iter().enumerate() {
            let value = if copy == row {
                at(&longest, i, j) + 1
            } else {
                at(&longest, i, j + 1).max(at(&longest, i + 1, j))
            };
            if let Some(cell) = longest.get_mut((i + 1) * width + j + 1) {
                *cell = value;
            }
        }
    }
    let mut paired = vec![None; copies.len()];
    let (mut i, mut j) = (copies.len(), rows.len());
    while i > 0 && j > 0 {
        let pairs = copies
            .get(i - 1)
            .is_some_and(|copy| rows.get(j - 1) == Some(copy));
        if pairs && at(&longest, i, j) == at(&longest, i - 1, j - 1) + 1 {
            if let Some(slot) = paired.get_mut(i - 1) {
                *slot = Some(j - 1);
            }
            i -= 1;
            j -= 1;
        } else if at(&longest, i, j - 1) >= at(&longest, i - 1, j) {
            j -= 1;
        } else {
            i -= 1;
        }
    }
    paired
}

/// Encode an [`meka_base::conversation::Event`] into the `(kind, content)` columns of the
/// `messages` table. `Event::Append` is stored under the message's role; `Event::CompactBoundary`,
/// `Event::Repair` and `Event::Redact` write a JSON envelope under a kind of their own.
pub(super) fn encode_event_for_db(
    event: &meka_base::conversation::Event,
) -> std::result::Result<(String, String), serde_json::Error> {
    use meka_base::conversation::Event;

    match event {
        Event::Append(message) => encode_message_for_db(message),
        Event::CompactBoundary { .. } => {
            let content = serde_json::to_string(event)?;
            Ok((COMPACT_BOUNDARY_KIND.to_string(), content))
        }
        Event::Repair { .. } => {
            let content = serde_json::to_string(event)?;
            Ok((REPAIR_KIND.to_string(), content))
        }
        Event::Redact { .. } => {
            let content = serde_json::to_string(event)?;
            Ok((REDACT_KIND.to_string(), content))
        }
        Event::Unsign => {
            let content = serde_json::to_string(event)?;
            Ok((UNSIGN_KIND.to_string(), content))
        }
        Event::CompactionFailed(_) => {
            let content = serde_json::to_string(event)?;
            Ok((COMPACTION_FAILED_KIND.to_string(), content))
        }
    }
}
/// The kind and content of the row an appended `message` is stored as.
pub(super) fn encode_message_for_db(
    message: &meka_base::conversation::Message,
) -> std::result::Result<(String, String), serde_json::Error> {
    use meka_base::conversation::{ContentBlock, Role};
    let (kind, content) = match message.role {
        Role::User => {
            if message
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::ToolResult { .. }))
            {
                ("tool_results", serde_json::to_string(&message.content)?)
            } else {
                (USER_BLOCKS_KIND, serde_json::to_string(&message.content)?)
            }
        }
        Role::Assistant => ("assistant", serde_json::to_string(&message.content)?),
    };
    Ok((kind.to_string(), content))
}

/// Decode one persisted row back into an [`meka_base::conversation::Event`]. Returns `Ok(None)`
/// when the row's kind is unrecognized (forward compatibility for new variants).
pub(super) fn decode_event_from_row(
    row: &StoredMessage,
) -> std::result::Result<Option<meka_base::conversation::Event>, serde_json::Error> {
    use meka_base::conversation::{ContentBlock, Event, Message, Role};

    // A message's own fields this build cannot read are said and read as none, rather than
    // costing the message.
    let provider_fields = || {
        row.provider_fields
            .as_deref()
            .and_then(|fields| match serde_json::from_str(fields) {
                Ok(fields) => Some(fields),
                Err(error) => {
                    tracing::warn!("failed to read a message's own fields: {error}");
                    None
                }
            })
    };
    match row.kind.as_str() {
        "assistant" => match serde_json::from_str::<Vec<ContentBlock>>(&row.content) {
            Ok(content) => Ok(Some(Event::Append(Message {
                role: Role::Assistant,
                content,
                provider_fields: provider_fields(),
            }))),
            Err(_) => {
                // Deliberately softer than the `tool_results` and `user_blocks` arms below, which
                // drop an unparseable row. Corruption here costs the turn's `tool_use` blocks, and
                // dropping the row entirely would take the assistant's prose with them. Keeping the
                // raw string as text leaves the transcript readable and the turn boundary intact.
                Ok(Some(Event::Append(Message::assistant_text(&row.content))))
            }
        },
        "tool_results" => match serde_json::from_str::<Vec<ContentBlock>>(&row.content) {
            Ok(content) => Ok(Some(Event::Append(Message {
                role: Role::User,
                content,
                provider_fields: provider_fields(),
            }))),
            Err(error) => Err(error),
        },
        kind if kind == USER_BLOCKS_KIND => {
            match serde_json::from_str::<Vec<ContentBlock>>(&row.content) {
                Ok(content) => Ok(Some(Event::Append(Message {
                    role: Role::User,
                    content,
                    provider_fields: provider_fields(),
                }))),
                Err(error) => Err(error),
            }
        }
        kind if kind == COMPACT_BOUNDARY_KIND
            || kind == REPAIR_KIND
            || kind == REDACT_KIND
            || kind == UNSIGN_KIND
            || kind == COMPACTION_FAILED_KIND =>
        {
            let event: Event = serde_json::from_str(&row.content)?;
            Ok(Some(event))
        }
        _ => Ok(None),
    }
}
/// Which rows of a session's log a read takes.
#[derive(Debug, Clone, Copy)]
pub(super) enum RowRange {
    /// Every row: the readers that replay the conversation, or carry the log whole.
    All,
    /// Every row but the copies a compaction kept: the readers that show history, which say a
    /// kept turn once, where it was first said.
    History,
    /// The last `compact_boundary` row and everything after it, or every row when there is none:
    /// the rows that produce the model's view. See [`Store::load_view_events`].
    FromLastBoundary,
}

/// The `WHERE` clause that starts a read at the session's last boundary row. `?1` is the session
/// id and `?2` is [`COMPACT_BOUNDARY_KIND`]; `MAX(id)` walks the session's index backward and
/// stops at the first boundary it meets, so the lookup costs the rows since it, not the log.
const VIEW_FLOOR_SQL: &str =
    "AND id >= COALESCE((SELECT MAX(id) FROM messages WHERE session_id = ?1 AND kind = ?2), 0)";

/// How old a row of `messages m` is, for the turn sweep and the check that decides whether one
/// could take anything: its turn's end, its turn's start for a turn no process closed, or its own
/// stamp for a row no turn names, which is how an older boundary, a repair, or any other row
/// outside a recorded turn is dated.
const ROW_AGE_SQL: &str = "COALESCE((SELECT COALESCE(t.ended_at, t.started_at) FROM turns t WHERE \
                           t.id = m.turn_id), m.created_at)";

/// The refusal of a write that was to carry the inbox items `ids`, taken back since its writer
/// read them ([`super::inbox::taken_back_among`]).
fn taken_back(ids: Vec<String>) -> MekaError {
    MekaError::InboxItemsWithdrawn {
        items: ids
            .iter()
            .filter_map(|id| Uuid::parse_str(id).ok())
            .collect(),
    }
}

fn stored_row_with_id(row: &rusqlite::Row<'_>) -> rusqlite::Result<(i64, StoredMessage)> {
    Ok((row.get(0)?, StoredMessage {
        kind: row.get(1)?,
        content: row.get(2)?,
        created_at: row.get(3)?,
        turn_id: row.get(4)?,
        copy_of: row.get(5)?,
        said_turn_id: row.get(6)?,
        said_at: row.get(7)?,
        reply: row.get(8)?,
        provider_fields: row.get(9)?,
    }))
}

/// What a session's record says it has run and spent, for a query over `sessions s`: its turn
/// rows counted and summed, the turns `GET /turns` lists, so the record and the listing never
/// disagree. The screen's own counters, which a sub-agent's spend and a turn that never finished
/// also reach, are its `/status` and nobody else's. Read by [`spent_from_row`].
const SPENT_COLUMNS: &str = "(SELECT COUNT(*) FROM turns t WHERE t.session_id = s.id), \
     (SELECT COALESCE(SUM(t.input_tokens), 0) FROM turns t WHERE t.session_id = s.id), \
     (SELECT COALESCE(SUM(t.output_tokens), 0) FROM turns t WHERE t.session_id = s.id), \
     (SELECT COALESCE(SUM(t.cache_creation_input_tokens), 0) FROM turns t \
      WHERE t.session_id = s.id), \
     (SELECT COALESCE(SUM(t.cache_read_input_tokens), 0) FROM turns t \
      WHERE t.session_id = s.id)";

/// The session's turn count and what its turns spent, from the five [`SPENT_COLUMNS`] at
/// `offset`.
fn spent_from_row(
    row: &rusqlite::Row<'_>,
    offset: usize,
) -> rusqlite::Result<(u64, meka_base::turn::TurnUsage)> {
    let count = |index: usize| -> rusqlite::Result<u64> {
        Ok(row.get::<_, i64>(offset + index)?.max(0) as u64)
    };
    Ok((count(0)?, meka_base::turn::TurnUsage {
        input_tokens: count(1)?,
        output_tokens: count(2)?,
        cache_creation_input_tokens: count(3)?,
        cache_read_input_tokens: count(4)?,
    }))
}

/// The ids of the rows this build could not read and has said so about; see
/// [`warn_once_about_row`].
pub(crate) type WarnedRows = std::sync::Mutex<std::collections::HashSet<i64>>;

/// Say that row `id` could not be read, once: a resume's hydration and the screen's page read
/// meet the same rows, and a second warning for one tells the user nothing new. Whether this was
/// the first time.
fn warn_once_about_row(
    warned: &WarnedRows,
    id: i64,
    kind: &str,
    error: Option<&serde_json::Error>,
) -> bool {
    if !meka_base::sync::lock(warned).insert(id) {
        return false;
    }
    match error {
        Some(error) => {
            tracing::warn!("failed to decode a session row of kind '{kind}': {error}");
        }
        None => tracing::warn!("dropping a session row with unknown kind '{kind}'"),
    }
    true
}

/// Decode rows as stored into log rows in the same order, skipping with a warning any row this
/// build cannot read, as every reader of the log does.
fn decode_log_rows(stored: Vec<(i64, StoredMessage)>, warned: &WarnedRows) -> Vec<LogRow> {
    stored
        .into_iter()
        .filter_map(|(id, row)| match decode_event_from_row(&row) {
            Ok(Some(event)) => Some(LogRow {
                id,
                said: row.said(),
                turn_id: row
                    .turn_id
                    .as_deref()
                    .and_then(|id| Uuid::parse_str(id).ok()),
                reply: row.reply_record(id),
                created_at: row.created_at,
                event,
            }),
            Ok(None) => {
                warn_once_about_row(warned, id, &row.kind, None);
                None
            }
            Err(error) => {
                warn_once_about_row(warned, id, &row.kind, Some(&error));
                None
            }
        })
        .collect()
}

/// Decode rows into `(created_at, event)` pairs in the order they were stored, skipping with a
/// warning any row this build cannot read, so one bad row costs itself and not the session.
fn decode_rows(
    stored: Vec<(i64, StoredMessage)>,
    warned: &WarnedRows,
) -> Vec<(EventStamp, meka_base::conversation::Event)> {
    let mut events = Vec::with_capacity(stored.len());
    for (id, row) in stored {
        match decode_event_from_row(&row) {
            Ok(Some(event)) => events.push((
                EventStamp {
                    id,
                    said: row.said(),
                    reply: row.reply_record(id),
                    created_at: row.created_at,
                    turn_id: row.turn_id.as_deref().and_then(session_id_in),
                    copy_of: row.copy_of,
                },
                event,
            )),
            Ok(None) => {
                warn_once_about_row(warned, id, &row.kind, None);
            }
            Err(error) => {
                warn_once_about_row(warned, id, &row.kind, Some(&error));
            }
        }
    }
    events
}

/// Pagination cursor for [`Store::list_sessions`]: a page's last row in the listing's own order,
/// as base64-url JSON. The shape is opaque to clients; they only round-trip it back as
/// `next_cursor`.
#[derive(Serialize, Deserialize)]
pub(super) struct ListSessionsCursor {
    /// Whether the row was pinned, which is the group it was listed in.
    #[serde(rename = "p")]
    pub(super) pinned: bool,
    /// The time its group is ordered by: `pinned_at` for a pinned row, else `updated_at`.
    #[serde(rename = "k")]
    pub(super) key: String,
    #[serde(rename = "i")]
    pub(super) id: String,
}
/// A page's last row, in the listing's own order, as the opaque token a client hands back.
pub(super) fn encode_list_cursor(row: &SessionSummary) -> String {
    use base64::Engine;
    let (pinned, key, id) = row.listing_key();
    let payload = ListSessionsCursor {
        pinned,
        key: key.to_string(),
        id: id.to_string(),
    };
    #[allow(
        clippy::expect_used,
        reason = "`ListSessionsCursor` is two owned `String`s, which `serde_json::to_vec` cannot fail on"
    )]
    let json = serde_json::to_vec(&payload)
        .expect("ListSessionsCursor is two owned Strings; serialization cannot fail");
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(json)
}
/// The row a client's token encodes, refused when it is not one this made.
pub(super) fn decode_list_cursor(token: &str) -> Result<ListSessionsCursor> {
    use base64::Engine;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(token)
        .map_err(|error| MekaError::Usage(format!("invalid list cursor: {error}")))?;
    serde_json::from_slice(&bytes)
        .map_err(|error| MekaError::Usage(format!("invalid list cursor: {error}")))
}
/// Encode an additional-root list for the `additional_workspace_directories_json` column. `None`
/// for the empty case keeps "no extra roots" as NULL, so the column has one representation for one
/// meaning rather than NULL and `[]` both appearing.
pub(super) fn encode_additional_roots(roots: &[PathBuf]) -> Result<Option<String>> {
    if roots.is_empty() {
        return Ok(None);
    }
    serde_json::to_string(roots)
        .map(Some)
        .map_err(|error| MekaError::Database(format!("failed to encode additional roots: {error}")))
}
/// Decode the persisted `additional_workspace_directories_json` column into workspace roots.
///
/// NULL (every session that never carried extra roots) and unparseable JSON both yield an empty
/// list. Failing soft is right here: a session whose root list can't be read is still perfectly
/// usable as a single-root session, and refusing to load it would be a far worse outcome than
/// silently narrowing its search scope.
pub(super) fn decode_additional_roots(json: Option<&str>) -> Vec<PathBuf> {
    match json.map(serde_json::from_str::<Vec<PathBuf>>) {
        Some(Ok(roots)) => roots,
        // A column Meka wrote is JSON; one that is not was hand-edited or damaged, and the
        // session runs with no extra roots rather than not at all. Said, since a root that
        // silently stopped applying is a fence a user believes is there.
        Some(Err(error)) => {
            tracing::warn!("ignoring an unreadable additional_roots column: {error}");
            Vec::new()
        }
        None => Vec::new(),
    }
}

/// A session id as a column holds it, or `None` with a warning for one that is not an id: every
/// id Meka writes parses, so a row that does not was hand-edited or damaged, and a reader that
/// dropped it silently would list a tree short a member with nothing said.
pub(super) fn session_id_in(raw: &str) -> Option<Uuid> {
    match Uuid::parse_str(raw) {
        Ok(id) => Some(id),
        Err(error) => {
            tracing::warn!("ignoring a session id that does not parse ('{raw}'): {error}");
            None
        }
    }
}
impl Store {
    /// The key under which a sub-agent's spawn terms record the profile the spawn call chose. The
    /// spec is the sub-agent tool's document and the store never reads it, except to move this
    /// one name when the profile is renamed; a test beside the spec pins the key to this.
    pub(crate) const SUBAGENT_SPEC_PROFILE_KEY: &'static str = "profile";

    /// Create a new session, optionally recording its working directory. `cwd` is persisted as an
    /// absolute path string; pass `None` only for code paths that genuinely have no cwd context.
    ///
    /// Leaves the row unlocked, so a sweep can reach it before anyone claims it. Every host that
    /// creates a session a turn will run against wants [`Self::create_session_locked`] instead;
    /// this one is reached from tests.
    #[cfg(any(test, feature = "testing"))]
    pub async fn create_session(
        &self,
        cwd: Option<std::path::PathBuf>,
        profile: impl Into<String>,
    ) -> Result<Uuid> {
        self.create_session_with_metadata(
            cwd,
            meka_base::permission::Permission::Read.to_string(),
            false,
            None,
            None,
            profile,
            String::new(),
        )
        .await
    }

    /// [`Self::create_session`] for a session on a project.
    #[cfg(any(test, feature = "testing"))]
    pub async fn create_session_in_project_for_test(
        &self,
        cwd: Option<std::path::PathBuf>,
        profile: impl Into<String>,
        project: impl Into<String>,
    ) -> Result<Uuid> {
        self.create_session_with_metadata(
            cwd,
            meka_base::permission::Permission::Read.to_string(),
            false,
            None,
            None,
            profile,
            project.into(),
        )
        .await
    }

    /// Like [`Self::create_session`] but also persists the HTTP API's per-session metadata
    /// (`permission` level, `capabilities_json` blob, and `token_id` fingerprint). The screen
    /// and ACP paths derive permission from process config and don't have a bearer token.
    ///
    /// No production caller: every host that creates a session goes through
    /// [`Self::create_session_locked`], which takes the lock before the row exists. This and
    /// [`Self::create_session`] are the unlocked doors, reached from tests and from callers that
    /// genuinely want a row nobody is holding.
    #[cfg(any(test, feature = "testing"))]
    #[allow(
        clippy::too_many_arguments,
        reason = "one parameter per column the doors decide, as `insert_session_row` takes them"
    )]
    pub(crate) async fn create_session_with_metadata(
        &self,
        cwd: Option<std::path::PathBuf>,
        permission: String,
        approvals: bool,
        capabilities_json: Option<String>,
        token_id: Option<String>,
        profile: impl Into<String>,
        project: String,
    ) -> Result<Uuid> {
        self.insert_session_row(
            Uuid::new_v4(),
            cwd,
            permission,
            approvals,
            capabilities_json,
            token_id,
            profile.into(),
            project,
        )
        .await
    }

    /// Create a session and take its lock, in that order: the lock **before** the row. Answers the
    /// new session's id with its lock.
    ///
    /// The ordering is the entire point. Committing the row first leaves a window (microseconds
    /// wide, but real) in which the session is visible to `SELECT id FROM sessions` and held by
    /// nobody. [`Self::delete_all_sessions`] enumerates at delete time, so it lands inside that
    /// window, takes the lock legitimately, and cascades the conversation away underneath the
    /// process creating it: the turn ends `FOREIGN KEY constraint failed` with the user's prompt
    /// gone. A targeted `meka session remove <id>` cannot, because its id list is gathered before
    /// the creator exists, which is what identifies the window as belonging to creation rather
    /// than to deletion.
    ///
    /// Locking first closes it with nothing left over: a sweeper either cannot see the row yet, or
    /// sees it and finds the lock held. A lock file whose row never lands is swept by
    /// [`Self::prune_orphan_lock_files`] like any other orphan.
    ///
    /// An `Err` in the second half means the claim could not be *made* (an unwritable lock
    /// directory, descriptors exhausted) and never that somebody else holds it, because no other
    /// process can know this id yet. It is returned rather than logged-and-dropped so a caller that
    /// refuses can report the reason it actually hit. Callers differ on what it is worth: a host
    /// that must be alone refuses, and the agent's own path warns and runs the turn regardless
    /// rather than breaking installations that work today.
    ///
    /// `claimed` is told the id once its lock is taken, ahead of the row's write: a caller that
    /// must be found by the id from the moment a reader can see the row registers it there, since
    /// the row is readable before this answers. It is told for a row that then fails to land too.
    #[allow(
        clippy::too_many_arguments,
        reason = "one parameter per column the doors decide, as `insert_session_row` takes them"
    )]
    pub async fn create_session_locked(
        &self,
        cwd: Option<std::path::PathBuf>,
        permission: String,
        approvals: bool,
        capabilities_json: Option<String>,
        token_id: Option<String>,
        profile: impl Into<String>,
        // The project the session opens on, empty for none: what the host or the run selected,
        // recorded with the row so every later process reads the same answer.
        project: String,
        claimed: impl FnOnce(Uuid),
    ) -> Result<(Uuid, std::result::Result<FileLock, MekaError>)> {
        let session_id = Uuid::new_v4();
        let lock = self.claim_a_fresh_id(session_id);
        claimed(session_id);
        // A failed insert leaves the claim's file in place here, unlike the two sibling doors that
        // call `discard_unused_claim`: `a_session_is_locked_before_its_row_is_written` reads that
        // leftover as its proof that the lock came first, and the sweep at `open()` collects it.
        let created = self
            .insert_session_row(
                session_id,
                cwd,
                permission,
                approvals,
                capabilities_json,
                token_id,
                profile.into(),
                project,
            )
            .await?;
        Ok((created, lock))
    }

    /// Drop a claim on an id that has no row, file included.
    ///
    /// Nothing is written under it, so the file the claim created is garbage the moment it exists.
    /// Left behind it accumulates once per failed insert or per lookup of an id a client can name,
    /// and the sweep that would collect it runs only at `open()` and after a delete. Nothing else
    /// can be holding it: the id is a fresh v4, or one this process has just locked itself. One
    /// definition for the doors that mint an id ahead of its row, and for the ones that lock an id
    /// and then find no row behind it.
    fn discard_unused_claim(&self, lock: std::result::Result<FileLock, MekaError>, id: Uuid) {
        drop(lock);
        let path = self.lock_dir.join(format!("{id}.lock"));
        // A file already gone is the outcome wanted: a sweep between the drop and here took it.
        if let Err(error) = std::fs::remove_file(&path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!("failed to remove '{path}': {error}", path = path.display());
        }
    }

    /// How many sessions run on one profile.
    ///
    /// For `meka profile remove`, which otherwise strands them silently: the refusal only arrives
    /// when the user next resumes one, which can be long after the removal and somewhere else.
    pub async fn count_sessions_on_profile(&self, profile: &str) -> Result<u64> {
        let profile = profile.to_string();
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                // Root sessions only, matching what `meka session list` shows and what the
                // warning's own advice can act on. A sub-agent row copies its parent's binding,
                // so counting children would report a number many times what the user can see,
                // about rows that `meka -r <id> --profile <name>` is not for.
                //
                // [`spawned_session_sql`], so "root" means here what it means in that listing.
                // An imported sub-agent has no parent link, so keying on the link alone would
                // count a row the user cannot see and cannot repin, in the one place whose whole
                // job is to state a number the user is about to act on.
                connection.query_row(
                    &format!(
                        "SELECT COUNT(*) FROM sessions
                         WHERE profile = ?1 AND NOT {} AND {}",
                        spawned_session_sql(""),
                        whole_session_sql("")
                    ),
                    rusqlite::params![profile],
                    |row| row.get::<_, i64>(0),
                )
            })
            .await
            .map(|count| count.max(0) as u64)
            .map_err(|error| {
                MekaError::Database(format!("failed to count sessions on a profile: {error}"))
            })
    }

    /// Move every session on `profile` to `new_profile`, the pinned spawn terms of a sub-agent
    /// included, and answer what moved: the ids of the rows, so a host can announce each as its
    /// row now reads, and of the pinned terms, so an undo puts back exactly these.
    ///
    /// One transaction, because a follow-up runs a pinned worker on its row while `session show`
    /// and an export read the spec: rows moved without specs would show a worker pinned to a
    /// name nothing is configured under.
    pub async fn rename_profile(&self, profile: &str, new_profile: &str) -> Result<ProfileMove> {
        let profile = profile.to_string();
        let new_profile = new_profile.to_string();
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                let transaction = connection.transaction()?;
                let sessions = ids_returned(
                    &transaction,
                    "UPDATE sessions SET profile = ?2 WHERE profile = ?1 RETURNING id",
                    rusqlite::params![profile, new_profile],
                )?;
                // `json_valid` first: `json_extract` raises on a spec that is not JSON, which an
                // import writes verbatim from its archive, and one such row must not block every
                // rename. It is left as it is, like any spec the rename has no name to move.
                let pins = ids_returned(
                    &transaction,
                    &format!(
                        "UPDATE sessions
                         SET subagent_spec_json = json_set(subagent_spec_json, '$.{key}', ?2)
                         WHERE json_valid(subagent_spec_json)
                           AND json_extract(subagent_spec_json, '$.{key}') = ?1
                         RETURNING id",
                        key = Self::SUBAGENT_SPEC_PROFILE_KEY
                    ),
                    rusqlite::params![profile, new_profile],
                )?;
                transaction.commit()?;
                Ok(ProfileMove {
                    sessions,
                    pins,
                    to: new_profile,
                })
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to rename a profile: {error}")))
    }

    /// Put what `moved` moved back onto `profile`, and nothing else: a row or a pin that recorded
    /// the name the rename moved them to before it ran stays as it was, and so does one moved
    /// again since, by a `PATCH` between the rename and its undo, which is the later act.
    pub async fn undo_profile_move(&self, moved: ProfileMove, profile: &str) -> Result<()> {
        let profile = profile.to_string();
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                let transaction = connection.transaction()?;
                for id in &moved.sessions {
                    transaction.execute(
                        "UPDATE sessions SET profile = ?2 WHERE id = ?1 AND profile = ?3",
                        rusqlite::params![id.to_string(), profile, moved.to],
                    )?;
                }
                for id in &moved.pins {
                    transaction.execute(
                        &format!(
                            "UPDATE sessions
                             SET subagent_spec_json = json_set(subagent_spec_json, '$.{key}', ?2)
                             WHERE id = ?1 AND json_valid(subagent_spec_json)
                               AND json_extract(subagent_spec_json, '$.{key}') = ?3",
                            key = Self::SUBAGENT_SPEC_PROFILE_KEY
                        ),
                        rusqlite::params![id.to_string(), profile, moved.to],
                    )?;
                }
                transaction.commit()
            })
            .await
            .map_err(|error| {
                MekaError::Database(format!("failed to put a renamed profile back: {error}"))
            })
    }

    /// What runs on the name `profile`, which a rename onto it would move to another profile: the
    /// root sessions that record it, each running on its row, and the roots of the trees holding
    /// a sub-agent pinned to it. A sub-agent that follows its parent runs on the parent's profile
    /// whatever its row records, so its row is not counted. A copy a fork or an import is still
    /// writing counts: it runs on its row once whole.
    pub async fn sessions_run_on_profile_name(&self, profile: &str) -> Result<RunOnName> {
        let profile = profile.to_string();
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                let roots: i64 = connection.query_row(
                    &format!(
                        "SELECT COUNT(*) FROM sessions WHERE profile = ?1 AND NOT {}",
                        spawned_session_sql("")
                    ),
                    rusqlite::params![profile],
                    |row| row.get(0),
                )?;
                let mut statement = connection.prepare(&format!(
                    "WITH RECURSIVE up(id, parent) AS (
                         SELECT id, parent_session_id FROM sessions
                         WHERE json_valid(subagent_spec_json)
                           AND json_extract(subagent_spec_json, '$.{key}') = ?1
                         UNION
                         SELECT sessions.id, sessions.parent_session_id
                         FROM sessions JOIN up ON sessions.id = up.parent
                     )
                     SELECT DISTINCT id FROM up WHERE parent IS NULL ORDER BY id",
                    key = Self::SUBAGENT_SPEC_PROFILE_KEY
                ))?;
                let pinned_under = statement
                    .query_map(rusqlite::params![profile], |row| {
                        let id: String = row.get(0)?;
                        Uuid::parse_str(&id).map_err(|error| {
                            rusqlite::Error::InvalidParameterName(error.to_string())
                        })
                    })?
                    .collect::<rusqlite::Result<Vec<Uuid>>>()?;
                Ok(RunOnName {
                    roots: roots.max(0) as u64,
                    pinned_under,
                })
            })
            .await
            .map_err(|error| {
                MekaError::Database(format!(
                    "failed to read the sessions run on a profile: {error}"
                ))
            })
    }

    /// What this session runs on, as recorded on its row.
    ///
    /// `None` means the session is gone. Every other answer is a profile name that resolved when it
    /// was written: every door that mints a session resolves one first and refuses without it, so
    /// there is no such thing as a session this Meka created with none. The empty string is still
    /// reachable, on a carried-forward row the migration could resolve no profile for, and needs no
    /// branch here: like a name that has since left `config.toml`, it is refused by
    /// `meka_provider::ProviderRegistry::settings`, by name.
    pub async fn recorded_profile(&self, session_id: Uuid) -> Result<Option<String>> {
        let id = session_id.to_string();
        self.connection
            .call(move |connection| {
                connection
                    .query_row("SELECT profile FROM sessions WHERE id = ?1", [&id], |row| {
                        row.get::<_, String>(0)
                    })
                    .optional()
            })
            .await
            .map_err(|error| {
                MekaError::Database(format!("failed to read the session's profile: {error}"))
            })
    }

    /// The project a session's row records, empty for none; `None` means the session is gone.
    /// A name the store no longer has is refused where the session next runs, with the remedy, as
    /// a profile that left the file is.
    pub async fn recorded_project(&self, session_id: Uuid) -> Result<Option<String>> {
        let id = session_id.to_string();
        self.connection
            .call(move |connection| {
                connection
                    .query_row("SELECT project FROM sessions WHERE id = ?1", [&id], |row| {
                        row.get::<_, String>(0)
                    })
                    .optional()
            })
            .await
            .map_err(|error| {
                MekaError::Database(format!("failed to read the session's project: {error}"))
            })
    }

    /// Take the lock on an id that is about to become a row.
    ///
    /// The ordering rule in one place, because four doors mint a session and each has to keep it.
    /// Committed and then claimed, a row is visible to `SELECT id FROM sessions` and held by
    /// nobody, which a concurrent [`Self::delete_all_sessions`] enumerates, locks and cascades
    /// away underneath its creator.
    ///
    /// The `Err` is carried rather than logged and dropped so a caller that refuses can name the
    /// reason it hit. It never means "somebody else holds it": no other process can know this id.
    pub(super) fn claim_a_fresh_id(
        &self,
        session_id: Uuid,
    ) -> std::result::Result<FileLock, MekaError> {
        self.lock_session(session_id).inspect_err(|error| {
            tracing::warn!(
                "failed to lock session {session_id} as it was created: {error}; another Meka process could \
                 attach to it or sweep it mid-turn"
            );
        })
    }

    /// The row half of session creation, shared by the locked and unlocked doors so the columns
    /// are written in one place, and so is the refusal of a project the store does not have,
    /// [`Store::require_project`]'s own, asked in the write's transaction.
    ///
    /// One parameter per column the doors decide, in column order; a struct here would carry the
    /// same eight names one step upstream and add nothing but a second place to keep them in order.
    /// The level is a `String` and not an `Option`: every door writes one, so the scheduler can
    /// read the row alone, and the type is what keeps the next door from forgetting.
    #[allow(
        clippy::too_many_arguments,
        reason = "one parameter per column the doors decide; a struct would carry the same names one step upstream"
    )]
    pub(super) async fn insert_session_row(
        &self,
        session_id: Uuid,
        cwd: Option<std::path::PathBuf>,
        permission: String,
        approvals: bool,
        capabilities_json: Option<String>,
        token_id: Option<String>,
        profile: String,
        project: String,
    ) -> Result<Uuid> {
        let created_at = self.clock.now().to_rfc3339();
        let cwd_string = cwd.map(|path| path.display().to_string());

        let created_at_for_db = created_at.clone();
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                // Immediate, so no removal lands between the question below and the row: the door
                // that took the name asked before this write, and a row naming a project the store
                // lacks is a session that refuses to open.
                let transaction = connection
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                if !project.is_empty()
                    && let Some(refusal) = super::projects::unknown_project(&transaction, &project)?
                {
                    return Ok(Decided::Refused(refusal));
                }
                transaction.execute(
                    "INSERT INTO sessions (id, created_at, updated_at, working_directory, permission, approvals, \
                     capabilities_json, token_id, profile, project)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                    rusqlite::params![
                        session_id.to_string(),
                        created_at_for_db,
                        created_at_for_db,
                        cwd_string,
                        permission,
                        approvals,
                        capabilities_json,
                        token_id,
                        profile,
                        project,
                    ],
                )?;
                transaction.commit()?;
                Ok(Decided::Done(()))
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to create session: {error}")))?
            .into_result()?;

        Ok(session_id)
    }

    /// [`Self::create_child_session`] for a sub-agent of a session on no project.
    #[cfg(any(test, feature = "testing"))]
    pub async fn create_child_session_for_test(
        &self,
        parent: Uuid,
        cwd: Option<std::path::PathBuf>,
        additional_roots: Vec<PathBuf>,
        subagent_spec_json: Option<String>,
        permission: String,
        profile: String,
    ) -> Result<(Uuid, std::result::Result<FileLock, MekaError>)> {
        self.create_child_session(
            parent,
            cwd,
            additional_roots,
            subagent_spec_json,
            permission,
            profile,
            String::new(),
            |_| {},
        )
        .await
    }

    /// Create a session whose `parent_session_id` references an existing session, used by
    /// `agent_spawn` so sub-agent conversations persist as children of the parent for auditing.
    /// Cascades on parent delete (see [`Self::delete_session`]). The optional `cwd` is the parent's
    /// cwd snapshot at spawn time, or the first of the sub-agent's `writable_roots`, and
    /// `additional_roots` the rest of them: empty for a sub-agent sharing its parent's workspace.
    ///
    /// `subagent_spec_json` records the terms the sub-agent was spawned under so `agent_followup`
    /// can rebuild it from them rather than from whatever the parent looks like at follow-up
    /// time. It is written with the row rather than updated afterwards, as the roots are: a spawn
    /// that fails between the two would otherwise leave a child that can be followed up on with
    /// no recorded terms.
    ///
    /// `claimed` is told the id ahead of the row's write, as [`Self::create_session_locked`] tells
    /// it. A `project` the store does not have is [`Store::require_project`]'s refusal, asked in
    /// the write's transaction, with no row written.
    #[allow(
        clippy::too_many_arguments,
        reason = "one parameter per column the doors decide, as `insert_session_row` takes them"
    )]
    pub async fn create_child_session(
        &self,
        parent: Uuid,
        cwd: Option<std::path::PathBuf>,
        additional_roots: Vec<PathBuf>,
        subagent_spec_json: Option<String>,
        // The level the sub-agent runs at, already clamped against its parent, so the row answers
        // for a sub-agent wherever a row is read.
        permission: String,
        // The profile the sub-agent will actually be built on, which is the parent *agent's* live
        // binding and not necessarily the parent *row's*. The two differ for exactly as long as a
        // repin that could not take the runtime lock: ACP's `session/set_config_option` moves the
        // row mid-turn, `try_lock` fails, and the agent stays where it was until the next turn.
        // Selecting the column here would record the profile the sub-agent is not running on, so
        // a later `agent_followup` on that child would resolve a different account from the one
        // that did the work. Passed in for the same reason the window is: everything about a
        // sub-agent's binding comes off one cell.
        profile: String,
        // The parent agent's live project, for the same reason: the row records what the worker's
        // view is seeded from.
        project: String,
        claimed: impl FnOnce(Uuid),
    ) -> Result<(Uuid, std::result::Result<FileLock, MekaError>)> {
        let session_id = Uuid::new_v4();
        // Locked before the row, like every other door that mints one, and the exposure here is
        // not the microsecond window the others have: an unlocked sub-agent row sits claimable for
        // the whole of the sub-agent's run, which is seconds to minutes. A concurrent
        // `meka session remove --all` enumerates it, takes the lock nobody holds, and cascades it
        // away; the sub-agent's next message insert then dies on `FOREIGN KEY constraint failed`
        // with its work gone.
        let lock = self.claim_a_fresh_id(session_id);
        let now = self.clock.now().to_rfc3339();
        let cwd_string = cwd.map(|path| path.display().to_string());
        let additional_roots_json = match encode_additional_roots(&additional_roots) {
            Ok(json) => json,
            Err(error) => {
                self.discard_unused_claim(lock, session_id);
                return Err(error);
            }
        };
        claimed(session_id);

        let inserted = self
            .connection
            .call(move |connection| -> rusqlite::Result<_> {
                // Immediate, so no rename lands between the question below and the row: the
                // project is the parent agent's live one, which a rename made by another process
                // leaves behind until the parent's next turn, and a worker on a project the store
                // lacks has no tier to file a memory in.
                let transaction = connection
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                if !project.is_empty()
                    && let Some(refusal) = super::projects::unknown_project(&transaction, &project)?
                {
                    return Ok(Decided::Refused(refusal));
                }
                let rows = transaction.execute(
                    // `SELECT … FROM sessions WHERE id = ?4` rather than a plain `VALUES`,
                    // because a parent that is gone must select no row and insert nothing. The
                    // provider is not read off that row; see the parameter's note. `approvals`
                    // is read off it: a sub-agent shares its parent's switch.
                    "INSERT INTO sessions
                         (id, created_at, updated_at, parent_session_id, working_directory,
                          additional_workspace_directories_json, subagent_spec_json, permission, approvals,
                          profile, project)
                     SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, approvals, ?9, ?10
                     FROM sessions WHERE id = ?4",
                    rusqlite::params![
                        session_id.to_string(),
                        now,
                        now,
                        parent.to_string(),
                        cwd_string,
                        additional_roots_json,
                        subagent_spec_json,
                        permission,
                        profile,
                        project,
                    ],
                )?;
                transaction.commit()?;
                Ok(Decided::Done(rows > 0))
            })
            .await
            .map_err(|error| {
                MekaError::Database(format!("failed to create child session: {error}"))
            })?;
        // Refused before any row, so the claim has nothing under it, as below.
        let inserted = match inserted {
            Decided::Done(inserted) => inserted,
            Decided::Refused(refusal) => {
                self.discard_unused_claim(lock, session_id);
                return Err(refusal);
            }
        };

        // A parent that is gone selects no row, so this statement inserts nothing and succeeds.
        // Reading the count back is what keeps that an error, where a plain `VALUES` form would be
        // refused by `parent_session_id`'s foreign key: without the check a spawn would hand back
        // an id with no row behind it, a sub-agent the model is told about, holding a lock file
        // for a session that never existed, whose first `save_message` dies on the constraint
        // instead. [`Self::fork_session_into`] reads its own count for the same reason.
        if !inserted {
            self.discard_unused_claim(lock, session_id);
            return Err(MekaError::Database(format!(
                "cannot spawn a sub-agent of session {parent}: it no longer exists"
            )));
        }

        Ok((session_id, lock))
    }

    /// Whether a row is a sub-agent's conversation, and its parent when the link survived.
    ///
    /// The one answer to that question for every caller that needs it in Rust;
    /// [`spawned_session_sql`] is the same rule for the callers that need it in a `WHERE` clause.
    /// `Ok(None)` means a root session, and also means "no such row", which every caller here
    /// already answers for separately.
    ///
    /// **Both columns, because either alone is wrong.** A sub-agent normally carries a parent link
    /// and a spec together, but `session export` on a sub-agent alone emits a `parent_id` pointing
    /// outside the archive, and `import_sessions` resolves that to `NULL` while copying
    /// `subagent_spec_json` faithfully: a real row that is a sub-agent's conversation with no
    /// parent in this store. `meka_runtime::assembly::refuse_a_spawned_session` reads it that way
    /// and refuses it, so every rule *around* that refusal has to agree, or a bare `meka -r`
    /// selects an orphan it cannot then drive, `session import` prints a `meka -r <id>` that is
    /// already illegal, and `POST /v1/schedules` accepts a schedule that fails on every fire.
    pub async fn spawn_terms(&self, session_id: Uuid) -> Result<Option<SpawnTerms>> {
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                connection
                    .query_row(
                        "SELECT parent_session_id, subagent_spec_json FROM sessions WHERE id = ?1",
                        rusqlite::params![session_id.to_string()],
                        |row| {
                            Ok((
                                row.get::<_, Option<String>>(0)?,
                                row.get::<_, Option<String>>(1)?,
                            ))
                        },
                    )
                    .optional()
            })
            .await
            .map_err(|error| {
                MekaError::Database(format!("failed to read session spawn terms: {error}"))
            })
            .map(|row| {
                let (parent, spec) = row?;
                if !is_spawned(parent.is_some(), spec.is_some()) {
                    return None;
                }
                Some(SpawnTerms {
                    parent: parent.as_deref().and_then(session_id_in),
                })
            })
    }

    /// The recorded spawn terms for a sub-agent session, or `None` for a root session.
    pub async fn load_subagent_spec(&self, session_id: Uuid) -> Result<Option<String>> {
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                connection
                    .query_row(
                        "SELECT subagent_spec_json FROM sessions WHERE id = ?1",
                        rusqlite::params![session_id.to_string()],
                        |row| row.get::<_, Option<String>>(0),
                    )
                    .optional()
                    .map(Option::flatten)
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to load sub-agent spec: {error}")))
    }

    /// Copy `source`'s conversation into a new session and return the copy's id with its lock, or
    /// `Ok(None)` when `source` doesn't exist (callers map that to their own not-found shape). The
    /// copy is listed by nothing until it is whole, and a failure takes back what it wrote; see
    /// [`Self::fork_session_into`].
    ///
    /// What travels: the event log verbatim (per-event timestamps included), `scratchpad_entries`,
    /// `permission`, `capabilities_json`, the cumulative stats, and `cwd` / `additional_roots`
    /// unless [`ForkOverrides`] replaces them.
    ///
    /// What deliberately does not:
    ///
    /// - **`created_at` / `updated_at`**, both stamped to now. Retention GC deletes by `updated_at`
    ///   at every agent startup, so inheriting the source's would let a fork of an old session be
    ///   swept before its first turn.
    /// - **Sub-agent children.** A child links to its parent only through `parent_session_id`,
    ///   while the sub-agent's *result* already sits in the parent's own event log as a tool
    ///   result, so the copy is self-contained without them. This is the intended divergence from
    ///   [`Self::import_sessions`], which copies the tree because an archive should restore whole.
    ///
    /// **`parent_session_id` and `subagent_spec_json` travel.** Written NULL, a fork of a sub-agent
    /// would be a *drivable* copy of a sub-agent's whole conversation carrying no spawn terms: no
    /// `[subagents]` denials, no memory or instruction grants, and the host's permission level
    /// rather than the sub-agent's. Carrying both columns is what makes "a session's row says
    /// whether something spawned it" survive a copy, which is the property
    /// `meka_runtime::assembly::refuse_a_spawned_session` rests on. A fork of a sub-agent is a
    /// sibling under the same parent, continued the same way: through `agent_followup`.
    ///
    /// Copied in SQL rather than through the export/import structs, which silently drop any column
    /// they do not model. The column list in [`Self::fork_session_into`] lives next to the schema,
    /// and `fork_copies_every_session_column` fails when a new column appears without a decision
    /// about it.
    ///
    /// **The source stands still and the copy is locked before it exists.** Two locks, one on each
    /// side of the copy. The source's, unless `source_lock` says the caller holds it: a turn
    /// persists its prompt before the provider answers, so a copy taken from a source another
    /// process is writing ends on a user message nothing answered, and restores as an unusable
    /// session; that is refused as [`MekaError::SessionLocked`]. The copy's, taken before its row
    /// lands: committing first and locking after is the same commit-then-claim window
    /// [`Self::create_session_locked`] closes, in the same width, where a concurrent
    /// `meka session remove --all` enumerates the copy, takes the lock nobody holds, and deletes
    /// it, after which the fork locks the vanished id successfully and its next turn dies on a
    /// foreign-key violation. Under ACP it is quieter still: `load_events` returns empty and the
    /// editor is handed a silently blank fork.
    ///
    /// The one fork door. Every host reaches it: `meka session fork` and the screen's `/fork`,
    /// `POST /v1/sessions/{id}/fork` and ACP's `session/fork`.
    ///
    /// `Ok(None)` means the source is gone; both claims are released *and* their files removed,
    /// since nothing was written for them to protect and an unknown id is client-reachable.
    ///
    /// `claimed` is told the copy's id once its lock is taken, ahead of its rows, as
    /// [`Self::create_session_locked`] tells a new session's: a caller that must be found by the
    /// id from the moment a reader can list the copy registers it there. It is told for a copy
    /// that then fails to land too.
    pub async fn fork_session_locked(
        &self,
        source: Uuid,
        overrides: ForkOverrides,
        source_lock: SourceLock,
        claimed: impl FnOnce(Uuid),
    ) -> Result<Option<(Uuid, std::result::Result<FileLock, MekaError>)>> {
        // First, so a refusal costs no claim on a copy that will not be made.
        let (_queued, source_held) = match source_lock {
            SourceLock::Probe => {
                let ProbedSource { queued, lock } = self.probe_fork_source(source).await?;
                (Some(queued), Some(lock))
            }
            SourceLock::Probed(ProbedSource { queued, lock }) => (Some(queued), Some(lock)),
            SourceLock::HeldByCaller => (None, None),
        };
        let new_id = Uuid::new_v4();
        let lock = self.claim_a_fresh_id(new_id);
        claimed(new_id);
        let created = match self.fork_session_into(new_id, source, overrides).await {
            Ok(Some(created)) => created,
            Ok(None) => {
                self.discard_unused_claim(lock, new_id);
                if let Some(source_held) = source_held {
                    self.discard_unused_claim(Ok(source_held), source);
                }
                return Ok(None);
            }
            Err(error) => {
                // A copy that failed has taken back what it wrote, so its claim goes, file
                // included, or every failed copy leaves a file per attempt; one whose taking back
                // failed is unlisted, and the startup sweep locks it afresh to delete it. The
                // source's is only released: its row is still there, and its file is the one
                // every other process locks it by, so unlinking it could leave two holders on two
                // inodes.
                self.discard_unused_claim(lock, new_id);
                drop(source_held);
                return Err(error);
            }
        };
        // The copy has committed, so the source is free to move again.
        drop(source_held);
        Ok(Some((created, lock)))
    }

    /// Hold a fork's source still: queue behind this process's sibling forks, whose flock would
    /// otherwise read as another process's (see `Store::probed_forks`), then take the source's
    /// lock, refused as [`MekaError::SessionLocked`] while another process holds it. For a door
    /// that reads the source before the copy, so what it read is what the copy takes; the copy
    /// releases it once it has committed.
    pub(crate) async fn probe_fork_source(&self, source: Uuid) -> Result<ProbedSource> {
        let queued = Arc::clone(&self.probed_forks).lock_owned().await;
        let lock = self.lock_session(source)?;
        Ok(ProbedSource { queued, lock })
    }

    /// [`Self::fork_session_locked`] with the copy's lock dropped, for tests about the copy rather
    /// than the locks.
    #[cfg(test)]
    pub(super) async fn fork_session_for_test(
        &self,
        source: Uuid,
        overrides: ForkOverrides,
    ) -> Result<Option<Uuid>> {
        Ok(self
            .fork_session_locked(source, overrides, SourceLock::Probe, |_| {})
            .await?
            .map(|(created, _lock)| created))
    }

    /// The copy itself, on an id the caller has already minted (and may already have locked).
    pub(super) async fn fork_session_into(
        &self,
        new_id: Uuid,
        source: Uuid,
        overrides: ForkOverrides,
    ) -> Result<Option<Uuid>> {
        let created_at = self.clock.now().to_rfc3339();
        let cwd_override = overrides.cwd.map(|path| path.display().to_string());
        // A flag rather than a nested `Option`: "inherit" and "override with no roots" both encode
        // to SQL NULL, so `COALESCE` alone can't tell them apart and would resurrect the source's
        // roots when a caller explicitly asked for none.
        let (override_roots, roots_override) = match overrides.additional_roots {
            Some(roots) => (true, encode_additional_roots(&roots)?),
            None => (false, None),
        };

        let created_at_for_db = created_at.clone();
        // The row first, marked unfinished, with the turns under fresh ids and the scratchpad
        // entries: one short transaction. Nothing lists the copy until the last transaction marks
        // it whole, and its lock, which the caller holds, refuses anyone who names it meanwhile.
        //
        // The messages follow in short transactions, so another process's write waits for one of
        // them rather than for the whole copy, which on a long session runs past its busy timeout.
        // No turn adds to the source in between, since every fork door holds its lock, and the copy
        // is bounded by the last row it held when the row was copied. The turn sweep takes no lock
        // and may take rows below the source's view meanwhile; the copy then lacks them, as a fork
        // made after that sweep would, except a kept turn whose row a chunk had copied before the
        // sweep released its copy, which the fork then shows twice.
        //
        // Guarded from before the first write: a future dropped while it is in flight leaves a row
        // that commits all the same.
        let unfinished = UnfinishedCopies::new(self.clone(), vec![new_id]);
        let started = self
            .connection
            .call(move |connection| -> rusqlite::Result<Option<(TurnIds, i64)>> {
                let transaction = connection.transaction()?;
                let source_id = source.to_string();
                let new_id_string = new_id.to_string();
                let rows = transaction.execute(
                    "INSERT INTO sessions (
                         id, created_at, updated_at, parent_session_id, subagent_spec_json,
                         working_directory, permission, approvals,
                         capabilities_json, token_id, additional_workspace_directories_json, profile,
                         project, turns,
                         input_tokens, output_tokens,
                         cache_creation_input_tokens, cache_read_input_tokens,
                         redactions, redacted_images, redacted_bytes,
                         prompt_index, turn_index, tools_used,
                         context_tokens, title, incomplete
                     )
                     SELECT ?1, ?2, ?2, parent_session_id, subagent_spec_json,
                            COALESCE(?3, working_directory), permission, approvals,
                            capabilities_json, ?4,
                            CASE WHEN ?5 THEN ?6 ELSE additional_workspace_directories_json END, profile,
                            project, turns,
                            input_tokens, output_tokens,
                            cache_creation_input_tokens, cache_read_input_tokens,
                            redactions, redacted_images, redacted_bytes,
                            prompt_index, turn_index, tools_used,
                            context_tokens, title, 1
                     FROM sessions WHERE id = ?7",
                    rusqlite::params![
                        new_id_string,
                        created_at_for_db,
                        cwd_override,
                        overrides.token_id,
                        override_roots,
                        roots_override,
                        source_id,
                    ],
                )?;
                if rows == 0 {
                    // No source row: nothing was inserted, so the rollback is a formality.
                    transaction.rollback()?;
                    return Ok(None);
                }

                // The turns travel under fresh ids, since a turn belongs to one session, and each
                // copied message keeps naming the turn that added it.
                let mut turn_ids: std::collections::HashMap<String, String> =
                    std::collections::HashMap::new();
                {
                    let source_turns: Vec<String> = transaction
                        .prepare("SELECT id FROM turns WHERE session_id = ?1")?
                        .query_map(rusqlite::params![source_id], |row| row.get(0))?
                        .collect::<rusqlite::Result<_>>()?;
                    for old in source_turns {
                        let new = Uuid::new_v4().to_string();
                        transaction.execute(
                            "INSERT INTO turns (id, session_id, source, started_at, ended_at, \
                             status, stop_reason, error_type, detail, input_tokens, \
                             output_tokens, cache_creation_input_tokens, \
                             cache_read_input_tokens, cancel_reason, profile, permission, refusal)
                             SELECT ?1, ?2, source, started_at, ended_at, status, stop_reason, \
                             error_type, detail, input_tokens, output_tokens, \
                             cache_creation_input_tokens, cache_read_input_tokens, cancel_reason, \
                             profile, permission, refusal
                             FROM turns WHERE id = ?3",
                            rusqlite::params![new, new_id_string, old],
                        )?;
                        turn_ids.insert(old, new);
                    }
                }
                transaction.execute(
                    "INSERT INTO scratchpad_entries (session_id, name, content, created_at)
                     SELECT ?1, name, content, created_at
                     FROM scratchpad_entries WHERE session_id = ?2",
                    rusqlite::params![new_id_string, source_id],
                )?;

                let ceiling: Option<i64> = transaction.query_row(
                    "SELECT MAX(id) FROM messages WHERE session_id = ?1",
                    rusqlite::params![source_id],
                    |row| row.get(0),
                )?;
                transaction.commit()?;
                Ok(Some((turn_ids, ceiling.unwrap_or(0))))
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to fork session: {error}")));
        let (turn_ids, ceiling) = match started {
            Ok(Some(started)) => started,
            // Nothing was written: the transaction rolled back.
            Ok(None) => {
                unfinished.settled();
                return Ok(None);
            }
            Err(error) => {
                unfinished.settled();
                return Err(error);
            }
        };
        let copied = match self.copy_messages(source, new_id, turn_ids, ceiling).await {
            Ok(()) => self.mark_copies_whole(vec![new_id]).await,
            Err(error) => Err(error),
        };
        let ids = unfinished.settled();
        if let Err(error) = copied {
            self.remove_unfinished_copies(ids).await;
            return Err(error);
        }
        Ok(Some(new_id))
    }

    /// Copy `source`'s messages up to row `ceiling` into `target`, [`COPY_ROWS_PER_TRANSACTION`]
    /// to a transaction, each naming the turn `turn_ids` maps its own to and a copy a compaction
    /// kept naming the new row of the one it copies.
    ///
    /// Row by row rather than one `INSERT ... SELECT`, because each copied message needs the
    /// source row's blob references under its own new id: a reference is what keeps an image from
    /// the sweep when the source is deleted, and what lets the copy read it over the API.
    async fn copy_messages(
        &self,
        source: Uuid,
        target: Uuid,
        turn_ids: TurnIds,
        ceiling: i64,
    ) -> Result<()> {
        let turn_ids = Arc::new(turn_ids);
        let mut after = 0_i64;
        // Each source row's new id, carried from one transaction to the next: a copy comes after
        // the row it copies, so that row's new id is known by the time the copy is written.
        let mut copied: std::collections::HashMap<i64, i64> = std::collections::HashMap::new();
        loop {
            let turn_ids = Arc::clone(&turn_ids);
            let (source_id, target_id) = (source.to_string(), target.to_string());
            let carried = std::mem::take(&mut copied);
            let (last, carried) = self
                .connection
                .call(move |connection| -> rusqlite::Result<_> {
                    let mut copied = carried;
                    // Immediate, since the chunk reads before it writes: a deferred one would fail
                    // at once on the upgrade if another process holds the write lock.
                    let transaction = connection
                        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                    let mut last = None;
                    {
                        let mut select = transaction.prepare(&format!(
                            "SELECT {STORED_COLUMNS} FROM messages WHERE session_id = ?1 \
                             AND id > ?2 AND id <= ?3 ORDER BY id ASC LIMIT ?4"
                        ))?;
                        let mut link = transaction.prepare(
                            "INSERT OR IGNORE INTO message_blobs (message_id, hash) \
                             SELECT ?1, hash FROM message_blobs WHERE message_id = ?2",
                        )?;
                        let rows = select.query_map(
                            rusqlite::params![
                                source_id,
                                after,
                                ceiling,
                                COPY_ROWS_PER_TRANSACTION as i64
                            ],
                            stored_row_with_id,
                        )?;
                        for row in rows {
                            let (source_message_id, row) = row?;
                            let message_id = super::search::insert_message(
                                &transaction,
                                &target_id,
                                &super::search::NewMessage {
                                    kind: &row.kind,
                                    content: &row.content,
                                    created_at: &row.created_at,
                                    turn_id: row
                                        .turn_id
                                        .and_then(|old| turn_ids.get(&old))
                                        .map(String::as_str),
                                    copy_of: row
                                        .copy_of
                                        .and_then(|original| copied.get(&original).copied()),
                                    said_turn_id: row
                                        .said_turn_id
                                        .and_then(|old| turn_ids.get(&old))
                                        .map(String::as_str),
                                    said_at: row.said_at.as_deref(),
                                    reply: row.reply.as_deref(),
                                    provider_fields: row.provider_fields.as_deref(),
                                },
                            )?;
                            link.execute(rusqlite::params![message_id, source_message_id])?;
                            copied.insert(source_message_id, message_id);
                            last = Some(source_message_id);
                        }
                    }
                    transaction.commit()?;
                    Ok((last, copied))
                })
                .await
                .map_err(|error| {
                    MekaError::Database(format!("failed to copy a session's messages: {error}"))
                })?;
            copied = carried;
            match last {
                Some(id) => after = id,
                None => return Ok(()),
            }
        }
    }

    /// Delete the copies a fork or an import left unfinished, which only a process that died
    /// partway leaves, and how many: one another process holds is spared, since that process may
    /// be writing it still.
    pub async fn delete_unfinished_copies(&self) -> Result<SessionSweep> {
        let unfinished: Vec<Uuid> = self
            .connection
            .call(|connection| -> rusqlite::Result<_> {
                // The topmost unfinished rows: an import's root, whose rows below it go with it, or
                // a fork of a sub-agent, whose parent is whole.
                connection
                    .prepare(&format!(
                        "SELECT id FROM sessions WHERE {UNFINISHED_COPY} AND (parent_session_id IS NULL \
                         OR parent_session_id NOT IN (SELECT id FROM sessions WHERE {UNFINISHED_COPY}))"
                    ))?
                    .query_map([], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<String>>>()
            })
            .await
            .map_err(|error| {
                MekaError::Database(format!("failed to list unfinished copies: {error}"))
            })?
            .iter()
            .filter_map(|id| session_id_in(id))
            .collect();
        if unfinished.is_empty() {
            return Ok(SessionSweep::default());
        }
        self.delete_the_unattached_among(&unfinished, UNFINISHED_COPY, None)
            .await
    }

    /// Write an import's events, each session's in order, [`COPY_ROWS_PER_TRANSACTION`] to a
    /// transaction. Each transaction stores the archive's blobs its rows reference along with them,
    /// since a blob nothing references is one any process's sweep may take between two, and
    /// refuses a reference neither it nor the store holds: an image no reader could ever show.
    async fn import_events(
        &self,
        events: Vec<(String, PreparedRows)>,
        archive_blobs: Vec<super::blobs::NewBlob>,
        imported_at: String,
    ) -> Result<()> {
        let mut carried: std::collections::HashMap<String, super::blobs::NewBlob> = archive_blobs
            .into_iter()
            .map(|blob| (blob.hash.clone(), blob))
            .collect();
        for (session_id, mut events) in events {
            // Each event's new row id by its position, carried from one transaction to the next
            // so a copy names the row of the event it copies, which always comes before it.
            let mut written: Vec<i64> = Vec::with_capacity(events.len());
            while !events.is_empty() {
                let chunk: PreparedRows = events
                    .drain(..events.len().min(COPY_ROWS_PER_TRANSACTION))
                    .collect();
                let blobs: Vec<super::blobs::NewBlob> = chunk
                    .iter()
                    .flat_map(|(_, prepared, ..)| prepared.references())
                    .filter_map(|hash| carried.remove(hash))
                    .collect();
                let (session_id, imported_at) = (session_id.clone(), imported_at.clone());
                let carried_ids = std::mem::take(&mut written);
                written = self
                    .connection
                    .call(move |connection| -> rusqlite::Result<_> {
                        let mut written = carried_ids;
                        // Immediate, as a fork's chunk is: one may read before it writes.
                        let transaction = connection
                            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                        super::blobs::insert_blobs(&transaction, &blobs, &imported_at)?;
                        for (created_at, prepared, turn_id, copy_of) in chunk {
                            if let Some(hash) =
                                super::blobs::missing_blob(&transaction, prepared.references())?
                            {
                                return Err(rusqlite::Error::InvalidParameterName(format!(
                                    "the archive references image blob {hash}, which it does not \
                                     carry and this store does not hold"
                                )));
                            }
                            let prepared = prepared.copy_of(
                                copy_of.and_then(|position| written.get(position).copied()),
                            );
                            written.push(insert_event(
                                &transaction,
                                &session_id,
                                &prepared,
                                &created_at,
                                turn_id.as_deref(),
                            )?);
                        }
                        transaction.commit()?;
                        Ok(written)
                    })
                    .await
                    .map_err(|error| {
                        MekaError::Database(format!("failed to import sessions: {error}"))
                    })?;
            }
        }
        Ok(())
    }

    /// Mark the copies `ids` whole, which lists them: the last transaction of a fork or an import.
    async fn mark_copies_whole(&self, ids: Vec<Uuid>) -> Result<()> {
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                let transaction = connection.transaction()?;
                for id in &ids {
                    transaction.execute("UPDATE sessions SET incomplete = 0 WHERE id = ?1", [
                        id.to_string(),
                    ])?;
                }
                transaction.commit()
            })
            .await
            .map_err(|error| {
                MekaError::Database(format!("failed to mark a copied session whole: {error}"))
            })
    }

    /// Take back the unfinished copies `ids`, rows, cascade and the blobs nothing references
    /// afterward, for a fork or an import that failed partway. Best-effort: one this cannot take
    /// stays unlisted, and the next startup's sweep takes it.
    async fn remove_unfinished_copies(&self, ids: Vec<Uuid>) {
        let removed = self
            .connection
            .call(move |connection| -> rusqlite::Result<_> {
                let transaction = connection.transaction()?;
                for id in &ids {
                    transaction.execute(
                        &format!(
                            "DELETE FROM sessions WHERE id = ?1 AND NOT {}",
                            whole_session_sql("")
                        ),
                        [id.to_string()],
                    )?;
                }
                super::blobs::sweep_unreferenced_blobs(&transaction)?;
                transaction.commit()
            })
            .await;
        if let Err(error) = removed {
            tracing::warn!(
                "failed to remove an unfinished copy; the next startup removes it: {error}"
            );
        }
    }

    /// Persist a single event from the conversation log. Events are
    /// encoded into the existing `messages(kind, content, …)` table:
    ///
    /// - `Event::Append(message)` writes one row whose kind is the message's role (`user` /
    ///   `assistant` / `tool_results`).
    /// - `Event::CompactBoundary { … }` writes one row of kind `compact_boundary` and a
    ///   JSON-serialized envelope in `content`.
    ///
    /// Answers the row's id, its position in the log.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) async fn save_event(
        &self,
        session_id: Uuid,
        event: &meka_base::conversation::Event,
        turn: Option<Uuid>,
    ) -> Result<i64> {
        self.save_event_marking_inbox(session_id, event, &[], turn)
            .await
            .map(|(position, _)| position)
    }

    /// Persist one event of the conversation log, stamping `inbox_items` as appended in the same
    /// transaction. The message carries their text, so the two facts have to land together: a
    /// stamp without the row would claim the model was shown words it never saw, and a row without
    /// the stamp would show them twice. Answers the row's id and each item it stamped.
    ///
    /// Refused as [`MekaError::InboxItemsWithdrawn`], naming them, with nothing written, when any
    /// of `inbox_items` was taken back since its caller read it: the event was built on that read,
    /// and what was taken back is not carried into the conversation. The caller writes again
    /// without them.
    pub async fn save_event_marking_inbox(
        &self,
        session_id: Uuid,
        event: &meka_base::conversation::Event,
        inbox_items: &[Uuid],
        turn: Option<Uuid>,
    ) -> Result<(i64, Vec<super::inbox::ChangedItem>)> {
        self.save_event_carrying(session_id, event, inbox_items, &[], turn)
            .await
            .map(|(position, stamped)| (position, stamped.items))
    }

    /// [`Self::save_event_marking_inbox`] for a message that also carries the report of the
    /// background tasks `outcomes`, stamping each delivered in the same transaction: an outcome is
    /// delivered by the write of the message that reports it and by nothing ahead of it, so a
    /// process that dies on either side of the write leaves the two agreeing, the report in the
    /// conversation and its task delivered, or neither. Answers the row's id and what it stamped.
    pub async fn save_event_carrying(
        &self,
        session_id: Uuid,
        event: &meka_base::conversation::Event,
        inbox_items: &[Uuid],
        outcomes: &[String],
        turn: Option<Uuid>,
    ) -> Result<(i64, Stamped)> {
        let appended = inbox_items.iter().map(Uuid::to_string).collect();
        self.save_row(
            session_id,
            PreparedEvent::from_event(event),
            appended,
            outcomes.to_vec(),
            turn,
        )
        .await
    }

    /// Persist the withdrawal of a prompt and offer the inbox items it carried again, in one
    /// transaction: the inverse of [`Self::save_event_marking_inbox`], for the same reason. A
    /// withdrawal written without the reset would leave the items claiming a place in a log that
    /// no longer holds them, and the next accepted request would report them read. Answers the
    /// row's id and each item it changed.
    pub async fn save_event_resetting_inbox(
        &self,
        session_id: Uuid,
        event: &meka_base::conversation::Event,
        inbox_items: &[Uuid],
        not_before: chrono::DateTime<chrono::Utc>,
        turn: Option<Uuid>,
    ) -> Result<(i64, Vec<super::inbox::ChangedItem>)> {
        let prepared = PreparedEvent::from_event(event);
        let ids: Vec<String> = inbox_items.iter().map(Uuid::to_string).collect();
        let not_before = not_before.to_rfc3339();
        let now = self.clock.now().to_rfc3339();
        let session_id = session_id.to_string();
        let turn = turn.map(|turn| turn.to_string());
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                let transaction = connection.transaction()?;
                let position =
                    insert_event(&transaction, &session_id, &prepared, &now, turn.as_deref())?;
                let reset = super::inbox::reset_pending_in(&transaction, &ids, &not_before)?;
                transaction.execute(
                    "UPDATE sessions SET updated_at = ?1 WHERE id = ?2",
                    rusqlite::params![now, session_id],
                )?;
                transaction.commit()?;
                Ok((position, reset))
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to save message: {error}")))
    }

    /// Persist a batch of events in one SQLite transaction, stamping `inbox_items` as appended in
    /// the same transaction; see [`Self::save_event_marking_inbox`] for why the two writes are one.
    /// The agent loop saves the assistant message and the matching tool-results message together
    /// this way: without the transaction, a failure on the tool-results row would leave the
    /// assistant message persisted with `tool_use` blocks but no matching results, corrupting the
    /// conversation for every later turn.
    ///
    /// An empty batch is a no-op. `updated_at` is bumped once at the end of the batch rather than
    /// once per row, so the row reflects the batch's commit time. Answers the rows' ids, in the
    /// batch's order, and each item it stamped. Refused as [`Self::save_event_marking_inbox`] is
    /// when an item was taken back since its caller read it.
    pub async fn save_events_atomic_marking_inbox(
        &self,
        session_id: Uuid,
        events: Vec<impl Into<RecordedEvent>>,
        inbox_items: &[Uuid],
        turn: Option<Uuid>,
    ) -> Result<(Vec<i64>, Vec<super::inbox::ChangedItem>)> {
        self.save_events_atomic_carrying(session_id, events, inbox_items, &[], turn)
            .await
            .map(|(positions, stamped)| (positions, stamped.items))
    }

    /// [`Self::save_events_atomic_marking_inbox`] for a batch whose message also carries the
    /// report of the background tasks `outcomes`, each stamped delivered in the batch's
    /// transaction for the reason [`Self::save_event_carrying`] gives. Answers the rows' ids and
    /// what the batch stamped.
    pub async fn save_events_atomic_carrying(
        &self,
        session_id: Uuid,
        events: Vec<impl Into<RecordedEvent>>,
        inbox_items: &[Uuid],
        outcomes: &[String],
        turn: Option<Uuid>,
    ) -> Result<(Vec<i64>, Stamped)> {
        let prepared: Vec<PreparedEvent> = events
            .into_iter()
            .map(|event| PreparedEvent::from_recorded(&event.into()))
            .collect();
        self.save_prepared_atomic(session_id, prepared, inbox_items, outcomes, turn)
            .await
    }

    /// A compaction's rows in one transaction, for the reason
    /// [`Self::save_events_atomic_marking_inbox`] gives: its boundary, then each message it kept,
    /// written as a copy so that every reader that shows history says the kept turn once, where it
    /// was first said, while the model reads it after the boundary, then the repair restating the
    /// view when it had rewritten a kept message. Answers each row's id by what the row is.
    pub async fn save_compaction(
        &self,
        session_id: Uuid,
        boundary: &meka_base::conversation::Event,
        kept: &[meka_base::conversation::Message],
        turn: Option<Uuid>,
    ) -> Result<CompactionRows> {
        self.save_compaction_carrying(session_id, boundary, kept, &[], turn)
            .await
            .map(|(rows, _)| rows)
    }

    /// [`Self::save_compaction`] for a compaction that carries to disk, in its summary or among
    /// what it kept, a message no write of its own had saved, which reports the background tasks
    /// `outcomes`: each is stamped delivered in the compaction's transaction, for the reason
    /// [`Self::save_event_carrying`] gives. Answers the rows and each task it stamped.
    pub async fn save_compaction_carrying(
        &self,
        session_id: Uuid,
        boundary: &meka_base::conversation::Event,
        kept: &[meka_base::conversation::Message],
        outcomes: &[String],
        turn: Option<Uuid>,
    ) -> Result<(CompactionRows, Vec<meka_base::task::BackgroundTask>)> {
        let prepared: Vec<PreparedEvent> = std::iter::once(PreparedEvent::from_event(boundary))
            .chain(kept.iter().map(|message| {
                PreparedEvent::from_event(&meka_base::conversation::Event::Append(message.clone()))
                    .kept()
            }))
            .collect();
        let (positions, stamped) = self
            .save_prepared_atomic(session_id, prepared, &[], outcomes, turn)
            .await?;
        // In the order written: `link_kept_copies` puts its repair after the last copy.
        let mut positions = positions.into_iter();
        let boundary = positions.next().ok_or_else(|| {
            MekaError::Internal("a compaction's write answered no boundary".to_string())
        })?;
        let copies = positions.by_ref().take(kept.len()).collect();
        Ok((
            CompactionRows {
                boundary,
                copies,
                repair: positions.next(),
            },
            stamped.tasks,
        ))
    }

    /// The one transaction both doors above write through.
    async fn save_prepared_atomic(
        &self,
        session_id: Uuid,
        prepared: Vec<PreparedEvent>,
        inbox_items: &[Uuid],
        outcomes: &[String],
        turn: Option<Uuid>,
    ) -> Result<(Vec<i64>, Stamped)> {
        if prepared.is_empty() {
            return Ok((Vec::new(), Stamped::default()));
        }
        let appended: Vec<String> = inbox_items.iter().map(Uuid::to_string).collect();
        let outcomes = outcomes.to_vec();
        let now = self.clock.now().to_rfc3339();
        let session_id_str = session_id.to_string();
        let turn = turn.map(|turn| turn.to_string());
        let mut prepared = prepared;
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                // One transaction, so an event that fails to encode or to write rolls the batch
                // back whole. Immediate, since a compaction's links are read before the batch
                // writes, and a deferred transaction that has read fails at once on the upgrade
                // when another process holds the write lock.
                let transaction = connection
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                let taken_back = super::inbox::taken_back_among(&transaction, &appended)?;
                if !taken_back.is_empty() {
                    return Ok(Err(taken_back));
                }
                link_kept_copies(&transaction, &session_id_str, &mut prepared)?;
                let mut positions = Vec::with_capacity(prepared.len());
                for prepared in &prepared {
                    positions.push(insert_event(
                        &transaction,
                        &session_id_str,
                        prepared,
                        &now,
                        turn.as_deref(),
                    )?);
                }
                let items = super::inbox::stamp_appended(&transaction, &appended, &now)?;
                let tasks = super::background::stamp_delivered_in(&transaction, &outcomes, &now)?;
                transaction.execute(
                    "UPDATE sessions SET updated_at = ?1 WHERE id = ?2",
                    rusqlite::params![now, session_id_str],
                )?;
                transaction.commit()?;
                Ok(Ok((positions, items, tasks)))
            })
            .await
            .map_err(|error| {
                MekaError::Database(format!("failed to save event batch atomically: {error}"))
            })?
            .map(|(positions, items, tasks)| {
                let tasks = super::background::decoded(tasks);
                (positions, Stamped { items, tasks })
            })
            .map_err(taken_back)
    }

    /// Persist a set of imported sessions (a root plus its sub-agent descendants): the `sessions`
    /// rows (preserving `created_at` and cumulative stats, but never the `token_id` fingerprint),
    /// each session's event log (preserving per-event timestamps), and its `scratchpad_entries`.
    /// `records` MUST be ordered parents-first so every `new_parent_id` references an
    /// already-inserted row (the `parent_session_id` foreign key is enforced). The tree is listed
    /// by nothing until all of it is whole, and a failure takes back every row it wrote.
    ///
    /// `updated_at` is stamped to the import time rather than restored from the export. Retention
    /// GC deletes by `updated_at` ([`Self::delete_expired_sessions`], run at startup when
    /// `[session].retention_days` is set), so restoring the original value would have an archive
    /// older than the window swept on the next launch, before anyone could resume it. `created_at`
    /// still carries the original for provenance.
    ///
    /// `blobs` are the image bytes the archive carries; every reference in the events has to name
    /// one of them or a blob the store already holds, or the import is refused whole, as it is for
    /// an image an event carries inline under a label that is not an image type. A project a
    /// record names has to be one the store has when the rows are written, or the import is
    /// refused whole in the planner's words.
    pub async fn import_sessions(
        &self,
        records: Vec<ImportSessionRecord>,
        blobs: Vec<super::blobs::StoredBlob>,
    ) -> Result<()> {
        if records.is_empty() {
            return Ok(());
        }
        // Encode every event up front so a serialization failure aborts before any DB I/O.
        struct EncodedSession {
            id: String,
            parent_id: Option<String>,
            created_at: String,
            cwd: Option<String>,
            permission: String,
            approvals: bool,
            capabilities_json: Option<String>,
            additional_roots_json: Option<String>,
            subagent_spec_json: Option<String>,
            profile: String,
            project: String,
            title: Option<String>,
            pinned_at: Option<String>,
            stats: meka_base::stats::SessionStatsSnapshot,
            tools_used: String,
            turns: Vec<super::export::ExportedTurn>,
            events: PreparedRows,
            scratchpad_entries: Vec<(String, String)>,
        }
        let imported_at = self.clock.now().to_rfc3339();
        let root_ids: Vec<Uuid> = records
            .iter()
            .filter(|record| record.new_parent_id.is_none())
            .map(|record| record.new_id)
            .collect();
        let archive_blobs: Vec<super::blobs::NewBlob> = blobs
            .into_iter()
            .map(|blob| super::blobs::NewBlob {
                hash: blob.hash,
                media_type: blob.media_type,
                bytes: blob.bytes,
            })
            .collect();
        let mut archive_blobs = archive_blobs;
        let mut encoded = Vec::with_capacity(records.len());
        for record in records {
            let mut events = Vec::with_capacity(record.events.len());
            for imported in record.events {
                // An archive carries references, but one written by hand or by another tool may
                // carry bytes; either way the row gets a reference and the bytes a blob. The
                // bytes join the archive's, stored ahead of the rows, so the check below sees
                // them. Their label is the event's, which the blob route serves back as a
                // `Content-Type`, so it is held to the rule the archive's own blobs are.
                let mut prepared = PreparedEvent::from_recorded(&RecordedEvent {
                    event: imported.event,
                    reply: imported.reply,
                })
                .said(imported.said.as_ref());
                let mut inline = prepared.take_blobs();
                if let Some(blob) = inline
                    .iter()
                    .find(|blob| !meka_base::image::is_raster_media_type(&blob.media_type))
                {
                    return Err(MekaError::Usage(format!(
                        "an event in the archive carries an image labeled '{}', which is not an \
                         image type",
                        blob.media_type
                    )));
                }
                archive_blobs.append(&mut inline);
                events.push((
                    imported.at,
                    prepared,
                    imported.turn_id.map(|turn| turn.to_string()),
                    imported.copy_of,
                ));
            }
            let tools_used = serde_json::to_string(&record.stats.tools_used).map_err(|error| {
                MekaError::Database(format!(
                    "failed to encode the tools a session used: {error}"
                ))
            })?;
            encoded.push(EncodedSession {
                id: record.new_id.to_string(),
                parent_id: record.new_parent_id.map(|id| id.to_string()),
                created_at: record.created_at,
                cwd: record.cwd.map(|path| path.to_string_lossy().into_owned()),
                permission: record.permission.to_string(),
                approvals: record.approvals,
                capabilities_json: record.capabilities_json,
                additional_roots_json: encode_additional_roots(&record.additional_roots)?,
                subagent_spec_json: record.subagent_spec_json,
                profile: record.profile,
                project: record.project,
                title: record.title,
                pinned_at: record.pinned_at,
                stats: record.stats,
                tools_used,
                turns: record.turns,
                events,
                scratchpad_entries: record.scratchpad_entries,
            });
        }
        // Resolved ahead of the transaction, so an archive naming a blob nobody holds is refused as
        // the caller's mistake, in words for them; the same check inside the transaction stays as
        // the fail-closed guard for a blob swept between the two.
        let carried: std::collections::HashSet<&str> = archive_blobs
            .iter()
            .map(|blob| blob.hash.as_str())
            .collect();
        let mut unresolved: Vec<String> = Vec::new();
        for session in &encoded {
            for (_, prepared, ..) in &session.events {
                for hash in prepared.references() {
                    if !carried.contains(hash.as_str()) && !unresolved.contains(hash) {
                        unresolved.push(hash.clone());
                    }
                }
            }
        }
        if let Some(hash) = self.first_missing_blob(unresolved).await? {
            return Err(MekaError::Usage(format!(
                "the archive references image blob {hash}, which it does not carry and this store \
                 does not hold"
            )));
        }
        // Each root of the tree is claimed before its row lands and released once it has, the
        // ordering every door that mints a session keeps (see `claim_a_fresh_id`): a row visible
        // before its lock is one a concurrent `meka session remove --all` enumerates and sweeps.
        // Only the parentless rows, because a sub-agent's row is never opened on its own. Nothing
        // here keeps the claims afterwards: an import hands back an id, not a live session.
        //
        // After the encoding, whose every `?` returns without reaching the match below: a claim
        // taken ahead of it would leave a file per refused archive.
        let root_claims: Vec<(Uuid, std::result::Result<FileLock, MekaError>)> = root_ids
            .into_iter()
            .map(|id| (id, self.claim_a_fresh_id(id)))
            .collect();
        // The rows first, marked unfinished, with their turns and scratchpad entries: one short
        // transaction. The events follow in short transactions, as a fork's messages do, and the
        // last marks every row whole; until then nothing lists them, and the roots' claims refuse
        // anyone who names one.
        let ids: Vec<Uuid> = encoded
            .iter()
            .filter_map(|session| session_id_in(&session.id))
            .collect();
        let events: Vec<(String, PreparedRows)> = encoded
            .iter_mut()
            .map(|session| (session.id.clone(), std::mem::take(&mut session.events)))
            .collect();
        let rows_imported_at = imported_at.clone();
        // Guarded from before the first write, as a fork is.
        let unfinished = UnfinishedCopies::new(self.clone(), ids.clone());
        let started = self
            .connection
            .call(move |connection| -> rusqlite::Result<_> {
                let imported_at = rows_imported_at;
                // Immediate, so no removal lands between the question below and the rows: the
                // planner asked of the projects as they stood when its caller read them, which a
                // removal since may have taken, and a row naming a project the store lacks is a
                // session that refuses to open.
                let transaction = connection
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                for session in &encoded {
                    if !session.project.is_empty()
                        && let Some(refusal) =
                            super::projects::unknown_project(&transaction, &session.project)?
                    {
                        return Ok(Decided::Refused(match refusal {
                            MekaError::UnknownProject { name, known } => {
                                MekaError::ImportNamesUnknownProject { name, known }
                            }
                            other => other,
                        }));
                    }
                }
                for session in &encoded {
                    transaction.execute(
                        "INSERT INTO sessions (
                             id, created_at, updated_at, parent_session_id, working_directory, permission,
                             capabilities_json, additional_workspace_directories_json, subagent_spec_json,
                             profile, approvals,
                             turns, input_tokens, output_tokens,
                             cache_creation_input_tokens, cache_read_input_tokens,
                             redactions, redacted_images, redacted_bytes,
                             title, pinned_at, prompt_index, turn_index, project, tools_used, incomplete
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, 1)",
                        rusqlite::params![
                            session.id,
                            session.created_at,
                            imported_at,
                            session.parent_id,
                            session.cwd,
                            session.permission,
                            session.capabilities_json,
                            session.additional_roots_json,
                            session.subagent_spec_json,
                            session.profile,
                            session.approvals,
                            session.stats.turns as i64,
                            session.stats.input_tokens as i64,
                            session.stats.output_tokens as i64,
                            session.stats.cache_creation_input_tokens as i64,
                            session.stats.cache_read_input_tokens as i64,
                            session.stats.redactions as i64,
                            session.stats.redacted_images as i64,
                            session.stats.redacted_bytes as i64,
                            session.title,
                            session.pinned_at,
                            session.stats.turn_position.map(|position| position.prompt_index as i64),
                            session.stats.turn_position.map(|position| position.turn_index as i64),
                            session.project,
                            session.tools_used,
                        ],
                    )?;
                    for turn in &session.turns {
                        super::turns::insert_turn_row(&transaction, &session.id, turn)?;
                    }
                    {
                        let mut insert_output = transaction.prepare(
                            "INSERT INTO scratchpad_entries (session_id, name, content, created_at) \
                             VALUES (?1, ?2, ?3, ?4)",
                        )?;
                        for (name, content) in &session.scratchpad_entries {
                            insert_output.execute(rusqlite::params![
                                session.id,
                                name,
                                content,
                                session.created_at
                            ])?;
                        }
                    }
                }
                transaction.commit()?;
                Ok(Decided::Done(()))
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to import sessions: {error}")))
            .and_then(Decided::into_result);
        let written = match started {
            Ok(()) => {
                let copied = match self.import_events(events, archive_blobs, imported_at).await {
                    Ok(()) => self.mark_copies_whole(ids).await,
                    Err(error) => Err(error),
                };
                let ids = unfinished.settled();
                if copied.is_err() {
                    self.remove_unfinished_copies(ids).await;
                }
                copied
            }
            // Nothing was written: the transaction rolled back.
            Err(error) => {
                unfinished.settled();
                Err(error)
            }
        };
        match written {
            // The rows exist, so their lock files stay, as every session's does.
            Ok(()) => drop(root_claims),
            Err(_) => {
                for (id, claim) in root_claims {
                    self.discard_unused_claim(claim, id);
                }
            }
        }
        written
    }

    /// Load every event for a session in chronological order. The `user`, `assistant`,
    /// `tool_results` and `user_blocks` roles are what `encode_event_for_db` writes for an
    /// `Event::Append`, so reading them back as `Event::Append` closes that round trip rather than
    /// falling back to anything; `compact_boundary` and `repair` rows are deserialized from their
    /// JSON envelope. Unknown roles are skipped with a warning.
    ///
    /// The whole log, the copies a compaction kept included, for the readers that replay the
    /// conversation: a rewind, a fork's count. A resume wants the view instead; see
    /// [`Self::load_view_events`]. A reader that shows history wants [`Self::load_history`].
    pub async fn load_events(
        &self,
        session_id: Uuid,
    ) -> Result<Vec<meka_base::conversation::Event>> {
        let stored = self.load_rows(session_id, RowRange::All).await?;
        Ok(decode_rows(stored, &self.warned_rows)
            .into_iter()
            .map(|(_, event)| event)
            .collect())
    }

    /// The log as history, each event with what its provider said about the reply it appends:
    /// every event but the copies a compaction kept, so a kept turn is said once, where it was
    /// first said. For a Markdown export, which records each repair beside what it replaced.
    pub async fn load_history(&self, session_id: Uuid) -> Result<Vec<RecordedEvent>> {
        let stored = self.load_rows(session_id, RowRange::History).await?;
        Ok(decode_log_rows(stored, &self.warned_rows)
            .into_iter()
            .map(|row| RecordedEvent {
                event: row.event,
                reply: row.reply,
            })
            .collect())
    }

    /// The messages of the session's history, oldest first, as every surface that shows it reads
    /// its rows ([`LogRow::said`]): a summary, a repair and what a rewind took are none of them.
    /// For `conversation_search` and `conversation_read`.
    pub async fn history_messages(
        &self,
        session_id: Uuid,
    ) -> Result<Vec<meka_base::conversation::Message>> {
        Ok(self
            .history_replies(session_id)
            .await?
            .into_iter()
            .map(|(message, _)| message)
            .collect())
    }

    /// [`Self::history_messages`], each with what its provider said about it when it is a reply
    /// that recorded that.
    pub async fn history_replies(&self, session_id: Uuid) -> Result<Vec<HistoryReply>> {
        let stored = self.load_rows(session_id, RowRange::History).await?;
        // After the rows, as a page of history reads them.
        let rewound = self.rewound(session_id).await?;
        Ok(
            history_entries(decode_log_rows(stored, &self.warned_rows), &rewound, 0)
                .into_iter()
                .filter_map(|entry| match entry.kind {
                    HistoryKind::Message { message, reply } => Some((message, reply)),
                    _ => None,
                })
                .collect(),
        )
    }

    /// The events that produce the model's view: the last `compact_boundary` row and everything
    /// after it, or the whole log when no compaction has run.
    ///
    /// Nothing before that row can reach the view, since a boundary replaces every message before
    /// it with its summary and carries the loaded-tool snapshot itself, so a resume that read the
    /// rows before it would decode, clone and inline images for history it then discards, at a
    /// cost that grows with the session's whole life rather than its window. The result is the log
    /// [`meka_base::conversation::Conversation::prune_compacted_events`] leaves behind, so a
    /// session looks the same whether it was compacted in this process or an earlier one.
    ///
    /// The floor is the boundary row's existence, not its content: one this build cannot decode
    /// is dropped with a warning like any other row, and the view is then the tail alone, without
    /// the summary. Reading past it would mean trusting the rows a compaction meant to replace.
    pub async fn load_view_events(
        &self,
        session_id: Uuid,
    ) -> Result<Vec<meka_base::conversation::Event>> {
        let stored = self
            .load_rows(session_id, RowRange::FromLastBoundary)
            .await?;
        Ok(decode_rows(stored, &self.warned_rows)
            .into_iter()
            .map(|(_, event)| event)
            .collect())
    }

    /// The conversation a resume runs on: the view's events with their images inlined, replayed,
    /// and stripped of assistant messages whose `tool_use` blocks a crash left unanswered.
    ///
    /// The one read for making a persisted conversation resident, whichever host or tool asks:
    /// the runtime's opening of a stored session, the sub-agent follow-up, and an agent reading
    /// its session again. It writes nothing: the repair it made is answered for the caller to
    /// write through its journal, once nothing can still refuse what it read for. What it repairs
    /// is said once, here, at `warn`.
    pub async fn load_conversation(&self, session_id: Uuid) -> Result<LoadedConversation> {
        let mut events = self.load_view_events(session_id).await?;
        // The rows hold image references; a turn needs the bytes, so they come back here, once,
        // and only for images the view still shows.
        self.inline_blobs(&mut events).await?;
        let mut conversation = meka_base::conversation::Conversation::from_events(events);

        // Anthropic's API rejects an orphaned `tool_use`, so a log a crash cut mid-tool-call is
        // repaired on the way in. Between turns, so it names none; it puts messages back, so it
        // is no rewind.
        let dropped = conversation.sanitize_orphans();
        let repair = if dropped.is_empty() {
            None
        } else {
            conversation.events().last().cloned()
        };
        for message in dropped {
            let tool_use_ids: Vec<String> = message
                .content
                .iter()
                .filter_map(|block| match block {
                    meka_base::conversation::ContentBlock::ToolUse { id, .. } => Some(id.clone()),
                    _ => None,
                })
                .collect();
            tracing::warn!(
                "session {session_id}: dropping an assistant message with orphaned tool_use ids: \
                 {tool_use_ids:?}"
            );
        }

        // Materializing the log also replaces images whose bytes contradict their declared media
        // type. Providers sniff and reject those with a 400, and since the block is already in the
        // log that 400 would repeat on every request, leaving the session unusable. A stored
        // session carrying such a block heals on the way in, for free; all that is left is to say
        // so.
        let replaced = conversation.invalid_images_replaced();
        if replaced > 0 {
            tracing::warn!(
                "session {session_id}: replaced {replaced} image(s) whose bytes did not match \
                 their declared media type"
            );
        }
        Ok(LoadedConversation {
            conversation,
            repair,
        })
    }

    /// [`Self::load_events`] with each event's row stamp, in the same order: for an export, which
    /// keeps when each event was written.
    pub(crate) async fn load_events_with_timestamps(
        &self,
        session_id: Uuid,
    ) -> Result<Vec<(EventStamp, meka_base::conversation::Event)>> {
        let stored = self.load_rows(session_id, RowRange::All).await?;
        Ok(decode_rows(stored, &self.warned_rows))
    }

    /// [`Self::load_events_with_timestamps`], for a test above.
    #[cfg(any(test, feature = "testing"))]
    pub async fn load_events_with_timestamps_for_test(
        &self,
        session_id: Uuid,
    ) -> Result<Vec<(EventStamp, meka_base::conversation::Event)>> {
        self.load_events_with_timestamps(session_id).await
    }

    /// Load a session together with every descendant sub-agent session (recursively via
    /// `parent_session_id`), ordered root-first (breadth-first by depth). Used by JSON session
    /// export to capture an entire agent tree, and the root-first order lets an importer insert
    /// parents before children so the `parent_session_id` foreign key is always satisfied. Returns
    /// an empty vec when the root session doesn't exist. A descendant a fork or an import is still
    /// copying is left out, as every reader that enumerates sessions leaves one out.
    pub async fn load_session_tree(&self, root: Uuid) -> Result<Vec<SessionMetaRow>> {
        self.load_tree(root, &whole_session_sql("s.")).await
    }

    /// The tree [`Self::load_session_tree`] reads, its descendants narrowed by `descendants`.
    async fn load_tree(&self, root: Uuid, descendants: &str) -> Result<Vec<SessionMetaRow>> {
        let descendants = descendants.to_string();
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                let mut statement = connection.prepare(&format!(
                    "WITH RECURSIVE tree(id, depth) AS (
                         SELECT id, 0 FROM sessions WHERE id = ?1
                         UNION ALL
                         SELECT s.id, tree.depth + 1
                         FROM sessions s JOIN tree ON s.parent_session_id = tree.id
                         WHERE {descendants}
                     )
                     SELECT s.id, s.parent_session_id, s.created_at, s.updated_at,
                            s.working_directory, s.permission, s.capabilities_json, s.additional_workspace_directories_json,
                            s.subagent_spec_json, s.profile, s.approvals, s.title, s.pinned_at,
                            s.project
                     FROM sessions s JOIN tree ON s.id = tree.id
                     ORDER BY tree.depth ASC, s.created_at ASC, s.id ASC"
                ))?;
                let parse_uuid = |value: String| {
                    Uuid::parse_str(&value)
                        .map_err(|error| rusqlite::Error::InvalidParameterName(error.to_string()))
                };
                let rows = statement.query_map(rusqlite::params![root.to_string()], |row| {
                    let id = parse_uuid(row.get::<_, String>(0)?)?;
                    let parent_id = match row.get::<_, Option<String>>(1)? {
                        Some(value) => Some(parse_uuid(value)?),
                        None => None,
                    };
                    Ok(SessionMetaRow {
                        id,
                        parent_id,
                        created_at: row.get(2)?,
                        updated_at: row.get(3)?,
                        cwd: row.get::<_, Option<String>>(4)?.map(PathBuf::from),
                        permission: meka_base::permission::parse_recorded_permission(
                            row.get::<_, Option<String>>(5)?.as_deref(),
                            &format_args!("session {id}"),
                        ),
                        capabilities_json: row.get(6)?,
                        additional_roots: decode_additional_roots(
                            row.get::<_, Option<String>>(7)?.as_deref(),
                        ),
                        subagent_spec_json: row.get(8)?,
                        profile: row.get(9)?,
                        approvals: row.get(10)?,
                        title: row.get(11)?,
                        pinned_at: row.get(12)?,
                        project: row.get(13)?,
                    })
                })?;
                let mut out = Vec::new();
                for row in rows {
                    out.push(row?);
                }
                Ok(out)
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to load session tree: {error}")))
    }

    /// Persist a single plain row into the `messages` table as written, bypassing the event
    /// door: a fixture may need a kind no event encodes to. Tests only; everything else goes
    /// through the event API.
    #[cfg(any(test, feature = "testing"))]
    pub async fn save_message(&self, session_id: Uuid, kind: &str, content: &str) -> Result<()> {
        let (kind, content) = (kind.to_string(), content.to_string());
        let now = chrono::Utc::now().to_rfc3339();
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                let transaction = connection.transaction()?;
                super::search::insert_message(
                    &transaction,
                    &session_id.to_string(),
                    &super::search::NewMessage {
                        kind: &kind,
                        content: &content,
                        created_at: &now,
                        turn_id: None,
                        copy_of: None,
                        said_turn_id: None,
                        said_at: None,
                        reply: None,
                        provider_fields: None,
                    },
                )?;
                transaction.execute(
                    "UPDATE sessions SET updated_at = ?1 WHERE id = ?2",
                    rusqlite::params![now, session_id.to_string()],
                )?;
                transaction.commit()
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to save message: {error}")))
    }

    /// The row half of [`Self::save_event_marking_inbox`]: the message, the blobs it took its
    /// images out into, and the references that tie the two, in one transaction.
    async fn save_row(
        &self,
        session_id: Uuid,
        prepared: PreparedEvent,
        appended_inbox_items: Vec<String>,
        reported_outcomes: Vec<String>,
        turn: Option<Uuid>,
    ) -> Result<(i64, Stamped)> {
        let now = self.clock.now().to_rfc3339();
        let turn = turn.map(|turn| turn.to_string());
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                // One transaction, like `save_events_atomic_marking_inbox`: a message committed
                // without its session's `updated_at` moving is ordered wrong in every listing and
                // judged expired by the retention sweep despite the turn that wrote it.
                let transaction = connection.transaction()?;
                let taken_back =
                    super::inbox::taken_back_among(&transaction, &appended_inbox_items)?;
                if !taken_back.is_empty() {
                    return Ok(Err(taken_back));
                }
                let position = insert_event(
                    &transaction,
                    &session_id.to_string(),
                    &prepared,
                    &now,
                    turn.as_deref(),
                )?;
                let items =
                    super::inbox::stamp_appended(&transaction, &appended_inbox_items, &now)?;
                let tasks =
                    super::background::stamp_delivered_in(&transaction, &reported_outcomes, &now)?;
                transaction.execute(
                    "UPDATE sessions SET updated_at = ?1 WHERE id = ?2",
                    rusqlite::params![now, session_id.to_string()],
                )?;
                transaction.commit()?;
                Ok(Ok((position, items, tasks)))
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to save message: {error}")))?
            .map(|(position, items, tasks)| {
                let tasks = super::background::decoded(tasks);
                (position, Stamped { items, tasks })
            })
            .map_err(taken_back)
    }

    /// Persist the cumulative `/status` counters onto the session row so they survive resume. The
    /// caller treats this as best-effort (a failed write must never fail a turn).
    pub async fn save_session_stats(
        &self,
        session_id: Uuid,
        stats: &meka_base::stats::SessionStatsSnapshot,
    ) -> Result<()> {
        // SQLite has no u64; counts never realistically exceed i64::MAX, so cast on the way in/out.
        let stats = stats.clone();
        let tools_used = serde_json::to_string(&stats.tools_used).map_err(|error| {
            MekaError::Database(format!(
                "failed to encode the tools a session used: {error}"
            ))
        })?;
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                connection.execute(
                    "UPDATE sessions SET
                         turns = ?2,
                         input_tokens = ?3,
                         output_tokens = ?4,
                         cache_creation_input_tokens = ?5,
                         cache_read_input_tokens = ?6,
                         redactions = ?7,
                         redacted_images = ?8,
                         redacted_bytes = ?9,
                         prompt_index = ?10,
                         turn_index = ?11,
                         tools_used = ?12
                     WHERE id = ?1",
                    rusqlite::params![
                        session_id.to_string(),
                        stats.turns as i64,
                        stats.input_tokens as i64,
                        stats.output_tokens as i64,
                        stats.cache_creation_input_tokens as i64,
                        stats.cache_read_input_tokens as i64,
                        stats.redactions as i64,
                        stats.redacted_images as i64,
                        stats.redacted_bytes as i64,
                        stats
                            .turn_position
                            .map(|position| position.prompt_index as i64),
                        stats
                            .turn_position
                            .map(|position| position.turn_index as i64),
                        tools_used,
                    ],
                )?;
                Ok(())
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to save session stats: {error}")))
    }

    /// Load the persisted cumulative stats for a session, seeding `SessionStats` on resume. Returns
    /// all-zero when the session row doesn't exist yet (fresh session).
    pub async fn load_session_stats(
        &self,
        session_id: Uuid,
    ) -> Result<meka_base::stats::SessionStatsSnapshot> {
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                let result = connection.query_row(
                    "SELECT turns, input_tokens, output_tokens,
                            cache_creation_input_tokens, cache_read_input_tokens,
                            redactions, redacted_images, redacted_bytes,
                            prompt_index, turn_index, tools_used
                     FROM sessions WHERE id = ?1",
                    rusqlite::params![session_id.to_string()],
                    |row| {
                        // Both columns or neither: a session that numbers nothing holds NULL in
                        // each, and a pair with one side missing is a row nothing here wrote.
                        let turn_position =
                            match (row.get::<_, Option<i64>>(8)?, row.get::<_, Option<i64>>(9)?) {
                                (Some(prompt_index), Some(turn_index)) => {
                                    Some(meka_base::stats::TurnPosition {
                                        prompt_index: prompt_index as u64,
                                        turn_index: turn_index as u64,
                                    })
                                }
                                _ => None,
                            };
                        Ok(meka_base::stats::SessionStatsSnapshot {
                            turns: row.get::<_, i64>(0)? as u64,
                            turn_position,
                            input_tokens: row.get::<_, i64>(1)? as u64,
                            output_tokens: row.get::<_, i64>(2)? as u64,
                            cache_creation_input_tokens: row.get::<_, i64>(3)? as u64,
                            cache_read_input_tokens: row.get::<_, i64>(4)? as u64,
                            redactions: row.get::<_, i64>(5)? as u64,
                            redacted_images: row.get::<_, i64>(6)? as u64,
                            redacted_bytes: row.get::<_, i64>(7)? as u64,
                            tools_used: serde_json::from_str(&row.get::<_, String>(10)?).map_err(
                                |error| {
                                    rusqlite::Error::FromSqlConversionFailure(
                                        10,
                                        rusqlite::types::Type::Text,
                                        Box::new(error),
                                    )
                                },
                            )?,
                        })
                    },
                );
                match result {
                    Ok(snapshot) => Ok(snapshot),
                    Err(rusqlite::Error::QueryReturnedNoRows) => {
                        Ok(meka_base::stats::SessionStatsSnapshot::default())
                    }
                    Err(error) => Err(error),
                }
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to load session stats: {error}")))
    }

    /// Record the context occupancy the provider last reported for a session, so a resume seeds its
    /// gauge from a measurement. Best-effort at the caller: a failed write must never fail a turn.
    pub async fn save_context_tokens(&self, session_id: Uuid, total: u64) -> Result<()> {
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                connection.execute(
                    "UPDATE sessions SET context_tokens = ?2 WHERE id = ?1",
                    rusqlite::params![
                        session_id.to_string(),
                        i64::try_from(total).unwrap_or(i64::MAX)
                    ],
                )?;
                Ok(())
            })
            .await
            .map_err(|error| {
                MekaError::Database(format!("failed to save the context occupancy: {error}"))
            })
    }

    /// Persist a rewind, forget the occupancy the row recorded, and offer again every inbox item
    /// whose text the rewind took, in one transaction. The occupancy counted turns that are gone,
    /// and a resume that seeded from it would compact against a conversation that no longer
    /// exists; the items are the appended, undelivered ones, whose text sat in the tail no
    /// accepted request had carried yet, which is what a rewind removes. Answers the row's id and
    /// each item it offers again.
    pub async fn save_rewind(
        &self,
        session_id: Uuid,
        event: &meka_base::conversation::Event,
    ) -> Result<(i64, Vec<super::inbox::ChangedItem>)> {
        let prepared = PreparedEvent::from_event(event);
        let now = self.clock.now().to_rfc3339();
        let session_id = session_id.to_string();
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                let transaction = connection.transaction()?;
                // A rewind is written between turns, so its repair names none.
                let position = insert_event(&transaction, &session_id, &prepared, &now, None)?;
                let reset = super::inbox::reset_appended_in(&transaction, &session_id)?;
                transaction.execute(
                    "UPDATE sessions SET context_tokens = NULL, updated_at = ?1 WHERE id = ?2",
                    rusqlite::params![now, session_id],
                )?;
                transaction.commit()?;
                Ok((position, reset))
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to save the rewind: {error}")))
    }

    /// The context occupancy last recorded for a session, or `None` for a row no turn has recorded
    /// on yet, and for one a rewind cleared.
    pub async fn load_context_tokens(&self, session_id: Uuid) -> Result<Option<u64>> {
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                let result = connection.query_row(
                    "SELECT context_tokens FROM sessions WHERE id = ?1",
                    rusqlite::params![session_id.to_string()],
                    |row| row.get::<_, Option<i64>>(0),
                );
                match result {
                    Ok(total) => Ok(total.map(|total| total.max(0) as u64)),
                    Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
                    Err(error) => Err(error),
                }
            })
            .await
            .map_err(|error| {
                MekaError::Database(format!("failed to load the context occupancy: {error}"))
            })
    }

    /// The rows of `range` with their ids, oldest first: what every reader that decodes goes
    /// through, so a row that cannot be read is known by its id and warned about once.
    async fn load_rows(
        &self,
        session_id: Uuid,
        range: RowRange,
    ) -> Result<Vec<(i64, StoredMessage)>> {
        let (floor, parameters) = match range {
            RowRange::All => ("", vec![session_id.to_string()]),
            RowRange::History => ("AND copy_of IS NULL", vec![session_id.to_string()]),
            RowRange::FromLastBoundary => (VIEW_FLOOR_SQL, vec![
                session_id.to_string(),
                COMPACT_BOUNDARY_KIND.to_string(),
            ]),
        };
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                let mut statement = connection.prepare(&format!(
                    "SELECT {STORED_COLUMNS} FROM messages WHERE session_id = ?1 {floor} \
                     ORDER BY id ASC"
                ))?;
                let rows = statement
                    .query_map(rusqlite::params_from_iter(parameters), stored_row_with_id)?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                Ok(rows)
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to load messages: {error}")))
    }

    /// The rows of `range` as stored, for the tests that read them back.
    #[cfg(test)]
    pub(super) async fn load_messages(
        &self,
        session_id: Uuid,
        range: RowRange,
    ) -> Result<Vec<StoredMessage>> {
        Ok(self
            .load_rows(session_id, range)
            .await?
            .into_iter()
            .map(|(_, row)| row)
            .collect())
    }

    /// The id of the session's last log row, or `None` for a session with no rows.
    pub async fn last_log_row(&self, session_id: Uuid) -> Result<Option<i64>> {
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                connection.query_row(
                    "SELECT MAX(id) FROM messages WHERE session_id = ?1",
                    [session_id.to_string()],
                    |row| row.get::<_, Option<i64>>(0),
                )
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to read the log's end: {error}")))
    }

    /// The profile that sent the request behind the latest reply the session's context holds that
    /// its own profile served, as the reply's record names it: what the conversation's next
    /// request is a switch from. The context is the rows after the latest compaction, the copies
    /// of a turn it kept among them; a reply a rewind took is not in it, and one a fallback served
    /// in a turn its row says so of was not the session's own, so neither counts. `None` when the
    /// context holds no such reply, as after a compaction that kept no turn.
    pub async fn last_context_reply_profile(&self, session_id: Uuid) -> Result<Option<String>> {
        let rewound = self.rewound(session_id).await?;
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                let mut statement = connection.prepare(
                    "SELECT m.id, json_extract(m.reply, '$.profile') FROM messages m \
                     LEFT JOIN turns t \
                     ON t.id = CASE WHEN m.said_at IS NULL THEN m.turn_id ELSE m.said_turn_id END \
                     WHERE m.session_id = ?1 AND m.reply IS NOT NULL AND m.id > COALESCE(( \
                     SELECT MAX(b.id) FROM messages b WHERE b.session_id = ?1 AND b.kind = ?2), 0) \
                     AND t.profile IS NULL ORDER BY m.id DESC",
                )?;
                let mut rows = statement.query(rusqlite::params![
                    session_id.to_string(),
                    COMPACT_BOUNDARY_KIND
                ])?;
                while let Some(row) = rows.next()? {
                    if !is_rewound(&rewound, row.get(0)?) {
                        return row.get::<_, Option<String>>(1);
                    }
                }
                Ok(None)
            })
            .await
            .map_err(|error| {
                MekaError::Database(format!(
                    "failed to read the latest reply's profile: {error}"
                ))
            })
    }

    /// The stretches of the session's log its history no longer holds, for every surface that
    /// shows the history: the screen, an editor's replay, the HTTP history and session search.
    ///
    /// A rewind is written between turns, and takes what it took and any rewind inside it. A turn
    /// writes the same repair to take its prompt back: to join a message to it, which brings the
    /// prompt straight back in the joined message, or to withdraw it when the provider rejected it,
    /// which the live run left on the screen and so does a replay. Only an empty repair takes
    /// anything, so a session without one answers without decoding its log, and one with one
    /// decodes it once for as long as the part of the log its stretches come from holds
    /// ([`RewoundCache`]).
    pub(crate) async fn rewound(&self, session_id: Uuid) -> Result<Vec<Rewound>> {
        let (taken, following, counted) = self
            .connection
            .call(move |connection| -> rusqlite::Result<_> {
                // A row that is not JSON is left to the decode, which skips it with a warning, as
                // every reader of the log does, rather than failing the question for the session.
                connection.query_row(
                    "WITH taken AS (
                         SELECT MAX(id) AS id FROM messages WHERE session_id = ?1 AND kind = ?2
                         AND CASE WHEN json_valid(content)
                             THEN json_array_length(content, '$.Repair.messages') END = 0
                     ),
                     following AS (
                         SELECT MIN(m.id) AS id FROM messages m, taken
                         WHERE m.session_id = ?1 AND m.id > taken.id
                     )
                     SELECT taken.id, following.id,
                            (SELECT COUNT(*) FROM messages m WHERE m.session_id = ?1
                             AND m.id <= COALESCE(following.id, taken.id))
                     FROM taken, following",
                    rusqlite::params![session_id.to_string(), REPAIR_KIND],
                    |row| {
                        Ok((
                            row.get::<_, Option<i64>>(0)?,
                            row.get::<_, Option<i64>>(1)?,
                            row.get::<_, i64>(2)?,
                        ))
                    },
                )
            })
            .await
            .map_err(|error| {
                MekaError::Database(format!("failed to look for the log's rewinds: {error}"))
            })?;
        let Some(taken) = taken else {
            return Ok(Vec::new());
        };
        let shape = (taken, following, counted);
        if let Some((cached, stretches)) =
            meka_base::sync::lock(&self.rewound_cache).get(&session_id)
            && *cached == shape
        {
            return Ok(stretches.clone());
        }
        let stretches = self.compute_rewound(session_id).await?;
        {
            let mut cache = meka_base::sync::lock(&self.rewound_cache);
            if cache.len() >= REWOUND_CACHE_SESSIONS {
                cache.clear();
            }
            cache.insert(session_id, (shape, stretches.clone()));
        }
        Ok(stretches)
    }

    /// [`Self::rewound`] worked out from the whole log.
    async fn compute_rewound(&self, session_id: Uuid) -> Result<Vec<Rewound>> {
        let stored = self.load_rows(session_id, RowRange::All).await?;
        let order: Vec<i64> = stored.iter().map(|(id, _)| *id).collect();
        let copies: std::collections::HashMap<i64, i64> = stored
            .iter()
            .filter_map(|(id, row)| row.copy_of.map(|original| (*id, original)))
            .collect();
        let history: Vec<i64> = order
            .iter()
            .copied()
            .filter(|id| !copies.contains_key(id))
            .collect();
        let events: Vec<(RowStamp, meka_base::conversation::Event)> =
            decode_log_rows(stored, &self.warned_rows)
                .into_iter()
                .map(|row| {
                    let stamp = RowStamp {
                        id: row.id,
                        turn_id: row.turn_id,
                        said_in: row.said.map_or(row.turn_id, |said| said.turn_id),
                    };
                    (stamp, row.event)
                })
                .collect();
        let turn_of: std::collections::HashMap<i64, Option<Uuid>> = events
            .iter()
            .map(|(stamp, _)| (stamp.id, stamp.said_in))
            .collect();
        Ok(meka_base::conversation::rewinds(&events)
            .into_iter()
            .filter_map(|taken| {
                // A prompt that came straight back joined, whatever its row names: in a log
                // whose rows name no turn, none does. A repair a turn wrote for any
                // other reason withdrew its prompt, which the history keeps as the screen did.
                if !taken.rejoined && taken.at.turn_id.is_some() {
                    return None;
                }
                let rows = taken_rows(&order, &copies, taken.first.id..taken.until.id);
                let turns: std::collections::HashSet<Uuid> = rows
                    .iter()
                    .filter_map(|id| turn_of.get(id).copied().flatten())
                    .collect();
                Some(Rewound {
                    rows: runs_of(&history, &rows),
                    at: taken.at.id,
                    joined: taken.rejoined,
                    turns: match (taken.rejoined, turns.len()) {
                        (true, _) => 0,
                        (false, 0) => taken.turns,
                        (false, turns) => turns,
                    },
                })
            })
            .collect())
    }

    /// Up to `rows` rows of the log below `before` (from the end when `None`), oldest first. The
    /// session index serves the walk in row order, so a page costs
    /// its rows however long the log is. A row this build cannot read is skipped with a warning,
    /// as on every other read of the log. A page is history, so a copy a compaction kept is left
    /// out: the row it copies is the turn, where it was said.
    pub async fn log_page_before(
        &self,
        session_id: Uuid,
        before: Option<i64>,
        rows: usize,
    ) -> Result<Vec<LogRow>> {
        let (stored, _) = self
            .read_log_rows(session_id, HistoryEdge::Before(before), rows)
            .await?;
        Ok(decode_log_rows(stored, &self.warned_rows))
    }

    /// A page of the session's history: up to `limit` entries on the side of `edge` it names,
    /// oldest first, and whether more lie past them. The rows a rewind took and those history does
    /// not show are read past rather than counted, so a page is short only at the end of the log.
    pub async fn history_page(
        &self,
        session_id: Uuid,
        edge: HistoryEdge,
        limit: usize,
    ) -> Result<HistoryPage> {
        let limit = limit.max(1);
        // Read after the first rows, so a rewind written between the two reads is known to this
        // page: its row, if the page holds it, says what it took, and what it took is left out.
        let mut rewound: Option<Vec<Rewound>> = None;
        let mut entries: Vec<HistoryEntry> = Vec::new();
        let mut more;
        // One entry past the page, so `more` says whether an entry lies beyond it rather than
        // whether rows do: the rows past a full page may be ones the history leaves out.
        let wanted = limit.saturating_add(1);
        match edge {
            HistoryEdge::Before(mut before) => loop {
                let (stored, has_more) = self
                    .read_log_rows(
                        session_id,
                        HistoryEdge::Before(before),
                        wanted - entries.len(),
                    )
                    .await?;
                more = has_more;
                let Some(&(oldest, _)) = stored.first() else {
                    break;
                };
                before = Some(oldest);
                let stretches = match &rewound {
                    Some(stretches) => stretches,
                    None => rewound.insert(self.rewound(session_id).await?),
                };
                let below = self.compactions_before(session_id, oldest).await?;
                let mut chunk =
                    history_entries(decode_log_rows(stored, &self.warned_rows), stretches, below);
                chunk.append(&mut entries);
                entries = chunk;
                if entries.len() >= wanted || !more {
                    break;
                }
            },
            HistoryEdge::After(mut after) => loop {
                let (stored, has_more) = self
                    .read_log_rows(
                        session_id,
                        HistoryEdge::After(after),
                        wanted - entries.len(),
                    )
                    .await?;
                more = has_more;
                let (Some(&(first, _)), Some(&(last, _))) = (stored.first(), stored.last()) else {
                    break;
                };
                after = last;
                let stretches = match &rewound {
                    Some(stretches) => stretches,
                    None => rewound.insert(self.rewound(session_id).await?),
                };
                let below = self.compactions_before(session_id, first).await?;
                entries.extend(history_entries(
                    decode_log_rows(stored, &self.warned_rows),
                    stretches,
                    below,
                ));
                if entries.len() >= wanted || !more {
                    break;
                }
            },
        }
        if entries.len() > limit {
            more = true;
            match edge {
                HistoryEdge::Before(_) => {
                    entries.drain(..entries.len() - limit);
                }
                HistoryEdge::After(_) => entries.truncate(limit),
            }
        }
        Ok(HistoryPage { entries, more })
    }

    /// The history entry at `position`, or `None` when the history shows nothing there: a copy, a
    /// row a rewind took, a row that only rewrites the context, a row of another session.
    pub async fn history_entry(
        &self,
        session_id: Uuid,
        position: i64,
    ) -> Result<Option<HistoryEntry>> {
        let stored = self
            .connection
            .call(move |connection| -> rusqlite::Result<_> {
                let mut statement = connection.prepare(&format!(
                    "SELECT {STORED_COLUMNS} FROM messages \
                     WHERE session_id = ?1 AND id = ?2 AND copy_of IS NULL"
                ))?;
                let found = statement
                    .query_map(
                        rusqlite::params![session_id.to_string(), position],
                        stored_row_with_id,
                    )?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                Ok(found)
            })
            .await
            .map_err(|error| {
                MekaError::Database(format!("failed to read a history entry: {error}"))
            })?;
        if stored.is_empty() {
            return Ok(None);
        }
        let rewound = self.rewound(session_id).await?;
        let below = self.compactions_before(session_id, position).await?;
        Ok(
            history_entries(decode_log_rows(stored, &self.warned_rows), &rewound, below)
                .into_iter()
                .next(),
        )
    }

    /// The position of the session's latest compaction, or `None` when it has had none.
    pub async fn last_compaction(&self, session_id: Uuid) -> Result<Option<i64>> {
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                connection.query_row(
                    "SELECT MAX(id) FROM messages WHERE session_id = ?1 AND kind = ?2",
                    rusqlite::params![session_id.to_string(), COMPACT_BOUNDARY_KIND],
                    |row| row.get::<_, Option<i64>>(0),
                )
            })
            .await
            .map_err(|error| {
                MekaError::Database(format!("failed to find the latest compaction: {error}"))
            })
    }

    /// Up to `rows` rows on the side of `edge` it names, copies left out, oldest first and as
    /// stored, and whether more lie past them: the one read every page of the log takes.
    async fn read_log_rows(
        &self,
        session_id: Uuid,
        edge: HistoryEdge,
        rows: usize,
    ) -> Result<(Vec<(i64, StoredMessage)>, bool)> {
        let fetch = i64::try_from(rows).unwrap_or(i64::MAX).saturating_add(1);
        let (sql, bound, newest_first) = match edge {
            HistoryEdge::Before(before) => (
                format!(
                    "SELECT {STORED_COLUMNS} FROM messages WHERE session_id = ?1 \
                     AND (?2 IS NULL OR id < ?2) AND copy_of IS NULL ORDER BY id DESC LIMIT ?3"
                ),
                before,
                true,
            ),
            HistoryEdge::After(after) => (
                format!(
                    "SELECT {STORED_COLUMNS} FROM messages WHERE session_id = ?1 AND id > ?2 \
                     AND copy_of IS NULL ORDER BY id ASC LIMIT ?3"
                ),
                Some(after),
                false,
            ),
        };
        let mut stored = self
            .connection
            .call(move |connection| -> rusqlite::Result<_> {
                let mut statement = connection.prepare(&sql)?;
                let found = statement
                    .query_map(
                        rusqlite::params![session_id.to_string(), bound, fetch],
                        stored_row_with_id,
                    )?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                Ok(found)
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to read the log: {error}")))?;
        let more = stored.len() > rows;
        stored.truncate(rows);
        if newest_first {
            stored.reverse();
        }
        Ok((stored, more))
    }

    /// How many compactions the session's log holds below `position`.
    pub async fn compactions_before(&self, session_id: Uuid, position: i64) -> Result<u64> {
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                connection.query_row(
                    "SELECT COUNT(*) FROM messages WHERE session_id = ?1 AND kind = ?2 AND id < ?3",
                    rusqlite::params![session_id.to_string(), COMPACT_BOUNDARY_KIND, position],
                    |row| row.get::<_, i64>(0),
                )
            })
            .await
            .map(|count| count.max(0) as u64)
            .map_err(|error| MekaError::Database(format!("failed to count compactions: {error}")))
    }

    /// The events that produce the model's view, as [`Self::load_view_events`] reads them, each
    /// with its row's stamp.
    pub async fn load_view_events_with_stamps(
        &self,
        session_id: Uuid,
    ) -> Result<Vec<(EventStamp, meka_base::conversation::Event)>> {
        let stored = self
            .load_rows(session_id, RowRange::FromLastBoundary)
            .await?;
        Ok(decode_rows(stored, &self.warned_rows))
    }

    /// For each of `positions`, the position of the row it stands for in history: the row itself,
    /// or for a copy a compaction kept, the row its chain of copies starts from, since a turn kept
    /// by two compactions is a copy of a copy. A position no row of the session holds is absent. A
    /// link that does not point back down the log ends the chain, so a hand-edited one cannot loop.
    pub async fn original_positions(
        &self,
        session_id: Uuid,
        positions: Vec<i64>,
    ) -> Result<std::collections::HashMap<i64, i64>> {
        if positions.is_empty() {
            return Ok(std::collections::HashMap::new());
        }
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                let placeholders = vec!["?"; positions.len()].join(",");
                let mut statement = connection.prepare(&format!(
                    "WITH RECURSIVE chain(start, id, copy_of) AS ( \
                         SELECT id, id, copy_of FROM messages \
                         WHERE session_id = ? AND id IN ({placeholders}) \
                         UNION ALL \
                         SELECT chain.start, m.id, m.copy_of FROM chain \
                         JOIN messages m ON m.id = chain.copy_of AND m.id < chain.id \
                     ) \
                     SELECT chain.start, chain.id FROM chain \
                     WHERE NOT EXISTS (SELECT 1 FROM messages o \
                                       WHERE o.id = chain.copy_of AND o.id < chain.id)"
                ))?;
                let session = session_id.to_string();
                let parameters: Vec<&dyn rusqlite::ToSql> = std::iter::once(&session as _)
                    .chain(positions.iter().map(|position| position as _))
                    .collect();
                let found = statement
                    .query_map(parameters.as_slice(), |row| {
                        Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
                    })?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                Ok(found.into_iter().collect())
            })
            .await
            .map_err(|error| {
                MekaError::Database(format!("failed to read the rows copies stand for: {error}"))
            })
    }

    /// How many times this session has been compacted, i.e. its compaction *generation*.
    ///
    /// Read from the database rather than the in-memory log because that log begins at the most
    /// recent boundary, whether [`Self::load_view_events`] hydrated it there or
    /// [`meka_base::conversation::Conversation::prune_compacted_events`] cut it there, so it holds
    /// at most one no matter how many compactions have run. Every boundary is still its own row
    /// here.
    ///
    /// Worth surfacing to the model: a fourth summary-of-a-summary has lost far more than a first,
    /// and an agent that knows its generation can compensate by writing to memory more readily.
    pub async fn count_compactions(&self, session_id: Uuid) -> Result<u64> {
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                connection.query_row(
                    "SELECT COUNT(*) FROM messages WHERE session_id = ?1 AND kind = ?2",
                    rusqlite::params![session_id.to_string(), COMPACT_BOUNDARY_KIND],
                    |row| row.get::<_, i64>(0),
                )
            })
            .await
            .map(|count| count.max(0) as u64)
            .map_err(|error| MekaError::Database(format!("failed to count compactions: {error}")))
    }

    /// The session a bare `meka -r` resumes: the most recently touched one a host can actually
    /// drive.
    ///
    /// Root sessions only, like [`Self::list_sessions`]'s default, and for a sharper reason than
    /// tidiness. A sub-agent's row is touched by its own turns, so a sub-agent still running when
    /// its parent's turn ends (which `agent_spawn`'s `background` parameter makes ordinary) sorts
    /// above the session the user was actually in.
    /// `meka_runtime::assembly::refuse_a_spawned_session` refuses a sub-agent, so picking one would
    /// dead-end `-r` on a session the user never named, with no way to ask for the next one down.
    ///
    /// [`spawned_session_sql`] rather than `parent_session_id IS NULL`, so the filter answers the
    /// same question the refusal does. An imported sub-agent has no parent link and is refused all
    /// the same, so keying on the link alone would let `-r` select one and then decline it:
    /// exactly the dead-end above, and permanent, because nothing newer can outrank it.
    ///
    /// With a project, the most recent root session on it: `-r --project <name>` resumes the
    /// user's latest work there rather than wherever they were last.
    pub async fn last_session_id(&self, project: Option<&str>) -> Result<Option<Uuid>> {
        let project = project.map(str::to_string);
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                let result: std::result::Result<String, _> = connection.query_row(
                    &format!(
                        "SELECT id FROM sessions
                         WHERE NOT {} AND {} AND (?1 IS NULL OR project = ?1)
                         ORDER BY updated_at DESC LIMIT 1",
                        spawned_session_sql(""),
                        whole_session_sql("")
                    ),
                    rusqlite::params![project],
                    |row| row.get(0),
                );

                match result {
                    Ok(id_str) => {
                        let uuid = Uuid::parse_str(&id_str).map_err(|error| {
                            rusqlite::Error::InvalidParameterName(error.to_string())
                        })?;
                        Ok(Some(uuid))
                    }
                    Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
                    Err(error) => Err(error),
                }
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to get last session: {error}")))
    }

    /// Resolve what a user typed for a session to one id: a full UUID that exists, or a prefix that
    /// matches exactly one session.
    ///
    /// A full id that is not there is [`meka_base::error::MekaError::SessionNotFound`], the refusal
    /// every host maps; the prefix errors are [`meka_base::error::MekaError::Usage`], because the
    /// words are for the person who typed the value.
    pub async fn resolve_session_id(&self, value: &str) -> Result<Uuid> {
        if let Ok(id) = value.parse::<Uuid>() {
            if !self.session_exists(id).await? {
                return Err(meka_base::error::MekaError::SessionNotFound(id));
            }
            return Ok(id);
        }

        let matches = self.find_sessions_by_prefix(value).await?;
        match matches.as_slice() {
            [] => Err(meka_base::error::MekaError::Usage(format!(
                "no session matches prefix '{value}'"
            ))),
            [one] => Ok(*one),
            _ => {
                let listing: Vec<String> = matches.iter().map(Uuid::to_string).collect();
                // "at least" once the scan's own bound is reached, because the count would
                // otherwise be the cap rather than the truth. Every id it did fetch
                // is named either way, which is what the caller needs to pick one.
                Err(meka_base::error::MekaError::Usage(format!(
                    "ambiguous prefix '{}' matches {}{} sessions: {}",
                    value,
                    if matches.len() >= PREFIX_MATCH_CAP {
                        "at least "
                    } else {
                        ""
                    },
                    matches.len(),
                    listing.join(", "),
                )))
            }
        }
    }

    /// Whether a row with this id is in the store.
    pub async fn session_exists(&self, session_id: Uuid) -> Result<bool> {
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                let count: i64 = connection.query_row(
                    "SELECT COUNT(*) FROM sessions WHERE id = ?1",
                    rusqlite::params![session_id.to_string()],
                    |row| row.get(0),
                )?;
                Ok(count > 0)
            })
            .await
            .map_err(|error| {
                MekaError::Database(format!("failed to check session existence: {error}"))
            })
    }

    /// Every session id in the store, which is the set a prefix is resolved against.
    ///
    /// A listing filters (`-n`, and sub-agent sessions hidden by default) while
    /// [`Self::find_sessions_by_prefix`] does not. Sizing the printed id column against the rows
    /// alone would therefore print a prefix that every command taking one refuses as ambiguous.
    pub async fn all_session_ids(&self) -> Result<Vec<String>> {
        self.connection
            .call(|connection| -> rusqlite::Result<_> {
                let mut statement = connection.prepare(&format!(
                    "SELECT id FROM sessions WHERE {}",
                    whole_session_sql("")
                ))?;
                let ids = statement
                    .query_map([], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<String>>>()?;
                Ok(ids)
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to list session ids: {error}")))
    }

    /// Resolve a session-ID prefix (e.g. `d64`) to the matching full UUIDs.
    ///
    /// Behind every command that takes a session id, so none of them needs the whole UUID typed.
    /// Capped at [`PREFIX_MATCH_CAP`] matches; ordered most-recent-first so the caller's "ambiguous
    /// prefix" listing leads with the session the user most likely meant.
    ///
    /// Anything outside the UUID alphabet (`0-9a-fA-F-`) returns an empty list, both because such
    /// a prefix can't match any real session ID and to keep SQL `LIKE` wildcards (`%`, `_`) from
    /// sneaking through.
    pub(crate) async fn find_sessions_by_prefix(&self, prefix: &str) -> Result<Vec<Uuid>> {
        if !meka_base::text::is_usable_id_prefix(prefix) {
            return Ok(Vec::new());
        }
        let pattern = format!("{prefix}%");
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                let mut statement = connection.prepare(
                    // Two is all a caller needs: one match resolves, and any second makes it
                    // ambiguous. A cap reported verbatim reads as the count, so the refusal says
                    // "at least" once the cap is hit and names every id it fetched, which is why
                    // fetching a bounded few is enough.
                    &format!(
                        "SELECT id FROM sessions WHERE id LIKE ?1 AND {} \
                         ORDER BY updated_at DESC LIMIT {PREFIX_MATCH_CAP}",
                        whole_session_sql("")
                    ),
                )?;
                let rows = statement.query_map(rusqlite::params![pattern], |row| {
                    let id: String = row.get(0)?;
                    Ok(id)
                })?;
                let mut ids = Vec::new();
                for row in rows {
                    if let Ok(uuid) = Uuid::parse_str(&row?) {
                        ids.push(uuid);
                    }
                }
                Ok(ids)
            })
            .await
            .map_err(|error| {
                MekaError::Database(format!("failed to find sessions by prefix: {error}"))
            })
    }

    /// List sessions: the pinned ones first, newest pin on top, then the rest most recently updated
    /// first. When `include_children` is `false`, sub-agent sessions
    /// (rows with non-NULL `parent_session_id`) are hidden; they're persisted for audit/debug but
    /// shouldn't clutter the user's view of their own conversations. Set to `true` to surface them,
    /// e.g. via `meka session list --include-children`.
    ///
    /// `cwd_filter`, if `Some`, restricts the result set to sessions whose persisted `cwd` matches
    /// the given path. Rows with NULL `cwd` are excluded: a session created by
    /// `create_session(None, "test-profile".to_string())` recorded no cwd to match against.
    ///
    /// `cursor`, if `Some`, is a previous `next_cursor` value from this method; rows are returned
    /// strictly *after* the cursor in the listing's order. Returns `(rows, next_cursor)`;
    /// `next_cursor` is `Some` iff there is at least one more row past `limit`. A cursor this
    /// method did not issue is refused with [`MekaError::Usage`], the caller's to fix.
    pub async fn list_sessions(
        &self,
        limit: u32,
        cursor: Option<&str>,
        filter: &SessionFilter,
    ) -> Result<(Vec<SessionSummary>, Option<String>)> {
        self.list_sessions_titled_within(
            limit,
            cursor,
            filter,
            meka_base::conversation::TITLE_CHARS,
        )
        .await
    }

    /// [`Self::list_sessions`] with each derived title cut to `title_chars` rather than the
    /// [`meka_base::conversation::TITLE_CHARS`] every wire carries, for a surface that lays the
    /// title out itself and has the room, as the sessions screen does.
    pub async fn list_sessions_titled_within(
        &self,
        limit: u32,
        cursor: Option<&str>,
        filter: &SessionFilter,
        title_chars: usize,
    ) -> Result<(Vec<SessionSummary>, Option<String>)> {
        let cursor_decoded = match cursor {
            Some(token) => Some(decode_list_cursor(token)?),
            None => None,
        };
        let (filter_clauses, filter_parameters) = filter.sql_terms();

        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                let whole = whole_session_sql("s.");
                let mut clauses: Vec<&str> = vec![&whole];
                clauses.extend(filter_clauses.iter().map(String::as_str));
                if cursor_decoded.is_some() {
                    // Keyset on the listing's own order, strictly past the cursor row: the pinned
                    // group first, each group by its time, and the id as the tie-break so two
                    // sessions sharing a timestamp page stably.
                    clauses.push(
                        "((s.pinned_at IS NOT NULL) < :cursor_pinned \
                          OR ((s.pinned_at IS NOT NULL) = :cursor_pinned \
                              AND (COALESCE(s.pinned_at, s.updated_at) < :cursor_key \
                                   OR (COALESCE(s.pinned_at, s.updated_at) = :cursor_key \
                                       AND s.id < :cursor_id))))",
                    );
                }
                let where_clause = if clauses.is_empty() {
                    String::new()
                } else {
                    format!("WHERE {}", clauses.join(" AND "))
                };
                let title_row = TITLE_ROW_WHERE_SQL.as_str();
                let (turn_columns, latest_turn_join) =
                    (super::turns::TURN_COLUMNS, super::turns::LATEST_TURN_JOIN);
                let query = format!(
                    "SELECT s.id, s.created_at, s.updated_at, s.working_directory, s.permission, s.capabilities_json, s.additional_workspace_directories_json, s.parent_session_id, s.profile, s.approvals,
                            s.title, s.pinned_at, s.project,
                            COALESCE(
                              (SELECT content FROM messages
                               WHERE {title_row}
                               ORDER BY id ASC LIMIT 1),
                              ''
                            ) AS title_content,
                            {SPENT_COLUMNS},
                            {turn_columns}
                     FROM sessions s
                     {latest_turn_join}
                     {where_clause}
                     ORDER BY (s.pinned_at IS NOT NULL) DESC,
                              COALESCE(s.pinned_at, s.updated_at) DESC,
                              s.id DESC
                     LIMIT :limit",
                );
                let mut statement = connection.prepare(&query)?;

                // Fetch one extra row to detect whether a next page exists without a second COUNT
                // query. Zero is every row, with no page after it.
                let fetch_limit: i64 = match limit {
                    0 => -1,
                    limit => i64::from(limit).saturating_add(1),
                };
                let mut params: Vec<(&str, &dyn rusqlite::ToSql)> = Vec::new();
                params.push((":limit", &fetch_limit));
                for (name, value) in &filter_parameters {
                    params.push((name, value));
                }
                if let Some(cursor) = &cursor_decoded {
                    params.push((":cursor_pinned", &cursor.pinned));
                    params.push((":cursor_key", &cursor.key));
                    params.push((":cursor_id", &cursor.id));
                }

                let rows = statement.query_map(params.as_slice(), |row| {
                    let id_str: String = row.get(0)?;
                    let created_at: String = row.get(1)?;
                    let updated_at: String = row.get(2)?;
                    let cwd: Option<String> = row.get(3)?;
                    let permission: Option<String> = row.get(4)?;
                    let capabilities_json: Option<String> = row.get(5)?;
                    let additional_roots_json: Option<String> = row.get(6)?;
                    let parent_id: Option<String> = row.get(7)?;
                    let profile: String = row.get(8)?;
                    let approvals: bool = row.get(9)?;
                    let set_title: Option<String> = row.get(10)?;
                    let title_set = set_title.is_some();
                    let pinned_at: Option<String> = row.get(11)?;
                    let project: String = row.get(12)?;
                    let title = effective_title(set_title, &id_str, row.get(13)?, title_chars);
                    let spent = spent_from_row(row, 14)?;
                    let last_turn = latest_turn_from_row(row, 19)?;
                    Ok((
                        id_str,
                        created_at,
                        updated_at,
                        cwd,
                        permission,
                        capabilities_json,
                        additional_roots_json,
                        parent_id,
                        profile,
                        project,
                        approvals,
                        (title, title_set),
                        pinned_at,
                        last_turn,
                        spent,
                    ))
                })?;

                let mut summaries = Vec::new();
                for row in rows {
                    let (
                        id_str,
                        created_at,
                        updated_at,
                        cwd,
                        permission,
                        capabilities_json,
                        additional_roots_json,
                        parent_id,
                        profile,
                        project,
                        approvals,
                        (title, title_set),
                        pinned_at,
                        last_turn,
                        spent,
                    ) = row?;
                    let id = Uuid::parse_str(&id_str).map_err(|error| {
                        rusqlite::Error::InvalidParameterName(error.to_string())
                    })?;
                    summaries.push(SessionSummary {
                        id,
                        created_at,
                        updated_at,
                        title,
                        title_set,
                        cwd: cwd.map(PathBuf::from),
                        permission: meka_base::permission::parse_recorded_permission(
                            permission.as_deref(),
                            &format_args!("session {id}"),
                        ),
                        approvals,
                        profile,
                        project,
                        capabilities_json,
                        additional_roots: decode_additional_roots(additional_roots_json.as_deref()),
                        parent_id: parent_id.as_deref().and_then(session_id_in),
                        pinned_at,
                        last_turn,
                        turn_count: spent.0,
                        usage: spent.1,
                    });
                }
                Ok(summaries)
            })
            .await
            .map(|mut rows| {
                let next_cursor = if limit > 0 && rows.len() > limit as usize {
                    rows.truncate(limit as usize);
                    rows.last().map(encode_list_cursor)
                } else {
                    None
                };
                (rows, next_cursor)
            })
            .map_err(|error| MekaError::Database(format!("failed to list sessions: {error}")))
    }

    /// Fetch a single session by id without scanning the full list. Returns `Ok(None)` if the
    /// session doesn't exist. Used by ACP's `session/load` to verify the requested session exists
    /// and to surface its persisted cwd back to the client.
    pub async fn session_info(&self, id: Uuid) -> Result<Option<SessionSummary>> {
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                let title_row = TITLE_ROW_WHERE_SQL.as_str();
                let (turn_columns, latest_turn_join) =
                    (super::turns::TURN_COLUMNS, super::turns::LATEST_TURN_JOIN);
                let mut statement = connection.prepare(&format!(
                    "SELECT s.id, s.created_at, s.updated_at, s.working_directory, s.permission, s.capabilities_json, s.additional_workspace_directories_json, s.parent_session_id, s.profile, s.approvals,
                            s.title, s.pinned_at, s.project,
                            COALESCE(
                              (SELECT content FROM messages
                               WHERE {title_row}
                               ORDER BY id ASC LIMIT 1),
                              ''
                            ) AS title_content,
                            {SPENT_COLUMNS},
                            {turn_columns}
                     FROM sessions s
                     {latest_turn_join}
                     WHERE s.id = ?1",
                ))?;
                let mut rows = statement.query_map(rusqlite::params![id.to_string()], |row| {
                    let id_str: String = row.get(0)?;
                    let created_at: String = row.get(1)?;
                    let updated_at: String = row.get(2)?;
                    let cwd: Option<String> = row.get(3)?;
                    let permission: Option<String> = row.get(4)?;
                    let capabilities_json: Option<String> = row.get(5)?;
                    let additional_roots_json: Option<String> = row.get(6)?;
                    let parent_id: Option<String> = row.get(7)?;
                    let profile: String = row.get(8)?;
                    let approvals: bool = row.get(9)?;
                    let set_title: Option<String> = row.get(10)?;
                    let title_set = set_title.is_some();
                    let pinned_at: Option<String> = row.get(11)?;
                    let project: String = row.get(12)?;
                    let title = effective_title(set_title, &id_str, row.get(13)?, meka_base::conversation::TITLE_CHARS);
                    let spent = spent_from_row(row, 14)?;
                    let last_turn = latest_turn_from_row(row, 19)?;
                    Ok((
                        id_str,
                        created_at,
                        updated_at,
                        cwd,
                        permission,
                        capabilities_json,
                        additional_roots_json,
                        parent_id,
                        profile,
                        project,
                        approvals,
                        (title, title_set),
                        pinned_at,
                        last_turn,
                        spent,
                    ))
                })?;
                match rows.next() {
                    Some(row) => {
                        let (
                            id_str,
                            created_at,
                            updated_at,
                            cwd,
                            permission,
                            capabilities_json,
                            additional_roots_json,
                            parent_id,
                            profile,
                            project,
                            approvals,
                            (title, title_set),
                            pinned_at,
                            last_turn,
                            spent,
                        ) = row?;
                        let id = Uuid::parse_str(&id_str).map_err(|error| {
                            rusqlite::Error::InvalidParameterName(error.to_string())
                        })?;
                        Ok(Some(SessionSummary {
                            id,
                            created_at,
                            updated_at,
                            title,
                            title_set,
                            cwd: cwd.map(PathBuf::from),
                            permission: meka_base::permission::parse_recorded_permission(
                                permission.as_deref(),
                                &format_args!("session {id}"),
                            ),
                            approvals,
                            profile,
                            project,
                            additional_roots: decode_additional_roots(
                                additional_roots_json.as_deref(),
                            ),
                            capabilities_json,
                            parent_id: parent_id
                                .as_deref()
                                .and_then(session_id_in),
                            pinned_at,
                            last_turn,
                            turn_count: spent.0,
                            usage: spent.1,
                        }))
                    }
                    None => Ok(None),
                }
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to fetch session: {error}")))
    }

    /// Take a session's lock, then read its row, in that order, so what the caller reads is what it
    /// now owns.
    ///
    /// Read first, a row's level, directory or profile can move under another process between the
    /// read and the lock (`meka -r --profile`, a `PATCH` on a server sharing the store), and the
    /// new holder then runs on a snapshot nobody else agrees with. The door for every host that
    /// makes a persisted session resident: a screen or one-shot resume, `serve`'s re-attach,
    /// ACP's `session/load` and `session/resume`. A host that refuses a sub-agent does so
    /// before this, on the spawn terms, which never move;
    /// `meka_runtime::assembly::refuse_a_spawned_session` says why that answer has to arrive ahead
    /// of `SessionLocked`.
    ///
    /// [`MekaError::SessionLocked`] when another process holds it. [`MekaError::SessionNotFound`]
    /// when the row is gone, in which case the claim's file goes with it, since an id a client can
    /// name would otherwise leave one per attempt.
    pub async fn open_session_row(&self, session_id: Uuid) -> Result<(FileLock, SessionSummary)> {
        let lock = self.lock_session(session_id)?;
        let Some(summary) = self.session_info(session_id).await? else {
            self.discard_unused_claim(Ok(lock), session_id);
            return Err(MekaError::SessionNotFound(session_id));
        };
        Ok((lock, summary))
    }

    /// Make `session` a sub-agent of `parent`, for tests about what a listing or a search hides.
    #[cfg(test)]
    pub(crate) async fn mark_spawned_for_test(&self, session: Uuid, parent: Uuid) {
        self.run_sql_for_test(&format!(
            "UPDATE sessions SET parent_session_id = '{parent}' WHERE id = '{session}'"
        ))
        .await;
    }

    /// Run one statement against the store, for a test that has to damage or inspect it in a
    /// way no door offers.
    #[cfg(any(test, feature = "testing"))]
    #[allow(
        clippy::expect_used,
        reason = "a test fixture panics on failure by design"
    )]
    pub async fn run_sql_for_test(&self, sql: &str) {
        let sql = sql.to_string();
        self.connection
            .call(move |connection| -> rusqlite::Result<_> { connection.execute_batch(&sql) })
            .await
            .expect("the statement runs");
    }

    /// Run `function` against the store's one connection and answer what it answered, for a test
    /// above that writes or reads a row no door of the store does.
    #[cfg(any(test, feature = "testing"))]
    #[allow(
        clippy::expect_used,
        reason = "a test fixture panics on failure by design"
    )]
    pub async fn call_for_test<F, R>(&self, function: F) -> R
    where
        F: FnOnce(&mut rusqlite::Connection) -> rusqlite::Result<R> + Send + 'static,
        R: Send + 'static,
    {
        self.connection
            .call(function)
            .await
            .expect("the statement runs")
    }

    /// Backdate a session's `updated_at`, for tests that need one to look old to the retention
    /// sweep. Lives here because `connection` is private to this module, so tests in other modules
    /// have no other way to age a row.
    #[cfg(any(test, feature = "testing"))]
    pub async fn set_session_updated_at_for_test(
        &self,
        session_id: uuid::Uuid,
        updated_at: &str,
    ) -> Result<()> {
        let updated_at = updated_at.to_string();
        let rows = self
            .connection
            .call(move |connection| -> rusqlite::Result<_> {
                connection.execute(
                    "UPDATE sessions SET updated_at = ?1 WHERE id = ?2",
                    rusqlite::params![updated_at, session_id.to_string()],
                )
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to backdate session: {error}")))?;
        // A typo'd id would otherwise backdate nothing and leave the test asserting against a
        // session that was never aged, which reads as the sweep failing to match.
        if rows != 1 {
            return Err(MekaError::Database(format!(
                "expected to backdate 1 session, updated {rows}"
            )));
        }
        Ok(())
    }

    /// Sweep sessions no turn has touched inside the retention window, leaving alone any that
    /// another Meka process currently has open.
    ///
    /// The lock check is not a nicety. `updated_at` is bumped by turns only, and resuming a session
    /// does not touch it, so a screen left sitting at its prompt past the window is a perfect
    /// candidate for deletion while a human is looking at it. Any start that goes through
    /// `async_main` runs this sweep, so without it a completely unrelated `meka` in another
    /// terminal destroys the live session and announces `deleted 1 session(s)`; the operator's
    /// next turn runs against the provider and *then* fails on a foreign-key violation, with the
    /// answer paid for and lost, and every later turn in that screen fails the same way.
    ///
    /// A root is locked with every sub-agent under it, since the cascade takes them: a child
    /// spawned with `background: true` keeps its lock for as long as it runs, after its parent's
    /// turn has ended and released the parent's.
    pub async fn delete_expired_sessions(
        &self,
        retention: std::time::Duration,
    ) -> Result<SessionSweep> {
        // Both steps can blow up on an absurd `retention`, and this takes user input straight from
        // `--older-than-days`, so a run of digits must not panic. `TimeDelta` overflows around
        // 10^11 days; subtracting from the current time overflows far sooner, around 96.4 million.
        // Both fall back to a ~100-year window, which matches nothing and so keeps every session:
        // the sane reading of "delete anything older than forever".
        let now = self.clock.now();
        #[allow(
            clippy::expect_used,
            reason = "36,500 days back from now is within `DateTime`'s range"
        )]
        let fallback = now
            .checked_sub_signed(chrono::TimeDelta::days(36_500))
            .expect("100 years before now is representable");
        let cutoff = chrono::TimeDelta::from_std(retention)
            .ok()
            .and_then(|retention| now.checked_sub_signed(retention))
            .unwrap_or(fallback);
        let cutoff_str = cutoff.to_rfc3339();
        let cutoff_for_delete = cutoff_str.clone();

        let expired: Vec<Uuid> = self
            .connection
            .call(move |connection| -> rusqlite::Result<_> {
                // Roots alone, with `EXPIRABLE` saying why; the cascade takes each root's
                // sub-agents, and their messages, scratchpad entries and blobs with them.
                //
                // Selected rather than deleted outright, because which of these rows may go is not
                // a question the database can answer: it depends on which of them another process
                // has open. [`Self::delete_the_unattached_among`] re-applies the same condition
                // inside the delete, so splitting one statement into two does not open a window
                // where a schedule created in between is cascaded away by a decision taken before
                // it existed.
                let mut statement = connection.prepare(&format!(
                    "SELECT id FROM sessions WHERE updated_at < ?1 AND {EXPIRABLE}"
                ))?;
                let ids = statement
                    .query_map(rusqlite::params![cutoff_str], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<String>>>()?;
                Ok(ids)
            })
            .await
            .map_err(|error| {
                MekaError::Database(format!("failed to list expired sessions: {error}"))
            })?
            .into_iter()
            .filter_map(|id| session_id_in(&id))
            .collect();

        self.delete_the_unattached_among(&expired, EXPIRABLE, Some(cutoff_for_delete.as_str()))
            .await
    }

    /// Delete every turn that ended before `cutoff` and that a compaction has since summarized,
    /// in one session or in every session: its rows, its record, and the blobs nothing references
    /// afterward. The search index follows the rows through its delete trigger. Inbox items and
    /// background outcomes go once they have been delivered or withdrawn for longer than the
    /// window, since that is when a turn consumed their words.
    ///
    /// Only rows before a session's latest `compact_boundary` row can go, because the model's view
    /// is that row and everything after it, so a deletion there would take words out of the
    /// context the model works from. A session never compacted loses nothing: its whole log is the
    /// view. Within that bound a row is dated as [`ROW_AGE_SQL`] dates it.
    ///
    /// A turn's record goes once none of its rows remain, so a turn split by a compaction inside
    /// it keeps its record while its rows after the boundary stand. No lock is taken: nothing a
    /// running process holds reads below its view, and a screen paging its history reads by id
    /// and tolerates a gap.
    ///
    /// The rows are chosen once and deleted in short transactions: a first sweep over a long
    /// archive takes seconds, and one transaction that long would hold the write lock past the
    /// busy timeout of a second process mid-turn. A session's rows are read only when its oldest
    /// row below the boundary is itself expired: rows are appended in time order, so when that
    /// one is inside the window nothing below the boundary is out of it, to within a boundary a
    /// compaction wrote inside a turn, which goes with that turn's rows once its end has aged.
    /// That is what keeps the sweep at the start of every turn, and the hourly one over every
    /// session, at a few indexed reads when there is nothing to take.
    pub async fn delete_expired_turns(
        &self,
        cutoff: chrono::DateTime<chrono::Utc>,
        scope: Option<Uuid>,
    ) -> Result<TurnSweep> {
        /// Rows deleted per transaction: a few milliseconds each with the index trigger, so a
        /// writer in another process waits for one chunk, not for the sweep.
        const ROWS_PER_TRANSACTION: usize = 2_000;

        let cutoff = cutoff.to_rfc3339();
        let scope_id = scope.map(|id| id.to_string());
        // The scope is spliced in as text rather than bound as a nullable parameter: an `?3 IS
        // NULL OR session_id = ?3` is planned without knowing which, and the turn start sweep of
        // one session must not scan every session's rows.
        // A copy a fork or an import is still writing is judged by none of its rows: its latest
        // boundary may not have arrived yet.
        let scope_clause = if scope_id.is_some() {
            format!("WHERE s.id = ?3 AND {}", whole_session_sql("s."))
        } else {
            format!("WHERE {}", whole_session_sql("s."))
        };
        let parameters: Vec<String> = [cutoff.clone(), COMPACT_BOUNDARY_KIND.to_string()]
            .into_iter()
            .chain(scope_id.clone())
            .collect();
        // Each session's latest boundary, found once per statement by walking the sessions and
        // taking each one's through the `(session_id, kind)` index, rather than by scanning every
        // row for the kind. A session with none is absent, and the join is what spares it.
        let latest_boundaries = format!(
            "latest AS (SELECT session_id, boundary FROM (SELECT s.id AS session_id, (SELECT \
             MAX(b.id) FROM messages b WHERE b.session_id = s.id AND b.kind = ?2) AS boundary \
             FROM sessions s {scope_clause}) WHERE boundary IS NOT NULL)"
        );
        // The sessions whose oldest row below the boundary is expired: the only ones with rows
        // to read, by the order rows are appended in.
        let due_sessions = format!(
            "due AS (SELECT session_id, boundary FROM latest WHERE (SELECT {ROW_AGE_SQL} < ?1 \
             FROM messages m WHERE m.session_id = latest.session_id AND m.id < latest.boundary \
             ORDER BY m.id LIMIT 1))"
        );
        let failed = |error: super::connection::Error| {
            MekaError::Database(format!("failed to delete expired turns: {error}"))
        };

        let (expired_rows, sessions): (Vec<i64>, std::collections::BTreeSet<String>) = self
            .connection
            .call({
                let parameters = parameters.clone();
                let latest_boundaries = latest_boundaries.clone();
                move |connection| -> rusqlite::Result<_> {
                    // `CROSS JOIN` pins the loop order: the due sessions outside, their rows
                    // inside. Left to itself the planner scans every message row and dates each
                    // before probing `due`, which is the whole archive on every empty sweep.
                    let mut statement = connection.prepare(&format!(
                        "WITH {latest_boundaries}, {due_sessions}
                         SELECT m.id, m.session_id FROM due
                         CROSS JOIN messages m
                           ON m.session_id = due.session_id AND m.id < due.boundary
                         WHERE {ROW_AGE_SQL} < ?1
                         ORDER BY m.id"
                    ))?;
                    let rows = statement
                        .query_map(rusqlite::params_from_iter(parameters.iter()), |row| {
                            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                        })?
                        .collect::<rusqlite::Result<Vec<(i64, String)>>>()?;
                    Ok(rows.into_iter().unzip())
                }
            })
            .await
            .map_err(failed)?;

        let mut rows = 0_u64;
        for chunk in expired_rows.chunks(ROWS_PER_TRANSACTION) {
            let chunk = chunk.to_vec();
            rows += self
                .connection
                .call(move |connection| -> rusqlite::Result<u64> {
                    // Immediate, so a second process mid-write makes this wait rather than fail
                    // on the upgrade from a read to the delete.
                    let transaction = connection
                        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                    // A copy a compaction kept of a row going now is what history shows of it
                    // from here on, so the turn stays in every history while the model reads it.
                    super::search::release_copies_of(&transaction, &chunk)?;
                    let placeholders = vec!["?"; chunk.len()].join(",");
                    let deleted = transaction.execute(
                        &format!("DELETE FROM messages WHERE id IN ({placeholders})"),
                        rusqlite::params_from_iter(chunk.iter()),
                    )?;
                    transaction.commit()?;
                    Ok(deleted as u64)
                })
                .await
                .map_err(failed)?;
        }

        let turns = self
            .connection
            .call(move |connection| -> rusqlite::Result<u64> {
                let transaction = connection
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                // A turn's age is its rows' age, so an expired turn in a compacted session has no
                // rows left that the sweep chose; one no row names at all is gone whole, unless a
                // copy a compaction kept still says it, which history names it by. Any row, not
                // only those at or above the boundary: a compaction landing since the rows were
                // chosen moves the boundary over rows nobody chose, and its record would go with
                // them standing. The turns still named are gathered once, not once per turn.
                let turns = transaction.execute(
                    &format!(
                        "WITH {latest_boundaries}
                         DELETE FROM turns WHERE id IN (
                             SELECT t.id FROM turns t
                             JOIN latest ON latest.session_id = t.session_id
                             WHERE COALESCE(t.ended_at, t.started_at) < ?1
                               AND t.id NOT IN (
                                   SELECT m.turn_id FROM messages m
                                   JOIN latest ON latest.session_id = m.session_id
                                   WHERE m.turn_id IS NOT NULL)
                               AND t.id NOT IN (
                                   SELECT m.said_turn_id FROM messages m
                                   JOIN latest ON latest.session_id = m.session_id
                                   WHERE m.said_turn_id IS NOT NULL))"
                    ),
                    rusqlite::params_from_iter(parameters.iter()),
                )?;
                // An item or an outcome is dated by when it left the pending state: that is when
                // a turn consumed it. One still pending is a turn's to deliver, however old.
                let scope_clause = if scope_id.is_some() {
                    "AND session_id = ?2"
                } else {
                    ""
                };
                let parameters: Vec<&str> = std::iter::once(cutoff.as_str())
                    .chain(scope_id.as_deref())
                    .collect();
                transaction.execute(
                    &format!(
                        "DELETE FROM inbox_items
                         WHERE (delivered_at < ?1 OR withdrawn_at < ?1) {scope_clause}"
                    ),
                    rusqlite::params_from_iter(parameters.iter()),
                )?;
                transaction.execute(
                    &format!("DELETE FROM background_tasks WHERE delivered_at < ?1 {scope_clause}"),
                    rusqlite::params_from_iter(parameters.iter()),
                )?;
                if rows > 0 {
                    super::blobs::sweep_unreferenced_blobs(&transaction)?;
                }
                transaction.commit()?;
                Ok(turns as u64)
            })
            .await
            .map_err(failed)?;
        let sweep = TurnSweep {
            turns,
            rows,
            sessions: sessions
                .iter()
                .filter_map(|id| Uuid::parse_str(id).ok())
                .collect(),
        };
        // A session's own sweep runs at the start of its every turn; the merge is left to the
        // store-wide sweep, whose caller is not waiting to send a request.
        if sweep.rows > 0 && scope.is_none() {
            self.optimize_search_index().await?;
        }
        Ok(sweep)
    }

    /// Whether the model's view of a session holds a turn that ended before `cutoff`: the
    /// condition under which a sweep could delete nothing and a compaction has to run first. The
    /// boundary row itself is never a reason, or a session compacted once would compact on every
    /// turn after its summary aged. A row's age is the sweep's reading of it.
    pub async fn view_holds_a_turn_older_than(
        &self,
        session_id: Uuid,
        cutoff: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool> {
        let cutoff = cutoff.to_rfc3339();
        self.connection
            .call(move |connection| -> rusqlite::Result<bool> {
                connection.query_row(
                    &format!(
                        "SELECT EXISTS (
                             SELECT 1 FROM messages m
                             WHERE m.session_id = ?1 {VIEW_FLOOR_SQL}
                               AND m.kind <> ?2
                               AND {ROW_AGE_SQL} < ?3)"
                    ),
                    rusqlite::params![session_id.to_string(), COMPACT_BOUNDARY_KIND, cutoff],
                    |row| row.get(0),
                )
            })
            .await
            .map_err(|error| {
                MekaError::Database(format!("failed to read the view's oldest turn: {error}"))
            })
    }

    /// Delete every one of `candidates` whose lock this process can take, and report what it left.
    ///
    /// The lock is held across the delete rather than probed and released, because the window
    /// between a probe and a `DELETE` is exactly long enough for another process to attach and
    /// start a turn on a row that is about to vanish underneath it.
    ///
    /// `still_eligible` is a SQL predicate re-applied inside the delete, so the statement decides
    /// on the rows as they are rather than on a list read earlier. Selecting candidates and then
    /// deleting them by id is two statements, and a condition checked only in the first can stop
    /// being true in between: the retention sweep's "no schedule ahead of it" is the case that
    /// matters, because a schedule created against a sub-agent child in that gap would be cascaded
    /// away with a parent nothing has locked. A `&'static str` and never anything derived from
    /// input; `""` for a caller with no further condition, which is `--all`.
    ///
    /// Chunked because a lock is an open file descriptor: a sweep over ten thousand expired
    /// sessions would otherwise hold ten thousand at once and hit the process limit, turning a
    /// housekeeping pass into a hard failure. The chunk is the unit of both locking and deleting,
    /// so no lock is held longer than its own statement.
    ///
    /// Every candidate is locked as a tree, root and sub-agents, since its deletion cascades to
    /// them: a sub-agent another process is running keeps its root, and is reported as left open.
    /// The callers hand in roots, so no tree is locked twice.
    pub(super) async fn delete_the_unattached_among(
        &self,
        candidates: &[Uuid],
        still_eligible: &'static str,
        // The `updated_at` cutoff the candidates were selected under, re-applied inside the
        // delete for the same reason `still_eligible` is: a session resumed and released between
        // the select and the delete has a fresh `updated_at`, and the stale list still names it.
        updated_before: Option<&str>,
    ) -> Result<SessionSweep> {
        /// Locks held and sessions deleted per statement. Counted in locks rather than candidates,
        /// since a root locked as a tree holds one per member: well under SQLite's parameter
        /// ceiling (32,766), and under the usual descriptor limit of 1024 with room for the store's
        /// own. A tree larger than this is one batch on its own.
        const CHUNK: usize = 100;

        let mut sweep = SessionSweep::default();
        let mut held: Vec<(Uuid, Vec<FileLock>)> = Vec::new();
        let mut held_locks = 0;
        let mut candidates = candidates.iter().peekable();
        while let Some(id) = candidates.next() {
            match self.lock_tree(*id).await {
                Ok(locks) => {
                    held_locks += locks.len();
                    held.push((*id, locks));
                }
                // Not "someone has it" but "we could not ask", which is the same answer here:
                // a session this process cannot establish a claim on is one it must not
                // delete. Counted as attached so the caller still reports incomplete coverage.
                Err(_) => sweep.attached_elsewhere += 1,
            }
            if held.is_empty() || (held_locks < CHUNK && candidates.peek().is_some()) {
                continue;
            }
            let batch = std::mem::take(&mut held);
            held_locks = 0;
            sweep.deleted += self
                .delete_held_batch(batch, still_eligible, updated_before)
                .await?;
        }
        if sweep.deleted > 0 {
            self.optimize_search_index().await?;
        }
        self.prune_orphan_lock_files().await;
        Ok(sweep)
    }

    /// Delete the sessions of `held`, whose locks this process holds, in one statement narrowed
    /// by `still_eligible` and `updated_before`; how many went. The locks are released here,
    /// ahead of the lock-file sweep that refuses to unlink a file it cannot lock.
    async fn delete_held_batch(
        &self,
        held: Vec<(Uuid, Vec<FileLock>)>,
        still_eligible: &str,
        updated_before: Option<&str>,
    ) -> Result<u64> {
        let ids: Vec<String> = held.iter().map(|(id, _)| id.to_string()).collect();
        let updated_before = updated_before.map(str::to_string);
        let still_eligible = still_eligible.to_string();
        let deleted = self
            .connection
            .call(move |connection| -> rusqlite::Result<_> {
                let placeholders = vec!["?"; ids.len()].join(",");
                let cutoff_clause = match &updated_before {
                    Some(_) => format!(" AND updated_at < ?{}", ids.len() + 1),
                    None => String::new(),
                };
                let parameters: Vec<String> = ids
                    .iter()
                    .cloned()
                    .chain(updated_before.iter().cloned())
                    .collect();
                let transaction = connection.transaction()?;
                let deleted = transaction.execute(
                    &format!(
                        "DELETE FROM sessions WHERE id IN ({}){}{}",
                        placeholders,
                        match still_eligible.as_str() {
                            "" => String::new(),
                            predicate => format!(" AND {predicate}"),
                        },
                        cutoff_clause
                    ),
                    rusqlite::params_from_iter(parameters.iter()),
                )?;
                super::blobs::sweep_unreferenced_blobs(&transaction)?;
                transaction.commit()?;
                Ok(deleted)
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to delete sessions: {error}")))?;
        drop(held);
        Ok(deleted as u64)
    }

    /// Move what a host may move on a session's row, in one statement, bumping `updated_at`.
    ///
    /// The one writer for every column a session carries once it exists: the level, the approvals
    /// switch, the working directory, the profile and the additional roots. Every door builds a
    /// [`SessionPatch`] and lands here, so the `updated_at` rule is stated once: any column that
    /// moves bumps it, roots included. Activating roots looks like how a session is being opened
    /// rather than activity in it, but a column that moves without the timestamp is invisible to
    /// every reader keyed on it (the idle sweep, `session/list` order, a client's change
    /// detection), and a door that wants no bump sends nothing, which is what every door does for a
    /// value the row already holds.
    ///
    /// `cwd` is stored as the path's `to_string_lossy()` form, UTF-8 being the only text SQLite
    /// has. An empty patch writes nothing. A patch for a row that is gone is
    /// [`MekaError::SessionNotFound`], and one naming a project the store does not have is
    /// [`Store::require_project`]'s refusal, asked in the write's transaction, with nothing
    /// written.
    ///
    /// **What a failed write costs is decided by the caller.** A session's own change writes the
    /// row before anything moves and is refused when the write fails (`meka_runtime::session`). The
    /// opening of a stored session fails when it cannot write the profile or the project asked for
    /// it, or the session would run on an account, or in a project, its row does not name, and
    /// warns and opens all the same when it cannot write the level or the workspace asked for it; a
    /// session being created is discarded when its roots cannot be written
    /// (`meka_runtime::process`).
    pub async fn update_session(&self, session_id: Uuid, patch: SessionPatch) -> Result<()> {
        if patch.is_empty() {
            return Ok(());
        }
        let moves_updated_at = patch.moves_updated_at();
        let SessionPatch {
            permission,
            approvals,
            cwd,
            profile,
            project,
            roots,
            title,
            pinned,
        } = patch;
        let permission = permission.map(|level| level.to_string());
        let cwd = cwd.map(|path| path.to_string_lossy().into_owned());
        // `Some(None)` clears the column: the difference between "leave the roots" and "no roots".
        let roots = match roots {
            Some(roots) => Some(encode_additional_roots(&roots)?),
            None => None,
        };
        let id = session_id.to_string();
        let now = self.clock.now().to_rfc3339();
        let changed = self
            .connection
            .call(move |connection| -> rusqlite::Result<_> {
                // Immediate, so no removal lands between the question below and the write: the
                // door that took the name asked before this write, and a row moved onto a project
                // the store lacks is a session that refuses to open.
                let transaction = connection
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                if let Some(project) = project.as_deref().filter(|project| !project.is_empty())
                    && let Some(refusal) = super::projects::unknown_project(&transaction, project)?
                {
                    return Ok(Decided::Refused(refusal));
                }
                // Column names come from this list and never from a caller; only the values are
                // bound.
                let mut assignments = Vec::new();
                let mut params: Vec<(&str, &dyn rusqlite::ToSql)> = vec![(":id", &id)];
                if moves_updated_at {
                    assignments.push("updated_at = :now");
                    params.push((":now", &now));
                }
                if let Some(permission) = &permission {
                    assignments.push("permission = :permission");
                    params.push((":permission", permission));
                }
                if let Some(approvals) = &approvals {
                    assignments.push("approvals = :approvals");
                    params.push((":approvals", approvals));
                }
                if let Some(cwd) = &cwd {
                    assignments.push("working_directory = :cwd");
                    params.push((":cwd", cwd));
                }
                if let Some(profile) = &profile {
                    assignments.push("profile = :profile");
                    params.push((":profile", profile));
                }
                if let Some(project) = &project {
                    assignments.push("project = :project");
                    params.push((":project", project));
                }
                if let Some(roots) = &roots {
                    assignments.push("additional_workspace_directories_json = :roots");
                    params.push((":roots", roots));
                }
                if let Some(title) = &title {
                    assignments.push("title = :title");
                    params.push((":title", title));
                }
                match pinned {
                    // A pin already set keeps its time, so re-pinning does not move the session
                    // among the pins.
                    Some(true) => {
                        assignments.push("pinned_at = COALESCE(pinned_at, :now)");
                        if !moves_updated_at {
                            params.push((":now", &now));
                        }
                    }
                    Some(false) => assignments.push("pinned_at = NULL"),
                    None => {}
                }
                let changed = transaction.execute(
                    &format!(
                        "UPDATE sessions SET {} WHERE id = :id",
                        assignments.join(", ")
                    ),
                    params.as_slice(),
                )?;
                transaction.commit()?;
                Ok(Decided::Done(changed))
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to update session: {error}")))?
            .into_result()?;
        if changed == 0 {
            return Err(MekaError::SessionNotFound(session_id));
        }
        Ok(())
    }

    /// Erase a row's level, which no door does, for the tests that need a row without one.
    #[cfg(any(test, feature = "testing"))]
    pub async fn erase_recorded_permission(&self, session_id: Uuid) -> Result<()> {
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                connection.execute(
                    "UPDATE sessions SET permission = NULL WHERE id = ?1",
                    rusqlite::params![session_id.to_string()],
                )?;
                Ok(())
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to erase the level: {error}")))
    }

    /// Empty a session's event log and scratchpad, for tests that reuse a row.
    #[cfg(any(test, feature = "testing"))]
    pub async fn clear_messages(&self, session_id: Uuid) -> Result<()> {
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                connection.execute(
                    "DELETE FROM scratchpad_entries WHERE session_id = ?1",
                    rusqlite::params![session_id.to_string()],
                )?;

                connection.execute(
                    "DELETE FROM messages WHERE session_id = ?1",
                    rusqlite::params![session_id.to_string()],
                )?;

                connection.execute(
                    "UPDATE sessions SET updated_at = ?1 WHERE id = ?2",
                    rusqlite::params![chrono::Utc::now().to_rfc3339(), session_id.to_string()],
                )?;
                Ok(())
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to clear messages: {error}")))
    }

    /// Delete a session this caller already owns, with every sub-agent under it, refusing with
    /// [`MekaError::SessionLocked`] while another holder has any of the sub-agents open.
    ///
    /// Deliberately does *not* consult the session's own lock, because every caller here is
    /// holding it already or is acting on a row nothing can have locked: the HTTP handler evicting
    /// its own entry, the GC dropping a session it served. Taking the lock in those cases would
    /// *refuse* the caller its own session (`flock` is per open file description rather than per
    /// process, so a second descriptor contends with the first), and `try_write` is non-blocking,
    /// so what it produces is a spurious [`MekaError::SessionLocked`] rather than a hang. The
    /// sub-agents are not the caller's: the cascade takes them, so each is locked first, as
    /// [`Self::delete_session_unless_attached`] locks them.
    ///
    /// A caller acting on a session it has never met wants
    /// [`Self::delete_session_unless_attached`] instead. A sub-agent tool is not an owner either:
    /// the child it created may be running in the background under its own lock, and so may a
    /// sub-agent of that child.
    pub async fn delete_session(&self, session_id: Uuid) -> Result<bool> {
        self.delete_session_holding(session_id, SubAgentLocks::default())
            .await
    }

    /// [`Self::delete_session`] for an owner that asked for its sub-agents' locks ahead of the
    /// delete ([`Self::lock_sub_agents`]) and hands them over as `held`: only a sub-agent `held`
    /// lacks is locked now, since a second lock on one this process holds would refuse the owner
    /// its own.
    pub async fn delete_session_holding(
        &self,
        session_id: Uuid,
        held: SubAgentLocks,
    ) -> Result<bool> {
        let held = self.lock_the_sub_agents(session_id, &[], held).await?;
        let deleted = self.delete_session_row(session_id).await?;
        drop(held);
        self.prune_orphan_lock_files().await;
        Ok(deleted)
    }

    /// Delete a root session whose tree is [`EXPIRABLE`], and nothing else: what an idle server
    /// may take from under nobody, by the rule the retention sweep follows, so a pin, a schedule or
    /// an open inbox item anywhere in the tree keeps it. `false` when the row was spared or is
    /// gone. The caller holds the root's lock; the sub-agents' are taken as
    /// [`Self::delete_session`] takes them.
    pub async fn delete_session_if_expirable(&self, session_id: Uuid) -> Result<bool> {
        let held = self.lock_sub_agents(session_id, &[]).await?;
        let deleted = self
            .connection
            .call(move |connection| -> rusqlite::Result<_> {
                let transaction = connection.transaction()?;
                let deleted = transaction.execute(
                    &format!("DELETE FROM sessions WHERE id = ?1 AND {EXPIRABLE}"),
                    rusqlite::params![session_id.to_string()],
                )?;
                super::blobs::sweep_unreferenced_blobs(&transaction)?;
                transaction.commit()?;
                Ok(deleted > 0)
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to delete session: {error}")))?;
        drop(held);
        self.prune_orphan_lock_files().await;
        Ok(deleted)
    }

    /// The row half of a delete, without the lock-directory sweep, so a caller holding this
    /// session's lock can drop it before the sweep runs rather than blocking its own cleanup.
    pub(super) async fn delete_session_row(&self, session_id: Uuid) -> Result<bool> {
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                // ON DELETE CASCADE on `messages.session_id`, `scratchpad_entries.session_id`, and
                // `sessions.parent_session_id` sweeps own-session rows + any sub-agent children +
                // their messages/scratchpad_entries in a single statement.
                let transaction = connection.transaction()?;
                let deleted = transaction
                    .execute("DELETE FROM sessions WHERE id = ?1", rusqlite::params![
                        session_id.to_string()
                    ])?;
                // The cascade took the references; the bytes nothing else names go with them, in
                // the same transaction so a crash cannot leave them behind.
                super::blobs::sweep_unreferenced_blobs(&transaction)?;
                transaction.commit()?;
                Ok(deleted > 0)
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to delete session: {error}")))
    }

    /// Delete a session and every sub-agent under it, refusing with [`MekaError::SessionLocked`]
    /// while another holder has any of them open. The door for a caller acting on a session it
    /// does not hold: `meka session remove`, the servers' deletes of a session they have not
    /// loaded, and `agent_delete`.
    ///
    /// The plain door would cascade the rows away underneath a conversation that carries on until
    /// its next turn fails on a foreign-key violation. The sub-agents are locked too, since the
    /// cascade takes them: one spawned with `background: true` may be running after its parent's
    /// turn ended. Every id is locked before the one statement runs, root first, so the refusal
    /// names the session that is busy and nothing is deleted ahead of it.
    pub async fn delete_session_unless_attached(&self, session_id: Uuid) -> Result<bool> {
        let held = self.lock_tree(session_id).await?;
        let deleted = self.delete_session_row(session_id).await?;
        // Released before the sweep: it will not unlink a file it cannot lock, and these are the
        // files.
        drop(held);
        self.prune_orphan_lock_files().await;
        Ok(deleted)
    }

    /// The locks on a session and every sub-agent under it, root first, or the
    /// [`MekaError::SessionLocked`] of the first one another process holds. Nothing is held when
    /// the refusal comes back.
    async fn lock_tree(&self, root: Uuid) -> Result<Vec<FileLock>> {
        let mut held = Vec::new();
        // Every row under the root, an unfinished copy included: deleting the root takes it, and
        // the process writing it holds its lock.
        for row in self.load_tree(root, "1").await? {
            held.push(self.lock_session(row.id)?);
        }
        Ok(held)
    }

    /// The locks on every sub-agent under `root`, the root's own excepted, which its caller holds:
    /// [`Self::lock_tree`] for an owner, or the [`MekaError::SessionLocked`] of the first one
    /// another holder has open, nothing held then. Each of `except` is left out with every
    /// sub-agent under it: the owner's sub-agents at work, which hold their own locks until they
    /// end. What an owner asks ahead of whatever its delete stops, and hands to
    /// [`Self::delete_session_holding`].
    pub async fn lock_sub_agents(&self, root: Uuid, except: &[Uuid]) -> Result<SubAgentLocks> {
        self.lock_the_sub_agents(root, except, SubAgentLocks::default())
            .await
    }

    /// `held` with the lock of every sub-agent under `root` it lacks, but each of `except` and the
    /// sub-agents under it: the one walk every owner's lock of its sub-agents is.
    async fn lock_the_sub_agents(
        &self,
        root: Uuid,
        except: &[Uuid],
        mut held: SubAgentLocks,
    ) -> Result<SubAgentLocks> {
        let mut left_out: std::collections::HashSet<Uuid> = except.iter().copied().collect();
        // Root first, then by depth: a row's parent is met before it.
        for row in self.load_tree(root, "1").await? {
            if row.id == root {
                continue;
            }
            if left_out.contains(&row.id)
                || row
                    .parent_id
                    .is_some_and(|parent| left_out.contains(&parent))
            {
                left_out.insert(row.id);
                continue;
            }
            if !held.0.iter().any(|(locked, _)| *locked == row.id) {
                held.0.push((row.id, self.lock_session(row.id)?));
            }
        }
        Ok(held)
    }

    /// Delete every session no other Meka process has open, and report what was left behind.
    ///
    /// Roots alone, each locked and deleted with its sub-agents: the cascade takes them anyway,
    /// and a child listed on its own would be counted as left open and then taken with its root.
    pub async fn delete_all_sessions(&self) -> Result<SessionSweep> {
        let ids: Vec<Uuid> = self
            .connection
            .call(move |connection| -> rusqlite::Result<_> {
                let mut statement = connection
                    .prepare("SELECT id FROM sessions WHERE parent_session_id IS NULL")?;
                let ids = statement
                    .query_map([], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<String>>>()?;
                Ok(ids)
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to list sessions: {error}")))?
            .into_iter()
            .filter_map(|id| session_id_in(&id))
            .collect();
        // No further condition: `--all` means every session nobody else has open, schedules
        // included. Sparing a schedule-owning session here would make the command quietly not mean
        // what it says.
        self.delete_the_unattached_among(&ids, "", None).await
    }
}

#[cfg(test)]
mod tests;

#[cfg(any(test, feature = "testing"))]
impl ImportSessionRecord {
    /// A session of no parent, turn or event, created at `created_at` on `test-profile` with the
    /// spawn terms `subagent_spec_json` when it has any, to be imported as `new_id`, for a test
    /// above.
    pub fn for_test(new_id: Uuid, created_at: String, subagent_spec_json: Option<String>) -> Self {
        Self {
            new_id,
            new_parent_id: None,
            created_at,
            cwd: None,
            permission: meka_base::permission::Permission::Read,
            approvals: false,
            capabilities_json: None,
            additional_roots: Vec::new(),
            subagent_spec_json,
            profile: "test-profile".to_string(),
            project: String::new(),
            title: None,
            pinned_at: None,
            stats: meka_base::stats::SessionStatsSnapshot::default(),
            turns: Vec::new(),
            events: Vec::new(),
            scratchpad_entries: Vec::new(),
        }
    }

    /// The profile the session is imported onto, for a test above.
    pub fn profile_for_test(&self) -> &str {
        &self.profile
    }

    /// The roots beyond its directory the session is imported with, for a test above.
    pub fn additional_roots_for_test(&self) -> &[PathBuf] {
        &self.additional_roots
    }
}

#[cfg(any(test, feature = "testing"))]
impl LogRow {
    /// Where the row was said, for a copy a compaction kept, for a test above.
    pub fn said_for_test(&self) -> Option<&SaidStamp> {
        self.said.as_ref()
    }
}

#[cfg(any(test, feature = "testing"))]
impl Store {
    /// [`Self::SUBAGENT_SPEC_PROFILE_KEY`], for a test above.
    pub const SUBAGENT_SPEC_PROFILE_KEY_FOR_TEST: &'static str = Self::SUBAGENT_SPEC_PROFILE_KEY;
}

#[cfg(any(test, feature = "testing"))]
impl SessionMetaRow {
    /// The row of `id`, a sub-agent of `parent` on `test-profile` with nothing else set, for a
    /// test above.
    pub fn child_for_test(id: Uuid, parent: Uuid) -> Self {
        Self {
            id,
            parent_id: Some(parent),
            created_at: String::new(),
            updated_at: String::new(),
            cwd: None,
            permission: None,
            approvals: false,
            capabilities_json: None,
            additional_roots: Vec::new(),
            subagent_spec_json: None,
            profile: "test-profile".to_string(),
            project: String::new(),
            title: None,
            pinned_at: None,
        }
    }
}
