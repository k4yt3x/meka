//! A session's conversation as the screen shows it: its transcript, the viewport over it, and the
//! reads of history that fill it.

use meka_host::render::tui as draw;
use meka_runtime::{
    event::{Event, HistoryChange, Row, RowPosition, Snapshot},
    history::{HistoryEdge, HistoryPage},
    tree::TaskFilter,
};
use uuid::Uuid;

use super::{
    channel::{self, PaneKey, UiEvent, UiSender},
    held::Read,
    model::{Transcript, events::turn_in_flight},
    view::Viewport,
};

/// History read whole, and why: what the read does once it lands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WholeRead {
    /// The session the pane opened on: the rows drawn as it opened stay.
    Opening,
    /// A conversation read from nothing: the pane has let go of what it held, and what waited
    /// behind a read on its way goes with it. The session a switch moved to, or a sub-agent's
    /// conversation, each time its view attaches to it without holding its log or finds its log
    /// ahead.
    StartingOver,
    /// The session shown, read again under a rewind or a row that could not be read back: what a
    /// turn said is drawn again from the record.
    Again,
}

/// A whole read of history on its way, and what waits for it: the snapshot to take once the page
/// it was read up to is drawn, and what the reader posted meanwhile, in order.
struct Reading {
    generation: u64,
    kind: WholeRead,
    attach: Option<Box<Snapshot>>,
    reads: std::collections::VecDeque<Read>,
}

/// What a whole read reads up to.
#[derive(Debug, Clone, Copy)]
enum Through {
    /// The row at this position, the newest the pane's owner has been handed.
    Row(i64),
    /// The end of what is recorded when the page is read.
    End,
}

/// History read whole, as it lands: the newest page up to `log_end`, and what its rows are drawn
/// with.
pub(crate) struct Landed {
    /// The window it was read for; a pane drops a read for a window it has let go of.
    pub(crate) generation: u64,
    pub(crate) log_end: Option<i64>,
    pub(crate) page: HistoryPage,
    /// The session's recorded turns, which close each turn's rows on the replay.
    pub(crate) turns: Vec<meka_base::turn::TurnRecord>,
    /// The session's task rows as of the read, for the direction a replayed report says.
    pub(crate) tasks: Vec<meka_base::task::BackgroundTask>,
    /// The pictures of the images the page holds, by the hash they rest under; none for a read
    /// that read nothing, which leaves the pictures the transcript holds.
    pub(crate) pictures: Option<std::collections::HashMap<String, draw::Picture>>,
    /// What waits in the session's inbox for a turn to read it, which no row holds yet.
    pub(crate) inbox: Vec<meka_base::inbox::InboxItem>,
}

/// What is left of a whole read once its page is drawn, which the pane's owner takes in this
/// order.
pub(crate) struct Remaining {
    /// The snapshot the page was read up to.
    pub(crate) attach: Option<Box<Snapshot>>,
    /// What waits in the session's inbox.
    pub(crate) inbox: Vec<meka_base::inbox::InboxItem>,
    /// What the reader posted while the read was on its way.
    pub(crate) reads: std::collections::VecDeque<Read>,
}

/// What a pane reads its session's history through.
#[derive(Clone, Copy)]
pub(crate) struct Source<'a> {
    pub(crate) runtime: &'a meka_runtime::process::Runtime,
    /// None for a session with no row yet, which has nothing recorded to read.
    pub(crate) session_id: Option<Uuid>,
    /// Where what was read lands.
    pub(crate) sender: &'a UiSender,
    /// Which pane it lands for.
    pub(crate) key: PaneKey,
}

/// A drag over the transcript: where it started and where the pointer is, in the frame's
/// coordinates, and whether it moved at all, which is what tells a drag from a click.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Selection {
    pub(crate) anchor: (u16, u16),
    pub(crate) head: (u16, u16),
    pub(crate) dragged: bool,
}

impl Selection {
    /// The selection's ends in reading order: the earlier row first, the earlier column on one row.
    pub(crate) fn ordered(self) -> ((u16, u16), (u16, u16)) {
        let (a, b) = (self.anchor, self.head);
        if (a.1, a.0) <= (b.1, b.0) {
            (a, b)
        } else {
            (b, a)
        }
    }
}

/// A session's transcript, the viewport over it, and the reads of history on their way to it.
pub(crate) struct Pane {
    pub(crate) transcript: Transcript,
    pub(crate) viewport: Viewport,
    /// The drag in progress or just finished over the transcript as the viewport shows it.
    pub(crate) selection: Option<Selection>,
    /// Bumped when the window is thrown away (a reload, a jump back to the bottom), so a page
    /// read for the old window is dropped when it lands rather than put into the new one.
    history_generation: u64,
    /// A page of history is on its way; one read at a time, so two scrolls do not ask twice.
    history_loading: bool,
    /// History read whole, on its way.
    reading: Option<Reading>,
}

impl Pane {
    pub(crate) fn new(transcript: Transcript) -> Self {
        Self {
            transcript,
            viewport: Viewport::new(),
            selection: None,
            history_generation: 0,
            history_loading: false,
            reading: None,
        }
    }

    /// The window's generation, which a read for it answers under.
    #[cfg(test)]
    pub(crate) fn history_generation(&self) -> u64 {
        self.history_generation
    }

    /// Whether history read whole is on its way.
    pub(crate) fn is_reading(&self) -> bool {
        self.reading.is_some()
    }

    /// Whether history read whole is on its way for a pane that has opened already: one that
    /// starts over, or the session shown read again.
    pub(crate) fn is_reloading(&self) -> bool {
        self.reading
            .as_ref()
            .is_some_and(|reading| reading.kind != WholeRead::Opening)
    }

    /// Read the page of history above the window.
    fn request_page_above(&mut self, source: Source<'_>) {
        if self.history_loading || self.reading.is_some() || !self.transcript.has_more_above() {
            return;
        }
        let Some(session_id) = source.session_id else {
            return;
        };
        let Some(before) = self
            .transcript
            .window_floor()
            .or_else(|| self.transcript.log_end().map(|end| end + 1))
        else {
            return;
        };
        self.history_loading = true;
        let generation = self.history_generation;
        let runtime = source.runtime.clone();
        let sender = source.sender.clone();
        let pane = source.key;
        tokio::spawn(async move {
            let page = read_page(
                &runtime,
                session_id,
                HistoryEdge::Before(Some(RowPosition(before))),
            )
            .await;
            let tasks = read_tasks(&runtime, session_id).await;
            let pictures = page_pictures(&runtime, session_id, &page).await;
            channel::send(&sender, UiEvent::HistoryPage {
                pane,
                above: true,
                page,
                tasks,
                pictures,
                generation,
            });
        });
    }

    /// Read the page of history below the window, toward the row the pane opened at.
    fn request_page_below(&mut self, source: Source<'_>) {
        if self.history_loading || self.reading.is_some() || self.transcript.is_attached() {
            return;
        }
        let (Some(session_id), Some(ceiling)) =
            (source.session_id, self.transcript.window_ceiling())
        else {
            return;
        };
        self.history_loading = true;
        let generation = self.history_generation;
        let runtime = source.runtime.clone();
        let sender = source.sender.clone();
        let pane = source.key;
        tokio::spawn(async move {
            let page = read_page(
                &runtime,
                session_id,
                HistoryEdge::After(RowPosition(ceiling)),
            )
            .await;
            let tasks = read_tasks(&runtime, session_id).await;
            let pictures = page_pictures(&runtime, session_id, &page).await;
            channel::send(&sender, UiEvent::HistoryPage {
                pane,
                above: false,
                page,
                tasks,
                pictures,
                generation,
            });
        });
    }

    /// Read the session's history whole, as `kind` asks: its newest page up to the last row the
    /// transcript holds, or, for a session just attached to, up to `attach`'s position, the
    /// snapshot handed back once that page is drawn. What the reader posts meanwhile waits behind
    /// it. A session with nothing recorded has nothing to read and lands at once, handing back what
    /// [`Self::landed`] does.
    pub(crate) fn read_whole(
        &mut self,
        kind: WholeRead,
        attach: Option<Box<Snapshot>>,
        source: Source<'_>,
    ) -> Option<Remaining> {
        let through = match &attach {
            Some(snapshot) => history_end(snapshot),
            None => self.transcript.holds_through(),
        };
        self.start_whole_read(kind, attach, through.map(Through::Row), source)
    }

    /// Read whole the history of a session nothing attaches to, as `kind` asks: its newest page, up
    /// to the end of what is recorded when the page is read.
    pub(crate) fn read_recorded(
        &mut self,
        kind: WholeRead,
        source: Source<'_>,
    ) -> Option<Remaining> {
        self.start_whole_read(kind, None, Some(Through::End), source)
    }

    /// Start a whole read up to `through`, in place of the one on its way; one with no session to
    /// read or nothing to read up to lands at once.
    fn start_whole_read(
        &mut self,
        kind: WholeRead,
        attach: Option<Box<Snapshot>>,
        through: Option<Through>,
        source: Source<'_>,
    ) -> Option<Remaining> {
        self.history_generation += 1;
        self.history_loading = false;
        let generation = self.history_generation;
        // What waited behind the read this one replaces follows this one, unless the pane starts
        // over: what waited then is of what it let go of.
        let reads = match (kind, self.reading.take()) {
            (WholeRead::Opening | WholeRead::Again, Some(replaced)) => replaced.reads,
            (WholeRead::StartingOver, _) | (_, None) => std::collections::VecDeque::new(),
        };
        self.reading = Some(Reading {
            generation,
            kind,
            attach,
            reads,
        });
        let (Some(session_id), Some(through)) = (source.session_id, through) else {
            return self.landed(Landed {
                generation,
                log_end: None,
                page: empty_page(),
                turns: Vec::new(),
                tasks: Vec::new(),
                pictures: None,
                inbox: Vec::new(),
            });
        };
        let runtime = source.runtime.clone();
        let sender = source.sender.clone();
        let pane = source.key;
        tokio::spawn(async move {
            let turns = match runtime.catalog().turns(session_id, None, usize::MAX).await {
                Ok(turns) => turns.turns,
                Err(error) => {
                    tracing::warn!("failed to read the session's turns: {error}");
                    Vec::new()
                }
            };
            let (page, log_end) = match through {
                Through::Row(end) => {
                    let edge = HistoryEdge::Before(Some(RowPosition(end + 1)));
                    (read_page(&runtime, session_id, edge).await, Some(end))
                }
                Through::End => {
                    let page = read_page(&runtime, session_id, HistoryEdge::Before(None)).await;
                    let end = log_end(page.position);
                    (page, end)
                }
            };
            let tasks = read_tasks(&runtime, session_id).await;
            let pictures = page_pictures(&runtime, session_id, &page).await;
            let inbox = read_inbox(&runtime, session_id).await;
            channel::send(&sender, UiEvent::Reloaded {
                pane,
                landed: Box::new(Landed {
                    generation,
                    log_end,
                    page,
                    turns,
                    tasks,
                    pictures: Some(pictures),
                    inbox,
                }),
            });
        });
        None
    }

    /// History read whole has landed: its page is drawn, and what is left of the read is handed
    /// back. None for a read the pane no longer waits for.
    pub(crate) fn landed(&mut self, landed: Landed) -> Option<Remaining> {
        let Landed {
            generation,
            log_end,
            page,
            mut turns,
            tasks,
            pictures,
            inbox,
        } = landed;
        if self
            .reading
            .as_ref()
            .is_none_or(|reading| reading.generation != generation)
        {
            return None;
        }
        let reading = self.reading.take()?;
        // A turn in flight ends on the stream, behind this read: the one the snapshot holds, or
        // the one the transcript was told started. Its record, read since, may say it has
        // ended, and the page would then close the turn the stream goes on to close.
        let in_flight = match &reading.attach {
            Some(snapshot) => snapshot
                .turn
                .as_ref()
                .map(|turn| turn_in_flight(&turn.opening)),
            None => self.transcript.record_in_flight(),
        };
        if let Some(in_flight) = in_flight
            && let Some(record) = turns.iter_mut().find(|record| record.id == in_flight.id)
        {
            *record = in_flight;
        }
        let transcript = &mut self.transcript;
        match reading.kind {
            WholeRead::Again => transcript.reset(log_end),
            WholeRead::Opening | WholeRead::StartingOver => transcript.set_log_end(log_end),
        }
        transcript.set_turn_records(turns);
        transcript.remember_background_tasks(tasks);
        if let Some(pictures) = pictures {
            transcript.set_pictures(pictures);
        }
        transcript.load_history_above(page);
        self.viewport.scroll_to_bottom();
        Some(Remaining {
            attach: reading.attach,
            inbox,
            reads: reading.reads,
        })
    }

    /// Draw what waits in the session's inbox for a turn to read it as waiting, as the words typed
    /// during a turn are, whoever left it and whenever: no row holds it until a turn reads it.
    pub(crate) fn show_waiting(&mut self, inbox: Vec<meka_base::inbox::InboxItem>) {
        for item in &inbox {
            self.transcript.show_waiting(item);
        }
    }

    /// A page of history the pane asked for has landed, above the window or below it.
    pub(crate) fn take_page(
        &mut self,
        above: bool,
        page: HistoryPage,
        tasks: Vec<meka_base::task::BackgroundTask>,
        pictures: std::collections::HashMap<String, draw::Picture>,
        generation: u64,
    ) {
        if generation != self.history_generation {
            return;
        }
        self.history_loading = false;
        self.transcript.remember_background_tasks(tasks);
        self.transcript.set_pictures(pictures);
        if above {
            self.transcript.load_history_above(page);
        } else {
            self.transcript.load_history_below(page);
        }
    }

    /// Hold `read` behind the whole read on its way, which it follows; handed back when none is
    /// on its way, to be taken now.
    pub(crate) fn hold(&mut self, read: Read) -> Option<Read> {
        match self.reading.as_mut() {
            Some(reading) => {
                reading.reads.push_back(read);
                None
            }
            None => Some(read),
        }
    }

    /// Ask for the page the view is about to need, if any.
    pub(crate) fn pump_history(&mut self, source: Source<'_>) {
        if self.viewport.is_near_top() {
            self.request_page_above(source);
        }
        if !self.transcript.is_attached() && self.viewport.is_near_bottom() {
            self.request_page_below(source);
        }
    }

    /// Return to the bottom: the tail under the last page of the log, following new output.
    pub(crate) fn back_to_bottom(&mut self, source: Source<'_>) {
        if !self.transcript.is_attached() {
            self.transcript.drop_window();
            // A page still being read was for the window just dropped.
            self.history_generation += 1;
            self.history_loading = false;
            self.request_page_above(source);
        }
        self.viewport.scroll_to_bottom();
    }

    /// Ready the pane for the frame about to be drawn: the paths its calls name are shown against
    /// `directory`, and every item is laid out at `width`, the terminal's, or left to the frame
    /// when that could not be read.
    pub(crate) fn lay_out(&mut self, directory: std::path::PathBuf, width: Option<usize>) {
        // Ahead of the layout, so the frame in which a thinking block ends draws it folded; and
        // only while the view follows the bottom, so a block a reader scrolled up to stays under
        // them.
        if self.viewport.is_following() {
            self.transcript.fold_streamed_thinking();
        }
        self.viewport.set_working_directory(directory);
        if let Some(width) = width {
            self.viewport.lay_out_all(&self.transcript, width);
        }
    }

    /// Flip the collapsible item at `index` of the last frame, held on the row it is on.
    pub(crate) fn toggle_at(&mut self, index: usize) {
        if let Some(id) = self.viewport.id_at(index)
            && self.transcript.toggle_item(id)
        {
            self.viewport.keep_in_place(index);
        }
    }
}

/// Whether `event` says rows the stream did not hand over, or took back: history is then read
/// again, up to the last row the transcript holds.
pub(crate) fn reads_again(event: &Event) -> bool {
    matches!(event, Event::HistoryChanged {
        because: HistoryChange::Rewound | HistoryChange::Unread,
        ..
    })
}

/// The newest row history holds of the session `snapshot` was taken of, which its first page is
/// read up to; none for a session with nothing recorded yet.
pub(crate) fn history_end(snapshot: &Snapshot) -> Option<i64> {
    snapshot.session.id().and(log_end(snapshot.position))
}

/// The last row of a log that stands at `position`; none for a log with no rows, which stands at 0.
pub(crate) fn log_end(position: RowPosition) -> Option<i64> {
    (position.0 > 0).then_some(position.0)
}

/// A page of the session's history at `edge`; an empty one, said in the log, when it cannot be
/// read.
async fn read_page(
    runtime: &meka_runtime::process::Runtime,
    session: Uuid,
    edge: HistoryEdge,
) -> HistoryPage {
    match runtime
        .catalog()
        .history(session, edge, super::model::HISTORY_PAGE_ROWS)
        .await
    {
        Ok(page) => page,
        Err(error) => {
            tracing::warn!("failed to read the session's history: {error}");
            empty_page()
        }
    }
}

/// A page of history with nothing on it.
fn empty_page() -> HistoryPage {
    HistoryPage {
        entries: Vec::new(),
        more: false,
        position: RowPosition(0),
    }
}

/// What waits in the session's inbox; nothing, said in the log, when it cannot be read.
pub(crate) async fn read_inbox(
    runtime: &meka_runtime::process::Runtime,
    session: Uuid,
) -> Vec<meka_base::inbox::InboxItem> {
    match runtime.catalog().inbox(session).await {
        Ok(inbox) => inbox,
        Err(error) => {
            tracing::warn!("failed to read what waits in the session's inbox: {error}");
            Vec::new()
        }
    }
}

/// The session's task rows, which a replayed report names its tasks by.
async fn read_tasks(
    runtime: &meka_runtime::process::Runtime,
    session: Uuid,
) -> Vec<meka_base::task::BackgroundTask> {
    match runtime
        .tasks()
        .list(TaskFilter {
            session: Some(session),
            status: None,
        })
        .await
    {
        Ok(tasks) => tasks,
        Err(error) => {
            tracing::warn!("failed to read the background tasks for the history: {error}");
            Vec::new()
        }
    }
}

/// The pictures of the images a page of history holds as references, read from the session's
/// blobs and decoded off the screen's thread, so a resumed session draws its images as the live
/// one did.
async fn page_pictures(
    runtime: &meka_runtime::process::Runtime,
    session: Uuid,
    page: &HistoryPage,
) -> std::collections::HashMap<String, draw::Picture> {
    let hashes: std::collections::BTreeSet<String> = page
        .entries
        .iter()
        .filter_map(|entry| match &entry.row {
            Row::Message { body, .. } => Some(body),
            _ => None,
        })
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            meka_base::conversation::ContentBlock::Image {
                source: meka_base::image::ImageSource::Blob { hash, .. },
            } => Some(hash.clone()),
            _ => None,
        })
        .collect();
    let mut blobs = Vec::new();
    for hash in hashes {
        match runtime.catalog().blob(session, &hash).await {
            Ok(blob) => blobs.push((hash, blob.bytes)),
            Err(error) => tracing::warn!("failed to read an image of the history: {error}"),
        }
    }
    if blobs.is_empty() {
        return std::collections::HashMap::new();
    }
    let decoded = tokio::task::spawn_blocking(move || {
        blobs
            .into_iter()
            .map(|(hash, bytes)| (hash, draw::Picture::from_bytes(&bytes)))
            .collect()
    })
    .await;
    match decoded {
        Ok(pictures) => pictures,
        Err(error) => {
            tracing::warn!("failed to decode the images of the history: {error}");
            std::collections::HashMap::new()
        }
    }
}

#[cfg(test)]
mod tests;
