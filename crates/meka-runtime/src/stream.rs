//! The process stream: one stream of what this process did, for a host that keeps a list of
//! sessions (`runtime-api.md` section 11).
//!
//! A resident session shares its turns, prompts, inbox changes, tasks, children and record through
//! its [`Tee`], in the one call that publishes them on its own stream, so the two agree on its
//! order; what no resident session's task publishes (a change to a dormant session) is announced
//! by whoever makes it. Nothing waits on the stream: a push is made under a lock held for that push
//! alone, and a subscriber that falls behind is told `Gap`.

use std::sync::{Arc, Mutex};

use meka_base::{clock::Clock, task::BackgroundTask};
use uuid::Uuid;

use super::{
    event::{
        ChildEvent, Event, HighWaterMark, InboxChange, PromptEvent, Published, Publisher, ReadFrom,
        Reader, SessionRecord, TurnEvent, Vocabulary,
    },
    process::Runtime,
    session::TurnSlots,
};

/// What this process did, as a host that keeps a list of sessions is told it.
#[derive(Debug, Clone)]
pub enum ProcessEvent {
    /// A row's first appearance: a session created, a fork's copy, an import.
    SessionCreated(Box<SessionRecord>),
    /// A session's record as it changed, resident or not.
    Session(Box<SessionRecord>),
    SessionDeleted {
        id: Uuid,
    },
    /// A session is resident here from now on, its opening complete: what only a session held here
    /// shows of itself can be read of it. Told of no session while the process is leaving.
    Resident {
        id: Uuid,
        /// Whether the session is a root's or a sub-agent's.
        whose: Sharing,
        /// Whether its creation is told by `SessionCreated`, so being resident is no news of its
        /// own: created here, told ahead of this, or a fork's copy, which its fork tells once it
        /// is open; rather than opened from its row.
        created: bool,
    },
    /// A session told resident here was let go, its close complete: one whose close deleted it was
    /// told deleted ahead of this. Told of no session while the process is leaving, since a
    /// shutdown lets every session go and then closes the stream.
    Released {
        id: Uuid,
        /// Whether the session is a root's or a sub-agent's.
        whose: Sharing,
    },
    Turn {
        session: Uuid,
        /// Whether the session is a root's or a sub-agent's.
        whose: Sharing,
        event: TurnEvent,
    },
    /// A root session's prompt: a sub-agent's questions are its root's.
    Prompt {
        session: Uuid,
        event: PromptEvent,
    },
    Inbox {
        session: Uuid,
        /// Whether the session is a root's or a sub-agent's.
        whose: Sharing,
        change: InboxChange,
    },
    Task(BackgroundTask),
    Child {
        event: ChildEvent,
    },
    /// Said to one subscriber: events it was owed are lost to it, this many when that can be
    /// counted.
    Gap {
        missed: Option<u64>,
        /// Whether it fell behind, its own queue full, so the ring may still hold what it lost;
        /// otherwise the ring no longer held what followed the position it subscribed after.
        behind: bool,
    },
}

impl Vocabulary for ProcessEvent {
    fn is_numbered(&self) -> bool {
        !matches!(self, Self::Gap { .. })
    }

    fn gap(missed: Option<u64>, behind: bool) -> Self {
        Self::Gap { missed, behind }
    }

    /// None: a subscription ends with nothing said, once what it holds is read.
    fn closed() -> Option<Self> {
        None
    }
}

// The stream.

/// The process's publisher, with ids and a ring of its own, behind a lock that is a leaf: under it
/// a push, a subscription or the close, and nothing that calls out.
pub(crate) struct ProcessStream {
    streaming: Mutex<Streaming>,
    /// The position before its first event, which a test subscribes after to be handed every
    /// event the ring still holds.
    #[cfg(test)]
    began: super::event::EventId,
}

enum Streaming {
    Open(Publisher<ProcessEvent>),
    /// Closed by the process's shutdown.
    Closed,
}

impl ProcessStream {
    /// A stream whose ids start from `clock`, keeping the newest `replay_events` events for a
    /// subscriber that comes back.
    pub(crate) fn new(clock: &Clock, replay_events: usize) -> Self {
        let publisher = Publisher::new(clock, &HighWaterMark::default(), replay_events);
        Self {
            #[cfg(test)]
            began: publisher.last_issued(),
            streaming: Mutex::new(Streaming::Open(publisher)),
        }
    }

    /// The position before the stream's first event.
    #[cfg(test)]
    pub(crate) fn began_for_test(&self) -> super::event::EventId {
        self.began
    }

    /// How many readers its publisher holds, detached ones included, and how many detaches it has
    /// not taken: none once the stream is closed.
    #[cfg(test)]
    pub(crate) fn held_for_test(&self) -> (usize, usize) {
        match &*meka_base::sync::lock(&self.streaming) {
            Streaming::Open(publisher) => publisher.held_for_test(),
            Streaming::Closed => (0, 0),
        }
    }

    /// Number `event` and hand it to every subscriber, a subscriber that fell behind told its gap
    /// by its own queue; nothing once the stream is closed.
    pub(crate) fn publish(&self, event: ProcessEvent) {
        self.publish_in(event, None);
    }

    /// [`Self::publish`] `event`, which a session shared as it was said in `turn`.
    fn publish_in(&self, event: ProcessEvent, turn: Option<Uuid>) {
        if let Streaming::Open(publisher) = &mut *meka_base::sync::lock(&self.streaming) {
            publisher.forget_detached();
            publisher.publish_in(event, turn);
        }
    }

    /// A subscription to what is published from now on, first handed what it is owed of the
    /// earlier events as it reads `from` there ([`Publisher::attach`]): after an id, what followed
    /// it when the ring still holds all of it, or a `Gap`, counted when the id is one this stream
    /// issued, then everything the ring holds; or everything held. Once the stream is closed, a
    /// subscription that ends at once.
    pub(crate) fn subscribe(&self, from: ReadFrom) -> ProcessSubscription {
        self.subscribe_as(from, false)
    }

    /// [`Self::subscribe`], for a subscriber that is never behind when `misses_nothing`: what it
    /// has not read is held for it with no bound, and no gap is said to it for falling behind. Made
    /// so under the stream's lock, before anything is pushed to it.
    fn subscribe_as(&self, from: ReadFrom, misses_nothing: bool) -> ProcessSubscription {
        match &mut *meka_base::sync::lock(&self.streaming) {
            Streaming::Open(publisher) => {
                publisher.forget_detached();
                let reader = publisher.attach(from);
                ProcessSubscription {
                    reader: Some(if misses_nothing {
                        reader.missing_nothing()
                    } else {
                        reader
                    }),
                }
            }
            Streaming::Closed => ProcessSubscription { reader: None },
        }
    }

    /// End every subscription after what it holds, and take no event from now on.
    pub(crate) fn close(&self) {
        *meka_base::sync::lock(&self.streaming) = Streaming::Closed;
    }
}

/// One subscriber's end of the process stream; dropping it unsubscribes.
pub struct ProcessSubscription {
    /// None for a subscription made once the stream was closed.
    reader: Option<Reader<ProcessEvent>>,
}

impl ProcessSubscription {
    /// The next event: what it was owed after the id it subscribed after, then what is published,
    /// and nothing once the process has shut down and what it held is read.
    pub async fn next(&mut self) -> Option<Published<ProcessEvent>> {
        match &mut self.reader {
            Some(reader) => reader.next().await,
            None => None,
        }
    }
}

// A resident session's share.

/// Whose session a tee shares from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sharing {
    Root,
    /// A sub-agent's, which shares no prompt: its questions are its root's.
    Child,
}

/// How a session became resident here, which its tee tells once it is open.
#[derive(Debug)]
pub(crate) enum Entering {
    /// Opened from its stored row.
    Stored(Uuid),
    /// Created, its row written now.
    Created(Box<SessionRecord>),
    /// Created, its row left to its first turn.
    Unwritten,
    /// A fork's copy, opened from its row before its fork tells it created.
    Copy(Uuid),
}

/// What a resident session shares with the process stream of what it publishes, which only the
/// session's task holds and feeds, from the one call that publishes on the session's own stream.
/// Built once the session's opening has succeeded, so a failed opening tells nothing; told when the
/// session is open, which tells it resident; dropped as the session is let go, or its task is
/// aborted, which tells it released.
pub(crate) struct Tee {
    stream: Arc<ProcessStream>,
    sharing: Sharing,
    /// What the session's turns are taken on, which says whether the process is leaving.
    slots: Arc<dyn TurnSlots>,
    /// The session's id, once it has a row: what is shared is named by it.
    session: Option<Uuid>,
    /// Whether the session's creation is told by `SessionCreated`, rather than its opening from
    /// its row being news.
    created: bool,
    /// Whether the session is open.
    open: bool,
    /// Whether it was told resident, which its release is told for.
    resident: bool,
}

impl Tee {
    /// A tee on `stream`, which tells at once what `entering` is: a session created with its row
    /// created, and nothing yet of a stored session, a fork's copy or one whose row is not
    /// written. `slots` says whether the process is leaving.
    pub(crate) fn new(
        stream: &Arc<ProcessStream>,
        sharing: Sharing,
        slots: Arc<dyn TurnSlots>,
        entering: Entering,
    ) -> Self {
        let mut tee = Self {
            stream: Arc::clone(stream),
            sharing,
            slots,
            session: None,
            created: false,
            open: false,
            resident: false,
        };
        match entering {
            Entering::Stored(id) => tee.session = Some(id),
            Entering::Copy(id) => {
                tee.session = Some(id);
                tee.created = true;
            }
            Entering::Created(record) => tee.created(record),
            Entering::Unwritten => {}
        }
        tee
    }

    fn created(&mut self, record: Box<SessionRecord>) {
        if let Some(id) = record.id() {
            self.stream.publish(ProcessEvent::SessionCreated(record));
            self.session = Some(id);
            self.created = true;
            self.tell_resident();
        }
    }

    /// The session is open: told resident now, or once it has a row when it has none yet.
    pub(crate) fn opened(&mut self) {
        self.open = true;
        self.tell_resident();
    }

    /// Tell the session resident, once it is open and has a row; never while the process is
    /// leaving, which lets every session go.
    fn tell_resident(&mut self) {
        let Some(id) = self.session else {
            return;
        };
        if !self.open || self.resident || self.slots.is_leaving() {
            return;
        }
        self.stream.publish(ProcessEvent::Resident {
            id,
            whose: self.sharing,
            created: self.created,
        });
        self.resident = true;
    }

    /// Share `event`, which the session publishes on its own stream in the same call, said in
    /// `turn`: its turns, a root's prompts, its inbox changes, tasks and children, and its record
    /// once the record has a row. Nothing before the session has a row: its first record with one
    /// tells it created, then resident.
    pub(crate) fn share(&mut self, event: &Event, turn: Option<Uuid>) {
        let Some(session) = self.session else {
            if let Event::Session(record) = event
                && record.row.is_some()
            {
                self.created(record.clone());
            }
            return;
        };
        let shared = match event {
            Event::Turn(event) => ProcessEvent::Turn {
                session,
                whose: self.sharing,
                event: event.clone(),
            },
            Event::Prompt(event) if self.sharing == Sharing::Root => ProcessEvent::Prompt {
                session,
                event: event.clone(),
            },
            Event::Inbox(change) => ProcessEvent::Inbox {
                session,
                whose: self.sharing,
                change: change.clone(),
            },
            Event::Task(task) => ProcessEvent::Task(task.clone()),
            Event::Child(event) => ProcessEvent::Child {
                event: event.clone(),
            },
            Event::Session(record) if record.row.is_some() => ProcessEvent::Session(record.clone()),
            _ => return,
        };
        self.stream.publish_in(shared, turn);
    }

    /// Tell each of `ids` deleted: the rows the session's close deleted, its own among them, ahead
    /// of its release.
    pub(crate) fn deleted(&self, ids: &[Uuid]) {
        for id in ids {
            self.stream
                .publish(ProcessEvent::SessionDeleted { id: *id });
        }
    }
}

impl Drop for Tee {
    fn drop(&mut self) {
        if let Some(id) = self.session
            && self.resident
            && !self.slots.is_leaving()
        {
            self.stream.publish(ProcessEvent::Released {
                id,
                whose: self.sharing,
            });
        }
    }
}

// What the runtime announces itself.

impl Runtime {
    /// What this process does from now on, first handed what it is owed of what came before as it
    /// reads `from` there: see [`ProcessStream::subscribe`]. The subscription holds no snapshot: a
    /// host that wants where things stand subscribes first and reads the doors after.
    pub fn subscribe(&self, from: ReadFrom) -> ProcessSubscription {
        self.stream().subscribe(from)
    }

    /// [`Self::subscribe`] for a reader that must miss nothing, one that hands each event on and
    /// cannot ask for it again: never told a gap for falling behind, what it has not read held for
    /// it with no bound.
    pub fn subscribe_missing_nothing(&self, from: ReadFrom) -> ProcessSubscription {
        self.stream().subscribe_as(from, true)
    }

    /// Announce `event`, which no resident session's task publishes: a change to a dormant
    /// session, an inbox change of a session nobody holds here.
    pub(super) fn announce(&self, event: ProcessEvent) {
        self.stream().publish(event);
    }
}

#[cfg(test)]
mod tests;
