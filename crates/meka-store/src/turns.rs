//! The `turns` table: one row per turn that began, however it ended, and the id every message
//! row a turn added carries. A turn is the unit a client reasons about (the feed names it, the
//! history groups by it, usage and outcome belong to it), so it is a row rather than something
//! each reader derives for itself.

use std::sync::Arc;

use meka_base::{
    error::{MekaError, Result},
    turn::{CancelReason, TurnEnding, TurnError, TurnRecord, TurnSource, TurnStatus, TurnUsage},
};
use rusqlite::OptionalExtension;
use uuid::Uuid;

/// The turns table, on a store's connection.
pub struct TurnStore {
    connection: Arc<super::connection::Connection>,
    clock: meka_base::clock::Clock,
}

/// The columns of one turn, aliased `t`, in the order [`turn_from_row`] reads them.
pub(super) const TURN_COLUMNS: &str = "t.id, t.source, t.started_at, t.ended_at, t.status, \
     t.stop_reason, t.error_type, t.detail, t.input_tokens, t.output_tokens, \
     t.cache_creation_input_tokens, t.cache_read_input_tokens, t.cancel_reason, t.profile, \
     t.permission, t.refusal";

/// The join that puts a session's latest turn beside its row as `t`, every column NULL for a
/// session no turn has begun on. The latest by when it began, whatever its state: a turn the
/// process died under is the latest fact about the session, not something to hide behind the
/// one before it.
pub(super) const LATEST_TURN_JOIN: &str = "LEFT JOIN turns t ON t.id = (SELECT id FROM turns \
     WHERE session_id = s.id ORDER BY started_at DESC, id DESC LIMIT 1)";

/// One turn from the [`TURN_COLUMNS`] starting at column `offset`, or `None` when the join
/// found no turn. A status word Meka cannot read is a row nothing here wrote, and is warned
/// about rather than invented; a `source` or `permission` it cannot read, which a record cannot
/// stand without, fails the read.
pub(super) fn turn_from_row(
    row: &rusqlite::Row<'_>,
    offset: usize,
) -> rusqlite::Result<Option<TurnRecord>> {
    match read_turn(row, offset)? {
        None => Ok(None),
        Some(Ok(turn)) => Ok(Some(turn)),
        Some(Err(unreadable)) => Err(rusqlite::Error::FromSqlConversionFailure(
            unreadable.column,
            rusqlite::types::Type::Text,
            unreadable.error.into(),
        )),
    }
}

/// [`turn_from_row`] for the latest turn a listing joins beside a session's row
/// ([`LATEST_TURN_JOIN`]): one whose `source` or `permission` this build cannot read is none,
/// warned about, so a damaged turn costs its session the latest turn the listing shows rather
/// than failing every listing that reaches the session.
pub(super) fn latest_turn_from_row(
    row: &rusqlite::Row<'_>,
    offset: usize,
) -> rusqlite::Result<Option<TurnRecord>> {
    match read_turn(row, offset)? {
        None => Ok(None),
        Some(Ok(turn)) => Ok(Some(turn)),
        Some(Err(unreadable)) => {
            tracing::warn!(
                "turn {id} records a {what} Meka cannot read: {error}",
                id = unreadable.id,
                what = unreadable.what,
                error = unreadable.error
            );
            Ok(None)
        }
    }
}

/// A column of a turn's row a record cannot stand without, which this build cannot read.
struct UnreadableTurn {
    id: Uuid,
    column: usize,
    what: &'static str,
    error: String,
}

/// The turn at `offset`, or which column of it a record cannot stand without does not read.
fn read_turn(
    row: &rusqlite::Row<'_>,
    offset: usize,
) -> rusqlite::Result<Option<std::result::Result<TurnRecord, UnreadableTurn>>> {
    let Some(id) = row.get::<_, Option<String>>(offset)? else {
        return Ok(None);
    };
    let id = Uuid::parse_str(&id)
        .map_err(|error| rusqlite::Error::InvalidParameterName(error.to_string()))?;
    let status = match row.get::<_, Option<String>>(offset + 4)? {
        Some(word) => match word.parse::<TurnStatus>() {
            Ok(status) => Some(status),
            Err(error) => {
                tracing::warn!("turn {id} records an ending Meka cannot read: {error}");
                None
            }
        },
        None => None,
    };
    let failure = match (
        row.get::<_, Option<String>>(offset + 7)?,
        row.get::<_, Option<String>>(offset + 15)?,
    ) {
        (_, Some(refusal)) => match serde_json::from_str(&refusal) {
            Ok(refusal) => Some(meka_base::error::RecordedFailure::Refusal(refusal)),
            Err(error) => {
                tracing::warn!("turn {id} records a refusal Meka cannot read: {error}");
                None
            }
        },
        (Some(detail), None) => Some(meka_base::error::RecordedFailure::Sentence(detail)),
        (None, None) => None,
    };
    let error = match (row.get::<_, Option<String>>(offset + 6)?, failure) {
        (Some(name), Some(failure)) => match meka_base::error::ErrorKind::from_name(&name) {
            Some(kind) => Some(TurnError { kind, failure }),
            None => {
                tracing::warn!("turn {id} records an error type Meka cannot read: {name}");
                None
            }
        },
        _ => None,
    };
    let stop_reason = match row.get::<_, Option<String>>(offset + 5)? {
        Some(word) => match word.parse::<meka_base::conversation::StopReason>() {
            Ok(stop_reason) => Some(stop_reason),
            Err(error) => {
                tracing::warn!("turn {id} records a stop reason Meka cannot read: {error}");
                None
            }
        },
        None => None,
    };
    let reason = match row.get::<_, Option<String>>(offset + 12)? {
        Some(word) => match word.parse::<CancelReason>() {
            Ok(reason) => Some(reason),
            Err(error) => {
                tracing::warn!("turn {id} records a cancel reason Meka cannot read: {error}");
                None
            }
        },
        None => None,
    };
    let source = match row.get::<_, String>(offset + 1)?.parse() {
        Ok(source) => source,
        Err(error) => {
            return Ok(Some(Err(UnreadableTurn {
                id,
                column: offset + 1,
                what: "source",
                error,
            })));
        }
    };
    let permission = match row.get::<_, String>(offset + 14)?.parse() {
        Ok(permission) => permission,
        Err(error) => {
            return Ok(Some(Err(UnreadableTurn {
                id,
                column: offset + 14,
                what: "permission level",
                error,
            })));
        }
    };
    Ok(Some(Ok(TurnRecord {
        id,
        source,
        started_at: row.get(offset + 2)?,
        permission,
        ended_at: row.get(offset + 3)?,
        status,
        stop_reason,
        error,
        reason,
        profile: row.get(offset + 13)?,
        usage: TurnUsage {
            input_tokens: row.get::<_, i64>(offset + 8)?.max(0) as u64,
            output_tokens: row.get::<_, i64>(offset + 9)?.max(0) as u64,
            cache_creation_input_tokens: row.get::<_, i64>(offset + 10)?.max(0) as u64,
            cache_read_input_tokens: row.get::<_, i64>(offset + 11)?.max(0) as u64,
        },
    })))
}

impl TurnStore {
    /// A handle on the table over `connection`, stamping by `clock`.
    pub(crate) fn new(
        connection: Arc<super::connection::Connection>,
        clock: meka_base::clock::Clock,
    ) -> Self {
        Self { connection, clock }
    }

    /// Record that a turn began; the rows the turn writes name it by this id, and
    /// [`Self::close_turn`] records how it ended.
    pub async fn open_turn(
        &self,
        session_id: Uuid,
        turn_id: Uuid,
        source: TurnSource,
        permission: meka_base::permission::Permission,
        started_at: &str,
    ) -> Result<()> {
        let source = source.name();
        let started_at = started_at.to_string();
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                connection.execute(
                    "INSERT INTO turns (id, session_id, source, permission, started_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    rusqlite::params![
                        turn_id.to_string(),
                        session_id.to_string(),
                        source,
                        permission.name(),
                        started_at
                    ],
                )?;
                Ok(())
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to open the turn: {error}")))
    }

    /// Every turn of a session, oldest first: what an archive carries.
    pub(crate) async fn load_turns(&self, session_id: Uuid) -> Result<Vec<TurnRecord>> {
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                let mut statement = connection.prepare(&format!(
                    "SELECT {TURN_COLUMNS} FROM turns t
                     WHERE t.session_id = ?1
                     ORDER BY t.started_at ASC, t.id ASC"
                ))?;
                let turns = statement
                    .query_map(rusqlite::params![session_id.to_string()], |row| {
                        turn_from_row(row, 0)
                    })?
                    .collect::<rusqlite::Result<Vec<Option<TurnRecord>>>>()?;
                Ok(turns.into_iter().flatten().collect::<Vec<TurnRecord>>())
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to load turns: {error}")))
    }

    /// [`Self::load_turns`], for a test above.
    #[cfg(any(test, feature = "testing"))]
    pub async fn load_turns_for_test(&self, session_id: Uuid) -> Result<Vec<TurnRecord>> {
        self.load_turns(session_id).await
    }

    /// Record how a turn ended.
    pub async fn close_turn(&self, turn_id: Uuid, ending: &TurnEnding) -> Result<()> {
        let ending = ending.clone();
        let ended_at = self.clock.now().to_rfc3339();
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                let (detail, refusal) =
                    failure_columns(ending.error.as_ref().map(|error| &error.failure))?;
                connection.execute(
                    "UPDATE turns SET
                         ended_at = ?2,
                         status = ?3,
                         stop_reason = ?4,
                         error_type = ?5,
                         detail = ?6,
                         input_tokens = ?7,
                         output_tokens = ?8,
                         cache_creation_input_tokens = ?9,
                         cache_read_input_tokens = ?10,
                         cancel_reason = ?11,
                         profile = ?12,
                         refusal = ?13
                     WHERE id = ?1",
                    rusqlite::params![
                        turn_id.to_string(),
                        ended_at,
                        ending.status.name(),
                        ending
                            .stop_reason
                            .map(meka_base::conversation::StopReason::name),
                        ending.error.as_ref().map(|error| error.kind.name()),
                        detail,
                        ending.usage.input_tokens as i64,
                        ending.usage.output_tokens as i64,
                        ending.usage.cache_creation_input_tokens as i64,
                        ending.usage.cache_read_input_tokens as i64,
                        ending.reason.map(CancelReason::name),
                        ending.profile,
                        refusal,
                    ],
                )?;
                Ok(())
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to close the turn: {error}")))
    }

    /// Close every turn of `session_id` that has no ending with `ending`, and answer which, oldest
    /// first: for a process that has just taken the session, whose previous holder is gone with
    /// its turns. Sound only under the session's lock, which says no other process runs one.
    pub async fn close_turns_left_open(
        &self,
        session_id: Uuid,
        ending: &TurnEnding,
    ) -> Result<Vec<Uuid>> {
        let open = self
            .connection
            .call(move |connection| -> rusqlite::Result<_> {
                let mut statement = connection.prepare(
                    "SELECT id FROM turns WHERE session_id = ?1 AND ended_at IS NULL
                     ORDER BY started_at ASC, id ASC",
                )?;
                let ids = statement
                    .query_map(rusqlite::params![session_id.to_string()], |row| {
                        row.get::<_, String>(0)
                    })?
                    .collect::<rusqlite::Result<Vec<String>>>()?;
                Ok(ids)
            })
            .await
            .map_err(|error| {
                MekaError::Database(format!("failed to read the turns left open: {error}"))
            })?;
        let mut closed = Vec::with_capacity(open.len());
        for id in open {
            let Ok(turn_id) = Uuid::parse_str(&id) else {
                tracing::warn!("turn row '{id}' of session {session_id} has no readable id");
                continue;
            };
            self.close_turn(turn_id, ending).await?;
            closed.push(turn_id);
        }
        Ok(closed)
    }

    /// A session's turns, newest first: at most `limit` of them, from the one before `before`
    /// when a cursor is given, and the id to pass back as `before` when more remain. A `before`
    /// that names no turn of the session is refused as [`MekaError::TurnNotFound`]: answered as an
    /// empty page, it would read as the end of the turns.
    pub async fn list_turns(
        &self,
        session_id: Uuid,
        limit: u32,
        before: Option<Uuid>,
    ) -> Result<(Vec<TurnRecord>, Option<Uuid>)> {
        let fetch = i64::from(limit).saturating_add(1);
        let page = self
            .connection
            .call(move |connection| -> rusqlite::Result<_> {
                // Among this session's turns alone: another session's would page this one from
                // where that turn began.
                let cursor: Option<(String, String)> = match before {
                    None => None,
                    Some(before) => {
                        let found = connection
                            .query_row(
                                "SELECT started_at, id FROM turns WHERE id = ?1 AND session_id = ?2",
                                rusqlite::params![before.to_string(), session_id.to_string()],
                                |row| Ok((row.get(0)?, row.get(1)?)),
                            )
                            .optional()?;
                        let Some(found) = found else {
                            return Ok(Err(before));
                        };
                        Some(found)
                    }
                };
                let (started_at, id) = cursor.unzip();
                let mut statement = connection.prepare(&format!(
                    "SELECT {TURN_COLUMNS} FROM turns t
                     WHERE t.session_id = ?1
                       AND (?2 IS NULL OR (t.started_at, t.id) < (?2, ?3))
                     ORDER BY t.started_at DESC, t.id DESC
                     LIMIT ?4"
                ))?;
                let turns = statement
                    .query_map(
                        rusqlite::params![session_id.to_string(), started_at, id, fetch],
                        |row| turn_from_row(row, 0),
                    )?
                    .collect::<rusqlite::Result<Vec<Option<TurnRecord>>>>()?;
                Ok(Ok(turns.into_iter().flatten().collect::<Vec<TurnRecord>>()))
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to list turns: {error}")))?;
        let mut turns = page.map_err(|turn| MekaError::TurnNotFound { turn })?;
        let next = if turns.len() > limit as usize {
            turns.truncate(limit as usize);
            turns.last().map(|turn| turn.id)
        } else {
            None
        };
        Ok((turns, next))
    }

    /// One turn of a session by id, or `None` when the session opened no turn under it.
    pub async fn get_turn(&self, session_id: Uuid, turn_id: Uuid) -> Result<Option<TurnRecord>> {
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                connection
                    .query_row(
                        &format!(
                            "SELECT {TURN_COLUMNS} FROM turns t WHERE t.id = ?1 AND t.session_id = ?2"
                        ),
                        rusqlite::params![turn_id.to_string(), session_id.to_string()],
                        |row| turn_from_row(row, 0),
                    )
                    .or_else(|error| match error {
                        rusqlite::Error::QueryReturnedNoRows => Ok(None),
                        other => Err(other),
                    })
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to load the turn: {error}")))
    }
}

/// Write a turn an archive carries, in the caller's transaction, as the row it was: the import's
/// door, which already holds the session's own transaction.
pub(super) fn insert_turn_row(
    transaction: &rusqlite::Transaction<'_>,
    session_id: &str,
    turn: &super::export::ExportedTurn,
) -> rusqlite::Result<()> {
    let refusal = turn.refusal.as_ref().map(refusal_column).transpose()?;
    transaction.execute(
        "INSERT INTO turns (id, session_id, source, started_at, ended_at, status, stop_reason, \
         error_type, detail, input_tokens, output_tokens, cache_creation_input_tokens, \
         cache_read_input_tokens, cancel_reason, profile, permission, refusal)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
        rusqlite::params![
            turn.id,
            session_id,
            turn.source,
            turn.started_at,
            turn.ended_at,
            turn.status,
            turn.stop_reason,
            turn.error_type,
            turn.detail,
            turn.usage.input_tokens as i64,
            turn.usage.output_tokens as i64,
            turn.usage.cache_creation_input_tokens as i64,
            turn.usage.cache_read_input_tokens as i64,
            turn.cancel_reason,
            turn.profile,
            turn.permission,
            refusal,
        ],
    )?;
    Ok(())
}

/// What a failure writes into `detail` and `refusal`: one of the two, the other NULL.
fn failure_columns(
    failure: Option<&meka_base::error::RecordedFailure>,
) -> rusqlite::Result<(Option<String>, Option<String>)> {
    Ok(match failure {
        None => (None, None),
        Some(meka_base::error::RecordedFailure::Sentence(sentence)) => {
            (Some(sentence.clone()), None)
        }
        Some(meka_base::error::RecordedFailure::Refusal(refusal)) => {
            (None, Some(refusal_column(refusal)?))
        }
    })
}

/// A refusal as `turns.refusal` holds it, as JSON.
fn refusal_column(refusal: &meka_base::error::RecordedRefusal) -> rusqlite::Result<String> {
    serde_json::to_string(refusal)
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
}
