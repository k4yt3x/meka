//! A session's history, read back from its rows as the [`Recorded`] values a live observer is
//! sent: in pages, newest first or from a position, in either direction.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use meka_base::error::Result;
use meka_store::{HistoryEntry, HistoryKind, Store};
use uuid::Uuid;

use super::event::{Recorded, Row, RowPosition};

/// Which page of history to read: the one below a position (the newest when `None`), or the one
/// above one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HistoryEdge {
    Before(Option<RowPosition>),
    After(RowPosition),
}

impl From<HistoryEdge> for meka_store::HistoryEdge {
    fn from(edge: HistoryEdge) -> Self {
        match edge {
            HistoryEdge::Before(before) => Self::Before(before.map(|position| position.0)),
            HistoryEdge::After(after) => Self::After(after.0),
        }
    }
}

/// A page of history, oldest entry first.
#[derive(Debug, Clone)]
pub(crate) struct HistoryPage {
    pub(crate) entries: Vec<Recorded>,
    /// Whether more lies past the page in the direction it was read.
    pub(crate) more: bool,
    /// The conversation's position, its log's last row or 0 for a session that has none, read
    /// before the page: a row written while the page is read can be in the page and above it. It
    /// is what an edit's precondition names, which such a row then makes refuse the edit rather
    /// than let it through; the page's own bounds are its entries' positions.
    pub(crate) position: RowPosition,
}

/// Up to `limit` entries of the session's history on the side of `edge` it names; a `limit` of 0
/// reads as 1, as the store reads at least one. What a rewind took and what a turn took back to
/// join are left out, and a message a compaction kept is said once, where it was said. Every entry
/// is the row as the store holds it, with no preview. A session with no rows, or none at all, reads
/// as an empty page at position 0: whether it exists is the caller's to ask.
pub(crate) async fn history(
    store: &Store,
    session: Uuid,
    edge: HistoryEdge,
    limit: usize,
) -> Result<HistoryPage> {
    // Read ahead of the page, so a row written while it is read can only make the position older
    // than the page, which refuses an edit decided on it rather than letting one through.
    let position = RowPosition(store.last_log_row(session).await?.unwrap_or(0));
    let page = store.history_page(session, edge.into(), limit).await?;
    Ok(HistoryPage {
        entries: page.entries.into_iter().map(recorded).collect(),
        more: page.more,
        position,
    })
}

/// When the row at `position` was written, by the time it records: the Unix epoch, warned about,
/// for one that does not parse, since the row is kept and its words matter more than its time.
pub(super) fn written_at(created_at: &str, position: i64) -> DateTime<Utc> {
    match DateTime::parse_from_rfc3339(created_at) {
        Ok(at) => at.with_timezone(&Utc),
        Err(error) => {
            tracing::warn!(
                "the row at position {position} has a time that does not parse ({error}); it \
                 reads as the Unix epoch"
            );
            DateTime::UNIX_EPOCH
        }
    }
}

/// `entry` as the row it records.
pub(super) fn recorded(entry: HistoryEntry) -> Recorded {
    let at = written_at(&entry.created_at, entry.position);
    let positions = |rows: Vec<std::ops::RangeInclusive<i64>>| {
        rows.into_iter()
            .map(|rows| RowPosition(*rows.start())..=RowPosition(*rows.end()))
            .collect()
    };
    let row = match entry.kind {
        HistoryKind::Message { message, reply } => Row::Message {
            body: Arc::new(message),
            reply: reply.map(|reply| *reply),
        },
        HistoryKind::Compaction { record, generation } => Row::Compaction { record, generation },
        HistoryKind::CompactionFailed { failure } => Row::CompactionFailed {
            // A failure that records no error was stopped.
            interrupted: failure.error.is_none(),
            failure,
        },
        HistoryKind::Rewind { rows, turns } => Row::Rewind {
            rows: positions(rows),
            turns,
        },
        HistoryKind::Join { rows } => Row::Join {
            rows: positions(rows),
        },
    };
    Recorded {
        position: RowPosition(entry.position),
        turn_id: entry.turn_id,
        written_in: entry.written_in,
        at,
        row,
        preview: None,
    }
}

#[cfg(test)]
mod tests;
