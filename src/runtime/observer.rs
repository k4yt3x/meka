//! Who watches a session: what an observer says of itself as it attaches, and the subscription it
//! is handed, whose first event is the session as it was when it attached.

use super::event::{Event, EventId, ObserverId, Published, Reader, Snapshot};

/// What an observer says of itself as it attaches.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Observer {
    /// Resume after this event: what the session still holds since then is handed over first.
    pub(crate) after: Option<EventId>,
    /// Is shown reasoning as it streams, so a provider attempt that streamed some cannot be
    /// retried silently.
    pub(crate) shows_reasoning: bool,
    /// Keeps the session resident while attached: it is not released for idleness.
    pub(crate) keeps_loaded: bool,
}

/// One observer's events: `Attached`, then what the session still held after the observer's
/// `after` (or `Gap`), then live events, then `Closed`. Dropping it detaches.
#[derive(Debug)]
pub(crate) struct Subscription {
    /// The snapshot, until it is handed over.
    attached: Option<Published>,
    reader: Reader,
}

impl Subscription {
    /// A subscription that hands over `snapshot` ahead of what `reader` reads. The snapshot names
    /// the last event issued before `reader` attached, and the two are taken in one step of the
    /// session's task, so nothing is published between them.
    pub(super) fn new(snapshot: Snapshot, reader: Reader) -> Self {
        Self {
            attached: Some(Published::to_one(Event::Attached(Box::new(snapshot)))),
            reader,
        }
    }

    pub(crate) fn id(&self) -> ObserverId {
        self.reader.id()
    }

    /// The next event, or none once `Closed` has been handed over.
    pub(crate) async fn next(&mut self) -> Option<Published> {
        if let Some(attached) = self.attached.take() {
            return Some(attached);
        }
        self.reader.next().await
    }
}
