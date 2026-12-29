//! The transcript drawn from the runtime's rows: one translator from a recorded row to what the
//! screen draws, the same for a row read back from history as for one a turn has just written, and
//! the pages of history the window holds, drawn through it.

use std::{borrow::Cow, collections::HashMap};

use meka_base::{
    checklist::ChecklistItem,
    conversation::{
        CompactionRecord, ContentBlock, Message, ReplyRecord, ResultDisplay, Role, Stop,
    },
    image::ImageSource,
    ports::{FireLateness, NoticeLevel},
    task::BackgroundTask,
    text::sanitize_stream_text,
    turn::TurnRecord,
};
use meka_host::{render::tui::Picture, rewound_note};
use meka_runtime::{
    event::{Recorded, Row},
    history::HistoryPage,
};
use uuid::Uuid;

use super::{
    Entry, HISTORY_WINDOW_ROWS, Item, NO_ANSWER, Page, PageResult, RanUnder, ToolState, Transcript,
    compaction_steps, result_text, settle_call,
};

/// What a row is drawn with that the row does not hold, handed in beside it.
pub(crate) struct Stored<'a> {
    /// The session's recorded turns, by id: the level a prompt was said under.
    pub(crate) turns: &'a HashMap<Uuid, TurnRecord>,
    /// The session's task rows, which a report names by id: which tasks reported, and how they
    /// ended.
    pub(crate) tasks: &'a [BackgroundTask],
    /// The pictures of the images the row holds, by the hash they rest under.
    pub(crate) pictures: &'a HashMap<String, Picture>,
}

/// One piece of what a row draws. Where it goes and the id it takes are the caller's: a piece that
/// settles or stands in for what an earlier row drew says what it settles.
#[derive(Debug, Clone)]
pub(crate) enum Drawn {
    /// An item of its own.
    Item(Item),
    /// A compaction's row, and the items that are its contents: its checkpoint's steps, then its
    /// summary.
    Compaction { head: Item, contents: Vec<Item> },
    /// The result of the call `call`, which an earlier row drew.
    Result {
        call: String,
        text: String,
        images: usize,
        is_error: bool,
        display: Option<ResultDisplay>,
    },
    /// The checklist a batch of calls left: drawn after the batch's results, in place of a list
    /// drawn just before it, and only when it differs from the list drawn last, as the dispatcher
    /// announces only a change.
    Checklist(Vec<ChecklistItem>),
    /// What stopped a reply, said once the results that answer its calls are drawn: some for a
    /// reply that made calls and stopped for a reason that is not a round's, none for any other
    /// message that holds no results, which leaves an earlier reply's unsaid.
    Stopped(Option<String>),
    /// The results of a round end here, where what stopped the reply that asked for them is said.
    RoundAnswered,
}

/// What `recorded` draws, as the live screen drew it: what each side said, the calls the model
/// made and their results, the stage directions the live run showed, and a row for each compaction
/// and rewind. What a row does not hold is read from `stored` alone, so a row read back from
/// history and the same row just written draw the same.
pub(crate) fn draw_row(recorded: &Recorded, stored: &Stored<'_>) -> Vec<Drawn> {
    let (message, reply) = match &recorded.row {
        Row::Message { body, reply } => (body, reply),
        Row::Compaction { record, .. } => return vec![compaction(record)],
        // The live screen drew nothing for a compaction that failed; the turn's end says how the
        // turn went.
        Row::CompactionFailed { .. } => return Vec::new(),
        Row::Rewind { turns, .. } => return vec![Drawn::Item(Item::note(rewound_note(*turns)))],
        // The live run said nothing of a prompt it took back to join a message to it.
        Row::Join { .. } => return Vec::new(),
    };
    let mut drawn = Vec::new();
    if let Some(note) = meka_host::render::nudge_direction(message) {
        drawn.push(Drawn::Item(Item::note(note)));
    }
    let blocks = Blocks::of(recorded, stored);
    // What the provider said about a stop that left the reply unfinished, which says why a reply
    // that answered nothing did.
    let explanation = reply
        .as_ref()
        .and_then(|reply| reply.stop.as_ref())
        .and_then(Stop::said_explanation);
    // Said of a reply that ended answering nothing with no word of why, as the live screen says
    // it; one cut short did not end, and its turn's row says what cut it.
    let no_answer = message.holds_no_answer() && !blocks.cut && explanation.is_none();
    let mut checklist = None;
    for block in drawn_content(message).iter() {
        match block {
            ContentBlock::ToolResult { display, .. } => {
                if let Some(items) = display
                    .as_ref()
                    .and_then(|display| display.checklist.clone())
                {
                    checklist = Some(items);
                }
            }
            _ => drawn.extend(checklist.take().map(Drawn::Checklist)),
        }
        blocks.draw(block, None, &mut drawn);
    }
    drawn.extend(checklist.take().map(Drawn::Checklist));
    if let Some(explanation) = explanation {
        drawn.push(Drawn::Item(Item::Notice {
            level: NoticeLevel::Warn,
            text: meka_host::render::explanation_line(explanation),
        }));
    }
    if no_answer {
        drawn.push(Drawn::Item(Item::note(NO_ANSWER)));
    }
    drawn.push(stop_piece(message, reply.as_ref()));
    drawn
}

/// What `message`, recorded with `reply`, says of what stopped a reply: a row of results answers
/// the round, and any other row holds its reply's stop, which only a reply that made calls and
/// stopped for a reason that is not a round's has. Said after the round's results, as the live
/// screen said it, and not at all when no round ran.
pub(super) fn stop_piece(message: &Message, reply: Option<&ReplyRecord>) -> Drawn {
    if message.carries_tool_results() {
        return Drawn::RoundAnswered;
    }
    Drawn::Stopped(
        reply
            .filter(|_| {
                message
                    .content
                    .iter()
                    .any(|block| matches!(block, ContentBlock::ToolUse { .. }))
            })
            .and_then(|reply| reply.stop.as_ref())
            .and_then(|stop| meka_host::render::reply_stop_direction(stop.reason)),
    )
}

/// The blocks of `message` as a row draws them: a person's words with what an editor attached
/// among them named in place, a reply's text as one.
pub(super) fn drawn_content(message: &Message) -> Cow<'_, [ContentBlock]> {
    if message.role == Role::User
        && message
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::Resource { .. }))
    {
        Cow::Owned(meka_base::conversation::mentions_inline(&message.content))
    } else {
        message.shown_content()
    }
}

/// How the blocks of one message row are drawn: who said them, the level a prompt among them was
/// said under, whether the reply was cut before it ended, and what the row does not hold. The one
/// rule a block is drawn by, for a row read back and for one a turn has just written.
pub(super) struct Blocks<'a> {
    role: Role,
    ran_under: RanUnder,
    /// A reply cut before it ended, whose calls never ran.
    pub(super) cut: bool,
    stored: &'a Stored<'a>,
}

impl<'a> Blocks<'a> {
    /// How the blocks of `recorded`, a message's row, are drawn with `stored`.
    pub(super) fn of(recorded: &Recorded, stored: &'a Stored<'a>) -> Self {
        let (role, cut) = match &recorded.row {
            Row::Message { body, reply } => (
                body.role,
                reply.as_ref().is_some_and(|reply| reply.cut.is_some()),
            ),
            _ => (Role::User, false),
        };
        Self {
            role,
            ran_under: ran_under(recorded.turn_id, stored.turns),
            cut,
            stored,
        }
    }

    /// Push what `block` draws onto `drawn`: a fire said with how late it ran when `late` says so,
    /// which only the live screen knows.
    pub(super) fn draw(
        &self,
        block: &ContentBlock,
        late: Option<FireLateness>,
        drawn: &mut Vec<Drawn>,
    ) {
        let ran_under = self.ran_under;
        match block {
            ContentBlock::Text { text, .. } => {
                if text.trim().is_empty() {
                    return;
                }
                drawn.push(Drawn::Item(match self.role {
                    Role::Assistant => Item::Text {
                        text: sanitize_stream_text(text),
                        streaming: false,
                    },
                    Role::User => Item::Prompt {
                        text: text.trim().to_string(),
                        class: None,
                        inbox_id: None,
                        delivered: true,
                        ran_under,
                    },
                }));
            }
            // The model's words in the field its provider keeps for declining, drawn as its words.
            ContentBlock::Refusal { text, .. } => drawn.push(Drawn::Item(Item::Text {
                text: sanitize_stream_text(text),
                streaming: false,
            })),
            // Nothing a reader can draw: kept for the record.
            ContentBlock::Unrecognized { .. } => {}
            // The person's words, labeled as the live screen labeled them.
            ContentBlock::Inbox {
                item_id,
                class,
                body,
                ..
            } => drawn.push(Drawn::Item(Item::Prompt {
                text: body.trim().to_string(),
                class: *class,
                inbox_id: *item_id,
                delivered: true,
                ran_under,
            })),
            // What was invoked, said as the live screen said it, then the words typed with it as
            // the person's.
            ContentBlock::Invocation {
                kind,
                name,
                directive,
                ..
            } => {
                drawn.push(Drawn::Item(Item::note(kind.direction(name))));
                if !meka_base::text::is_blank(directive) {
                    drawn.push(Drawn::Item(Item::Prompt {
                        text: directive.trim().to_string(),
                        class: None,
                        inbox_id: None,
                        delivered: true,
                        ran_under,
                    }));
                }
            }
            // Folded into the words around it by `conversation::mentions_inline`.
            ContentBlock::Resource { .. } => {}
            // Meka's words: the stage direction the live screen said. How late a fire ran is not
            // the row's: the live screen says it from the fire's item.
            ContentBlock::Scheduled {
                schedule_id,
                prompt,
                ..
            } => drawn.push(Drawn::Item(Item::note(meka_host::render::fire_direction(
                schedule_id,
                prompt,
                late,
            )))),
            ContentBlock::BackgroundReport { task_ids, .. } => drawn.push(Drawn::Item(Item::note(
                meka_runtime::tree::replayed_report_direction(self.stored.tasks, task_ids),
            ))),
            // Meka's own words for the turn or the model; what was typed is drawn instead.
            ContentBlock::TurnContext { .. }
            | ContentBlock::Nudge { .. }
            | ContentBlock::HarnessNote { .. }
            | ContentBlock::Summary { .. } => {}
            ContentBlock::Image { source } => {
                drawn.push(Drawn::Item(Item::Image(picture_of(
                    source,
                    self.stored.pictures,
                ))));
            }
            // A block with no words is none: the live run let its counter go as it ended.
            ContentBlock::Thinking { parts, .. } => {
                let thinking = meka_base::conversation::reasoning_text(parts);
                if !thinking.trim().is_empty() {
                    drawn.push(Drawn::Item(Item::Thinking {
                        text: sanitize_stream_text(&thinking),
                        estimate: None,
                        ended: true,
                    }));
                }
            }
            ContentBlock::RedactedThinking { .. } => drawn.push(Drawn::Item(Item::Thinking {
                text: meka_base::conversation::REDACTED_THINKING.to_string(),
                estimate: None,
                ended: true,
            })),
            // A call of a reply cut before it ended never ran, and the live screen took it out
            // when its turn ended.
            ContentBlock::ToolUse { .. } if self.cut => {}
            ContentBlock::ToolUse {
                id, name, input, ..
            } => drawn.push(Drawn::Item(Item::ToolCall {
                id: id.clone(),
                name: name.clone(),
                input: Some(input.clone()),
                summary: None,
                // Done without an error until its result says otherwise; one no result answers
                // when its turn ends never ran, and goes then.
                state: ToolState::Done { is_error: false },
                output: String::new(),
                result: None,
                result_images: 0,
                activity: String::new(),
                progress: None,
                change: None,
                exit_code: None,
            })),
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
                display,
            } => {
                let (text, images) = result_text(content);
                drawn.push(Drawn::Result {
                    call: tool_use_id.clone(),
                    text,
                    images,
                    is_error: *is_error,
                    display: display.clone(),
                });
            }
        }
    }
}

/// What stopped the last reply that made calls, carried through a turn's run from the reply's row
/// to the row that answers its calls, where it is said: the one rule both halves say a reply's
/// stop by.
#[derive(Debug, Default)]
pub(super) struct ReplyStop(Option<String>);

impl ReplyStop {
    /// What to say now that `piece`, a row's [`Drawn::Stopped`] or [`Drawn::RoundAnswered`], is
    /// drawn: a reply's stop is held and says nothing yet; a round answered says the stop held,
    /// once. Any other piece says nothing.
    pub(super) fn say(&mut self, piece: Drawn) -> Option<String> {
        match piece {
            Drawn::Stopped(direction) => {
                self.0 = direction;
                None
            }
            Drawn::RoundAnswered => self.0.take(),
            _ => None,
        }
    }
}

/// A compaction's row, and what it did: the checkpoint's steps, as a turn's are drawn, then its
/// summary unless that is blank.
fn compaction(record: &CompactionRecord) -> Drawn {
    let mut contents = compaction_steps(record);
    let summary = record.written_summary.trim();
    if !summary.is_empty() {
        contents.push(Item::CompactionSummary {
            text: summary.to_string(),
        });
    }
    Drawn::Compaction {
        head: Item::Compaction {
            headline: record.headline().to_string(),
            departures: record
                .departures()
                .into_iter()
                .map(str::to_string)
                .collect(),
        },
        contents,
    }
}

/// What a prompt said in `turn` ran under: the level its turn recorded.
fn ran_under(turn: Option<Uuid>, turns: &HashMap<Uuid, TurnRecord>) -> RanUnder {
    turn.and_then(|turn| turns.get(&turn))
        .map_or(RanUnder::Unrecorded, |record| {
            RanUnder::Level(record.permission)
        })
}

/// The picture of `source`: decoded from its bytes when they are in the row, else the one read for
/// the hash it rests under, or its label when none was.
fn picture_of(source: &ImageSource, pictures: &HashMap<String, Picture>) -> Picture {
    match source {
        ImageSource::Blob { hash, .. } => {
            pictures.get(hash).cloned().unwrap_or_else(Picture::unread)
        }
        ImageSource::Base64 { .. } => Picture::from_source(source),
    }
}

/// The turn whose run of rows `recorded` is drawn in: the one that wrote it. A turn's run ends,
/// and the row that closes it is drawn, where the next row was written by another. A copy a
/// compaction kept that stands alone was written by the compacting turn, so it neither ends that
/// turn's run nor closes the turn it copies; what a row is drawn as, such as the level its prompt
/// ran under, reads the turn that said it. Every reader of a row's run asks here.
fn written_in(recorded: &Recorded) -> Option<Uuid> {
    recorded.written_in
}

/// The positions a page of history spans, or `None` for an empty one.
fn history_span(page: &HistoryPage) -> Option<(i64, i64)> {
    Some((
        page.entries.first()?.position.0,
        page.entries.last()?.position.0,
    ))
}

/// The runs of a page's first and last entries, `None` for an entry written between turns.
fn history_edge_turns(page: &HistoryPage) -> (Option<Uuid>, Option<Uuid>) {
    (
        page.entries.first().and_then(written_in),
        page.entries.last().and_then(written_in),
    )
}

impl Transcript {
    /// What a row is drawn with that it does not hold: the turns, the tasks and the pictures the
    /// transcript has been handed.
    pub(super) fn stored(&self) -> Stored<'_> {
        Stored {
            turns: &self.turn_records,
            tasks: &self.background_tasks,
            pictures: &self.pictures,
        }
    }

    /// A page of history read upward from the window's floor (or from the opening row into an
    /// empty window), put above what the window holds. What a rewind took and what a turn took
    /// back to join are not in it.
    pub(crate) fn load_history_above(&mut self, page: HistoryPage) {
        self.more_above = page.more;
        let Some((first_row, last_row)) = history_span(&page) else {
            self.put_held_checklist();
            return;
        };
        // The first page after a reset is the newest, so its last turn ends with the log.
        let closes_log = self.pages.is_empty() && self.window.is_empty();
        // History leaves some rows out, and the row the screen opened at can be one: the opening
        // is the newest entry at or below it, which a page read down to the opening ends on.
        if closes_log {
            self.log_end = Some(last_row);
        }
        let (mut entries, mut ends_with_turn_end, last_turn_start, owed) =
            self.history_entries(&page.entries, false, closes_log);
        self.take_owed_results(&mut entries);
        let (first_turn, last_turn) = history_edge_turns(&page);
        // The page's last turn ended in the window below when another turn's rows, or the log's
        // end, are there: each of its calls here that nothing there answered never ran, as
        // `history_entries` takes out of a turn that ends inside the page.
        if let Some(turn) = last_turn
            && !self.pages.is_empty()
            && (self.attached || self.pages.iter().any(|page| page.last_turn != Some(turn)))
        {
            self.take_out_unrun_calls(&mut entries, last_turn_start, turn);
        }
        // The join with the page below: a turn that ends where the next page begins closes here,
        // unless that page already opens with the row.
        if let Some(below) = self.pages.front()
            && !below.starts_with_turn_end
            && let Some(ended) = last_turn
            && below.first_turn != Some(ended)
        {
            let closing = self.turn_end_entries(ended);
            ends_with_turn_end |= !closing.is_empty();
            entries.extend(closing);
        }
        self.pages.push_front(Page {
            first_row,
            last_row,
            entries: entries.len(),
            first_turn,
            last_turn,
            last_turn_start,
            starts_with_turn_end: false,
            ends_with_turn_end,
            owed,
        });
        entries.append(&mut self.window);
        self.window = entries;
        while self.rows_held() > HISTORY_WINDOW_ROWS && self.pages.len() > 1 {
            if let Some(dropped) = self.pages.pop_back() {
                let keep = self.window.len().saturating_sub(dropped.entries);
                // The newest page goes first, so the first list found is the last drawn.
                if self.below_checklist.is_none() {
                    self.below_checklist = self
                        .window
                        .get(keep..)
                        .unwrap_or_default()
                        .iter()
                        .rev()
                        .find_map(|entry| match &entry.item {
                            Item::Checklist { items } => Some(items.clone()),
                            _ => None,
                        });
                }
                self.window.truncate(keep);
                self.attached = false;
            }
        }
        self.settle_banner();
        self.revision += 1;
        self.put_held_checklist();
    }

    /// A page of history read downward from the window's ceiling, put below what the window holds.
    /// History read down from a position runs on past the row the screen opened at, and what lies
    /// past it is the tail's, so the page ends there; the window reattaches to the tail once it
    /// reaches it.
    pub(crate) fn load_history_below(&mut self, mut page: HistoryPage) {
        let read = page.entries.len();
        match self.log_end {
            Some(end) => page.entries.retain(|entry| entry.position.0 <= end),
            None => page.entries.clear(),
        }
        let reaches_the_opening = page.entries.len() < read
            || page.entries.last().map(|entry| entry.position.0) == self.log_end;
        let more = page.more && !reaches_the_opening;
        let Some((first_row, last_row)) = history_span(&page) else {
            self.attached = true;
            self.below_checklist = None;
            return;
        };
        let (mut entries, ends_with_turn_end, last_turn_start, owed) =
            self.history_entries(&page.entries, true, !more);
        let (first_turn, last_turn) = history_edge_turns(&page);
        // The window's last turn ends in this page when another turn's rows, or the log's end, are
        // here: each of its calls above that nothing answered never ran, as `history_entries`
        // takes out of a turn that ends inside the page.
        if let Some(above) = self.pages.back()
            && let Some(turn) = above.last_turn
            && (first_turn != Some(turn) || last_turn != Some(turn) || !more)
        {
            let from = self.window.len().saturating_sub(above.entries) + above.last_turn_start;
            let mut window = std::mem::take(&mut self.window);
            let held = window.len();
            self.take_out_unrun_calls(&mut window, from, turn);
            let removed = held.saturating_sub(window.len());
            self.window = window;
            if let Some(above) = self.pages.back_mut() {
                above.entries = above.entries.saturating_sub(removed);
            }
        }
        // The join with the page above: the turn its last row belongs to ends here when this page
        // opens another, unless that page already closes it.
        let mut closed = 0;
        if let Some(above) = self.pages.back()
            && !above.ends_with_turn_end
            && let Some(ended) = above.last_turn
            && first_turn != Some(ended)
        {
            let closing = self.turn_end_entries(ended);
            closed = closing.len();
            entries.splice(0..0, closing);
        }
        let starts_with_turn_end = closed > 0;
        self.pages.push_back(Page {
            first_row,
            last_row,
            entries: entries.len(),
            first_turn,
            last_turn,
            last_turn_start: last_turn_start + closed,
            starts_with_turn_end,
            ends_with_turn_end,
            owed,
        });
        self.window.extend(entries);
        if !more {
            self.attached = true;
            self.below_checklist = None;
        }
        while self.rows_held() > HISTORY_WINDOW_ROWS && self.pages.len() > 1 {
            if let Some(dropped) = self.pages.pop_front() {
                let gone: std::collections::HashSet<u64> = self
                    .window
                    .drain(..dropped.entries.min(self.window.len()))
                    .map(|entry| entry.id)
                    .collect();
                self.more_above = true;
                // A result a call on the page was given waits for the page to be read above again.
                for owed in self.pages.iter_mut().flat_map(|page| page.owed.iter_mut()) {
                    if owed.given_to.is_some_and(|entry| gone.contains(&entry)) {
                        owed.given_to = None;
                    }
                }
            }
        }
        self.settle_banner();
        self.revision += 1;
    }

    /// The entries a run of history's rows draws: each row's pieces from [`draw_row`], put in
    /// place. A turn's run ends where the next row names another turn or none, and the last run of
    /// the log ends with the log when `closes_log`: its calls no result answered never ran, and its
    /// closing row is drawn, unless the tail drew it, for a turn that went on there. A result whose
    /// call is not among the rows is handed back, for their page to keep for the older page the
    /// call is on, and is given to the call in the window when `window_holds_older` (a page read
    /// below it): a call precedes its result, so a page read above the window cannot owe one to
    /// it, and a repeated call id must not take a newer call's result. Besides the entries,
    /// whether they end on a turn's closing row, where the last run begins, and those results.
    fn history_entries(
        &mut self,
        rows: &[Recorded],
        window_holds_older: bool,
        closes_log: bool,
    ) -> (Vec<Entry>, bool, usize, Vec<PageResult>) {
        let mut out: Vec<Entry> = Vec::new();
        let mut owed = Vec::new();
        let mut shown_checklist: Option<Vec<ChecklistItem>> = None;
        let mut turn: Option<Uuid> = None;
        // Where the run being drawn begins in `out`.
        let mut turn_start = 0;
        // What stopped a reply that made calls, said once the results that answered them are.
        let mut stop = ReplyStop::default();
        for recorded in rows {
            let written = written_in(recorded);
            if written != turn {
                if let Some(ended) = turn {
                    self.take_out_unrun_calls(&mut out, turn_start, ended);
                    let closing = self.turn_end_entries(ended);
                    out.extend(closing);
                }
                stop = ReplyStop::default();
                turn_start = out.len();
            }
            turn = written;
            for piece in draw_row(recorded, &self.stored()) {
                match piece {
                    Drawn::Item(item) => {
                        let entry = self.entry(item);
                        out.push(entry);
                    }
                    Drawn::Compaction { head, contents } => {
                        let head = self.entry(head);
                        let id = head.id;
                        out.push(head);
                        for item in contents {
                            let mut entry = self.entry(item);
                            entry.compaction = Some(id);
                            out.push(entry);
                        }
                    }
                    Drawn::Result {
                        call,
                        text,
                        images,
                        is_error,
                        display,
                    } => owed.extend(self.settle_history_result(
                        &mut out,
                        window_holds_older,
                        PageResult {
                            call,
                            given_to: None,
                            text,
                            images,
                            is_error,
                            display,
                        },
                    )),
                    Drawn::Checklist(items) => {
                        self.draw_batch_checklist(&mut out, &mut Some(items), &mut shown_checklist);
                    }
                    piece @ (Drawn::Stopped(_) | Drawn::RoundAnswered) => {
                        if let Some(direction) = stop.say(piece) {
                            let entry = self.entry(Item::note(direction));
                            out.push(entry);
                        }
                    }
                }
            }
        }
        let mut ends_with_turn_end = false;
        if closes_log && let Some(ended) = turn {
            self.take_out_unrun_calls(&mut out, turn_start, ended);
            // A turn in flight at the log's end went on in the tail, which closed it.
            if !self.closed_on_tail.contains(&ended) {
                let closing = self.turn_end_entries(ended);
                ends_with_turn_end = !closing.is_empty();
                out.extend(closing);
            }
        }
        (out, ends_with_turn_end, turn_start, owed)
    }

    /// Give `result` to its call: the last call with its id among `out`, the page the result is
    /// on. Else the call is on an older page, and the result is handed back for its page to keep;
    /// when `window_holds_older`, the last call with its id in the window is given it now.
    fn settle_history_result(
        &mut self,
        out: &mut [Entry],
        window_holds_older: bool,
        mut result: PageResult,
    ) -> Option<PageResult> {
        let is_call =
            |entry: &Entry| matches!(&entry.item, Item::ToolCall { id, .. } if *id == result.call);
        if let Some(entry) = out.iter_mut().rev().find(|entry| is_call(entry)) {
            settle_call(
                &mut entry.item,
                result.text,
                result.images,
                result.is_error,
                result.display.as_ref(),
            );
            return None;
        }
        if window_holds_older && let Some(index) = self.window.iter().rposition(is_call) {
            self.revision += 1;
            let revision = self.revision;
            if let Some(entry) = self.window.get_mut(index) {
                settle_call(
                    &mut entry.item,
                    result.text.clone(),
                    result.images,
                    result.is_error,
                    result.display.as_ref(),
                );
                entry.revision = revision;
                result.given_to = Some(entry.id);
            }
        }
        Some(result)
    }
}

/// A runtime over a temporary installation whose `config.toml` is `config`, on `clock`, serving
/// `serves`, its sessions scripted by `providers` and given `tools`: what the tests of the stored
/// half and of the live half draw through. The directory holds the installation until it is
/// dropped.
#[cfg(test)]
pub(crate) async fn runtime_for_test(
    config: &str,
    clock: meka_base::clock::Clock,
    serves: meka_runtime::process::Serves,
    providers: Option<meka_provider::ProviderFactory>,
    tools: Vec<std::sync::Arc<dyn meka_tools::Tool>>,
) -> (tempfile::TempDir, meka_runtime::process::Runtime) {
    use meka_runtime::process::{Runtime, RuntimeSettings, RuntimeSetup};
    let root = tempfile::tempdir().expect("a temporary directory");
    let directory = root.path().join("config");
    let data = root.path().join("data");
    std::fs::create_dir_all(&directory).expect("the config directory");
    std::fs::create_dir_all(&data).expect("the data directory");
    std::fs::write(directory.join("config.toml"), config).expect("config.toml");
    let directories = meka_base::paths::Directories::new(Some(directory), Some(data));
    let config = meka_base::config::ResolvedConfig::resolve(
        meka_base::config::CliOverrides::default(),
        &meka_base::config::Environment::default(),
        &directories,
    );
    let runtime = Runtime::open(RuntimeSetup {
        config,
        clock,
        serves,
        settings: RuntimeSettings {
            idle_release: None,
            delete_when_idle: false,
            max_concurrent_turns: None,
            inbox_retry_ceiling: std::time::Duration::from_secs(60),
            reattach_grace: std::time::Duration::from_secs(30),
            shutdown_grace: std::time::Duration::from_secs(5),
            replay_events: 0,
            default_directory: None,
        },
        serving: None,
        item_error_text: None,
        item_reason_text: None,
        one_shot: false,
        mcp_without_servers: false,
        providers,
        tools,
    })
    .await
    .expect("the runtime opens")
    .runtime;
    (root, runtime)
}

#[cfg(test)]
mod tests;
