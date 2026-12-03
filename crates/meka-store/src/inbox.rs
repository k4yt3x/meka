//! The session inbox: the `inbox_items` table.
//!
//! A message for a session from outside its turn: an HTTP client, a parent agent steering a
//! worker, or a schedule's fire. A `steer` is read by the running turn at its next round boundary;
//! an `interrupt` cuts the answer the turn is streaming and is read at the boundary otherwise; a
//! `followup` waits for the turn to end. Any of them rides the opening of the next turn, or opens
//! one when nothing is running.
//!
//! An item is `pending` until its text is in the conversation log (`appended_at`), `appended` until
//! a request carrying it is accepted by the provider (`delivered_at`), and `withdrawn` when it was
//! taken back or given up on. `appended_at` is stamped by the same transaction that writes the
//! conversation row, in [`stamp_appended`], never on its own: a stamp without the row would make
//! the store claim the model was shown words it never saw. The stamps follow the log the other way
//! too: a prompt taken back out of it leaves its items `pending` again, whichever of the two stamps
//! they had ([`reset_pending_in`]).

use chrono::{DateTime, Utc};
use meka_base::{
    conversation::InboxClass,
    inbox::{Fire, InboxItem, InboxOrigin, InboxState},
};
use rusqlite::OptionalExtension;

use super::*;

/// The `class IN (...)` clause selecting `classes`, or nothing for every class. Built from
/// `name()`, which is why no value is bound.
fn class_clause(classes: &[InboxClass]) -> String {
    if classes.is_empty() {
        return String::new();
    }
    let names: Vec<String> = classes
        .iter()
        .map(|class| format!("'{}'", class.name()))
        .collect();
    format!(" AND class IN ({})", names.join(", "))
}

/// Where a fire's write left it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueuedFire {
    /// The item that stands for the fire now.
    pub item_id: Uuid,
    /// The id the waiting fire it joined had, when it joined one.
    pub replaces: Option<Uuid>,
    /// How many occurrences the item stands for now.
    pub(crate) occurrences: u32,
}

/// An item about to be enqueued, validated once for every door.
#[derive(Debug, Clone)]
pub struct NewInboxItem {
    pub(crate) session_id: Uuid,
    pub(crate) class: InboxClass,
    pub(crate) source: Option<String>,
    pub(crate) body: String,
    /// The bearer token that enqueued it, which scopes its idempotency key.
    pub(crate) token_id: Option<String>,
    pub(crate) idempotency_key: Option<String>,
}

impl NewInboxItem {
    /// Refuses a blank body: it costs a provider round-trip to deliver nothing, and the model
    /// cannot tell it from a message whose content went missing.
    pub fn from_parts(
        session_id: Uuid,
        class: InboxClass,
        source: Option<String>,
        body: impl Into<String>,
    ) -> Result<Self> {
        let body = body.into();
        if body.trim().is_empty() {
            return Err(MekaError::EmptyPrompt);
        }
        Ok(Self {
            session_id,
            class,
            source,
            body,
            token_id: None,
            idempotency_key: None,
        })
    }

    /// Scope a replayable submission to the token that made it.
    pub fn idempotent(mut self, token_id: String, key: String) -> Self {
        self.token_id = Some(token_id);
        self.idempotency_key = Some(key);
        self
    }
}

/// What [`InboxStore::enqueue`] answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Enqueued {
    pub id: Uuid,
    /// The key had been used before on this session, so the row is the earlier one.
    pub replayed: bool,
    /// The row as it stands after the call, the earlier one for a replayed key; none when it does
    /// not decode.
    pub item: Option<InboxItem>,
}

/// What a client's withdrawal found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Withdrawal {
    /// The row as the withdrawal left it; none when it does not decode.
    Withdrawn(Option<Box<InboxItem>>),
    /// The text is already in the conversation; only a turn can answer it now.
    AlreadyAppended,
    /// Delivered or withdrawn before, which is the same "nothing to take back" from outside.
    Closed,
    Missing,
}

/// An item a write changed, whatever changed in it: the state it was in before the write, none
/// for a row the write made, and the row as the write left it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedItem {
    /// Where the item stood before the write.
    pub was: Option<InboxState>,
    /// The row as the write left it.
    pub item: InboxItem,
}

/// The inbox's slice of the session database, handed out by
/// [`crate::Store::inbox_store`].
#[derive(Clone)]
pub struct InboxStore {
    pub(crate) connection: std::sync::Arc<super::connection::Connection>,
    clock: meka_base::clock::Clock,
}

const COLUMNS: &str = "id, session_id, class, source, body, created_at, attempts, appended_at, \
                       delivered_at, withdrawn_at, failure, not_before, last_error, schedule_id, \
                       gate_output, occurrences, due_at, fired_at";

/// A row is offered to a turn while its text is not yet in the log, it has not been taken back,
/// and any retry wait has passed.
const PENDING: &str = "appended_at IS NULL AND withdrawn_at IS NULL \
                       AND (not_before IS NULL OR not_before <= ?2)";

impl InboxStore {
    /// A handle on the table over `connection`, stamping by `clock`.
    pub(crate) fn new(
        connection: std::sync::Arc<super::connection::Connection>,
        clock: meka_base::clock::Clock,
    ) -> Self {
        Self { connection, clock }
    }

    /// What this handle reads as now, for a caller whose `now` is compared with the stamps it
    /// writes.
    pub fn clock(&self) -> &meka_base::clock::Clock {
        &self.clock
    }

    /// Record an item. A key already used on this session by the same token answers the earlier
    /// row rather than a second one, so a client that retries across a Meka restart enqueues once.
    pub async fn enqueue(&self, item: NewInboxItem) -> Result<Enqueued> {
        let id = Uuid::new_v4();
        let created_at = self.clock.now().to_rfc3339();
        self.connection
            .call(move |connection| -> rusqlite::Result<Enqueued> {
                // Immediate, because the read decides the write: a deferred transaction
                // upgrading under a second process's write would fail rather than wait.
                let transaction = connection
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                if let (Some(token_id), Some(key)) = (&item.token_id, &item.idempotency_key) {
                    let earlier: Option<String> = transaction
                        .query_row(
                            "SELECT id FROM inbox_items WHERE session_id = ?1 AND token_id = ?2 \
                             AND idempotency_key = ?3",
                            rusqlite::params![item.session_id.to_string(), token_id, key],
                            |row| row.get(0),
                        )
                        .optional()?;
                    if let Some(earlier) = earlier {
                        let found = raw_rows(&transaction, std::slice::from_ref(&earlier))?;
                        transaction.commit()?;
                        let id = Uuid::parse_str(&earlier).map_err(|error| {
                            rusqlite::Error::FromSqlConversionFailure(
                                0,
                                rusqlite::types::Type::Text,
                                Box::new(error),
                            )
                        })?;
                        let item = found.into_iter().next().and_then(|(_, row)| {
                            row.and_then(InboxRow::decode)
                                .inspect_err(|reason| {
                                    tracing::warn!("inbox item {id} does not read: {reason}");
                                })
                                .ok()
                        });
                        return Ok(Enqueued {
                            id,
                            replayed: true,
                            item,
                        });
                    }
                }
                let ((), mut made) = changing(&transaction, &[id.to_string()], || {
                    transaction.execute(
                        "INSERT INTO inbox_items \
                         (id, session_id, class, source, body, token_id, idempotency_key, \
                         created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                        rusqlite::params![
                            id.to_string(),
                            item.session_id.to_string(),
                            item.class.name(),
                            // The column was created NOT NULL and only this module reads it, so
                            // an empty string stands for nobody rather than a rebuild of the
                            // table.
                            item.source.unwrap_or_default(),
                            item.body,
                            item.token_id,
                            item.idempotency_key,
                            created_at,
                        ],
                    )?;
                    Ok(())
                })?;
                transaction.commit()?;
                Ok(Enqueued {
                    id,
                    replayed: false,
                    item: made.pop().map(|made| made.item),
                })
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to enqueue inbox item: {error}")))
    }

    /// One item by id.
    pub async fn get(&self, id: Uuid) -> Result<Option<InboxItem>> {
        let rows = self
            .query(
                &format!("SELECT {COLUMNS} FROM inbox_items WHERE id = ?1"),
                vec![id.to_string()],
            )
            .await?;
        Ok(rows.into_iter().next())
    }

    /// A session's items the model has not been shown a request for, oldest first.
    pub async fn list_open(&self, session_id: Uuid) -> Result<Vec<InboxItem>> {
        self.query(
            &format!(
                "SELECT {COLUMNS} FROM inbox_items WHERE session_id = ?1 \
                 AND delivered_at IS NULL AND withdrawn_at IS NULL ORDER BY created_at, rowid"
            ),
            vec![session_id.to_string()],
        )
        .await
    }

    /// The items a turn may append now, oldest first; every class when `classes` is empty. Reads
    /// only: the stamp is written with the conversation row, by [`stamp_appended`].
    pub async fn take_pending(
        &self,
        session_id: Uuid,
        classes: &[InboxClass],
        now: DateTime<Utc>,
    ) -> Result<Vec<InboxItem>> {
        let class_clause = class_clause(classes);
        self.query(
            &format!(
                "SELECT {COLUMNS} FROM inbox_items WHERE session_id = ?1 AND {PENDING}{class_clause} \
                 ORDER BY created_at, rowid"
            ),
            vec![session_id.to_string(), now.to_rfc3339()],
        )
        .await
    }

    /// Whether an item of `class` other than `except` is waiting to be appended: what a turn asks
    /// once a second while a provider call is in flight, so it costs one indexed count and reads
    /// no row. `except` is what the turn already carries: an item whose stamp is waiting on the
    /// prompt's own save is still pending, and is not news.
    pub async fn has_pending(
        &self,
        session_id: Uuid,
        class: InboxClass,
        now: DateTime<Utc>,
        except: &[Uuid],
    ) -> Result<bool> {
        #[cfg(any(test, feature = "testing"))]
        self.connection
            .interrupt_reads
            .one_session
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let session_id = session_id.to_string();
        let now = now.to_rfc3339();
        let class_clause = class_clause(&[class]);
        let except: Vec<String> = except.iter().map(Uuid::to_string).collect();
        self.connection
            .call(move |connection| -> rusqlite::Result<bool> {
                let mut statement = connection.prepare(&format!(
                    "SELECT id FROM inbox_items WHERE session_id = ?1 AND {PENDING}{class_clause}"
                ))?;
                let mut rows = statement.query(rusqlite::params![session_id, now])?;
                while let Some(row) = rows.next()? {
                    let id: String = row.get(0)?;
                    if !except.contains(&id) {
                        return Ok(true);
                    }
                }
                Ok(false)
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to read the inbox: {error}")))
    }

    /// The interrupts waiting now for any of `sessions`, as (session, item) pairs, oldest first:
    /// one read for every session whose turn is in flight, so the process asks once however many
    /// there are.
    pub async fn pending_interrupts(
        &self,
        sessions: &[Uuid],
        now: DateTime<Utc>,
    ) -> Result<Vec<(Uuid, Uuid)>> {
        #[cfg(any(test, feature = "testing"))]
        self.connection
            .interrupt_reads
            .busy_sessions
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if sessions.is_empty() {
            return Ok(Vec::new());
        }
        let sessions: Vec<String> = sessions.iter().map(Uuid::to_string).collect();
        let now = now.to_rfc3339();
        let class_clause = class_clause(&[InboxClass::Interrupt]);
        let rows: Vec<(String, String)> = self
            .connection
            .call(
                move |connection| -> rusqlite::Result<Vec<(String, String)>> {
                    // `?1` is unused by `PENDING`, which binds `?2`; the sessions follow it.
                    let listed = (0..sessions.len())
                        .map(|index| format!("?{}", index + 3))
                        .collect::<Vec<_>>()
                        .join(", ");
                    let mut statement = connection.prepare(&format!(
                        "SELECT session_id, id FROM inbox_items WHERE {PENDING}{class_clause} \
                     AND session_id IN ({listed}) ORDER BY created_at, rowid"
                    ))?;
                    let mut parameters = vec![String::new(), now];
                    parameters.extend(sessions);
                    let rows = statement
                        .query_map(rusqlite::params_from_iter(parameters), |row| {
                            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                        })?;
                    rows.collect()
                },
            )
            .await
            .map_err(|error| MekaError::Database(format!("failed to read the inbox: {error}")))?;
        Ok(rows
            .iter()
            .filter_map(|(session, item)| {
                Some((Uuid::parse_str(session).ok()?, Uuid::parse_str(item).ok()?))
            })
            .collect())
    }

    /// How often the two reads for an interrupt were asked of this store: one session's
    /// ([`Self::has_pending`]) and every busy session's at once ([`Self::pending_interrupts`]).
    #[cfg(any(test, feature = "testing"))]
    pub fn interrupt_reads_for_test(&self) -> (usize, usize) {
        let reads = &self.connection.interrupt_reads;
        (
            reads.one_session.load(std::sync::atomic::Ordering::Relaxed),
            reads
                .busy_sessions
                .load(std::sync::atomic::Ordering::Relaxed),
        )
    }

    /// How many items are waiting to be appended, for the session view.
    pub async fn pending_count(&self, session_id: Uuid) -> Result<u64> {
        let session_id = session_id.to_string();
        let now = self.clock.now().to_rfc3339();
        self.connection
            .call(move |connection| -> rusqlite::Result<i64> {
                connection.query_row(
                    &format!(
                        "SELECT COUNT(*) FROM inbox_items WHERE session_id = ?1 AND {PENDING}"
                    ),
                    rusqlite::params![session_id, now],
                    |row| row.get(0),
                )
            })
            .await
            .map(|count| count.max(0) as u64)
            .map_err(|error| MekaError::Database(format!("failed to count inbox items: {error}")))
    }

    /// Stamp every appended, undelivered item of a session as delivered, answering each.
    ///
    /// Called when the provider accepts a request: one turn runs per session, so everything
    /// appended and not yet delivered is in that request. That holds for an item withdrawn once its
    /// text was in the conversation, a fire whose schedule was canceled: the model reads it all the
    /// same, and the stamp says so beside the withdrawal.
    pub async fn mark_delivered(&self, session_id: Uuid) -> Result<Vec<ChangedItem>> {
        let session_id = session_id.to_string();
        let delivered_at = self.clock.now().to_rfc3339();
        self.connection
            .call(move |connection| -> rusqlite::Result<Vec<ChangedItem>> {
                // `IMMEDIATE`, as every read-then-write transaction in the store is: a deferred
                // one that read while another process wrote cannot upgrade, and SQLite answers
                // that with `SQLITE_BUSY` at once, past the busy timeout, so a screen beside
                // `serve` leaves the items appended and a rewind then delivers them again.
                let transaction = connection
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                let ids = {
                    let mut statement = transaction.prepare(
                        "SELECT id FROM inbox_items WHERE session_id = ?1 \
                         AND appended_at IS NOT NULL AND delivered_at IS NULL \
                         ORDER BY created_at, rowid",
                    )?;
                    let rows = statement.query_map([&session_id], |row| row.get::<_, String>(0))?;
                    rows.collect::<rusqlite::Result<Vec<String>>>()?
                };
                let ((), delivered) = changing(&transaction, &ids, || {
                    let mut statement = transaction
                        .prepare("UPDATE inbox_items SET delivered_at = ?2 WHERE id = ?1")?;
                    for id in &ids {
                        statement.execute(rusqlite::params![id, delivered_at])?;
                    }
                    Ok(())
                })?;
                transaction.commit()?;
                Ok(delivered)
            })
            .await
            .map_err(|error| {
                MekaError::Database(format!("failed to mark inbox items delivered: {error}"))
            })
    }

    /// Stamp items as appended after a conversation rewrite carried their message to disk.
    ///
    /// The one stamp not written with the row: a compaction that runs before the first provider
    /// call persists the prompt inside its own transaction, which knows nothing of the inbox. The
    /// text is already on disk by the time this runs, so the stamp follows it rather than the
    /// other way round. Answers each item it stamped.
    pub async fn stamp_appended_after_rewrite(&self, ids: &[Uuid]) -> Result<Vec<ChangedItem>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let ids: Vec<String> = ids.iter().map(Uuid::to_string).collect();
        let now = self.clock.now().to_rfc3339();
        self.connection
            .call(move |connection| -> rusqlite::Result<Vec<ChangedItem>> {
                let transaction = connection.transaction()?;
                let stamped = stamp_appended(&transaction, &ids, &now)?;
                transaction.commit()?;
                Ok(stamped)
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to stamp inbox items: {error}")))
    }

    /// Offer items again after the prompt that carried them left the log without reaching the
    /// store, not before `not_before`. The counterpart of [`stamp_appended`] for a withdrawal the
    /// store never saw; one it did see goes through
    /// [`crate::Store::save_event_resetting_inbox`], which resets inside the same
    /// transaction as the withdrawal row. Answers each item it changed.
    pub async fn reset_pending(
        &self,
        ids: &[Uuid],
        not_before: DateTime<Utc>,
    ) -> Result<Vec<ChangedItem>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let ids: Vec<String> = ids.iter().map(Uuid::to_string).collect();
        let not_before = not_before.to_rfc3339();
        self.connection
            .call(move |connection| -> rusqlite::Result<Vec<ChangedItem>> {
                let transaction = connection.transaction()?;
                let reset = reset_pending_in(&transaction, &ids, &not_before)?;
                transaction.commit()?;
                Ok(reset)
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to reset inbox items: {error}")))
    }

    /// Hold pending items back until `not_before`, counting an attempt and keeping `last_error`,
    /// for a test that needs an item put off whatever its attempts read. Answers the ids it held
    /// back; a row already in the conversation is left alone and is not among them.
    #[cfg(any(test, feature = "testing"))]
    pub async fn defer_pending_for_test(
        &self,
        ids: &[Uuid],
        not_before: DateTime<Utc>,
        last_error: Option<&str>,
    ) -> Result<Vec<Uuid>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let ids: Vec<Uuid> = ids.to_vec();
        let not_before = not_before.to_rfc3339();
        let last_error = last_error.map(str::to_string);
        self.connection
            .call(move |connection| -> rusqlite::Result<Vec<Uuid>> {
                let transaction = connection.transaction()?;
                let mut deferred = Vec::new();
                {
                    let mut statement = transaction.prepare(
                        "UPDATE inbox_items SET not_before = ?2, attempts = attempts + 1, \
                         last_error = ?3 \
                         WHERE id = ?1 AND appended_at IS NULL AND withdrawn_at IS NULL",
                    )?;
                    for id in &ids {
                        let changed = statement.execute(rusqlite::params![
                            id.to_string(),
                            not_before,
                            last_error
                        ])?;
                        if changed > 0 {
                            deferred.push(*id);
                        }
                    }
                }
                transaction.commit()?;
                Ok(deferred)
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to defer inbox items: {error}")))
    }

    /// Hold `items` back until `not_before` after a turn on them failed, as their caller read them,
    /// counting the attempt and keeping `last_error`: each is held back only while it is still due
    /// and still counts the attempts it was read with, so callers that read it
    /// alike (two processes that found it at once) count one attempt between them. Answers each
    /// item it held back.
    pub async fn defer_as_read(
        &self,
        items: &[InboxItem],
        not_before: DateTime<Utc>,
        last_error: Option<&str>,
    ) -> Result<Vec<ChangedItem>> {
        if items.is_empty() {
            return Ok(Vec::new());
        }
        let read: Vec<(String, u32)> = items
            .iter()
            .map(|item| (item.id.to_string(), item.attempts))
            .collect();
        let now = self.clock.now().to_rfc3339();
        let not_before = not_before.to_rfc3339();
        let last_error = last_error.map(str::to_string);
        self.connection
            .call(move |connection| -> rusqlite::Result<Vec<ChangedItem>> {
                let transaction = connection.transaction()?;
                let ids: Vec<String> = read.iter().map(|(id, _)| id.clone()).collect();
                let ((), deferred) = changing(&transaction, &ids, || {
                    let mut statement = transaction.prepare(&format!(
                        "UPDATE inbox_items SET not_before = ?3, attempts = attempts + 1, \
                         last_error = ?4 WHERE id = ?1 AND {PENDING} AND attempts = ?5"
                    ))?;
                    for (id, attempts) in &read {
                        statement.execute(rusqlite::params![
                            id, now, not_before, last_error, attempts
                        ])?;
                    }
                    Ok(())
                })?;
                transaction.commit()?;
                Ok(deferred)
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to defer inbox items: {error}")))
    }

    /// Take a pending item back, from outside or because Meka gave up on it.
    pub async fn withdraw(
        &self,
        id: Uuid,
        reason: Option<String>,
        last_error: Option<String>,
    ) -> Result<Withdrawal> {
        let id = id.to_string();
        let withdrawn_at = self.clock.now().to_rfc3339();
        self.connection
            .call(move |connection| -> rusqlite::Result<Withdrawal> {
                let transaction = connection
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                let stamps: Option<(Option<String>, Option<String>, Option<String>)> = transaction
                    .query_row(
                        "SELECT appended_at, delivered_at, withdrawn_at FROM inbox_items \
                         WHERE id = ?1",
                        [&id],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    )
                    .optional()?;
                let outcome = match stamps {
                    None => Withdrawal::Missing,
                    Some((_, Some(_), _) | (_, _, Some(_))) => Withdrawal::Closed,
                    Some((Some(_), None, None)) => Withdrawal::AlreadyAppended,
                    Some((None, None, None)) => {
                        // `last_error` is what the caller says decided it: a give-up's error,
                        // or nothing for a withdrawal no failure decided (a client's `DELETE`, a
                        // canceled turn), so an earlier attempt's error is not read as the
                        // reason. No next attempt remains, so none is scheduled.
                        let (_, mut withdrawn) =
                            changing(&transaction, std::slice::from_ref(&id), || {
                                transaction.execute(
                                    "UPDATE inbox_items SET withdrawn_at = ?2, failure = ?3, \
                                     last_error = ?4, not_before = NULL WHERE id = ?1",
                                    rusqlite::params![id, withdrawn_at, reason, last_error],
                                )
                            })?;
                        Withdrawal::Withdrawn(withdrawn.pop().map(|changed| Box::new(changed.item)))
                    }
                };
                transaction.commit()?;
                Ok(outcome)
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to withdraw inbox item: {error}")))
    }

    /// Root sessions with an item a turn may append now. A worker's turns are run by its parent,
    /// so its items wait for the parent's next follow-up rather than for a driver.
    pub async fn sessions_with_work(&self, now: DateTime<Utc>) -> Result<Vec<Uuid>> {
        let now = now.to_rfc3339();
        let ids: Vec<String> = self
            .connection
            .call(move |connection| -> rusqlite::Result<Vec<String>> {
                // `spawned_session_sql`, not the parent link alone: an imported sub-agent whose
                // parent did not come with it has no parent link and is still not a session a
                // driver may run, and offering it every tick reaches the refusal at re-attach.
                let spawned = super::sessions::spawned_session_sql("");
                let mut statement = connection.prepare(&format!(
                    "SELECT DISTINCT session_id FROM inbox_items WHERE {PENDING} \
                     AND session_id IN (SELECT id FROM sessions WHERE NOT {spawned}) \
                     ORDER BY session_id"
                ))?;
                // `?1` is unused by `PENDING`, which binds `?2`; a placeholder is still counted.
                let rows = statement.query_map(rusqlite::params![String::new(), now], |row| {
                    row.get::<_, String>(0)
                })?;
                rows.collect::<rusqlite::Result<Vec<String>>>()
            })
            .await
            .map_err(|error| {
                MekaError::Database(format!("failed to list sessions with inbox work: {error}"))
            })?;
        Ok(ids
            .iter()
            .filter_map(|id| Uuid::parse_str(id).ok())
            .collect())
    }

    async fn query(&self, sql: &str, params: Vec<String>) -> Result<Vec<InboxItem>> {
        let sql = sql.to_string();
        let rows: Vec<InboxRow> = self
            .connection
            .call(move |connection| -> rusqlite::Result<Vec<InboxRow>> {
                let mut statement = connection.prepare(&sql)?;
                let rows =
                    statement.query_map(rusqlite::params_from_iter(params), InboxRow::read)?;
                rows.collect()
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to read inbox items: {error}")))?;
        let mut items = Vec::with_capacity(rows.len());
        let mut unreadable = Vec::new();
        for row in rows {
            let id = row.id.clone();
            match row.decode() {
                Ok(item) => items.push(item),
                Err(reason) => unreadable.push((id, reason)),
            }
        }
        // Quarantined rather than failing the read: one row this build cannot decode (a hand
        // edit, damage) would otherwise fail every read of the session's inbox, and the driver,
        // which re-wakes on the pending count, would ask again at once for as long as the row
        // stood. Withdrawn with the reason, so it leaves the count and a listing says why.
        for (id, reason) in unreadable {
            tracing::warn!("withdrawing unreadable inbox item {id}: {reason}");
            self.quarantine(id, format!("unreadable: {reason}")).await;
        }
        Ok(items)
    }

    /// Withdraw a row by its raw id, which [`Self::withdraw`] cannot take when the id itself is
    /// what does not read. A failure is logged: the read that found the row goes on either way.
    async fn quarantine(&self, id: String, failure: String) {
        let withdrawn_at = self.clock.now().to_rfc3339();
        let outcome = self
            .connection
            .call(move |connection| -> rusqlite::Result<usize> {
                connection.execute(
                    "UPDATE inbox_items SET withdrawn_at = ?2, failure = ?3 \
                     WHERE id = ?1 AND withdrawn_at IS NULL",
                    rusqlite::params![id, withdrawn_at, failure],
                )
            })
            .await;
        if let Err(error) = outcome {
            tracing::warn!("failed to withdraw an unreadable inbox item: {error}");
        }
    }
}

/// Stamp `ids` as appended inside the transaction that writes their conversation row.
///
/// `pub(super)` rather than a method, because the transaction belongs to the sessions store: the
/// two writes have to commit together or not at all, and that is only possible from inside its
/// call. Answers each item it stamped.
///
/// An item taken back while it waited is never stamped: whoever took it back was answered that it
/// is withdrawn, and a stamp beside the withdrawal would have the next accepted request tell it
/// delivered. A writer that read its items before this transaction asks [`taken_back_among`]
/// first, and carries none it names.
pub(super) fn stamp_appended(
    transaction: &rusqlite::Transaction<'_>,
    ids: &[String],
    now: &str,
) -> rusqlite::Result<Vec<ChangedItem>> {
    let ((), stamped) = changing(transaction, ids, || {
        let mut statement = transaction.prepare(
            "UPDATE inbox_items SET appended_at = ?2, not_before = NULL, last_error = NULL \
             WHERE id = ?1 AND appended_at IS NULL AND withdrawn_at IS NULL",
        )?;
        for id in ids {
            statement.execute(rusqlite::params![id, now])?;
        }
        Ok(())
    })?;
    Ok(stamped)
}

/// The items among `ids` that were taken back while they waited, withdrawn with their words in no
/// conversation, in the order named: what a write that would carry `ids` into the conversation
/// asks inside its own transaction, ahead of its rows, since its writer read them pending before
/// it and a withdrawal lands whenever it lands, from this process or another. Such a write
/// carries none of them: it writes nothing, and its writer makes it again without them. An item
/// withdrawn once its words were in the conversation is not one: its stamp is there already.
///
/// The transaction must hold the write lock, for the reason [`changing`] gives, so that nothing
/// is taken back between this answer and the stamp.
pub(super) fn taken_back_among(
    transaction: &rusqlite::Transaction<'_>,
    ids: &[String],
) -> rusqlite::Result<Vec<String>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    if transaction.transaction_state(Some(rusqlite::MAIN_DB))? != rusqlite::TransactionState::Write
    {
        return Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_MISUSE),
            Some("an inbox write read its rows without holding the write lock".to_string()),
        ));
    }
    let mut statement = transaction.prepare_cached(
        "SELECT 1 FROM inbox_items \
         WHERE id = ?1 AND appended_at IS NULL AND withdrawn_at IS NOT NULL",
    )?;
    let mut taken_back = Vec::new();
    for id in ids {
        if statement.exists([id])? && !taken_back.contains(id) {
            taken_back.push(id.clone());
        }
    }
    Ok(taken_back)
}

/// Make `write` inside `transaction` and answer, beside what it answers, each row of `ids` it
/// changed, whatever changed in it, in the order named: the state the row had before, none for a
/// row it made, and the row as it left it. A row that cannot be read or does not decode is left
/// out and logged, and the write stands.
///
/// The rows are read on either side of the write, so `transaction` must hold the write lock when
/// it gets here, and one that does not is refused: a deferred transaction that has read cannot
/// take the lock once another process wrote, and SQLite answers that at once, past the busy
/// timeout, so the write would fail only when another process is at work.
pub(super) fn changing<T>(
    transaction: &rusqlite::Transaction<'_>,
    ids: &[String],
    write: impl FnOnce() -> rusqlite::Result<T>,
) -> rusqlite::Result<(T, Vec<ChangedItem>)> {
    if transaction.transaction_state(Some(rusqlite::MAIN_DB))? != rusqlite::TransactionState::Write
    {
        return Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_MISUSE),
            Some("an inbox write read its rows without holding the write lock".to_string()),
        ));
    }
    let before = raw_rows(transaction, ids)?;
    let written = write()?;
    let mut changed = Vec::new();
    for (id, row) in raw_rows(transaction, ids)? {
        let was = before
            .iter()
            .find(|(read, _)| *read == id)
            .map(|(_, row)| row);
        if was == Some(&row) {
            continue;
        }
        let was = was
            .cloned()
            .map(|was| was.and_then(InboxRow::decode))
            .transpose();
        match (was, row.and_then(InboxRow::decode)) {
            (Ok(was), Ok(item)) => changed.push(ChangedItem {
                was: was.map(|was| was.state()),
                item,
            }),
            (Err(reason), _) | (_, Err(reason)) => {
                tracing::warn!("inbox item {id} changed and does not read: {reason}");
            }
        }
    }
    Ok((written, changed))
}

/// The rows of `ids` that exist, each once, in the order named, as they stand in `transaction`,
/// or why one could not be read. A column of another storage class than its own fails that row
/// alone: only the statement's own failure fails the write the rows are read for.
fn raw_rows(
    transaction: &rusqlite::Transaction<'_>,
    ids: &[String],
) -> rusqlite::Result<Vec<(String, std::result::Result<InboxRow, String>)>> {
    let mut statement =
        transaction.prepare_cached(&format!("SELECT {COLUMNS} FROM inbox_items WHERE id = ?1"))?;
    let mut rows: Vec<(String, std::result::Result<InboxRow, String>)> = Vec::new();
    for id in ids {
        if rows.iter().any(|(read, _)| read == id) {
            continue;
        }
        let mut found = statement.query([id])?;
        if let Some(row) = found.next()? {
            let read = InboxRow::read(row).map_err(|error| format!("unreadable column: {error}"));
            rows.push((id.clone(), read));
        }
    }
    Ok(rows)
}

/// Offer `ids` again inside the transaction that takes their message out of the log: the
/// counterpart of [`stamp_appended`], and `pub(super)` for the same reason. One a request had
/// delivered is offered again too: the provider accepts a request before the turn has kept anything
/// of the reply, and a prompt taken back in between leaves the conversation without the item's
/// words, so a delivery left standing would be of a message nothing holds, which no failed turn
/// tries again and no stop takes back. One withdrawn while its text was in the conversation leaves
/// the conversation with the message and stays withdrawn: it is offered to nobody, and no later
/// request is taken to have delivered it. Answers each item it changed.
pub(super) fn reset_pending_in(
    transaction: &rusqlite::Transaction<'_>,
    ids: &[String],
    not_before: &str,
) -> rusqlite::Result<Vec<ChangedItem>> {
    let ((), reset) = changing(transaction, ids, || {
        let mut statement = transaction.prepare(
            "UPDATE inbox_items SET appended_at = NULL, delivered_at = NULL, \
             not_before = CASE WHEN withdrawn_at IS NULL THEN ?2 END \
             WHERE id = ?1",
        )?;
        for id in ids {
            statement.execute(rusqlite::params![id, not_before])?;
        }
        Ok(())
    })?;
    Ok(reset)
}

/// Offer every appended, undelivered item of a session again, inside the transaction that removes
/// the tail of its log. Those are exactly the items whose text has not yet been in an accepted
/// request, which is the tail a rewind takes. One withdrawn meanwhile leaves the conversation with
/// them and stays withdrawn. Answers each item it changed.
pub(super) fn reset_appended_in(
    transaction: &rusqlite::Transaction<'_>,
    session_id: &str,
) -> rusqlite::Result<Vec<ChangedItem>> {
    const APPENDED: &str = "session_id = ?1 AND appended_at IS NOT NULL AND delivered_at IS NULL";
    let ids = transaction
        .prepare(&format!(
            "SELECT id FROM inbox_items WHERE {APPENDED} ORDER BY created_at, rowid"
        ))?
        .query_map([session_id], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    let (_, reset) = changing(transaction, &ids, || {
        transaction.execute(
            &format!(
                "UPDATE inbox_items SET appended_at = NULL, not_before = NULL WHERE {APPENDED}"
            ),
            [session_id],
        )
    })?;
    Ok(reset)
}

/// Queue `fire`, of the schedule whose words are `body`, inside the transaction that spends its
/// occurrence. `pub(super)` rather than a method, as [`stamp_appended`] is: the transaction
/// belongs to the schedules store, and the two writes commit together or not at all.
///
/// A schedule has one waiting fire. When it has a pending one (not in the conversation, not
/// withdrawn), the occurrence joins it: the count grows by `fire`'s, and the gate's output and
/// when it fired become `fire`'s, while the item keeps its age, when its first occurrence was due
/// and its retry state. The joined item takes a new id. A turn may have read the item a moment ago
/// and be about to stamp it as in the conversation by the id it read; under that id the stamp
/// touches nothing, the item stays pending and the next pause reads it whole, so the model can be
/// told of an occurrence twice and cannot lose one. The newest pending fire is the one joined: a
/// rewind can put an older one back beside it, and both are read. Otherwise the fire is a new
/// `steer`.
pub(super) fn queue_fire_in(
    transaction: &rusqlite::Transaction<'_>,
    session_id: &str,
    body: &str,
    fire: &Fire,
    now: &str,
) -> rusqlite::Result<QueuedFire> {
    let id = Uuid::new_v4();
    let waiting: Option<(String, i64)> = transaction
        .query_row(
            "SELECT id, occurrences FROM inbox_items WHERE schedule_id = ?1 \
             AND appended_at IS NULL AND withdrawn_at IS NULL \
             ORDER BY created_at DESC, rowid DESC LIMIT 1",
            [&fire.schedule_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((waiting_id, waiting_occurrences)) = waiting else {
        transaction.execute(
            "INSERT INTO inbox_items (id, session_id, class, source, body, created_at, \
             schedule_id, gate_output, occurrences, due_at, fired_at) \
             VALUES (?1, ?2, ?3, '', ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            rusqlite::params![
                id.to_string(),
                session_id,
                InboxClass::Steer.name(),
                body,
                now,
                fire.schedule_id,
                fire.gate_output,
                fire.occurrences,
                fire.due_at.to_rfc3339(),
                fire.fired_at.to_rfc3339(),
            ],
        )?;
        return Ok(QueuedFire {
            item_id: id,
            replaces: None,
            occurrences: fire.occurrences,
        });
    };
    transaction.execute(
        "UPDATE inbox_items SET id = ?2, occurrences = occurrences + ?3, gate_output = ?4, \
         fired_at = ?5 WHERE id = ?1",
        rusqlite::params![
            waiting_id,
            id.to_string(),
            fire.occurrences,
            fire.gate_output,
            fire.fired_at.to_rfc3339(),
        ],
    )?;
    let replaces = Uuid::parse_str(&waiting_id).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(error))
    })?;
    Ok(QueuedFire {
        item_id: id,
        replaces: Some(replaces),
        occurrences: u32::try_from(waiting_occurrences)
            .unwrap_or(u32::MAX)
            .saturating_add(fire.occurrences),
    })
}

/// Withdraw every fire of `schedule_id` that no request has delivered, inside the transaction that
/// deletes the schedule, and answer each item withdrawn, as it was and as the write left it. A fire
/// the model has not read is the canceled schedule's, its text in the conversation or not, and
/// withdrawn it is one no failed turn or rewind offers again. One whose text is in the conversation
/// cannot be unsaid: a request that carries it and is accepted all the same delivers it
/// ([`InboxStore::mark_delivered`]). One a provider already accepted is history and stays.
pub(super) fn withdraw_fires_in(
    transaction: &rusqlite::Transaction<'_>,
    schedule_id: &str,
    now: &str,
) -> rusqlite::Result<Vec<ChangedItem>> {
    let waiting: Vec<String> = transaction
        .prepare(
            "SELECT id FROM inbox_items \
             WHERE schedule_id = ?1 AND delivered_at IS NULL AND withdrawn_at IS NULL",
        )?
        .query_map([schedule_id], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let (_, withdrawn) = changing(transaction, &waiting, || {
        transaction.execute(
            "UPDATE inbox_items SET withdrawn_at = ?2, failure = 'its schedule was canceled', \
             last_error = NULL, not_before = NULL \
             WHERE schedule_id = ?1 AND delivered_at IS NULL AND withdrawn_at IS NULL",
            rusqlite::params![schedule_id, now],
        )
    })?;
    Ok(withdrawn)
}

/// A raw row, decoded outside the connection call so a bad row names itself.
#[derive(Clone, PartialEq)]
struct InboxRow {
    id: String,
    session_id: String,
    class: String,
    source: String,
    body: String,
    created_at: String,
    attempts: i64,
    appended_at: Option<String>,
    delivered_at: Option<String>,
    withdrawn_at: Option<String>,
    failure: Option<String>,
    not_before: Option<String>,
    last_error: Option<String>,
    schedule_id: Option<String>,
    gate_output: Option<String>,
    occurrences: Option<i64>,
    due_at: Option<String>,
    fired_at: Option<String>,
}

impl InboxRow {
    /// The row `row` holds, read as [`COLUMNS`] lists it.
    fn read(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            session_id: row.get(1)?,
            class: row.get(2)?,
            source: row.get(3)?,
            body: row.get(4)?,
            created_at: row.get(5)?,
            attempts: row.get(6)?,
            appended_at: row.get(7)?,
            delivered_at: row.get(8)?,
            withdrawn_at: row.get(9)?,
            failure: row.get(10)?,
            not_before: row.get(11)?,
            last_error: row.get(12)?,
            schedule_id: row.get(13)?,
            gate_output: row.get(14)?,
            occurrences: row.get(15)?,
            due_at: row.get(16)?,
            fired_at: row.get(17)?,
        })
    }

    fn decode(self) -> std::result::Result<InboxItem, String> {
        let stamp = |value: Option<String>| -> std::result::Result<Option<DateTime<Utc>>, String> {
            value
                .map(|text| {
                    DateTime::parse_from_rfc3339(&text)
                        .map(|at| at.with_timezone(&Utc))
                        .map_err(|error| format!("bad timestamp '{text}': {error}"))
                })
                .transpose()
        };
        let origin = match self.schedule_id {
            None => InboxOrigin::Sent {
                source: (!self.source.is_empty()).then_some(self.source),
            },
            Some(schedule_id) => InboxOrigin::Fire(Fire {
                schedule_id,
                gate_output: self.gate_output,
                occurrences: self
                    .occurrences
                    .and_then(|count| u32::try_from(count).ok())
                    .filter(|count| *count >= 1)
                    .ok_or_else(|| format!("bad occurrences: {:?}", self.occurrences))?,
                due_at: stamp(self.due_at)?.ok_or("missing due_at")?,
                fired_at: stamp(self.fired_at)?.ok_or("missing fired_at")?,
            }),
        };
        Ok(InboxItem {
            id: Uuid::parse_str(&self.id).map_err(|error| format!("bad id: {error}"))?,
            session_id: Uuid::parse_str(&self.session_id)
                .map_err(|error| format!("bad session id: {error}"))?,
            class: self.class.parse()?,
            origin,
            body: self.body,
            created_at: stamp(Some(self.created_at))?.ok_or("missing created_at")?,
            attempts: u32::try_from(self.attempts.max(0)).unwrap_or(u32::MAX),
            not_before: stamp(self.not_before)?,
            last_error: self.last_error,
            appended_at: stamp(self.appended_at)?,
            delivered_at: stamp(self.delivered_at)?,
            withdrawn_at: stamp(self.withdrawn_at)?,
            failure: self.failure,
        })
    }
}

#[cfg(test)]
mod tests;
