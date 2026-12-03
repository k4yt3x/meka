//! The journal: every write the engine makes to its session's rows, through one port.
//! [`StoreJournal`] writes straight onto the store; a runtime that owns the session builds the
//! engine with a journal of its own that wraps it, to learn which row each write wrote and so read
//! back what history now says.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use meka_base::{
    conversation::{Event, Message},
    error::{MekaError, Result},
    fs::FileLock,
    permission::Permission,
    turn::{TurnEnding, TurnSource},
};
use meka_store::{CompactionRows, RecordedEvent, Store, TurnSweep};
use uuid::Uuid;

/// The session row the engine writes at its first turn: what the session opens with.
#[derive(Debug, Clone)]
pub struct NewSessionRow {
    /// The working directory the session runs in.
    pub(crate) cwd: Option<std::path::PathBuf>,
    /// The level the session starts at, which a scheduled gate reads from the row.
    pub(crate) permission: Permission,
    /// Whether calls above the level are put to a person, carried to a resume.
    pub(crate) approvals: bool,
    /// The profile the session runs on, by name.
    pub(crate) profile: String,
    /// The project the session opens on, empty for none.
    pub(crate) project: String,
}

/// Every write to a session's rows the engine makes. Each write of the conversation answers the
/// position of each row it wrote, the row's id in the store, in the order written.
#[async_trait]
pub trait Journal: Send + Sync {
    /// Create the session's row, locked: the lock is taken first, and the second half says
    /// whether it could be ([`Store::create_session_locked`]).
    async fn ensure_session(
        &self,
        row: NewSessionRow,
    ) -> Result<(Uuid, std::result::Result<FileLock, MekaError>)>;

    /// Record that turn `turn_id` began, before it is announced.
    async fn open_turn(
        &self,
        session_id: Uuid,
        turn_id: Uuid,
        source: TurnSource,
        permission: Permission,
        started_at: DateTime<Utc>,
    ) -> Result<()>;

    /// Record how turn `turn_id` ended.
    async fn close_turn(&self, turn_id: Uuid, ending: &TurnEnding) -> Result<()>;

    /// One row, stamping `marking` as appended in the same write, and as delivered each
    /// background task of `outcomes`, whose report the row carries.
    async fn save_event(
        &self,
        session_id: Uuid,
        event: &Event,
        marking: &[Uuid],
        outcomes: &[String],
        turn: Option<Uuid>,
    ) -> Result<i64>;

    /// One row, offering `resetting` again from `not_before` in the same write.
    async fn save_event_resetting_inbox(
        &self,
        session_id: Uuid,
        event: &Event,
        resetting: &[Uuid],
        not_before: DateTime<Utc>,
        turn: Option<Uuid>,
    ) -> Result<i64>;

    /// Rows that land together or not at all, stamping `marking` as appended with them, and as
    /// delivered each background task of `outcomes`, whose report a row of them carries.
    async fn save_events(
        &self,
        session_id: Uuid,
        events: Vec<RecordedEvent>,
        marking: &[Uuid],
        outcomes: &[String],
        turn: Option<Uuid>,
    ) -> Result<Vec<i64>>;

    /// A compaction's boundary and the copies of what it kept, in one write, with the repair the
    /// store writes after them when the view had rewritten one: each row's position by what it is.
    /// `outcomes` are the background tasks reported by a message the compaction carries to disk
    /// that no write of its own had saved, each stamped delivered in the same write.
    async fn save_compaction(
        &self,
        session_id: Uuid,
        boundary: &Event,
        kept: &[Message],
        outcomes: &[String],
        turn: Option<Uuid>,
    ) -> Result<CompactionRows>;

    /// A rewind, written between turns.
    async fn save_rewind(&self, session_id: Uuid, event: &Event) -> Result<i64>;

    /// Stamp the session's appended items delivered, as a request carrying them was accepted:
    /// the items stamped.
    async fn mark_delivered(&self, session_id: Uuid) -> Result<Vec<Uuid>>;

    /// Stamp `ids` appended, once a rewrite of the conversation carried their message to disk.
    async fn stamp_appended_after_rewrite(&self, ids: &[Uuid]) -> Result<()>;

    /// Offer `ids` again from `not_before`, their message gone from the log without a row.
    async fn reset_pending(&self, ids: &[Uuid], not_before: DateTime<Utc>) -> Result<()>;

    /// Delete the session's turns that ended before `cutoff` and the rows only they name.
    async fn sweep_expired_turns(
        &self,
        session_id: Uuid,
        cutoff: DateTime<Utc>,
    ) -> Result<TurnSweep>;
}

/// Each write straight onto the store: what a session's own journal writes through, and a test's
/// agent's journal.
#[derive(Clone)]
pub struct StoreJournal {
    store: Store,
}

impl StoreJournal {
    /// The journal that writes onto `store`.
    pub fn new(store: Store) -> Self {
        Self { store }
    }
}

#[async_trait]
impl Journal for StoreJournal {
    async fn ensure_session(
        &self,
        row: NewSessionRow,
    ) -> Result<(Uuid, std::result::Result<FileLock, MekaError>)> {
        self.store
            .create_session_locked(
                row.cwd,
                row.permission.to_string(),
                row.approvals,
                None,
                None,
                row.profile,
                row.project,
                // A session written at its first turn learns its id from what the engine tells
                // once the row is in, in a process where nothing else asks for it by its id.
                |_| {},
            )
            .await
    }

    async fn open_turn(
        &self,
        session_id: Uuid,
        turn_id: Uuid,
        source: TurnSource,
        permission: Permission,
        started_at: DateTime<Utc>,
    ) -> Result<()> {
        self.store
            .turn_store()
            .open_turn(
                session_id,
                turn_id,
                source,
                permission,
                &started_at.to_rfc3339(),
            )
            .await
    }

    async fn close_turn(&self, turn_id: Uuid, ending: &TurnEnding) -> Result<()> {
        self.store.turn_store().close_turn(turn_id, ending).await
    }

    async fn save_event(
        &self,
        session_id: Uuid,
        event: &Event,
        marking: &[Uuid],
        outcomes: &[String],
        turn: Option<Uuid>,
    ) -> Result<i64> {
        self.store
            .save_event_carrying(session_id, event, marking, outcomes, turn)
            .await
            .map(|(position, _)| position)
    }

    async fn save_event_resetting_inbox(
        &self,
        session_id: Uuid,
        event: &Event,
        resetting: &[Uuid],
        not_before: DateTime<Utc>,
        turn: Option<Uuid>,
    ) -> Result<i64> {
        self.store
            .save_event_resetting_inbox(session_id, event, resetting, not_before, turn)
            .await
            .map(|(position, _)| position)
    }

    async fn save_events(
        &self,
        session_id: Uuid,
        events: Vec<RecordedEvent>,
        marking: &[Uuid],
        outcomes: &[String],
        turn: Option<Uuid>,
    ) -> Result<Vec<i64>> {
        self.store
            .save_events_atomic_carrying(session_id, events, marking, outcomes, turn)
            .await
            .map(|(positions, _)| positions)
    }

    async fn save_compaction(
        &self,
        session_id: Uuid,
        boundary: &Event,
        kept: &[Message],
        outcomes: &[String],
        turn: Option<Uuid>,
    ) -> Result<CompactionRows> {
        self.store
            .save_compaction_carrying(session_id, boundary, kept, outcomes, turn)
            .await
            .map(|(rows, _)| rows)
    }

    async fn save_rewind(&self, session_id: Uuid, event: &Event) -> Result<i64> {
        self.store
            .save_rewind(session_id, event)
            .await
            .map(|(position, _)| position)
    }

    async fn mark_delivered(&self, session_id: Uuid) -> Result<Vec<Uuid>> {
        let delivered = self.store.inbox_store().mark_delivered(session_id).await?;
        Ok(delivered
            .into_iter()
            .map(|changed| changed.item.id)
            .collect())
    }

    async fn stamp_appended_after_rewrite(&self, ids: &[Uuid]) -> Result<()> {
        self.store
            .inbox_store()
            .stamp_appended_after_rewrite(ids)
            .await
            .map(drop)
    }

    async fn reset_pending(&self, ids: &[Uuid], not_before: DateTime<Utc>) -> Result<()> {
        self.store
            .inbox_store()
            .reset_pending(ids, not_before)
            .await
            .map(drop)
    }

    async fn sweep_expired_turns(
        &self,
        session_id: Uuid,
        cutoff: DateTime<Utc>,
    ) -> Result<TurnSweep> {
        self.store
            .delete_expired_turns(cutoff, Some(session_id))
            .await
    }
}
