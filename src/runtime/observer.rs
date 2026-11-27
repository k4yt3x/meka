//! Who watches a session: what an observer says of itself as it attaches, and the subscription it
//! is handed, whose first event is the session as it was when it attached.

use std::{sync::Arc, time::Duration};

use meka_base::frontend::ElicitationKind;

use super::{
    event::{Event, ObserverId, Published, ReadFrom, Reader, Snapshot},
    prompt::FileService,
};

/// What an observer says of itself as it attaches.
#[derive(Clone, Default)]
pub(crate) struct Observer {
    /// Where it reads from: what the session still holds of the events published before it
    /// attached is handed over first, as this says.
    pub(crate) reads_from: ReadFrom,
    /// Answers approvals, letting one expire after this long; `Some(None)`: never lets one expire
    /// (a person at the screen).
    pub(crate) attends: Option<Option<Duration>>,
    /// Can show an MCP server's elicitations of these kinds.
    pub(crate) elicits: Option<ElicitationKinds>,
    /// Serves this session's file reads and writes (an editor). At most one per session.
    pub(crate) files: Option<Arc<dyn FileService>>,
    /// Is shown reasoning as it streams, so a provider attempt that streamed some cannot be
    /// retried silently.
    pub(crate) shows_reasoning: bool,
    /// Keeps the session resident while attached: it is not released for idleness.
    pub(crate) keeps_loaded: bool,
    /// Is never behind: what it has not read is held for it, however much that is, where any other
    /// observer is told of a gap past what a session holds ahead of a slow one. For a reader in
    /// this process that can read nothing again; a client on a wire can stop reading for good, and
    /// is bounded.
    pub(crate) misses_nothing: bool,
    /// Its attachment holds no turn: it is not counted where a held turn asks whether anybody is
    /// still attached, attaching it resets no grace, and it is never the lone reader whose falling
    /// behind stops a held turn. For a reader that reads a turn on to its end for someone who is
    /// no longer there.
    pub(crate) holds_no_turn: bool,
}

impl Observer {
    /// Whether it only watches: it answers nothing, shows no elicitation, serves no file and keeps
    /// nothing loaded, which is all an observer of a sub-agent's session may do, its prompts and
    /// its files being its root's and its residency its parent's.
    pub(crate) fn only_watches(&self) -> bool {
        self.attends.is_none()
            && self.elicits.is_none()
            && self.files.is_none()
            && !self.keeps_loaded
    }
}

impl std::fmt::Debug for Observer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Observer")
            .field("reads_from", &self.reads_from)
            .field("attends", &self.attends)
            .field("elicits", &self.elicits)
            .field("files", &self.files.is_some())
            .field("shows_reasoning", &self.shows_reasoning)
            .field("keeps_loaded", &self.keeps_loaded)
            .field("misses_nothing", &self.misses_nothing)
            .field("holds_no_turn", &self.holds_no_turn)
            .finish()
    }
}

/// The kinds of an MCP server's elicitation an observer can show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ElicitationKinds {
    /// A form of fields to fill.
    pub(crate) form: bool,
    /// A link to visit and come back from.
    pub(crate) url: bool,
}

impl ElicitationKinds {
    /// Both kinds.
    pub(crate) const BOTH: Self = Self {
        form: true,
        url: true,
    };

    /// Whether an elicitation of `kind` is one of these.
    pub(crate) fn covers(self, kind: &ElicitationKind) -> bool {
        match kind {
            ElicitationKind::Form { .. } => self.form,
            ElicitationKind::Url { .. } => self.url,
        }
    }
}

/// One observer's events: `Attached`, then what the session still held of what it reads from (with
/// a `Gap` ahead of it when that was no longer all held), then live events, then `Closed`.
/// Dropping it detaches.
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
