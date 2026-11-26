//! The process stream: one stream of what this process did, for a host that keeps a list of
//! sessions (`runtime-api.md` section 11).
//!
//! A resident session shares its turns, prompts, inbox changes, tasks, children and record through
//! its [`Tee`], in the one call that publishes them on its own stream, so the two agree on its
//! order; what no resident session's task publishes (a change to a dormant session, an MCP
//! server's status) is announced by whoever makes it. Nothing waits on the stream: a push is made
//! under a lock held for that push alone, and a subscriber that falls behind is told `Gap`.

use std::sync::{Arc, Mutex};

use meka_base::{clock::Clock, task::BackgroundTask};
use meka_mcp::{ServerStatus, ServerStatusObserver};
use uuid::Uuid;

use super::{
    event::{
        ChildEvent, ClosedBecause, Event, EventId, HighWaterMark, InboxChange, PromptEvent,
        Published, Publisher, Reader, SessionRecord, TurnEvent, Vocabulary,
    },
    handle::{Pending, SessionHandle, answer_later, reply},
    process::{Runtime, Tree},
};

/// What this process did, as a host that keeps a list of sessions is told it.
#[derive(Debug, Clone)]
pub(crate) enum ProcessEvent {
    /// A row's first appearance: a session created, a fork's copy, an import.
    SessionCreated(Box<SessionRecord>),
    /// A session's record as it changed, resident or not.
    Session(Box<SessionRecord>),
    SessionDeleted {
        id: Uuid,
    },
    /// A session is resident here from now on.
    Resident {
        id: Uuid,
    },
    /// A session resident here was let go.
    Released {
        id: Uuid,
    },
    Turn {
        session: Uuid,
        event: TurnEvent,
    },
    /// A root session's prompt: a sub-agent's questions are its root's.
    Prompt {
        session: Uuid,
        event: PromptEvent,
    },
    Inbox {
        session: Uuid,
        change: InboxChange,
    },
    Task(BackgroundTask),
    Child {
        session: Uuid,
        event: ChildEvent,
    },
    /// An MCP server's state as it changed.
    McpServer {
        name: String,
        status: ServerStatus,
    },
    /// An MCP server was taken out of the running client.
    McpServerRemoved {
        name: String,
    },
    /// Said to one subscriber: events it was owed are lost to it, this many when that can be
    /// counted.
    Gap {
        missed: Option<u64>,
    },
}

impl Vocabulary for ProcessEvent {
    fn is_numbered(&self) -> bool {
        !matches!(self, Self::Gap { .. })
    }

    fn gap(missed: Option<u64>) -> Self {
        Self::Gap { missed }
    }

    /// None: a subscription ends with nothing said, once what it holds is read.
    fn closed(_because: ClosedBecause) -> Option<Self> {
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
    began: EventId,
}

enum Streaming {
    Open(Publisher<ProcessEvent>),
    /// Closed by the process's shutdown, after this id, the last it issued.
    Closed(EventId),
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
    pub(crate) fn began_for_test(&self) -> EventId {
        self.began
    }

    /// How many readers its publisher holds, detached ones included, and how many detaches it has
    /// not taken: none once the stream is closed.
    #[cfg(test)]
    pub(crate) fn held_for_test(&self) -> (usize, usize) {
        match &*meka_base::sync::lock(&self.streaming) {
            Streaming::Open(publisher) => publisher.held_for_test(),
            Streaming::Closed(_) => (0, 0),
        }
    }

    /// Number `event` and hand it to every subscriber, a subscriber that fell behind told its gap
    /// by its own queue; nothing once the stream is closed.
    pub(crate) fn publish(&self, event: ProcessEvent) {
        if let Streaming::Open(publisher) = &mut *meka_base::sync::lock(&self.streaming) {
            publisher.forget_detached();
            publisher.publish(event);
        }
    }

    /// A subscription to what is published from now on, and, after `after`, first to what followed
    /// it when the ring still holds all of it, or a `Gap` otherwise, counted when `after` is an id
    /// this stream issued. Once the stream is closed, a subscription that ends at once.
    pub(crate) fn subscribe(&self, after: Option<EventId>) -> ProcessSubscription {
        match &mut *meka_base::sync::lock(&self.streaming) {
            Streaming::Open(publisher) => {
                publisher.forget_detached();
                ProcessSubscription {
                    joined_after: publisher.last_issued(),
                    reader: Some(publisher.attach(after)),
                }
            }
            Streaming::Closed(last) => ProcessSubscription {
                joined_after: *last,
                reader: None,
            },
        }
    }

    /// End every subscription after what it holds, and take no event from now on.
    pub(crate) fn close(&self) {
        let mut streaming = meka_base::sync::lock(&self.streaming);
        let Streaming::Open(publisher) = &*streaming else {
            return;
        };
        let last = publisher.last_issued();
        if let Streaming::Open(publisher) =
            std::mem::replace(&mut *streaming, Streaming::Closed(last))
        {
            publisher.close(ClosedBecause::ShutDown);
        }
    }
}

/// The MCP client tells on whatever task changes a server's state, under that server's state lock:
/// each tell is one push, and nothing of the client is called back.
impl ServerStatusObserver for ProcessStream {
    fn server_status_changed(&self, server: &str, status: &ServerStatus) {
        self.publish(ProcessEvent::McpServer {
            name: server.to_string(),
            status: status.clone(),
        });
    }

    fn server_removed(&self, server: &str) {
        self.publish(ProcessEvent::McpServerRemoved {
            name: server.to_string(),
        });
    }
}

/// One subscriber's end of the process stream; dropping it unsubscribes.
pub(crate) struct ProcessSubscription {
    /// None for a subscription made once the stream was closed.
    reader: Option<Reader<ProcessEvent>>,
    joined_after: EventId,
}

impl ProcessSubscription {
    /// The next event: what it was owed after the id it subscribed after, then what is published,
    /// and nothing once the process has shut down and what it held is read.
    pub(crate) async fn next(&mut self) -> Option<Published<ProcessEvent>> {
        match &mut self.reader {
            Some(reader) => reader.next().await,
            None => None,
        }
    }

    /// The last id issued as it subscribed, which its live events follow: a subscriber that has
    /// read nothing comes back after it and misses nothing.
    pub(crate) fn joined_after(&self) -> EventId {
        self.joined_after
    }
}

// A resident session's share.

/// Whose session a tee shares from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Sharing {
    Root,
    /// A sub-agent's, which shares no prompt: its questions are its root's.
    Child,
}

/// How a session became resident here, which its tee tells as it is built.
#[derive(Debug)]
pub(crate) enum Entering {
    /// Opened from its stored row.
    Stored(Uuid),
    /// Created, its row written now.
    Created(Box<SessionRecord>),
    /// Created, its row left to its first turn.
    Unwritten,
}

/// What a resident session shares with the process stream of what it publishes, which only the
/// session's task holds and feeds, from the one call that publishes on the session's own stream.
/// Built once the session's opening has succeeded, so a failed opening tells nothing; dropped as
/// the session is let go, or its task is aborted, which tells it released.
pub(crate) struct Tee {
    stream: Arc<ProcessStream>,
    sharing: Sharing,
    /// The session's id, once it was told resident.
    session: Option<Uuid>,
}

impl Tee {
    /// A tee on `stream`, which tells at once what `entering` is: a stored session resident, a
    /// session created with its row created and then resident, and nothing yet of one whose row is
    /// not written.
    pub(crate) fn new(stream: &Arc<ProcessStream>, sharing: Sharing, entering: Entering) -> Self {
        let mut tee = Self {
            stream: Arc::clone(stream),
            sharing,
            session: None,
        };
        match entering {
            Entering::Stored(id) => tee.resident(id),
            Entering::Created(record) => tee.created(record),
            Entering::Unwritten => {}
        }
        tee
    }

    fn created(&mut self, record: Box<SessionRecord>) {
        if let Some(id) = record.id() {
            self.stream.publish(ProcessEvent::SessionCreated(record));
            self.resident(id);
        }
    }

    fn resident(&mut self, id: Uuid) {
        self.stream.publish(ProcessEvent::Resident { id });
        self.session = Some(id);
    }

    /// Share `event`, which the session publishes on its own stream in the same call: its turns,
    /// a root's prompts, its inbox changes, tasks and children, and its record once the record has
    /// a row. Nothing before the session has a row: its first record with one tells it created,
    /// then resident.
    pub(crate) fn share(&mut self, event: &Event) {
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
                event: event.clone(),
            },
            Event::Prompt(event) if self.sharing == Sharing::Root => ProcessEvent::Prompt {
                session,
                event: event.clone(),
            },
            Event::Inbox(change) => ProcessEvent::Inbox {
                session,
                change: change.clone(),
            },
            Event::Task(task) => ProcessEvent::Task(task.clone()),
            Event::Child(event) => ProcessEvent::Child {
                session,
                event: event.clone(),
            },
            Event::Session(record) if record.row.is_some() => ProcessEvent::Session(record.clone()),
            _ => return,
        };
        self.stream.publish(shared);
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
        if let Some(id) = self.session {
            self.stream.publish(ProcessEvent::Released { id });
        }
    }
}

// What the runtime announces itself.

impl Runtime {
    /// What this process does from now on, and after `after` first what followed it, or `Gap`:
    /// see [`ProcessStream::subscribe`]. The subscription holds no snapshot: a host that wants
    /// where things stand subscribes first and reads the doors after.
    pub(crate) fn subscribe(&self, after: Option<EventId>) -> ProcessSubscription {
        self.stream().subscribe(after)
    }

    /// Announce `event`, which no resident session's task publishes: a change to a dormant
    /// session, an inbox change of a session nobody holds here.
    pub(super) fn announce(&self, event: ProcessEvent) {
        self.stream().publish(event);
    }

    /// Claim the announcement of the ended background tasks `ids`, for a host that tells the
    /// outside world of each once: answered with the ids this caller won, each won by one caller
    /// in every process on the store.
    pub(crate) fn claim_announcement(&self, ids: Vec<String>) -> Pending<Vec<String>> {
        let (answer, pending) = answer_later();
        let store = self.assembly().store.clone();
        tokio::spawn(async move {
            reply(
                answer,
                store
                    .background_store()
                    .mark_background_tasks_announced(&ids)
                    .await,
            );
        });
        pending
    }

    /// The background tasks of every session resident here that have ended and whose announcement
    /// nobody has claimed: what a host sweeps after a `Gap`, or a claim of its own that failed. A
    /// session whose tasks cannot be read is warned about and left out.
    pub(crate) fn unannounced(&self) -> Pending<Vec<BackgroundTask>> {
        let (answer, pending) = answer_later();
        let store = self.assembly().store.clone();
        // A sub-agent runs nothing in the background: its tasks are none.
        let sessions: Vec<Uuid> = self
            .serving(Tree::Roots)
            .iter()
            .filter_map(SessionHandle::id)
            .collect();
        tokio::spawn(async move {
            let tasks = store.background_store();
            let mut unannounced = Vec::new();
            for session in sessions {
                match tasks.list_unannounced_background_tasks(session).await {
                    Ok(listed) => unannounced.extend(listed),
                    Err(error) => tracing::warn!(
                        "failed to list the unannounced background tasks of session {session}: \
                         {error}"
                    ),
                }
            }
            reply(answer, Ok(unannounced));
        });
        pending
    }
}

#[cfg(test)]
mod tests;
