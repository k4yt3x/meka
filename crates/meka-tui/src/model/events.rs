//! The transcript drawn from the runtime's events: each event a session publishes to the screen's
//! observer, drawn where it lands, and each row a turn writes through the translator a row read
//! back from history is drawn by ([`super::rows`]), so a live row and the same row resumed draw
//! the same.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use meka_base::{
    checklist::ChecklistItem,
    conversation::{ContentBlock, Message, Role},
    inbox::{InboxItem, InboxOrigin, InboxState},
    ports::{FireLateness, NoticeLevel},
    turn::{TurnRecord, TurnSource, TurnStatus, TurnUsage},
};
use meka_runtime::event::{
    Event, HistoryChange, InboxChange, LiveExtras, MessageRef, Notice, NoticeKind, PartDelta,
    PartEvent, PartKind, PartRef, Preview, Recorded, Row, RowPosition, Snapshot, TurnClosing,
    TurnEvent, TurnOpening, Withdrawal,
};
use uuid::Uuid;

use super::{
    Entry, Item, ToolState, Transcript, composing_call, progress_line,
    rows::{Blocks, Drawn, draw_row, drawn_content, stop_piece},
    settle_call,
};

/// What the transcript holds between the events it takes: what the parts drew, the turn in flight,
/// and what an event of the turn says where an earlier one stood.
#[derive(Default)]
pub(super) struct Live {
    /// The call each part of a call's use or its result drew, by the part.
    calls: HashMap<PartRef, u64>,
    /// The call drawn last under each id: the one a result's part that starts next answers.
    uses: HashMap<String, u64>,
    /// The messages a part was drawn under: a row they preview is drawn already.
    previewed: HashSet<MessageRef>,
    /// The turn in flight, from its start to its end.
    flight: Option<Flight>,
    /// What stopped the turn's last reply that made calls, said once its round is answered.
    stop: super::rows::ReplyStop,
    /// The fires told that no row has carried yet, which a fire's block is said with.
    fires: Vec<InboxItem>,
    /// Where a notice told behind the row it stands ahead of goes, and which row holds the place,
    /// until the turn's next part, row or end gives it up.
    place: Option<(usize, Holder)>,
    /// The items the turn in flight gave up on, and those it put off, said once its end is.
    given_up: Vec<InboxItem>,
    put_off: Vec<InboxItem>,
    /// Outside a turn: the failure a run of items was put off or given up on for, whose row is
    /// drawn, and the entry saying when those put off are tried again.
    refused: Option<Refused>,
    /// Whether the session's row was announced.
    announced: bool,
    /// The highest position handed over, by the stream or by history read whole: what history is
    /// read again up to.
    handed: Option<RowPosition>,
}

impl Live {
    /// Where the place held for a notice is on the tail, which moves with the entries around it.
    pub(super) fn place_at(&mut self) -> Option<&mut usize> {
        self.place.as_mut().map(|(at, _)| at)
    }
}

/// The turn in flight.
struct Flight {
    id: Uuid,
    /// A compaction's turn, which the screen says by its row alone.
    compaction: bool,
    /// Whether the prompts sent for it are its own yet: from its opening row, or the first part or
    /// the end of a turn whose opening row never lands.
    opened: bool,
    /// The last row of the person's side drawn, and how many blocks it held, which a join can take
    /// back.
    said: Option<(RowPosition, usize)>,
    /// How many blocks of a row a join took back were drawn: the row it joined them to draws the
    /// rest.
    joined: Option<usize>,
    /// The last reply was cut for an interrupt: the row after it is what the interrupt brought in.
    cut: bool,
}

/// A row that holds a place for the notice the engine tells behind it, which stands ahead of what
/// the row carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Holder {
    /// A checklist nudge, whose stage direction is told after it.
    Nudge,
    /// What an interrupt brought in, an item among it, whose advisory is told after it.
    Arrivals,
}

impl Holder {
    /// Whether `kind` is the notice this row holds the place for.
    fn takes(self, kind: &NoticeKind) -> bool {
        matches!(
            (self, kind),
            (Self::Nudge, NoticeKind::StageDirection) | (Self::Arrivals, NoticeKind::Advisory)
        )
    }
}

/// A run of items put off or given up on outside a turn, for one failure.
struct Refused {
    failure: String,
    /// The entry saying when the items put off are tried again, and the items.
    deferred: Option<(u64, Vec<InboxItem>)>,
}

impl Transcript {
    /// Take one event of the session's, drawn where it lands.
    pub(crate) fn take(&mut self, event: &Event) {
        if !matches!(event, Event::Inbox(_)) {
            self.live.refused = None;
        }
        // The turn's next part, row or end gives up a place no notice took.
        if matches!(
            event,
            Event::Part(_) | Event::Recorded(_) | Event::Turn(TurnEvent::Ended(_))
        ) {
            self.live.place = None;
        }
        match event {
            Event::Attached(snapshot) => self.attached(snapshot),
            Event::Turn(TurnEvent::Started(opening)) => self.turn_started(opening),
            Event::Turn(TurnEvent::Ended(closing)) => self.turn_ended(closing),
            Event::Part(part) => self.part(part),
            Event::Recorded(recorded) => self.recorded(recorded),
            Event::Inbox(change) => self.inbox(change),
            Event::Task(task) => self.remember_background_tasks(vec![task.clone()]),
            Event::Session(record) => {
                if let Some(id) = record.id()
                    && !std::mem::replace(&mut self.live.announced, true)
                {
                    self.session_created(id);
                }
            }
            Event::Checklist(items) => self.checklist(items.clone()),
            Event::Notice(notice) => self.notice(notice),
            // Rows history holds that were never handed over: read again with the rest.
            Event::HistoryChanged {
                position,
                because: HistoryChange::Unread,
            } => self.handed(*position),
            // What a reload reads again is the screen's to decide, by the reason.
            Event::HistoryChanged { .. } | Event::Gap { .. } | Event::Closed => {}
            // The compaction's row shows its checkpoint once it lands, from the record.
            Event::Compaction(_) => {}
            // The gauge, the prompts and the sub-agents are drawn beside the transcript.
            Event::Context { .. } | Event::Prompt(_) | Event::Child(_) => {}
        }
    }

    /// The last row of the log the transcript holds: what it was handed, by the stream or by
    /// history read whole. A reload reads history up to it, and the tail keeps what was drawn of a
    /// message no row has come for.
    pub(crate) fn holds_through(&self) -> Option<i64> {
        self.live.handed.map(|position| position.0)
    }

    /// The transcript was handed the log through `position`.
    pub(super) fn handed(&mut self, position: RowPosition) {
        self.live.handed = Some(self.live.handed.map_or(position, |held| held.max(position)));
    }

    /// The session as the observer attached, taken from nothing: whether its row was announced,
    /// what history holds up to, its checklist as the agent announces it at launch, and the turn
    /// in flight, its opening said already, since history holds it, and its reply so far drawn.
    fn attached(&mut self, snapshot: &Snapshot) {
        self.live = Live::default();
        self.live.announced = snapshot.session.row.is_some();
        self.handed(snapshot.position);
        self.checklist(snapshot.checklist.clone());
        let Some(turn) = &snapshot.turn else {
            return;
        };
        self.turn_started(&turn.opening);
        if let Some(message) = &turn.message {
            self.open_turn();
            self.opening_at = None;
            if let (Some(flight), Row::Message { body, .. }) =
                (self.live.flight.as_mut(), &message.event.row)
            {
                flight.said = Some((message.event.position, body.content.len()));
            }
        }
        for part in &turn.reply {
            self.part(part);
        }
    }

    /// The checklist as the agent announces it: held for the first page of history while one is
    /// read, drawn now otherwise.
    fn checklist(&mut self, items: Vec<ChecklistItem>) {
        if self.reading_first_page() {
            self.held_checklist = Some((items, self.tail.len()));
        } else {
            self.show_checklist(items);
        }
    }

    /// A turn starts: its record is kept beside the recorded ones, which gives what its rows say
    /// the level they were said under and closes its rows once it ends.
    fn turn_started(&mut self, opening: &TurnOpening) {
        let compaction = opening.source == TurnSource::Compaction;
        self.live.flight = Some(Flight {
            id: opening.turn_id,
            compaction,
            opened: false,
            said: None,
            joined: None,
            cut: false,
        });
        self.live.stop = super::rows::ReplyStop::default();
        self.live.place = None;
        self.live.calls.clear();
        self.live.uses.clear();
        self.live.previewed.clear();
        // The engine tells no turn for a compaction run between turns: its row says it.
        if compaction {
            return;
        }
        self.turn_records
            .insert(opening.turn_id, turn_in_flight(opening));
        self.flush_turn_end();
        self.turn_started = Some(opening.started_at);
        self.close_streams();
    }

    /// The record of the turn the transcript was told started and not that it ended, as its
    /// opening made it.
    pub(crate) fn record_in_flight(&self) -> Option<TurnRecord> {
        let flight = self.live.flight.as_ref()?;
        self.turn_records.get(&flight.id).cloned()
    }

    /// The turn opens: every prompt sent and waiting for the turn is the turn's.
    fn open_turn(&mut self) {
        let Some(flight) = self
            .live
            .flight
            .as_mut()
            .filter(|flight| !flight.compaction && !flight.opened)
        else {
            return;
        };
        flight.opened = true;
        let Some(permission) = self
            .turn_records
            .get(&flight.id)
            .map(|record| record.permission)
        else {
            return;
        };
        self.turn_opened(permission);
    }

    /// The turn ends: its streams close, then what the screen's loop says of a turn that did not
    /// succeed, which its closing row follows, then what became of the items it was opened on.
    fn turn_ended(&mut self, closing: &TurnClosing) {
        // The log's end once the turn is settled, which can be past the last row handed: history
        // leaves a repair's row out.
        self.handed(closing.position);
        // A turn whose opening row never landed opened all the same.
        self.open_turn();
        let Some(flight) = self
            .live
            .flight
            .take_if(|flight| flight.id == closing.turn_id)
        else {
            return;
        };
        if flight.compaction {
            return;
        }
        self.closed_on_tail.insert(closing.turn_id);
        if let Some(record) = self.turn_records.remove(&closing.turn_id) {
            self.turn_records.insert(
                closing.turn_id,
                record.ended(&closing.ending, closing.ended_at.to_rfc3339()),
            );
        }
        self.close_streams();
        self.turn_closing();
        let closing_row = self.turn_end_entry(closing.turn_id);
        self.turn_started = None;
        if let Some(Entry {
            item: Item::TurnEnd(text),
            ..
        }) = closing_row
        {
            self.turn_end_row(closing.ending.status, text);
        }
        // Left to the replay, which draws each from the turn's record ([`Self::turn_end_entries`]).
        match closing.ending.status {
            // In the words the turn's record keeps, which the replay draws, and the live error's
            // own beyond them.
            TurnStatus::Failed => match (&closing.failure, &closing.ending.error) {
                (Some(failure), Some(error)) => {
                    self.push_left_to_replay(super::failure_row(&error.failure, Some(failure)));
                }
                // The session closes a turn that returned with nothing on record of how it ended as
                // failed, with no error to say.
                _ => self.flush_turn_end(),
            },
            TurnStatus::Canceled => self.push_left_to_replay(Item::interrupted()),
            TurnStatus::Succeeded => {}
        }
        for item in std::mem::take(&mut self.live.given_up) {
            self.push(given_up(&item));
        }
        let put_off = std::mem::take(&mut self.live.put_off);
        if let Some(not_before) = put_off.iter().find_map(|item| item.not_before) {
            self.push(Item::note(meka_host::render::deferral_notice(
                &put_off, not_before,
            )));
        }
    }

    /// A part of a message being written, drawn as it streams.
    fn part(&mut self, part: &PartEvent) {
        // The engine opens a turn before it asks anything of a provider.
        self.open_turn();
        match part {
            PartEvent::Started { part, kind } => {
                self.live.previewed.insert(part.message);
                match kind {
                    // As `ToolCallComposing`.
                    PartKind::ToolUse { call, name } => {
                        self.close_streams();
                        let id = self.push(composing_call(call.clone(), name.clone()));
                        self.live.calls.insert(*part, id);
                        self.live.uses.insert(call.clone(), id);
                    }
                    PartKind::ToolResult { call } => {
                        if let Some(id) = self.live.uses.get(call).copied() {
                            self.live.calls.insert(*part, id);
                        }
                    }
                    // Opened by what streams into them.
                    PartKind::Text | PartKind::Reasoning => {}
                }
            }
            PartEvent::Delta { part, delta } => self.delta(part, delta),
            PartEvent::Completed { part, block, live } => {
                self.live.previewed.insert(part.message);
                self.completed(part, block, live.as_ref());
            }
            // A call nothing will run goes, as `ToolCallDropped` takes it, and only one still being
            // written or running: what ran was answered. What streamed of a reply stays.
            PartEvent::Dropped { part } => {
                if let Some(index) = self.call_index(part)
                    && matches!(
                        self.tail.get(index).map(|entry| &entry.item),
                        Some(Item::ToolCall {
                            state: ToolState::Composing | ToolState::Running,
                            ..
                        })
                    )
                {
                    self.remove_entry(index);
                }
            }
        }
    }

    /// Where on the tail the call a part of drew stands.
    fn call_index(&self, part: &PartRef) -> Option<usize> {
        let id = self.live.calls.get(part)?;
        self.tail.iter().rposition(|entry| entry.id == *id)
    }

    fn delta(&mut self, part: &PartRef, delta: &PartDelta) {
        match delta {
            PartDelta::Text(text) => self.append_text(text),
            PartDelta::Reasoning(text) => self.append_thinking(Some(text), None),
            PartDelta::ReasoningEstimate(estimate) => self.append_thinking(None, *estimate),
            PartDelta::Output(chunk) => {
                if let Some(index) = self.call_index(part) {
                    self.call_output(index, chunk);
                }
            }
            // On the call it reports on.
            PartDelta::Progress {
                server,
                tool,
                progress,
                total,
                message,
            } => {
                let line = progress_line(server, tool, *progress, *total, message.as_deref());
                if let Some(index) = self.call_index(part) {
                    self.call_progress(index, line);
                }
            }
            PartDelta::Activity(summary) => {
                if let Some(index) = self.call_index(part) {
                    self.call_activity(index, summary.clone());
                }
            }
        }
    }

    fn completed(&mut self, part: &PartRef, block: &ContentBlock, live: Option<&LiveExtras>) {
        match block {
            // As `ThinkingBlock`, and as `ThinkingEnded` for a block the stream gave no words.
            ContentBlock::Thinking { parts, .. } => {
                self.thought_ended(&meka_base::conversation::reasoning_text(parts));
            }
            ContentBlock::RedactedThinking { .. } => self.thought_redacted(),
            // As `ToolCallStarted`: the call being written under this part, never an earlier
            // round's call a provider gave the same id.
            ContentBlock::ToolUse {
                id, name, input, ..
            } => {
                self.close_streams();
                let index = match self.call_index(part) {
                    Some(index) => index,
                    None => {
                        let index = self.push_entry(composing_call(id.clone(), name.clone()));
                        if let Some(entry) = self.tail.get(index) {
                            self.live.calls.insert(*part, entry.id);
                            self.live.uses.insert(id.clone(), entry.id);
                        }
                        index
                    }
                };
                let summary = match live {
                    Some(LiveExtras::ToolUse { display_summary }) => display_summary.clone(),
                    _ => None,
                };
                self.call_started(index, name.clone(), input.clone(), summary);
            }
            // As `ToolCallCompleted`.
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
                display,
            } => {
                let index = self.call_index(part).or_else(|| {
                    let id = self.live.uses.get(tool_use_id)?;
                    self.tail.iter().rposition(|entry| entry.id == *id)
                });
                let metadata = match live {
                    Some(LiveExtras::ToolResult(metadata)) => Some(metadata),
                    _ => None,
                };
                if let Some(index) = index {
                    self.call_completed(index, content, *is_error, metadata, display);
                }
            }
            // A text part has no completion, and no other block streams.
            _ => {}
        }
    }

    /// A row a turn wrote, or one written between turns.
    fn recorded(&mut self, recorded: &Recorded) {
        self.handed(recorded.position);
        match &recorded.row {
            // A copy a compaction kept that stands alone repeats a row said before.
            Row::Message { .. } if recorded.written_in != recorded.turn_id => {}
            Row::Message { body, .. } if body.role == Role::Assistant => self.reply_row(recorded),
            Row::Message { body, .. } => self.person_row(recorded, body),
            Row::Compaction { .. } => self.compaction_row(recorded),
            // Said in the log's words; the screen reads history again behind it.
            Row::Rewind { .. } => {
                for piece in self.row_pieces(recorded) {
                    if let Drawn::Item(item) = piece {
                        self.push_left_to_replay(item);
                    }
                }
            }
            Row::Join { rows } => {
                if let Some(flight) = self.live.flight.as_mut()
                    && let Some((said, blocks)) = flight.said
                    && rows.iter().any(|taken| taken.contains(&said))
                {
                    flight.joined = Some(blocks);
                }
            }
            // The turn's end says how the turn went.
            Row::CompactionFailed { .. } => {}
        }
    }

    /// What `recorded` draws, with what the transcript has been handed.
    fn row_pieces(&self, recorded: &Recorded) -> Vec<Drawn> {
        draw_row(recorded, &self.stored())
    }

    /// Whether the parts of the message `recorded` records were drawn.
    fn was_previewed(&self, recorded: &Recorded) -> bool {
        matches!(&recorded.preview, Some(Preview::Message(message))
            if self.live.previewed.contains(message))
    }

    /// A reply's row. Its parts drew it: what the row adds is the reply's record, a reply with
    /// nothing in it, and what stopped it, said once its round is answered.
    fn reply_row(&mut self, recorded: &Recorded) {
        if let Some(flight) = self.live.flight.as_mut() {
            flight.cut = matches!(&recorded.row, Row::Message { reply: Some(reply), .. }
                if reply.cut == Some(meka_base::conversation::ReplyCut::Interrupted));
        }
        if !self.was_previewed(recorded) {
            self.place_whole(recorded);
            return;
        }
        for piece in self.row_pieces(recorded) {
            match piece {
                Drawn::Item(item @ Item::Notice { .. }) => {
                    self.close_streams();
                    self.push_left_to_replay(item);
                }
                piece @ Drawn::Stopped(_) => {
                    self.live.stop.say(piece);
                }
                _ => {}
            }
        }
    }

    /// A row of the person's side: the turn's opening, a round's results, a nudge, or what arrived
    /// while a request was cut, each drawn where it lands.
    fn person_row(&mut self, recorded: &Recorded, message: &Message) {
        let Some(flight) = self
            .live
            .flight
            .as_mut()
            .filter(|flight| !flight.compaction)
        else {
            self.place_whole(recorded);
            return;
        };
        let opening = flight.said.is_none();
        let joined = flight.joined.take();
        let cut = std::mem::take(&mut flight.cut);
        flight.said = Some((recorded.position, message.content.len()));
        // A join rewrites the row it took back with what joined it behind: the rest is drawn.
        let rest;
        let (recorded, message) = match joined {
            Some(drawn) => {
                let message = Message {
                    role: message.role,
                    content: message.content.get(drawn..).unwrap_or_default().to_vec(),
                    provider_fields: None,
                };
                rest = Recorded {
                    row: Row::Message {
                        body: Arc::new(message),
                        reply: None,
                    },
                    preview: None,
                    ..recorded.clone()
                };
                match &rest.row {
                    Row::Message { body, .. } => (&rest, body.as_ref()),
                    _ => return,
                }
            }
            None => (recorded, message),
        };
        if opening && joined.is_none() {
            self.open_turn();
            self.opening_row(recorded, message);
        } else {
            self.later_row(recorded, message, cut || joined.is_some());
        }
    }

    /// How late each fire among `content` ran, by the fire told for it: the oldest told of its
    /// schedule that no row has carried.
    fn lateness(&mut self, content: &[ContentBlock]) -> Vec<Option<FireLateness>> {
        content
            .iter()
            .map(|block| {
                let ContentBlock::Scheduled { schedule_id, .. } = block else {
                    return None;
                };
                let told = self
                    .live
                    .fires
                    .iter()
                    .enumerate()
                    .filter(|(_, item)| {
                        matches!(&item.origin, InboxOrigin::Fire(fire) if fire.schedule_id == *schedule_id)
                    })
                    .min_by_key(|(_, item)| item.created_at)
                    .map(|(index, _)| index)?;
                let item = self.live.fires.remove(told);
                match &item.origin {
                    InboxOrigin::Fire(fire) => FireLateness::of(fire),
                    InboxOrigin::Sent { .. } => None,
                }
            })
            .collect()
    }

    /// What each block of `content` draws, in order, by the one rule a block is drawn by.
    fn block_pieces(&mut self, recorded: &Recorded, content: &[ContentBlock]) -> Vec<Vec<Drawn>> {
        let lateness = self.lateness(content);
        let stored = self.stored();
        let blocks = Blocks::of(recorded, &stored);
        content
            .iter()
            .zip(lateness)
            .map(|(block, late)| {
                let mut drawn = Vec::new();
                blocks.draw(block, late, &mut drawn);
                drawn
            })
            .collect()
    }

    /// The turn's opening row: the person's words and pictures were drawn when they were sent,
    /// unless the session is only watched; what the message says ahead of them stands ahead of
    /// them.
    fn opening_row(&mut self, recorded: &Recorded, message: &Message) {
        let content = drawn_content(message);
        let invoked = content
            .iter()
            .any(|block| matches!(block, ContentBlock::Invocation { .. }));
        // The pictures the composer drew of the images an invocation took, handed in for the
        // blocks that hold them, in the order sent.
        let mut offered = std::mem::take(&mut self.offered_pictures).into_iter();
        if invoked {
            for block in content.iter() {
                if let ContentBlock::Image {
                    source: meka_base::image::ImageSource::Blob { hash, .. },
                } = block
                    && let Some(picture) = offered.next()
                {
                    self.pictures.insert(hash.clone(), picture);
                }
            }
        }
        let sent_at = content.iter().position(|block| {
            matches!(
                block,
                ContentBlock::Text { .. } | ContentBlock::Image { .. }
            )
        });
        let pieces = self.block_pieces(recorded, &content);
        let mut ahead = self.opening_at.take();
        for (position, (block, drawn)) in content.iter().zip(pieces).enumerate() {
            let items: Vec<Item> = match block {
                ContentBlock::Scheduled { .. } | ContentBlock::BackgroundReport { .. } => {
                    items_of(drawn)
                }
                ContentBlock::Image { .. } if invoked => items_of(drawn),
                // A command line is not echoed when it is typed: what it invoked is said, with
                // the words typed with it under it.
                ContentBlock::Invocation { .. } => {
                    let mut items = items_of(drawn).into_iter();
                    if let Some(direction) = items.next() {
                        self.close_streams();
                        self.push_left_to_replay(direction);
                    }
                    items.collect()
                }
                ContentBlock::Inbox { .. } => match self.inbox_prompt(block) {
                    Some(item) => vec![item],
                    None => continue,
                },
                // Sent from elsewhere to a session that is only watched, and drawn here as a
                // replay of the log draws them.
                _ if self.watched => items_of(drawn),
                // Drawn when they were sent.
                _ => continue,
            };
            for item in items {
                self.place_in_opening(item, position, sent_at, &mut ahead);
            }
        }
    }

    /// A row of the person's side after the opening: what a round's boundary, a nudge or an
    /// interrupt brought in, a report, a message and a fire, and what stopped the reply its results
    /// answer. What an interrupt brought in, `interrupted`, an item among it, holds a place for the
    /// advisory the engine tells behind it, as a checklist nudge does for its stage direction.
    fn later_row(&mut self, recorded: &Recorded, message: &Message, interrupted: bool) {
        let content = drawn_content(message);
        let brought_an_item = content.iter().any(|block| {
            matches!(
                block,
                ContentBlock::Inbox { .. } | ContentBlock::Scheduled { .. }
            )
        });
        let holder = if meka_host::render::nudge_direction(message).is_some() {
            Some(Holder::Nudge)
        } else if interrupted && brought_an_item {
            Some(Holder::Arrivals)
        } else {
            None
        };
        if let Some(holder) = holder {
            self.close_streams();
            self.live.place = Some((self.tail.len(), holder));
        }
        let previewed = self.was_previewed(recorded);
        let pieces = self.block_pieces(recorded, &content);
        for (block, drawn) in content.iter().zip(pieces) {
            match block {
                ContentBlock::ToolResult { .. } if !previewed => {
                    for piece in drawn {
                        self.settle_live_result(piece);
                    }
                }
                ContentBlock::Inbox { .. } => {
                    if let Some(item) = self.inbox_prompt(block) {
                        self.close_streams();
                        self.push(item);
                    }
                }
                ContentBlock::Scheduled { .. } | ContentBlock::BackgroundReport { .. } => {
                    for item in items_of(drawn) {
                        self.close_streams();
                        self.push_left_to_replay(item);
                    }
                }
                _ => {}
            }
        }
        let reply = match &recorded.row {
            Row::Message { reply, .. } => reply.as_ref(),
            _ => None,
        };
        if let Some(direction) = self.live.stop.say(stop_piece(message, reply)) {
            self.close_streams();
            self.push_left_to_replay(Item::note(direction));
        }
    }

    /// Settle a result no part drew on the call it answers.
    fn settle_live_result(&mut self, piece: Drawn) {
        let Drawn::Result {
            call,
            text,
            images,
            is_error,
            display,
        } = piece
        else {
            return;
        };
        if let Some(index) = self.tool_index(&call) {
            if let Some(entry) = self.tail.get_mut(index)
                && matches!(entry.item, Item::ToolCall { result: None, .. })
            {
                settle_call(&mut entry.item, text, images, is_error, display.as_ref());
            }
            self.touch(index);
        }
    }

    /// A row drawn whole, its parts unseen: written between turns, or before the observer came.
    fn place_whole(&mut self, recorded: &Recorded) {
        for piece in self.row_pieces(recorded) {
            match piece {
                Drawn::Item(item @ Item::Notice { .. }) => {
                    self.close_streams();
                    self.push_left_to_replay(item);
                }
                Drawn::Item(item) => {
                    self.close_streams();
                    self.push(item);
                }
                piece @ Drawn::Result { .. } => self.settle_live_result(piece),
                piece @ (Drawn::Stopped(_) | Drawn::RoundAnswered) => {
                    if let Some(direction) = self.live.stop.say(piece) {
                        self.close_streams();
                        self.push_left_to_replay(Item::note(direction));
                    }
                }
                // A row's list is the agent's to announce, as it is live.
                Drawn::Checklist(_) | Drawn::Compaction { .. } => {}
            }
        }
    }

    /// A compaction's row: a compaction ahead of the turn's opening stands ahead of the prompts the
    /// turn opens with, as the log writes the two.
    fn compaction_row(&mut self, recorded: &Recorded) {
        self.close_streams();
        let mut entries = Vec::new();
        for piece in self.row_pieces(recorded) {
            if let Drawn::Compaction { head, contents } = piece {
                let head = self.entry(head);
                let id = head.id;
                entries.push(head);
                for item in contents {
                    let mut entry = self.entry(item);
                    entry.compaction = Some(id);
                    entries.push(entry);
                }
            }
        }
        self.place_compaction(entries);
    }

    /// A notice, drawn where it lands; one told behind the row it stands ahead of goes to the place
    /// that row holds.
    fn notice(&mut self, notice: &Notice) {
        self.close_streams();
        let item = Item::Notice {
            level: notice.level,
            text: notice.text.clone(),
        };
        let place = self
            .live
            .place
            .take_if(|(_, holder)| holder.takes(&notice.kind));
        match place {
            Some((at, holder)) => {
                let mut entry = self.entry(item);
                // A nudge's direction stands for a nudge the log records; an advisory said while
                // a turn runs is the turn's.
                entry.left_to_replay = holder == Holder::Nudge
                    || self.turn_started.is_some()
                    || self.pending_turn_end.is_some();
                self.insert_entries(at, vec![entry]);
                self.flush_turn_end();
            }
            None => {
                self.push(item);
            }
        }
    }

    /// An inbox item as it is now: its prompt marked read or let go, and what the screen's loop
    /// says of one given up on or put off, after the turn's end when the turn in flight did it.
    fn inbox(&mut self, change: &InboxChange) {
        let item = &change.item;
        if let Some(replaced) = change.replaces {
            self.live.fires.retain(|told| told.id != replaced);
        }
        self.live.fires.retain(|told| told.id != item.id);
        let state = item.state();
        if matches!(item.origin, InboxOrigin::Fire(_))
            && matches!(state, InboxState::Pending | InboxState::Appended)
        {
            self.live.fires.push(item.clone());
        }
        let in_turn = self
            .live
            .flight
            .as_ref()
            .is_some_and(|flight| !flight.compaction);
        match state {
            InboxState::Delivered => self.mark_delivered(&[item.id]),
            InboxState::Withdrawn => {
                self.mark_withdrawn(&[item.id]);
                if change.withdrawal == Some(Withdrawal::GivenUp) {
                    if in_turn {
                        self.live.given_up.push(item.clone());
                    } else {
                        self.refused(change);
                        self.push(given_up(item));
                    }
                }
            }
            InboxState::Pending if change.is_put_off() => {
                if in_turn {
                    self.live.put_off.push(item.clone());
                } else {
                    self.refused(change);
                    self.defer_outside_a_turn(item);
                }
            }
            // Left by someone else for a session that is only watched: the screen that leaves
            // words draws them as it does, and nothing drew these.
            InboxState::Pending if self.watched => self.show_waiting(item),
            InboxState::Pending | InboxState::Appended => {}
        }
    }

    /// The failure a change outside a turn was made for, said once for the run of changes it
    /// made, as the screen's loop says a refused opening.
    fn refused(&mut self, change: &InboxChange) {
        let Some(failure) = change.failure.as_ref().map(ToString::to_string) else {
            return;
        };
        if self
            .live
            .refused
            .as_ref()
            .is_some_and(|refused| refused.failure == failure)
        {
            return;
        }
        self.push(Item::Error(failure.clone()));
        self.live.refused = Some(Refused {
            failure,
            deferred: None,
        });
    }

    /// Say when `item`, put off outside a turn, is tried again: one notice for the run, said again
    /// with each item it adds.
    fn defer_outside_a_turn(&mut self, item: &InboxItem) {
        let (Some(not_before), Some(refused)) = (item.not_before, self.live.refused.as_mut())
        else {
            return;
        };
        let (said, items) = refused.deferred.take().unzip();
        let mut items = items.unwrap_or_default();
        items.push(item.clone());
        if let Some(index) = said.and_then(|id| self.tail.iter().position(|entry| entry.id == id)) {
            self.remove_entry(index);
        }
        let id = self.push(Item::note(meka_host::render::deferral_notice(
            &items, not_before,
        )));
        if let Some(refused) = self.live.refused.as_mut() {
            refused.deferred = Some((id, items));
        }
    }
}

/// The record of a turn in flight, as its opening tells it: its end is the stream's to tell.
pub(crate) fn turn_in_flight(opening: &TurnOpening) -> TurnRecord {
    TurnRecord {
        id: opening.turn_id,
        source: opening.source,
        started_at: opening.started_at.to_rfc3339(),
        permission: opening.permission,
        ended_at: None,
        status: None,
        stop_reason: None,
        error: None,
        reason: None,
        profile: None,
        usage: TurnUsage::default(),
    }
}

/// The items among a block's pieces.
fn items_of(drawn: Vec<Drawn>) -> Vec<Item> {
    drawn
        .into_iter()
        .filter_map(|piece| match piece {
            Drawn::Item(item) => Some(item),
            _ => None,
        })
        .collect()
}

/// What the screen's loop says of `item`, given up on.
fn given_up(item: &InboxItem) -> Item {
    Item::Notice {
        level: NoticeLevel::Warn,
        text: meka_host::render::give_up_notice(item, item.failure.as_deref().unwrap_or_default()),
    }
}

#[cfg(test)]
mod tests;
