//! What the terminal UI knows: the transcript as a list of items, built from the agent's events
//! and the host's own actions, with the view state laid over it.
//!
//! An item is a fact and never changes meaning once added; the one exception is the item still
//! being streamed, which grows until its turn moves on. Whether a thinking block or a tool call is
//! expanded is view state, kept beside the item rather than in it, so the two global toggles and
//! a click share one place to read and write.

use chrono::{DateTime, Utc};
use meka_base::{
    checklist::ChecklistItem,
    config::{PromptPadding, TurnEndFact},
    conversation::{Change, ContentBlock, InboxClass, ResultDisplay, Role, ToolResultContent},
    frontend::{FrontendEvent, NoticeLevel},
    text::sanitize_stream_text,
    turn::{TurnRecord, TurnStatus},
};
use meka_store::LogRow;
use uuid::Uuid;

/// Bytes of a tool's output or result kept for display. Shell output can run to the 64 MiB bound
/// the tool itself imposes, and a transcript holding every byte of it would be as slow to draw as
/// it is pointless to read; the tail is what a person looks at.
const TOOL_TEXT_KEEP_BYTES: usize = 64 * 1024;

/// What the UI starts from, taken from the config once.
#[derive(Debug, Clone)]
pub(crate) struct Settings {
    pub(crate) show_session_id_on_create: bool,
    /// `[display].turn_end_summary`: the facts the row that closes a turn states, in order; empty
    /// for no row.
    pub(crate) turn_end_summary: Vec<TurnEndFact>,
    /// `[display].fold_steps`: whether a finished run of steps folds into one row.
    pub(crate) fold_steps: bool,
    /// `[display].expand_streaming_thinking`: whether a thinking block shows open while it
    /// streams, to fold once it ends.
    pub(crate) expand_streaming_thinking: bool,
    /// `[display].prompt_padding`: how much of their gray the composer and every sent prompt
    /// have above and below the words.
    pub(crate) prompt_padding: PromptPadding,
}

/// Where a tool call is in its life.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ToolState {
    /// The model is still writing the call's arguments.
    Composing,
    Running,
    Done {
        is_error: bool,
    },
}

/// One thing on the transcript.
#[derive(Debug, Clone, PartialEq)]
#[allow(
    clippy::large_enum_variant,
    reason = "a transcript holds thousands of items at most, and boxing the tool call would cost an allocation per call to save a few hundred bytes on the rest"
)]
pub(crate) enum Item {
    /// What the user sent. `class` is set when it went to the inbox during a turn, and
    /// `delivered` says whether the loop has read it yet; `ran_under` is what its bar shows.
    Prompt {
        text: String,
        class: Option<InboxClass>,
        inbox_id: Option<Uuid>,
        delivered: bool,
        ran_under: RanUnder,
    },
    /// The answer. While `streaming`, the tail after its last newline is still arriving.
    Text {
        text: String,
        streaming: bool,
    },
    /// Reasoning: the text when the provider shows it, the token estimate when it only counts.
    Thinking {
        text: String,
        estimate: Option<u64>,
        ended: bool,
    },
    ToolCall {
        id: String,
        name: String,
        input: Option<serde_json::Value>,
        summary: Option<String>,
        state: ToolState,
        /// What the tool has written so far, tail-capped.
        output: String,
        /// The result's text, tail-capped, once the call is done.
        result: Option<String>,
        /// Images the result carried, which the terminal cannot show.
        result_images: usize,
        /// A sub-agent's rolling record of its own calls, under the `agent_spawn` call it runs in.
        activity: String,
        /// An MCP server's progress line for the running call.
        progress: Option<String>,
        /// What the call changed in a file, a memory or a skill, when it reported a change;
        /// drawn in place of the result's text.
        change: Option<Change>,
        /// The code the program the call ran exited with, when it was not 0.
        exit_code: Option<i32>,
    },
    Checklist {
        items: Vec<ChecklistItem>,
    },
    /// A compaction: a boundary row that opens to what set it going and what differed from the
    /// ordinary case. The items after it whose [`Entry::compaction`] names it are its own (the
    /// checkpoint turn's steps, then the summary), shown only while it is open.
    Compaction {
        headline: String,
        departures: Vec<String>,
    },
    /// The summary a compaction replaced the conversation with, the last of its contents.
    CompactionSummary {
        text: String,
    },
    /// A line said beside the conversation: a warning in its color, or at `Info` a note in the
    /// dim register of an act of the agent, which is also what the host says of its own doings
    /// (a command's outcome, a stage direction, a compaction read back from the log).
    Notice {
        level: NoticeLevel,
        text: String,
    },
    /// A log line quieter than a warning, which only `-v` lets onto the screen: the module that
    /// wrote it and its message, drawn as written, since a log line is not said in the screen's
    /// voice.
    Log {
        target: String,
        message: String,
    },
    Error(String),
    /// What `!command` printed, escapes included.
    ShellOutput(String),
    SessionId {
        label: String,
        id: String,
    },
    /// The row that closes a turn: how it ended and the facts `[display].turn_end_summary` lists.
    TurnEnd(String),
    /// An input image, drawn as its picture.
    Image(crate::render::tui::Picture),
    /// What a session with nothing in its log opens on: the build, and what the agent carries
    /// for the whole session. The session's own facts are the status row's. Gone once the
    /// conversation starts; see [`Self::keeps_banner`].
    Banner {
        version: String,
        /// The commit the binary was built from, `-dirty` when the tree had uncommitted changes;
        /// `None` for a build outside a checkout.
        revision: Option<String>,
        /// Whether the binary is an unoptimized build.
        debug: bool,
        /// The MCP servers the configuration enables.
        mcp_servers: usize,
        skills: usize,
        /// The memories the session's opening view holds.
        memories: usize,
        /// The pieces of standing instructions in effect: each file read, or one for a flag or
        /// a variable; zero for none.
        instructions: usize,
    },
}

/// What the screen says of a reply that held nothing to read and no call, live and on a replay.
const NO_ANSWER: &str = "The model returned no answer";

impl Item {
    /// Whether the banner stays with this item beside it: a line said beside the conversation
    /// does not start one, where a prompt, an answer, a call or the session's own rows do.
    fn keeps_banner(&self) -> bool {
        matches!(
            self,
            Item::Banner { .. }
                | Item::Notice { .. }
                | Item::Log { .. }
                | Item::Error(_)
                | Item::Compaction { .. }
        )
    }

    /// A note in the dim register: what the host says of its own doings.
    pub(crate) fn note(text: impl Into<String>) -> Self {
        Item::Notice {
            level: NoticeLevel::Info,
            text: text.into(),
        }
    }

    /// The row a stopped turn leaves. An interrupt is the user's own act, not a fault, but it
    /// ends the turn short, and a dim note is missed where the warning color is not.
    pub(crate) fn interrupted() -> Self {
        Item::Notice {
            level: meka_base::frontend::NoticeLevel::Warn,
            text: "Interrupted".to_string(),
        }
    }
}

/// What a sent prompt ran under, which the bar down its left edge shows in color.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RanUnder {
    /// A turn at this permission level.
    Level(meka_base::permission::Permission),
    /// The shell, as a `!command` beside the session.
    Shell,
    /// A turn the log has no record of, as in a log written before turns were recorded.
    Unrecorded,
    /// A turn that has not opened yet: a prompt on its way, or one waiting to be delivered. The
    /// turn that takes it gives it the level it opened under.
    Pending,
}

/// An item with the state the view keeps about it.
#[derive(Debug, Clone)]
pub(crate) struct Entry {
    /// Stable for the life of the screen, however the list moves around it: what the viewport
    /// keys its cache and its anchor by.
    pub(crate) id: u64,
    pub(crate) item: Item,
    /// Whether a collapsible item shows its whole content. Meaningless for the rest.
    pub(crate) expanded: bool,
    /// Bumped on every change to the item or its expansion, so a cache of what it was drawn as
    /// knows when to redraw.
    pub(crate) revision: u64,
    /// The id of the compaction this item is part of the contents of, if it is.
    pub(crate) compaction: Option<u64>,
    /// Whether a reset lets the item go for what the replay of the log says in its place: a stage
    /// direction for something the log records, a nudge, a fire, a report or an invocation, which
    /// the replay draws in its own right, and anything said while a turn ran, whose place among
    /// the turn's rows the replay cannot give back.
    pub(crate) left_to_replay: bool,
}

impl Entry {
    /// Whether the item has a collapsed and an expanded form.
    pub(crate) fn is_collapsible(&self) -> bool {
        matches!(
            self.item,
            Item::Thinking { .. } | Item::ToolCall { .. } | Item::Compaction { .. }
        )
    }
}

/// Rows of the log held at once. A page beyond this from either end drops a page from the
/// other, so the view costs the same on a session of ten turns and one of ten thousand.
pub(crate) const HISTORY_WINDOW_ROWS: usize = 2000;
/// Rows one read of the log brings in.
pub(crate) const HISTORY_PAGE_ROWS: usize = 200;

/// One page of the log as the window holds it: the rows it covers, and how many entries they
/// became, so a page can be dropped whole.
#[derive(Debug, Clone, Copy)]
struct Page {
    first_row: i64,
    last_row: i64,
    entries: usize,
    /// The turns of the page's first and last rows, for the turn-end row a join between two pages
    /// owes when the turn changes there.
    first_turn: Option<Uuid>,
    last_turn: Option<Uuid>,
    /// Where among the page's entries its last turn begins, for the calls of that turn a later
    /// page shows ending to take out.
    last_turn_start: usize,
    /// Whether the page's entries open with the row closing the turn above it, or end with the
    /// row closing its own last turn: the join between two pages owes one such row, and whichever
    /// page loads second draws it unless the first already has.
    starts_with_turn_end: bool,
    ends_with_turn_end: bool,
}

/// A tool result a page held without its call, kept for the older page the call is on.
struct OrphanResult {
    text: String,
    images: usize,
    is_error: bool,
    display: Option<ResultDisplay>,
}

/// The transcript and its view state.
///
/// Two lists. The **window** is a contiguous run of the session's log, loaded in pages as the view
/// scrolls up and bounded by [`HISTORY_WINDOW_ROWS`]. The **tail** is this run: everything since
/// the row the screen opened at, always resident, the list every event lands in. The view draws
/// the window and then the tail, the tail only while the window reaches the opening row; a window
/// cut from its bottom to stay within the bound leaves a gap that scrolling down fills again.
pub(crate) struct Transcript {
    window: Vec<Entry>,
    pages: std::collections::VecDeque<Page>,
    /// Whether the log goes on above the window's first page.
    more_above: bool,
    /// Whether the window reaches the opening row, so the tail is drawn after it.
    attached: bool,
    /// The log's last row when the screen opened or reloaded; the tail begins after it, and a
    /// page is never read past it. `None` for a session with no rows yet.
    log_end: Option<i64>,
    /// Results whose calls lie on a page not yet loaded, by tool call id.
    orphan_results: std::collections::HashMap<String, OrphanResult>,
    tail: Vec<Entry>,
    settings: Settings,
    /// The session's task rows, for the direction a replayed report says; see
    /// [`Self::remember_background_tasks`].
    background_tasks: Vec<meka_base::task::BackgroundTask>,
    /// The recorded turns of the session, by id, for the row that closes each turn on a replay.
    turn_records: std::collections::HashMap<Uuid, TurnRecord>,
    /// The permission level the running turn opened under, from its opening until its end:
    /// what a prompt that joins it runs under.
    turn_level: Option<meka_base::permission::Permission>,
    /// Whether a checklist nudge was the last thing said, so the stage direction that follows
    /// stands for a nudge the log records.
    nudged: bool,
    /// Where the running turn's opening stands on the tail, its first prompt, from the opening
    /// until its message is announced: what the opening's message says ahead of the words typed,
    /// a report, goes there, as a replay of the log draws it.
    opening_at: Option<usize>,
    /// The checklist the pages below the window drew last, while the window is cut from the
    /// tail: the list drawn last before the tail, which the window no longer holds.
    below_checklist: Option<Vec<ChecklistItem>>,
    /// Whether the transcript waits for the first page of a session it switched to, which a
    /// checklist the agent announces meanwhile waits for, as one announced at launch does.
    awaiting_first_page: bool,
    /// The inbox items the screen drew that the running turn put in the conversation, by id:
    /// delivered when it ends, whether or not the provider read them.
    appended_inbox: Vec<Uuid>,
    /// The checklist the agent announced while the first page of the log was still being read,
    /// and where on the tail it was announced, put there once the page lands, so a list the page
    /// already draws is not drawn twice and a turn under way is not cut by it.
    held_checklist: Option<(Vec<ChecklistItem>, usize)>,
    /// The stretches of the log the session's conversation no longer holds, which a replay leaves
    /// out, so the screen shows the conversation that goes on rather than the log; `None` until
    /// they are read after a reset.
    rewound: Option<Vec<meka_store::Rewound>>,
    /// When the running turn started, for the duration its closing row states.
    turn_started: Option<DateTime<Utc>>,
    /// The closing row of a turn that failed or was interrupted, held until the row that says so
    /// has been drawn, so the two read in that order.
    pending_turn_end: Option<Item>,
    /// What the thinking toggle last set, and what a new thinking item starts as.
    thinking_shown: bool,
    /// The thinking items opened for their stream, by id, each to fold once it ends unless a hand
    /// or the thinking toggle takes it over first.
    streamed_open: Vec<u64>,
    /// What the tool toggle last set, and what a new tool call starts as.
    tools_expanded: bool,
    /// The tail item the answer is streaming into, if one is open.
    open_text: Option<usize>,
    /// The tail item reasoning is streaming into, if one is open.
    open_thinking: Option<usize>,
    /// Bumped on every change, so the screen redraws only when something moved.
    revision: u64,
    next_id: u64,
    /// The id of the last entry made before a switch to another session was asked for, while the
    /// answer is awaited; see [`Self::expect_switch`].
    switch_asked_after: Option<u64>,
    /// The pictures of the images the next page of the log holds, by the hash they rest under,
    /// since a page holds an image as a reference into the store.
    pictures: std::collections::HashMap<String, crate::render::tui::Picture>,
    /// The pictures the composer drew of the images an invocation took, in the order it sent
    /// them, which the turn's opening shows rather than decoding the images again on the screen's
    /// thread.
    offered_pictures: Vec<crate::render::tui::Picture>,
    /// What the transcript holds between the runtime's events it takes; see [`Self::take`].
    live: events::Live,
}

impl Transcript {
    pub(crate) fn new(settings: Settings) -> Self {
        Self {
            window: Vec::new(),
            pages: std::collections::VecDeque::new(),
            more_above: false,
            attached: true,
            log_end: None,
            orphan_results: std::collections::HashMap::new(),
            tail: Vec::new(),
            settings,
            background_tasks: Vec::new(),
            turn_records: std::collections::HashMap::new(),
            turn_level: None,
            nudged: false,
            opening_at: None,
            below_checklist: None,
            awaiting_first_page: false,
            appended_inbox: Vec::new(),
            held_checklist: None,
            rewound: None,
            turn_started: None,
            pending_turn_end: None,
            thinking_shown: false,
            streamed_open: Vec::new(),
            tools_expanded: false,
            open_text: None,
            open_thinking: None,
            revision: 0,
            next_id: 0,
            switch_asked_after: None,
            pictures: std::collections::HashMap::new(),
            offered_pictures: Vec::new(),
            live: events::Live::default(),
        }
    }

    /// The items on screen, oldest first: the window, then the tail while the window reaches it.
    pub(crate) fn drawn(&self) -> impl Iterator<Item = &Entry> {
        let tail = if self.attached { &self.tail[..] } else { &[] };
        self.window.iter().chain(tail.iter())
    }

    pub(crate) fn drawn_len(&self) -> usize {
        self.window.len() + if self.attached { self.tail.len() } else { 0 }
    }

    /// The tail alone: this run's items, in order.
    #[cfg(test)]
    pub(crate) fn tail(&self) -> &[Entry] {
        &self.tail
    }

    pub(crate) fn thinking_shown(&self) -> bool {
        self.thinking_shown
    }

    pub(crate) fn tools_expanded(&self) -> bool {
        self.tools_expanded
    }

    /// Whether finished runs of steps are folded: the configured default, which showing every
    /// call expanded suspends.
    pub(crate) fn folds_steps(&self) -> bool {
        self.settings.fold_steps && !self.tools_expanded
    }

    /// How much of their gray the composer and every sent prompt have above and below the words.
    pub(crate) fn prompt_padding(&self) -> PromptPadding {
        self.settings.prompt_padding
    }

    /// Whether a turn is running, whose steps may still grow.
    pub(crate) fn turn_running(&self) -> bool {
        self.turn_started.is_some()
    }

    pub(crate) fn has_more_above(&self) -> bool {
        self.more_above
    }

    pub(crate) fn is_attached(&self) -> bool {
        self.attached
    }

    pub(crate) fn log_end(&self) -> Option<i64> {
        self.log_end
    }

    /// The first row the window holds, below which the next page up is read.
    pub(crate) fn window_floor(&self) -> Option<i64> {
        self.pages.front().map(|page| page.first_row)
    }

    /// The last row the window holds, above which the next page down is read.
    pub(crate) fn window_ceiling(&self) -> Option<i64> {
        self.pages.back().map(|page| page.last_row)
    }

    fn next_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    fn entry(&mut self, item: Item) -> Entry {
        let expanded = match &item {
            Item::Thinking { .. } => self.thinking_shown,
            Item::ToolCall { .. } => self.tools_expanded,
            _ => false,
        };
        self.revision += 1;
        Entry {
            id: self.next_id(),
            item,
            expanded,
            revision: self.revision,
            compaction: None,
            left_to_replay: false,
        }
    }

    /// A compaction's row and its contents: the checkpoint's steps, as the transcript draws a
    /// turn's, then `summary` unless it is blank.
    #[allow(
        dead_code,
        reason = "the old translator, which only its tests call; step 4.7g deletes it"
    )]
    fn compaction_entries(
        &mut self,
        record: &meka_base::conversation::CompactionRecord,
    ) -> Vec<Entry> {
        let mut contents = compaction_steps(record);
        let summary = record.written_summary.trim();
        if !summary.is_empty() {
            contents.push(Item::CompactionSummary {
                text: summary.to_string(),
            });
        }
        let head = self.entry(Item::Compaction {
            headline: record.headline().to_string(),
            departures: record
                .departures()
                .into_iter()
                .map(str::to_string)
                .collect(),
        });
        let id = head.id;
        let mut entries = vec![head];
        for item in contents {
            let mut entry = self.entry(item);
            entry.compaction = Some(id);
            entries.push(entry);
        }
        entries
    }

    fn touch(&mut self, index: usize) {
        self.revision += 1;
        if let Some(entry) = self.tail.get_mut(index) {
            entry.revision = self.revision;
        }
    }

    /// Add an item to the tail and return its id, which is what outlives a reload: the tail's
    /// positions move when a reload keeps only part of it.
    pub(crate) fn push(&mut self, item: Item) -> u64 {
        let index = self.push_entry(item);
        let id = self.tail.get(index).map_or(0, |entry| entry.id);
        self.flush_turn_end();
        id
    }

    /// Add a stage direction for something the log records; see [`Entry::left_to_replay`].
    fn push_left_to_replay(&mut self, item: Item) {
        let index = self.push_entry(item);
        if let Some(entry) = self.tail.get_mut(index) {
            entry.left_to_replay = true;
        }
        self.flush_turn_end();
    }

    /// Draw the closing row of a turn that failed or was interrupted, if one is still held: after
    /// the row that says what went wrong, or when the host says the turn is over.
    pub(crate) fn flush_turn_end(&mut self) {
        if let Some(item) = self.pending_turn_end.take() {
            self.close_streams();
            self.push_entry(item);
        }
    }

    /// The session's recorded turns, which close each turn's rows on a replay.
    pub(crate) fn set_turn_records(&mut self, records: Vec<TurnRecord>) {
        self.turn_records = records
            .into_iter()
            .map(|record| (record.id, record))
            .collect();
    }

    /// The pictures the composer drew of the images the turn about to open took with an
    /// invocation, in the order they were sent.
    pub(crate) fn offer_pictures(&mut self, pictures: Vec<crate::render::tui::Picture>) {
        self.offered_pictures = pictures;
    }

    /// The pictures of the images the page about to be loaded holds, by the hash they rest under.
    pub(crate) fn set_pictures(
        &mut self,
        pictures: std::collections::HashMap<String, crate::render::tui::Picture>,
    ) {
        self.pictures = pictures;
    }

    /// The picture of `source`: decoded from its bytes when they are here, else the one read for
    /// the page it is on.
    #[allow(
        dead_code,
        reason = "the old translator, which only its tests call; step 4.7g deletes it"
    )]
    fn picture_of(&self, source: &meka_base::image::ImageSource) -> crate::render::tui::Picture {
        match source {
            meka_base::image::ImageSource::Blob { hash, .. } => self
                .pictures
                .get(hash)
                .cloned()
                .unwrap_or_else(crate::render::tui::Picture::unread),
            meka_base::image::ImageSource::Base64 { .. } => {
                crate::render::tui::Picture::from_source(source)
            }
        }
    }

    /// Whether the log has rows the transcript has not read a page of yet.
    fn reading_first_page(&self) -> bool {
        self.awaiting_first_page
            || (self.log_end.is_some() && self.pages.is_empty() && self.window.is_empty())
    }

    /// Put the checklist held for the first page where it was announced, now that the page is
    /// read, unless it is the list the page drew last.
    fn put_held_checklist(&mut self) {
        self.awaiting_first_page = false;
        let Some((items, at)) = self.held_checklist.take() else {
            return;
        };
        if items.is_empty() || self.last_checklist() == Some(&items) {
            return;
        }
        let entry = self.entry(Item::Checklist { items });
        self.insert_entries(at, vec![entry]);
    }

    /// Draw the checklist as it stands, unless it is the list drawn last.
    fn show_checklist(&mut self, items: Vec<ChecklistItem>) {
        if self.last_checklist() == Some(&items) {
            return;
        }
        self.close_streams();
        // The list as it stands replaces the list as it stood a moment ago, when nothing came
        // between them; a list after an answer is a new fact.
        if let Some(index) = self.tail.len().checked_sub(1)
            && let Some(Entry {
                item: Item::Checklist { items: held },
                ..
            }) = self.tail.get_mut(index)
        {
            *held = items;
            self.touch(index);
        } else if !items.is_empty() {
            self.push(Item::Checklist { items });
        }
    }

    /// The checklist the transcript drew last, live or from the log, the pages cut from below the
    /// window included.
    fn last_checklist(&self) -> Option<&Vec<ChecklistItem>> {
        fn last_list(entries: &[Entry]) -> Option<&Vec<ChecklistItem>> {
            entries.iter().rev().find_map(|entry| match &entry.item {
                Item::Checklist { items } => Some(items),
                _ => None,
            })
        }
        last_list(&self.tail)
            .or(self.below_checklist.as_ref())
            .or_else(|| last_list(&self.window))
    }

    /// What a prompt that arrives now runs under: the running turn's level once it has opened.
    fn joining_turn(&self) -> RanUnder {
        self.turn_level.map_or(RanUnder::Pending, RanUnder::Level)
    }

    /// What a replayed prompt of `turn` ran under: the level its turn recorded.
    #[allow(
        dead_code,
        reason = "the old translator, which only its tests call; step 4.7g deletes it"
    )]
    fn ran_under(&self, turn: Option<Uuid>) -> RanUnder {
        turn.and_then(|turn| self.turn_records.get(&turn))
            .map_or(RanUnder::Unrecorded, |record| {
                RanUnder::Level(record.permission)
            })
    }

    /// What the session's conversation no longer holds of its log, which a replay leaves out.
    #[allow(
        dead_code,
        reason = "the old translator, which only its tests call; step 4.7g deletes it"
    )]
    pub(crate) fn set_rewound(&mut self, rewound: Vec<meka_store::Rewound>) {
        self.rewound = Some(rewound);
    }

    /// Whether the session's rewound stretches have been read since the window was reset.
    #[allow(
        dead_code,
        reason = "the old translator, which only its tests call; step 4.7g deletes it"
    )]
    pub(crate) fn knows_rewound(&self) -> bool {
        self.rewound.is_some()
    }

    /// `page` without the rows the conversation no longer holds, read before anything else is, so
    /// a rewound turn closes nowhere either, at a page's edge included. The page's span is the
    /// page as read, which is what the next read starts from.
    #[allow(
        dead_code,
        reason = "the old translator, which only its tests call; step 4.7g deletes it"
    )]
    fn without_rewound(&self, mut page: meka_store::LogPage) -> meka_store::LogPage {
        let rewound = self.rewound.as_deref().unwrap_or_default();
        page.rows
            .retain(|row| !meka_store::is_rewound(rewound, row.id));
        page
    }

    /// The row that closes the recorded turn `turn`, or `None` while the turn is still open, when
    /// its record is unknown, or when the summary is switched off.
    fn turn_end_entry(&mut self, turn: Uuid) -> Option<Entry> {
        let record = self
            .turn_records
            .get(&turn)
            // A compaction's turn is said by its divider, as the live screen says it.
            .filter(|record| record.source != meka_base::turn::TurnSource::Compaction)?;
        let status = record.status?;
        let ended_at = DateTime::parse_from_rfc3339(record.ended_at.as_deref()?)
            .ok()?
            .with_timezone(&Utc);
        let elapsed = DateTime::parse_from_rfc3339(&record.started_at)
            .ok()
            .and_then(|started| (ended_at - started.with_timezone(&Utc)).to_std().ok());
        let text = crate::render::turn_end_summary(
            &self.settings.turn_end_summary,
            status,
            record.stop_reason,
            ended_at,
            elapsed,
            &record.usage,
            Utc::now(),
        )?;
        Some(self.entry(Item::TurnEnd(text)))
    }

    /// Add an item to the tail and return where in the tail it landed, for the streams that
    /// append to it by position.
    fn push_entry(&mut self, item: Item) -> usize {
        let mut entry = self.entry(item);
        // The host's row saying how a turn failed is the turn's too, drawn before its closing row.
        entry.left_to_replay = self.turn_started.is_some() || self.pending_turn_end.is_some();
        self.tail.push(entry);
        self.settle_banner();
        self.tail.len() - 1
    }

    /// The banner is the opening of a session with nothing in it: the first item that is not a
    /// line said beside the conversation takes it down, whichever door it came in by.
    fn settle_banner(&mut self) {
        if !matches!(
            self.tail.first().map(|entry| &entry.item),
            Some(Item::Banner { .. })
        ) {
            return;
        }
        let accompanied = self
            .window
            .iter()
            .chain(self.tail.iter().skip(1))
            .any(|entry| !entry.item.keeps_banner());
        if accompanied {
            self.tail.remove(0);
            self.revision += 1;
        }
    }

    /// Start over at `log_end`: the window empty and attached, and the tail down to what the
    /// log does not hold. What a reload after a rewind or a fork does once the last page is read
    /// again, before it is put up: the page brings this run's turns back in their stored form, so
    /// the tail keeps only what the host said on its own account between turns, the fork's
    /// banner among it, and the shell's commands; see [`Entry::left_to_replay`].
    pub(crate) fn reset(&mut self, log_end: Option<i64>) {
        self.window.clear();
        self.pages.clear();
        self.more_above = log_end.is_some();
        self.attached = true;
        self.below_checklist = None;
        self.log_end = log_end;
        self.orphan_results.clear();
        self.turn_records.clear();
        self.rewound = None;
        self.turn_started = None;
        self.pending_turn_end = None;
        self.tail.retain(|entry| match entry.item {
            Item::Banner { .. }
            | Item::SessionId { .. }
            | Item::ShellOutput(_)
            | Item::Prompt {
                ran_under: RanUnder::Shell,
                ..
            } => true,
            Item::Error(_) | Item::Notice { .. } | Item::Log { .. } => !entry.left_to_replay,
            _ => false,
        });
        self.open_text = None;
        self.open_thinking = None;
        self.streamed_open.clear();
        self.nudged = false;
        self.opening_at = None;
        self.appended_inbox.clear();
        self.offered_pictures.clear();
        self.revision += 1;
    }

    /// A switch to another session has been asked for. Until it is answered, the notices, errors
    /// and log rows drawn are what opening that session says, and [`Self::forget_session`] keeps
    /// them: they can be drawn before the switch lets this transcript go.
    pub(crate) fn expect_switch(&mut self) {
        self.switch_asked_after = Some(self.next_id);
    }

    /// The switch asked for has been answered, whichever way.
    pub(crate) fn settle_switch(&mut self) {
        self.switch_asked_after = None;
    }

    /// Let go of everything the transcript holds of the session it showed but the banner, and
    /// what opening the next session has said since the switch was asked for: what switching to
    /// another session does before that session's log is read.
    pub(crate) fn forget_session(&mut self) {
        let asked_after = self.switch_asked_after.take();
        self.tail.retain_mut(|entry| match entry.item {
            Item::Banner { .. } => true,
            Item::Error(_) | Item::Notice { .. } | Item::Log { .. }
                if asked_after.is_some_and(|after| entry.id > after) =>
            {
                // Said of the session being opened, whose log does not record it.
                entry.left_to_replay = false;
                true
            }
            _ => false,
        });
        self.turn_level = None;
        self.held_checklist = None;
        self.background_tasks.clear();
        self.reset(None);
        self.awaiting_first_page = true;
    }

    /// Give the prompts sent for a turn that never opened, one refused before it began, the gray
    /// of a prompt nothing ran: what the host's answer to them closing says.
    pub(crate) fn settle_unopened_prompts(&mut self) {
        for index in 0..self.tail.len() {
            if let Some(Entry {
                item:
                    Item::Prompt {
                        delivered: true,
                        ran_under,
                        ..
                    },
                ..
            }) = self.tail.get_mut(index)
                && *ran_under == RanUnder::Pending
            {
                *ran_under = RanUnder::Unrecorded;
                self.touch(index);
            }
        }
    }

    /// Let the window go, keeping the tail attached: what returning to the bottom does when the
    /// window had been cut from it, before the last page is read again.
    pub(crate) fn drop_window(&mut self) {
        self.window.clear();
        self.pages.clear();
        self.orphan_results.clear();
        self.more_above = self.log_end.is_some();
        self.attached = true;
        self.below_checklist = None;
        self.revision += 1;
    }

    /// Where the screen opened: the log's end, which the first page is read down from.
    pub(crate) fn set_log_end(&mut self, log_end: Option<i64>) {
        self.log_end = log_end;
        self.more_above = log_end.is_some();
    }

    /// A page read upward from the window's floor (or from the log's end into an empty window),
    /// put above what the window holds. The newest pages go when the window would exceed its
    /// bound, which detaches the tail until scrolling down brings them back.
    #[allow(
        dead_code,
        reason = "the old translator, which only its tests call; step 4.7g deletes it"
    )]
    pub(crate) fn load_page_above(&mut self, page: meka_store::LogPage) {
        self.more_above = page.more;
        let Some((first_row, last_row)) = page_span(&page) else {
            self.put_held_checklist();
            return;
        };
        let page = self.without_rewound(page);
        // The first page after a reset is the newest, so its last turn ends with the log.
        let closes_log = self.pages.is_empty() && self.window.is_empty();
        let (mut entries, mut ends_with_turn_end, last_turn_start) =
            self.build_entries(&page.rows, false, closes_log);
        self.attach_orphans(&mut entries);
        let (first_turn, last_turn) = edge_turns(&page);
        // The page's last turn ended in the window below when another turn's rows, or the log's
        // end, are there: each of its calls here that nothing there answered never ran, as
        // `build_entries` takes out of a turn that ends inside the page.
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
            && let Some(entry) = self.turn_end_entry(ended)
        {
            entries.push(entry);
            ends_with_turn_end = true;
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

    /// A page read downward from the window's ceiling, put below what the window holds; the
    /// window reattaches to the tail when the page reaches the opening row. The oldest pages go
    /// when the window would exceed its bound.
    #[allow(
        dead_code,
        reason = "the old translator, which only its tests call; step 4.7g deletes it"
    )]
    pub(crate) fn load_page_below(&mut self, page: meka_store::LogPage) {
        let Some((first_row, last_row)) = page_span(&page) else {
            self.attached = true;
            self.below_checklist = None;
            return;
        };
        let page = self.without_rewound(page);
        let (mut entries, ends_with_turn_end, last_turn_start) =
            self.build_entries(&page.rows, true, !page.more);
        let (first_turn, last_turn) = edge_turns(&page);
        // The window's last turn ends in this page when another turn's rows, or the log's end,
        // are here: each of its calls above that nothing answered never ran, as `build_entries`
        // takes out of a turn that ends inside the page.
        if let Some(above) = self.pages.back()
            && let Some(turn) = above.last_turn
            && (first_turn != Some(turn) || last_turn != Some(turn) || !page.more)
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
        // The join with the page above: the turn its last row belongs to ends here when this
        // page opens another, unless that page already closes it.
        let mut starts_with_turn_end = false;
        if let Some(above) = self.pages.back()
            && !above.ends_with_turn_end
            && let Some(ended) = above.last_turn
            && first_turn != Some(ended)
            && let Some(entry) = self.turn_end_entry(ended)
        {
            entries.insert(0, entry);
            starts_with_turn_end = true;
        }
        self.pages.push_back(Page {
            first_row,
            last_row,
            entries: entries.len(),
            first_turn,
            last_turn,
            last_turn_start: last_turn_start + usize::from(starts_with_turn_end),
            starts_with_turn_end,
            ends_with_turn_end,
        });
        self.window.extend(entries);
        if !page.more {
            self.attached = true;
            self.below_checklist = None;
        }
        while self.rows_held() > HISTORY_WINDOW_ROWS && self.pages.len() > 1 {
            if let Some(dropped) = self.pages.pop_front() {
                self.window.drain(..dropped.entries.min(self.window.len()));
                self.more_above = true;
            }
        }
        self.settle_banner();
        self.revision += 1;
    }

    fn rows_held(&self) -> usize {
        self.pages
            .iter()
            .map(|page| usize::try_from(page.last_row - page.first_row + 1).unwrap_or(0))
            .sum()
    }

    /// Give the calls on a freshly built older page the results a newer page held for them.
    fn attach_orphans(&mut self, entries: &mut [Entry]) {
        if self.orphan_results.is_empty() {
            return;
        }
        // A result follows its call, so an orphan from the page below belongs to the last call
        // with its id that has none, which matters on a backend that reuses ids round to round. A
        // compaction's steps carry their own results.
        for entry in entries
            .iter_mut()
            .rev()
            .filter(|entry| entry.compaction.is_none())
        {
            let orphan = match &entry.item {
                Item::ToolCall {
                    id, result: None, ..
                } => self.orphan_results.remove(id),
                _ => None,
            };
            if let Some(orphan) = orphan {
                settle_call(
                    &mut entry.item,
                    orphan.text,
                    orphan.images,
                    orphan.is_error,
                    orphan.display.as_ref(),
                );
            }
        }
    }

    /// Flip one collapsible item, by its id, which holds wherever the item has moved since the
    /// frame it was picked in; whether there was one to flip.
    pub(crate) fn toggle_item(&mut self, id: u64) -> bool {
        // Flipped by hand, a thinking item opened for its stream is the user's now.
        self.streamed_open.retain(|&held| held != id);
        self.revision += 1;
        let revision = self.revision;
        let attached = self.attached;
        let tail = if attached {
            &mut self.tail[..]
        } else {
            &mut []
        };
        if let Some(entry) = self
            .window
            .iter_mut()
            .chain(tail.iter_mut())
            .find(|entry| entry.id == id)
            && entry.is_collapsible()
        {
            entry.expanded = !entry.expanded;
            entry.revision = revision;
            return true;
        }
        false
    }

    /// Flip one collapsible item, by its place on screen; see [`Self::toggle_item`].
    #[cfg(test)]
    pub(crate) fn toggle(&mut self, index: usize) -> bool {
        let id = self.drawn().nth(index).map(|entry| entry.id);
        id.is_some_and(|id| self.toggle_item(id))
    }

    /// Show or hide every thinking block, and start new ones that way.
    pub(crate) fn set_thinking_shown(&mut self, shown: bool) {
        self.thinking_shown = shown;
        self.streamed_open.clear();
        self.revision += 1;
        let revision = self.revision;
        for entry in self.window.iter_mut().chain(self.tail.iter_mut()) {
            if matches!(entry.item, Item::Thinking { .. }) {
                entry.expanded = shown;
                entry.revision = revision;
            }
        }
    }

    /// Fold the thinking items opened for their stream that have ended. The screen asks while the
    /// view follows the bottom, so an item a reader scrolled up to stays open under them; one no
    /// longer held is let go.
    pub(crate) fn fold_streamed_thinking(&mut self) {
        if self.streamed_open.is_empty() {
            return;
        }
        let revision = self.revision + 1;
        let mut folded = false;
        let mut streaming = Vec::new();
        for entry in self.window.iter_mut().chain(self.tail.iter_mut()) {
            if !self.streamed_open.contains(&entry.id) {
                continue;
            }
            if matches!(entry.item, Item::Thinking { ended: true, .. }) {
                entry.expanded = false;
                entry.revision = revision;
                folded = true;
            } else {
                streaming.push(entry.id);
            }
        }
        if folded {
            self.revision = revision;
        }
        self.streamed_open = streaming;
    }

    /// Show the thinking item at `index` open while it streams, when the screen is set to and the
    /// thinking toggle does not show every item already.
    fn open_for_stream(&mut self, index: usize) {
        if !self.settings.expand_streaming_thinking || self.thinking_shown {
            return;
        }
        if let Some(entry) = self.tail.get_mut(index) {
            entry.expanded = true;
            self.streamed_open.push(entry.id);
        }
    }

    /// Expand or collapse every tool call, and start new ones that way.
    pub(crate) fn set_tools_expanded(&mut self, expanded: bool) {
        self.tools_expanded = expanded;
        self.revision += 1;
        let revision = self.revision;
        for entry in self.window.iter_mut().chain(self.tail.iter_mut()) {
            if matches!(entry.item, Item::ToolCall { .. }) {
                entry.expanded = expanded;
                entry.revision = revision;
            }
        }
    }

    /// The prompt an inbox block stands for, to draw where the block lands. One the screen drew
    /// when it enqueued it is taken from where it was typed, which a replay of the log knows
    /// nothing of; it is the running turn's now, and reads delivered once the turn ends if the
    /// provider has not read it by then, as the replay draws it.
    fn inbox_prompt(&mut self, block: &ContentBlock) -> Option<Item> {
        let ContentBlock::Inbox {
            item_id,
            class,
            body,
            ..
        } = block
        else {
            return None;
        };
        if let Some(id) = *item_id
            && let Some(index) = self.tail.iter().position(|entry| {
                matches!(&entry.item, Item::Prompt { inbox_id: Some(drawn), .. } if *drawn == id)
            })
        {
            self.appended_inbox.push(id);
            let drawn = self.tail.get(index).map(|entry| entry.item.clone());
            self.remove_entry(index);
            return drawn;
        }
        Some(Item::Prompt {
            text: body.trim().to_string(),
            class: *class,
            inbox_id: *item_id,
            delivered: false,
            ran_under: self.joining_turn(),
        })
    }

    /// Mark the prompt items the loop has read.
    pub(crate) fn mark_delivered(&mut self, ids: &[Uuid]) {
        for index in 0..self.tail.len() {
            if let Some(Entry {
                item:
                    Item::Prompt {
                        inbox_id: Some(id),
                        delivered,
                        ..
                    },
                ..
            }) = self.tail.get_mut(index)
                && ids.contains(id)
                && !*delivered
            {
                *delivered = true;
                self.touch(index);
                self.join_running_turn(index);
            }
        }
    }

    /// Let the waiting prompt items go that the inbox gave up on or took back: each is a prompt
    /// nothing ran, no longer said to wait for a turn that will not read it.
    pub(crate) fn mark_withdrawn(&mut self, ids: &[Uuid]) {
        for index in 0..self.tail.len() {
            if let Some(Entry {
                item:
                    Item::Prompt {
                        class,
                        inbox_id,
                        delivered: false,
                        ran_under,
                        ..
                    },
                ..
            }) = self.tail.get_mut(index)
                && inbox_id.is_some_and(|id| ids.contains(&id))
            {
                *class = None;
                *inbox_id = None;
                *ran_under = RanUnder::Unrecorded;
                self.touch(index);
            }
        }
    }

    /// Give the prompt at `index`, once delivered, the level of the running turn it joined.
    fn join_running_turn(&mut self, index: usize) {
        let Some(level) = self.turn_level else {
            return;
        };
        if let Some(Entry {
            item:
                Item::Prompt {
                    delivered: true,
                    ran_under,
                    ..
                },
            ..
        }) = self.tail.get_mut(index)
            && *ran_under == RanUnder::Pending
        {
            *ran_under = RanUnder::Level(level);
            self.touch(index);
        }
    }

    /// Send the followup the screen held for the end of a turn, `id` while it waited: drawn again
    /// at the end of the tail, where the turn it opens begins, as the prompt it now is, its waiting
    /// copy let go wherever it was typed.
    #[allow(
        dead_code,
        reason = "the old loop's followup, which only its test calls; step 4.7g deletes it"
    )]
    pub(crate) fn send_followup(&mut self, id: u64, text: String) {
        if let Some(index) = self.tail.iter().position(|entry| entry.id == id) {
            self.remove_entry(index);
        }
        self.push(Item::Prompt {
            text,
            class: None,
            inbox_id: None,
            delivered: true,
            ran_under: RanUnder::Pending,
        });
    }

    fn close_streams(&mut self) {
        if let Some(index) = self.open_thinking.take() {
            self.end_thinking(index);
        }
        if let Some(index) = self.open_text.take() {
            self.end_text(index);
        }
    }

    /// End the thinking block at `index`. One that ended with no words is let go, as a replay of
    /// the log draws none: its counter stood while it streamed.
    fn end_thinking(&mut self, index: usize) {
        let Some(Entry {
            item: Item::Thinking { text, ended, .. },
            ..
        }) = self.tail.get_mut(index)
        else {
            return;
        };
        if text.trim().is_empty() {
            self.remove_entry(index);
        } else {
            *ended = true;
            self.touch(index);
        }
    }

    /// End the answer text at `index`. Text of spaces alone says nothing, and a replay of the
    /// log draws none.
    fn end_text(&mut self, index: usize) {
        let Some(Entry {
            item: Item::Text { streaming, text },
            ..
        }) = self.tail.get_mut(index)
        else {
            return;
        };
        if text.trim().is_empty() {
            self.remove_entry(index);
        } else {
            *streaming = false;
            self.touch(index);
        }
    }

    /// Put `entries` into the tail at `at`, keeping the open streams, the opening and a place held
    /// for a notice on the entries they were on.
    fn insert_entries(&mut self, at: usize, entries: Vec<Entry>) {
        let at = at.min(self.tail.len());
        let count = entries.len();
        self.tail.splice(at..at, entries);
        for index in [
            self.open_text.as_mut(),
            self.open_thinking.as_mut(),
            self.opening_at.as_mut(),
            self.live.place_at(),
        ]
        .into_iter()
        .flatten()
        {
            if *index >= at {
                *index += count;
            }
        }
        self.revision += 1;
        self.settle_banner();
    }

    /// Where the prompts sent for a turn that has not opened yet start on the tail: the first of
    /// the delivered prompts still waiting for their turn, with the pictures sent with them, that
    /// end it.
    fn unopened_prompts_at(&self) -> Option<usize> {
        let mut at = None;
        for (index, entry) in self.tail.iter().enumerate().rev() {
            match &entry.item {
                // The pictures are what a prompt of images alone is drawn as.
                Item::Prompt {
                    delivered: true,
                    ran_under: RanUnder::Pending,
                    ..
                }
                | Item::Image(_) => at = Some(index),
                _ => break,
            }
        }
        at
    }

    /// Take the tail's entry at `index` out, keeping the open streams, the opening and a place held
    /// for a notice on the entries they were on.
    fn remove_entry(&mut self, index: usize) {
        if index >= self.tail.len() {
            return;
        }
        self.tail.remove(index);
        let shift = |open: &mut Option<usize>| {
            *open = match *open {
                Some(at) if at == index => None,
                Some(at) if at > index => Some(at - 1),
                other => other,
            };
        };
        shift(&mut self.open_text);
        shift(&mut self.open_thinking);
        for at in [self.opening_at.as_mut(), self.live.place_at()]
            .into_iter()
            .flatten()
        {
            if *at > index {
                *at -= 1;
            }
        }
        self.revision += 1;
    }

    fn tool_index(&self, id: &str) -> Option<usize> {
        self.tail
            .iter()
            .rposition(|entry| matches!(&entry.item, Item::ToolCall { id: call, .. } if call == id))
    }

    /// Append streamed answer text to the open answer, opening one when there is none.
    fn append_text(&mut self, delta: &str) {
        let delta = sanitize_stream_text(delta);
        if let Some(index) = self.open_thinking.take()
            && let Some(Entry {
                item: Item::Thinking { ended, .. },
                ..
            }) = self.tail.get_mut(index)
        {
            *ended = true;
            self.touch(index);
        }
        let index = match self.open_text {
            Some(index) => index,
            None => {
                // A leading newline is the provider clearing its throat, not a paragraph.
                if delta.trim_start_matches('\n').is_empty() {
                    return;
                }
                let index = self.push_entry(Item::Text {
                    text: String::new(),
                    streaming: true,
                });
                self.open_text = Some(index);
                index
            }
        };
        if let Some(Entry {
            item: Item::Text { text, .. },
            ..
        }) = self.tail.get_mut(index)
        {
            if text.is_empty() {
                text.push_str(delta.trim_start_matches('\n'));
            } else {
                text.push_str(&delta);
            }
        }
        self.touch(index);
    }

    /// Append streamed reasoning to the open thinking block, opening one when there is none.
    fn append_thinking(&mut self, delta: Option<&str>, estimate: Option<u64>) {
        if let Some(index) = self.open_text.take() {
            self.end_text(index);
        }
        let index = match self.open_thinking {
            Some(index) => index,
            None => {
                let index = self.push_entry(Item::Thinking {
                    text: String::new(),
                    estimate: None,
                    ended: false,
                });
                self.open_thinking = Some(index);
                self.open_for_stream(index);
                index
            }
        };
        if let Some(Entry {
            item:
                Item::Thinking {
                    text,
                    estimate: shown,
                    ..
                },
            ..
        }) = self.tail.get_mut(index)
        {
            if let Some(delta) = delta {
                text.push_str(&sanitize_stream_text(delta));
            }
            // The server's figure is not monotonic, and a counter that runs backwards reads as a
            // bug rather than as progress; real spend only accumulates, so the peak is kept.
            if let Some(estimate) = estimate {
                *shown = Some(shown.map_or(estimate, |peak| peak.max(estimate)));
            }
        }
        self.touch(index);
    }

    /// Say that the session `id` was created, when the screen is set to.
    fn session_created(&mut self, id: Uuid) {
        if self.settings.show_session_id_on_create {
            self.push(Item::SessionId {
                label: "Creating new session".to_string(),
                id: id.to_string(),
            });
        }
    }

    /// The running turn opens under `permission`: every prompt sent and waiting for it is its.
    fn turn_opened(&mut self, permission: meka_base::permission::Permission) {
        self.turn_level = Some(permission);
        self.opening_at = self.unopened_prompts_at();
        for index in 0..self.tail.len() {
            if let Some(Entry {
                item:
                    Item::Prompt {
                        delivered: true,
                        ran_under,
                        ..
                    },
                ..
            }) = self.tail.get_mut(index)
                && *ran_under == RanUnder::Pending
            {
                *ran_under = RanUnder::Level(permission);
                self.touch(index);
            }
        }
    }

    /// The running turn ends: what it took from the inbox is delivered, what it opened under is
    /// let go, and its calls that never ran go.
    fn turn_closing(&mut self) {
        let appended = std::mem::take(&mut self.appended_inbox);
        self.mark_delivered(&appended);
        self.turn_level = None;
        self.nudged = false;
        self.opening_at = None;
        // A call with no result when the turn ended never ran: one still being written, or
        // written whole and cut before it was run, an attempt that failed and was tried
        // again or one the stop cut. What ran was answered, if only to say the stop
        // interrupted it. A replay takes the same calls out where their turn ends.
        while let Some(index) = self.tail.iter().rposition(|entry| {
            matches!(entry.item, Item::ToolCall {
                state: ToolState::Composing | ToolState::Running,
                ..
            })
        }) {
            self.remove_entry(index);
        }
    }

    /// The running turn's closing row, `text`: drawn at once for a turn that succeeded, held for
    /// one that failed or was interrupted until the host's row saying so.
    fn turn_end_row(&mut self, status: TurnStatus, text: String) {
        if matches!(status, TurnStatus::Succeeded) {
            self.close_streams();
            self.push_entry(Item::TurnEnd(text));
        } else {
            self.pending_turn_end = Some(Item::TurnEnd(text));
        }
    }

    /// Draw `item`, of the opening's block at `position`: what the message says ahead of what was
    /// sent, at `sent_at`, stands at `ahead`, ahead of the prompt it was drawn as, as a replay of
    /// the log draws it.
    fn place_in_opening(
        &mut self,
        item: Item,
        position: usize,
        sent_at: Option<usize>,
        ahead: &mut Option<usize>,
    ) {
        self.close_streams();
        // A fire's and a report's directions are the replay's own words for blocks
        // the log records.
        let replayed = matches!(item, Item::Notice { .. });
        match *ahead {
            Some(at) if sent_at.is_some_and(|sent| position < sent) => {
                let mut entry = self.entry(item);
                entry.left_to_replay = replayed;
                self.insert_entries(at, vec![entry]);
                *ahead = Some(at + 1);
            }
            _ if replayed => self.push_left_to_replay(item),
            _ => {
                self.push(item);
            }
        }
    }

    /// A thought the provider redacted, drawn as a replay of the log draws the block.
    fn thought_redacted(&mut self) {
        match self.open_thinking.take() {
            Some(index) => {
                if let Some(Entry {
                    item: Item::Thinking { text, .. },
                    ..
                }) = self.tail.get_mut(index)
                {
                    *text = meka_base::conversation::REDACTED_THINKING.to_string();
                }
                self.end_thinking(index);
            }
            None => {
                self.close_streams();
                self.push(Item::Thinking {
                    text: meka_base::conversation::REDACTED_THINKING.to_string(),
                    estimate: None,
                    ended: true,
                });
            }
        }
    }

    /// A thought ends as the block `content`.
    fn thought_ended(&mut self, content: &str) {
        match self.open_thinking.take() {
            // The text is already here; this is only the end of the block.
            Some(index) => {
                if let Some(Entry {
                    item: Item::Thinking { text, .. },
                    ..
                }) = self.tail.get_mut(index)
                    && text.is_empty()
                {
                    *text = sanitize_stream_text(content);
                }
                self.end_thinking(index);
            }
            // A block with no words is none, as on a replay of the log.
            None if content.trim().is_empty() => {}
            None => {
                self.close_streams();
                self.push(Item::Thinking {
                    text: sanitize_stream_text(content),
                    estimate: None,
                    ended: true,
                });
            }
        }
    }

    /// The call at `index` runs, its arguments `input` written whole.
    fn call_started(
        &mut self,
        index: usize,
        name: String,
        input: serde_json::Value,
        display_summary: Option<String>,
    ) {
        if let Some(Entry {
            item:
                Item::ToolCall {
                    name: shown,
                    input: held,
                    summary,
                    state,
                    ..
                },
            ..
        }) = self.tail.get_mut(index)
        {
            *shown = name;
            *held = Some(input);
            *summary = display_summary;
            *state = ToolState::Running;
        }
        self.touch(index);
    }

    /// What the call at `index` wrote, `chunk`, its tail kept.
    fn call_output(&mut self, index: usize, chunk: &str) {
        if let Some(Entry {
            item: Item::ToolCall { output, .. },
            ..
        }) = self.tail.get_mut(index)
        {
            output.push_str(chunk);
            keep_tail(output, TOOL_TEXT_KEEP_BYTES);
        }
        self.touch(index);
    }

    /// The call at `index` returns `content`, with what its live run knows that the record does
    /// not, `metadata`.
    fn call_completed(
        &mut self,
        index: usize,
        content: &[ToolResultContent],
        is_error: bool,
        metadata: Option<&meka_base::frontend::ToolOutputMetadata>,
        display: &Option<ResultDisplay>,
    ) {
        if let Some(entry) = self.tail.get_mut(index) {
            let (mut text, images) = result_text(content);
            // A large output's result keeps its opening, and a row that streamed the
            // output was showing how it ends, which is what was being read when it
            // finished; a replay, which streams nothing, shows the opening. What was
            // streamed is the command's own output, so what the result's text says
            // around it goes around it here too: why Meka ended the command ahead,
            // the words the text ends on after.
            if let Item::ToolCall { output, .. } = &entry.item
                && !output.is_empty()
                && content
                    .iter()
                    .any(|part| matches!(part, ToolResultContent::LargeOutput { .. }))
            {
                let (reason, closing) = match &metadata {
                    Some(meka_base::frontend::ToolOutputMetadata::CommandExit {
                        reason,
                        closing,
                        ..
                    }) => (reason.as_deref(), closing.as_deref()),
                    _ => (None, None),
                };
                text = match reason {
                    Some(reason) => format!("{reason}\n{output}"),
                    None => output.clone(),
                };
                text.push_str(closing.unwrap_or_default());
            }
            settle_call(&mut entry.item, text, images, is_error, display.as_ref());
        }
        self.touch(index);
    }

    /// A sub-agent at work under the call at `index`, as `summary` says.
    fn call_activity(&mut self, index: usize, summary: String) {
        if let Some(Entry {
            item: Item::ToolCall { activity, .. },
            ..
        }) = self.tail.get_mut(index)
        {
            *activity = summary;
        }
        self.touch(index);
    }

    /// An MCP server's progress `line` for the call at `index`.
    fn call_progress(&mut self, index: usize, line: String) {
        if let Some(Entry {
            item: Item::ToolCall { progress, .. },
            ..
        }) = self.tail.get_mut(index)
        {
            *progress = Some(line);
        }
        self.touch(index);
    }

    /// A compaction's row and its contents, `entries`, put on the tail.
    fn place_compaction(&mut self, entries: Vec<Entry>) {
        // A compaction ahead of the turn's opening stands ahead of the prompt the turn
        // opens with, as the log writes the two.
        let ahead = (self.turn_started.is_some() && self.turn_level.is_none())
            .then(|| self.unopened_prompts_at())
            .flatten();
        match ahead {
            Some(at) => self.insert_entries(at, entries),
            None => self.tail.extend(entries),
        }
        self.settle_banner();
        self.flush_turn_end();
    }

    /// Take one event from the agent.
    #[allow(
        dead_code,
        reason = "the old translator, which only its tests call; step 4.7g deletes it"
    )]
    pub(crate) fn apply(&mut self, event: FrontendEvent) {
        match event {
            FrontendEvent::SessionStarted { id } => self.session_created(id),
            FrontendEvent::TurnStarted { .. } => {
                self.flush_turn_end();
                self.turn_started = Some(Utc::now());
                self.close_streams();
            }
            // Every prompt sent and waiting for this turn is the turn's.
            FrontendEvent::TurnOpened { permission } => self.turn_opened(permission),
            FrontendEvent::TurnFinished => self.close_streams(),
            // The turn's closing row. A turn that succeeded closes at once; one that failed or was
            // interrupted waits for the host's row saying so, which follows this event.
            FrontendEvent::TurnEnded { ending, .. } => {
                self.turn_closing();
                let ended_at = Utc::now();
                let elapsed = self
                    .turn_started
                    .take()
                    .and_then(|started| (ended_at - started).to_std().ok());
                if let Some(text) = crate::render::turn_end_summary(
                    &self.settings.turn_end_summary,
                    ending.status,
                    ending.stop_reason,
                    ended_at,
                    elapsed,
                    &ending.usage,
                    ended_at,
                ) {
                    self.turn_end_row(ending.status, text);
                }
            }
            // A typed prompt is never withdrawn here, and an inbox turn's withdrawal is the inbox's
            // own bookkeeping.
            FrontendEvent::PromptWithdrawn => {}
            // Words another client posted and a schedule's fire, landing at a round boundary:
            // drawn where they land, as a replay draws them. A fire is said as the stage direction
            // a replay says, with how late it ran, which only the live announcement knows.
            FrontendEvent::InboxAppended { blocks, late } => {
                for (position, block) in blocks.iter().enumerate() {
                    if let ContentBlock::Scheduled {
                        schedule_id,
                        prompt,
                        ..
                    } = block
                    {
                        self.close_streams();
                        self.push_left_to_replay(Item::note(crate::render::fire_direction(
                            schedule_id,
                            prompt,
                            lateness_of(&late, position),
                        )));
                    } else if let Some(item) = self.inbox_prompt(block) {
                        self.close_streams();
                        self.push(item);
                    }
                }
            }
            FrontendEvent::InboxDelivered { item_ids } => self.mark_delivered(&item_ids),
            FrontendEvent::InboxWithdrawn { item_id } => self.mark_withdrawn(&[item_id]),
            // The reply is recorded as it came, with no words to draw, so the screen says what
            // happened in its own words, as the replay of the log says it.
            FrontendEvent::NoAnswer => {
                self.close_streams();
                self.push_left_to_replay(Item::note(NO_ANSWER));
            }
            // Said as the replay of the log says it, from the reply's record.
            FrontendEvent::ReplyStopped { stop_reason } => {
                if let Some(direction) = crate::render::reply_stop_direction(stop_reason) {
                    self.close_streams();
                    self.push_left_to_replay(Item::note(direction));
                }
            }
            // The words are the model's to read; the stage direction that follows a checklist
            // nudge is what the person sees of it, counted live, where a replay of the log says it
            // in the words the log can carry.
            FrontendEvent::Nudged { kind, .. } => {
                self.nudged = kind == meka_base::conversation::NudgeKind::Checklist;
            }
            // What reported is said as a stage direction; the words are the model's to read.
            FrontendEvent::BackgroundReported { tasks, .. } => {
                self.remember_background_tasks(tasks.clone());
                self.close_streams();
                self.push_left_to_replay(Item::Notice {
                    level: NoticeLevel::Info,
                    text: meka_tools::background::report_direction(&tasks),
                });
            }
            // The message a turn opens with, whichever door opened it. The person's own words are
            // drawn as they are typed and the context block is Meka's; a fire and a report are
            // said as the stage directions a replay of the log says, so the two read alike.
            // A fire says how late it ran, news as it happens, which a replay of the log does
            // not know.
            FrontendEvent::MessageAppended {
                message,
                outcomes,
                late,
            } => {
                self.remember_background_tasks(outcomes.clone());
                let mut offered = std::mem::take(&mut self.offered_pictures).into_iter();
                let invoked = message
                    .content
                    .iter()
                    .any(|block| matches!(block, ContentBlock::Invocation { .. }));
                // What the message says ahead of what was sent, a report, stands ahead of the
                // prompt it was drawn as, its words or the pictures of a prompt of images alone,
                // as a replay of the log draws it.
                let sent_at = message.content.iter().position(|block| {
                    matches!(
                        block,
                        ContentBlock::Text { .. } | ContentBlock::Image { .. }
                    )
                });
                let mut ahead = self.opening_at.take();
                for (position, block) in message.content.iter().enumerate() {
                    let item = match block {
                        ContentBlock::Scheduled {
                            schedule_id,
                            prompt,
                            ..
                        } => Item::note(crate::render::fire_direction(
                            schedule_id,
                            prompt,
                            lateness_of(&late, position),
                        )),
                        ContentBlock::BackgroundReport { .. } => {
                            Item::note(meka_tools::background::report_direction(&outcomes))
                        }
                        // A command line is not echoed when it is typed, so what it invoked is
                        // said here, as a replay says it, with the words typed with it under it.
                        ContentBlock::Invocation {
                            kind,
                            name,
                            directive,
                            ..
                        } => {
                            self.close_streams();
                            self.push_left_to_replay(Item::note(kind.direction(name)));
                            if meka_base::text::is_blank(directive) {
                                continue;
                            }
                            Item::Prompt {
                                text: directive.trim().to_string(),
                                class: None,
                                inbox_id: None,
                                delivered: true,
                                ran_under: self.joining_turn(),
                            }
                        }
                        // Words another client posted to the inbox, read by the model with this
                        // turn: drawn as a replay draws them, unless the screen drew them when it
                        // enqueued them itself; the delivery mark then reaches either.
                        ContentBlock::Inbox { .. } => match self.inbox_prompt(block) {
                            Some(item) => item,
                            None => continue,
                        },
                        // The images a command line took, said with what it invoked, as a replay
                        // says them.
                        ContentBlock::Image { source } if invoked => {
                            Item::Image(offered.next().unwrap_or_else(|| self.picture_of(source)))
                        }
                        // Drawn when they were typed; an editor's resources never reach the
                        // screen live.
                        ContentBlock::Text { .. }
                        | ContentBlock::Resource { .. }
                        | ContentBlock::TurnContext { .. }
                        | ContentBlock::Nudge { .. }
                        | ContentBlock::HarnessNote { .. }
                        | ContentBlock::Summary { .. }
                        | ContentBlock::Refusal { .. }
                        | ContentBlock::Unrecognized { .. }
                        | ContentBlock::Image { .. }
                        | ContentBlock::Thinking { .. }
                        | ContentBlock::RedactedThinking { .. }
                        | ContentBlock::ToolUse { .. }
                        | ContentBlock::ToolResult { .. } => continue,
                    };
                    self.place_in_opening(item, position, sent_at, &mut ahead);
                }
            }
            FrontendEvent::AssistantTextDelta(text) => self.append_text(&text),
            FrontendEvent::ThinkingProgress { estimated_tokens } => {
                self.append_thinking(None, estimated_tokens);
            }
            FrontendEvent::ThinkingDelta(text) => self.append_thinking(Some(&text), None),
            FrontendEvent::ThinkingEnded => {
                if let Some(index) = self.open_thinking.take() {
                    self.end_thinking(index);
                }
            }
            // Drawn as a replay of the log draws the block.
            FrontendEvent::RedactedThinking => self.thought_redacted(),
            FrontendEvent::ThinkingBlock { content } => self.thought_ended(&content),
            FrontendEvent::ToolCallComposing { id, name } => {
                self.close_streams();
                self.push(composing_call(id, name));
            }
            FrontendEvent::ToolCallStarted {
                id,
                name,
                input,
                display_summary,
                ..
            } => {
                self.close_streams();
                // The call being written under this id, never an earlier round's call that a
                // provider gave the same id, which a call that streamed no composing first meets.
                let composing = self.tail.iter().rposition(|entry| {
                    matches!(&entry.item, Item::ToolCall {
                        id: call,
                        state: ToolState::Composing,
                        ..
                    } if *call == id)
                });
                let index = match composing {
                    Some(index) => index,
                    None => self.push_entry(composing_call(id, name.clone())),
                };
                self.call_started(index, name, input, display_summary);
            }
            FrontendEvent::ToolCallOutputDelta { id, chunk } => {
                if let Some(index) = self.tool_index(&id) {
                    self.call_output(index, &chunk);
                }
            }
            FrontendEvent::ToolCallCompleted {
                id,
                is_error,
                content,
                metadata,
                display,
                ..
            } => {
                if let Some(index) = self.tool_index(&id) {
                    self.call_completed(index, &content, is_error, metadata.as_ref(), &display);
                }
            }
            // A list announced while the first page of the log is still being read waits for it,
            // and the list a resumed session hydrates is then the list its replay drew last, which
            // says nothing new.
            FrontendEvent::ChecklistUpdated { items } if self.reading_first_page() => {
                self.held_checklist = Some((items, self.tail.len()));
            }
            FrontendEvent::ChecklistUpdated { items } => self.show_checklist(items),
            FrontendEvent::SubAgentActivity {
                tool_call_id,
                summary,
            } => {
                if let Some(index) = self.tool_index(&tool_call_id) {
                    self.call_activity(index, summary);
                }
            }
            // The turn's usage reaches the screen with its ending.
            FrontendEvent::TokenUsage(_) => {}
            // The gauge reads the cells the screen shares with the agent, on every frame.
            FrontendEvent::ContextMeasured { .. } => {}
            // A stage direction and an advisory are one register on the screen; the level is
            // what tells a warning from a note.
            FrontendEvent::Notice(notice) => {
                self.close_streams();
                let item = Item::Notice {
                    level: notice.level,
                    text: notice.text,
                };
                // A nudge's direction stands for a nudge the log records, which a replay draws
                // in its own words; another notice between the two leaves the nudge waiting for
                // it.
                if notice.kind == meka_base::frontend::NoticeKind::StageDirection
                    && std::mem::take(&mut self.nudged)
                {
                    self.push_left_to_replay(item);
                } else {
                    self.push(item);
                }
            }
            FrontendEvent::McpProgress(update) => {
                let line = progress_line(
                    &update.server_name,
                    &update.tool_name,
                    update.progress,
                    update.total,
                    update.message.as_deref(),
                );
                if let Some(index) = self.tail.iter().rposition(|entry| {
                    matches!(&entry.item, Item::ToolCall {
                        state: ToolState::Running,
                        ..
                    })
                }) {
                    self.call_progress(index, line);
                }
            }
            // The transcript is a record of what was said, not a view of the model's window, so
            // a compaction changes nothing already on it; the row says what happened, in the words
            // a replay of the log's boundary uses, so a resumed session reads as this one did.
            FrontendEvent::Compacted { record, .. } => {
                self.close_streams();
                let entries = self.compaction_entries(&record);
                self.place_compaction(entries);
            }
            FrontendEvent::CompactionStarted { .. } | FrontendEvent::CompactionFailed { .. } => {}
            // The compaction's row shows its checkpoint once it lands, from the record.
            FrontendEvent::CheckpointCallCompleted { .. } => {}
            // A call its round ended without running goes now, as one the turn's end finds does:
            // the log holds none of it.
            //
            // By its state too, since a stream tried again can bring a call under the same id while
            // the attempt before left one composing.
            FrontendEvent::ToolCallDropped { id, started } => {
                let state = if started {
                    ToolState::Running
                } else {
                    ToolState::Composing
                };
                if let Some(index) = self.tail.iter().rposition(|entry| {
                    matches!(&entry.item, Item::ToolCall { id: call, state: drawn, .. }
                        if *call == id && *drawn == state)
                }) {
                    self.remove_entry(index);
                }
            }
        }
    }

    /// How many of the session's background tasks run, as the rows held say: a sub-agent run in
    /// the background, spawned or followed up, is a task row too, and is counted as the sub-agent
    /// it is, not here.
    pub(crate) fn background_tasks_running(&self) -> usize {
        self.background_tasks
            .iter()
            .filter(|task| {
                task.status == meka_base::task::TaskStatus::Running
                    && !meka_tools::subagent::runs_a_worker(&task.tool)
            })
            .count()
    }

    /// Whether the tail draws the inbox item `id` as a prompt.
    pub(crate) fn draws_inbox_item(&self, id: Uuid) -> bool {
        self.tail.iter().any(
            |entry| matches!(&entry.item, Item::Prompt { inbox_id: Some(drawn), .. } if *drawn == id),
        )
    }

    /// Take the item drawn as `id` off the tail, wherever it has moved to.
    pub(crate) fn remove_item(&mut self, id: u64) {
        if let Some(index) = self.tail.iter().position(|entry| entry.id == id) {
            self.remove_entry(index);
        }
    }

    /// Keep the session's task rows, so a replayed report can say which tasks reported and how
    /// they ended: the block names them by id, and the rows hold the facts. Replaces by id, so a
    /// row read again with a later page or finished live supersedes the one held.
    pub(crate) fn remember_background_tasks(
        &mut self,
        tasks: Vec<meka_base::task::BackgroundTask>,
    ) {
        for task in tasks {
            match self
                .background_tasks
                .iter_mut()
                .find(|held| held.id == task.id)
            {
                Some(held) => *held = task,
                None => self.background_tasks.push(task),
            }
        }
    }

    /// The stage direction for a replayed report, from the tasks the screen has read.
    #[allow(
        dead_code,
        reason = "the old translator, which only its tests call; step 4.7g deletes it"
    )]
    fn replayed_report_direction(&self, task_ids: &[String]) -> String {
        meka_tools::background::replayed_report_direction(&self.background_tasks, task_ids)
    }

    /// The items a run of log events shows, the way a resume shows them: what each side said, the
    /// calls the model made with their results, the stage directions the live run showed, and a
    /// row for each compaction and rewind. A result whose call is not in the run is given to the
    /// call in the window when `window_holds_older` (a page read below it), and otherwise kept
    /// for the older page the call is on: a call precedes its result, so a page read above the
    /// window cannot owe one to it, and a repeated call id must not take a newer call's result.
    /// Besides the items, whether they end on a turn's closing row and where the last turn's begin.
    #[allow(
        dead_code,
        reason = "the old translator, which only its tests call; step 4.7g deletes it"
    )]
    fn build_entries(
        &mut self,
        rows: &[LogRow],
        window_holds_older: bool,
        closes_log: bool,
    ) -> (Vec<Entry>, bool, usize) {
        use meka_store::Said;
        let mut out: Vec<Entry> = Vec::new();
        let mut shown_checklist: Option<Vec<ChecklistItem>> = None;
        // Without the stretches, which a failed read leaves the screen, every row says what it
        // holds and a rewind says nothing.
        let rewound = self.rewound.clone().unwrap_or_default();
        // The turn of the last row: a turn ends where the next row names another or none, and the
        // last turn of the log ends with the log.
        let mut turn: Option<Uuid> = None;
        let find_call = |out: &[Entry], id: &str| {
            out.iter().rposition(
                |entry| matches!(&entry.item, Item::ToolCall { id: call, .. } if call == id),
            )
        };
        // Where the turn being drawn begins in `out`.
        let mut turn_start = 0;
        // What stopped a reply that made calls, said once the results that answered them are.
        let mut stop_direction: Option<String> = None;
        for row in rows {
            if row.turn_id != turn {
                if let Some(ended) = turn {
                    self.take_out_unrun_calls(&mut out, turn_start, ended);
                    if let Some(entry) = self.turn_end_entry(ended) {
                        out.push(entry);
                    }
                }
                stop_direction = None;
                turn_start = out.len();
            }
            // A row naming no turn was written between turns, as a rewind is, so the turn before it
            // has ended; in a log written before turns were recorded, no row names one.
            turn = row.turn_id;
            // A copy standing alone marks where the turn that wrote it ends, and is drawn as the
            // turn that said it.
            let ran_under = self.ran_under(row.said.as_ref().map_or(turn, |said| said.turn_id));
            let message = match row.said(&rewound) {
                Said::Message(message) => message,
                Said::Compaction { record } => {
                    let entries = self.compaction_entries(record);
                    out.extend(entries);
                    continue;
                }
                // The live screen drew nothing for a compaction that failed; the turn's end says
                // how the turn went.
                Said::CompactionFailed { .. } => continue,
                Said::Rewind { turns, .. } => {
                    let entry = self.entry(Item::note(rewound_note(turns)));
                    out.push(entry);
                    continue;
                }
                // The live run said nothing of a prompt it took back to join a message to it.
                Said::Join { .. } => continue,
                Said::Nothing => continue,
            };
            if let Some(note) = crate::render::nudge_direction(message) {
                let entry = self.entry(Item::note(note));
                out.push(entry);
            }
            // Said of a reply that ended answering nothing, as the live screen says it; one cut
            // short did not end, and its turn's row says what cut it.
            let cut = row.reply.as_ref().is_some_and(|reply| reply.cut.is_some());
            let no_answer = message.holds_no_answer() && !cut;
            let mut checklist = None;
            let with_mentions;
            let shown;
            let content = if message.role == Role::User
                && message
                    .content
                    .iter()
                    .any(|block| matches!(block, ContentBlock::Resource { .. }))
            {
                with_mentions = meka_base::conversation::mentions_inline(&message.content);
                with_mentions.as_slice()
            } else {
                shown = message.shown_content();
                &shown
            };
            for block in content {
                if !matches!(block, ContentBlock::ToolResult { .. }) {
                    self.draw_batch_checklist(&mut out, &mut checklist, &mut shown_checklist);
                }
                match block {
                    ContentBlock::Text { text, .. } => {
                        if text.trim().is_empty() {
                            continue;
                        }
                        let item = match message.role {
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
                        };
                        let entry = self.entry(item);
                        out.push(entry);
                    }
                    // The model's words in the field its provider keeps for declining, drawn as
                    // its words.
                    ContentBlock::Refusal { text, .. } => {
                        let entry = self.entry(Item::Text {
                            text: sanitize_stream_text(text),
                            streaming: false,
                        });
                        out.push(entry);
                    }
                    // Nothing a reader can draw: kept for the record.
                    ContentBlock::Unrecognized { .. } => {}
                    // The person's words, labeled as the live screen labeled them.
                    ContentBlock::Inbox {
                        item_id,
                        class,
                        body,
                        ..
                    } => {
                        let entry = self.entry(Item::Prompt {
                            text: body.trim().to_string(),
                            class: *class,
                            inbox_id: *item_id,
                            delivered: true,
                            ran_under,
                        });
                        out.push(entry);
                    }
                    // What was invoked, said as the live screen said it, then the words typed
                    // with it as the person's.
                    ContentBlock::Invocation {
                        kind,
                        name,
                        directive,
                        ..
                    } => {
                        let entry = self.entry(Item::note(kind.direction(name)));
                        out.push(entry);
                        if !meka_base::text::is_blank(directive) {
                            let entry = self.entry(Item::Prompt {
                                text: directive.trim().to_string(),
                                class: None,
                                inbox_id: None,
                                delivered: true,
                                ran_under,
                            });
                            out.push(entry);
                        }
                    }
                    // Folded into the words around it by `conversation::mentions_inline`.
                    ContentBlock::Resource { .. } => {}
                    // Meka's words: a replay says the stage direction the live screen said.
                    ContentBlock::Scheduled {
                        schedule_id,
                        prompt,
                        ..
                    } => {
                        let entry = self.entry(Item::note(crate::render::fire_direction(
                            schedule_id,
                            prompt,
                            None,
                        )));
                        out.push(entry);
                    }
                    ContentBlock::BackgroundReport { task_ids, .. } => {
                        let entry =
                            self.entry(Item::note(self.replayed_report_direction(task_ids)));
                        out.push(entry);
                    }
                    // Meka's own words for the turn or the model; a replay shows what was typed.
                    ContentBlock::TurnContext { .. }
                    | ContentBlock::Nudge { .. }
                    | ContentBlock::HarnessNote { .. }
                    | ContentBlock::Summary { .. } => {}
                    ContentBlock::Image { source } => {
                        let entry = self.entry(Item::Image(self.picture_of(source)));
                        out.push(entry);
                    }
                    // A block with no words is none: the live run let its counter go as it ended.
                    ContentBlock::Thinking { parts, .. } => {
                        let thinking = meka_base::conversation::reasoning_text(parts);
                        if !thinking.trim().is_empty() {
                            let entry = self.entry(Item::Thinking {
                                text: sanitize_stream_text(&thinking),
                                estimate: None,
                                ended: true,
                            });
                            out.push(entry);
                        }
                    }
                    ContentBlock::RedactedThinking { .. } => {
                        let entry = self.entry(Item::Thinking {
                            text: meka_base::conversation::REDACTED_THINKING.to_string(),
                            estimate: None,
                            ended: true,
                        });
                        out.push(entry);
                    }
                    // A call of a reply cut before it ended never ran, and the live screen took it
                    // out when its turn ended.
                    ContentBlock::ToolUse { .. } if cut => {}
                    ContentBlock::ToolUse {
                        id, name, input, ..
                    } => {
                        let entry = self.entry(Item::ToolCall {
                            id: id.clone(),
                            name: name.clone(),
                            input: Some(input.clone()),
                            summary: None,
                            // Replayed as done without an error until its result says otherwise;
                            // one no result answers when its turn ends never ran, and goes then.
                            state: ToolState::Done { is_error: false },
                            output: String::new(),
                            result: None,
                            result_images: 0,
                            activity: String::new(),
                            progress: None,
                            change: None,
                            exit_code: None,
                        });
                        out.push(entry);
                    }
                    ContentBlock::ToolResult {
                        tool_use_id,
                        content,
                        is_error,
                        display,
                    } => {
                        if let Some(items) = display
                            .as_ref()
                            .and_then(|display| display.checklist.clone())
                        {
                            checklist = Some(items);
                        }
                        let (text, images) = result_text(content);
                        let index = find_call(&out, tool_use_id).or_else(|| {
                            if !window_holds_older {
                                return None;
                            }
                            self.window
                                .iter()
                                .rposition(|entry| matches!(&entry.item, Item::ToolCall { id, .. } if id == tool_use_id))
                                .map(|index| index + out.len())
                        });
                        match index {
                            Some(index) if index < out.len() => {
                                if let Some(entry) = out.get_mut(index) {
                                    settle_call(
                                        &mut entry.item,
                                        text,
                                        images,
                                        *is_error,
                                        display.as_ref(),
                                    );
                                }
                            }
                            Some(index) => {
                                let index = index - out.len();
                                self.revision += 1;
                                let revision = self.revision;
                                if let Some(entry) = self.window.get_mut(index) {
                                    settle_call(
                                        &mut entry.item,
                                        text,
                                        images,
                                        *is_error,
                                        display.as_ref(),
                                    );
                                    entry.revision = revision;
                                }
                            }
                            None => {
                                self.orphan_results
                                    .insert(tool_use_id.clone(), OrphanResult {
                                        text,
                                        images,
                                        is_error: *is_error,
                                        display: display.clone(),
                                    });
                            }
                        }
                    }
                }
            }
            self.draw_batch_checklist(&mut out, &mut checklist, &mut shown_checklist);
            if no_answer {
                let entry = self.entry(Item::note(NO_ANSWER));
                out.push(entry);
            }
            // A reply that made calls and stopped for a reason that is not a round's is said after
            // the round's results, as the live screen said it, and not at all when no round ran.
            if message.carries_tool_results() {
                if let Some(direction) = stop_direction.take() {
                    let entry = self.entry(Item::note(direction));
                    out.push(entry);
                }
            } else {
                stop_direction = row
                    .reply
                    .as_ref()
                    .filter(|_| {
                        message
                            .content
                            .iter()
                            .any(|block| matches!(block, ContentBlock::ToolUse { .. }))
                    })
                    .and_then(|reply| reply.stop.as_ref())
                    .and_then(|stop| crate::render::reply_stop_direction(stop.reason));
            }
        }
        let mut ends_with_turn_end = false;
        if closes_log && let Some(ended) = turn {
            self.take_out_unrun_calls(&mut out, turn_start, ended);
            if let Some(entry) = self.turn_end_entry(ended) {
                out.push(entry);
                ends_with_turn_end = true;
            }
        }
        (out, ends_with_turn_end, turn_start)
    }

    /// Take out of `out`, from `from` on, the calls of `turn` that no result answered, once the
    /// turn has ended: they never ran, and the live screen took them out when the turn ended. A
    /// compaction's steps carry their own results.
    fn take_out_unrun_calls(&self, out: &mut Vec<Entry>, from: usize, turn: Uuid) {
        if !self
            .turn_records
            .get(&turn)
            .is_some_and(|record| record.status.is_some())
        {
            return;
        }
        let drawn = out.split_off(from.min(out.len()));
        out.extend(drawn.into_iter().filter(|entry| {
            entry.compaction.is_some() || !matches!(entry.item, Item::ToolCall { result: None, .. })
        }));
    }

    /// Draw the list a batch of checklist calls left, `checklist`, where the live screen drew it:
    /// after the batch's results and ahead of what arrived behind them, standing in for the list
    /// drawn just before it, and only when it differs from `shown`, the last one drawn, as the
    /// dispatcher announces only a change.
    fn draw_batch_checklist(
        &mut self,
        out: &mut Vec<Entry>,
        checklist: &mut Option<Vec<ChecklistItem>>,
        shown: &mut Option<Vec<ChecklistItem>>,
    ) {
        let Some(items) = checklist.take() else {
            return;
        };
        if shown.as_ref() == Some(&items) {
            return;
        }
        *shown = Some(items.clone());
        if let Some(Entry {
            item: Item::Checklist { items: held },
            ..
        }) = out.last_mut()
        {
            *held = items;
        } else if !items.is_empty() {
            let entry = self.entry(Item::Checklist { items });
            out.push(entry);
        }
    }
}

/// The rows a page spans, or `None` for an empty one.
#[allow(
    dead_code,
    reason = "the old translator, which only its tests call; step 4.7g deletes it"
)]
fn page_span(page: &meka_store::LogPage) -> Option<(i64, i64)> {
    Some((page.rows.first()?.id, page.rows.last()?.id))
}

/// The turns of a page's first and last rows, `None` for a row naming none, which was written
/// between turns.
#[allow(
    dead_code,
    reason = "the old translator, which only its tests call; step 4.7g deletes it"
)]
fn edge_turns(page: &meka_store::LogPage) -> (Option<Uuid>, Option<Uuid>) {
    (
        page.rows.first().and_then(|row| row.turn_id),
        page.rows.last().and_then(|row| row.turn_id),
    )
}

/// A call as it starts to be written.
fn composing_call(id: String, name: String) -> Item {
    Item::ToolCall {
        id,
        name,
        input: None,
        summary: None,
        state: ToolState::Composing,
        output: String::new(),
        result: None,
        result_images: 0,
        activity: String::new(),
        progress: None,
        change: None,
        exit_code: None,
    }
}

/// An MCP server's progress line for a call: the server and the tool, how far, and what it says.
fn progress_line(
    server: &str,
    tool: &str,
    progress: f64,
    total: Option<f64>,
    message: Option<&str>,
) -> String {
    meka_base::text::sanitize_to_line(
        &format!(
            "{}/{} {}{}",
            server,
            tool,
            match total {
                Some(total) if total > 0.0 => format!("{progress:.0}/{total:.0}"),
                _ => format!("{progress:.0}"),
            },
            message
                .map(|message| format!(" {message}"))
                .unwrap_or_default()
        ),
        usize::MAX,
    )
}

/// The readable part of a tool result, tail-capped, and how many images it carried. What Meka
/// wrote into a result for the model alone is left out or said for a reader: a note; the caption
/// naming where an image came from, which the count says while the image is there; the tools a
/// load made callable, which its row names; the directions around a large output kept in the
/// scratchpad. The notice of a call sent to the background is the call's to say; see
/// [`settle_call`].
fn result_text(content: &[ToolResultContent]) -> (String, usize) {
    let images = content
        .iter()
        .filter(|part| matches!(part, ToolResultContent::Image { .. }))
        .count();
    let mut text = String::new();
    for part in content {
        let shown = match part {
            ToolResultContent::Text { text } => std::borrow::Cow::Borrowed(text.as_str()),
            // The opening a large output keeps inline, the rest being in the scratchpad. A live
            // row that streamed the output keeps its tail instead; see `Transcript::apply`.
            ToolResultContent::LargeOutput { preview, .. } => {
                std::borrow::Cow::Borrowed(preview.as_str())
            }
            ToolResultContent::ImageCaption { .. } if images == 0 => match part.wire_part() {
                meka_base::conversation::ResultPart::Text(caption) => caption,
                _ => continue,
            },
            ToolResultContent::ImageCaption { .. }
            | ToolResultContent::HarnessNote { .. }
            | ToolResultContent::Image { .. }
            | ToolResultContent::ToolReference { .. } => continue,
        };
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&shown);
    }
    keep_tail(&mut text, TOOL_TEXT_KEEP_BYTES);
    (text, images)
}

/// Close a call with its result, live or replayed, so the two read alike: the text, the images,
/// how it ended and what the log records of it for the screen. A result that records nothing
/// shows the change the call's arguments describe, unless it failed, which changed nothing.
fn settle_call(
    item: &mut Item,
    text: String,
    images: usize,
    is_error: bool,
    display: Option<&ResultDisplay>,
) {
    let Item::ToolCall {
        name,
        state,
        result,
        result_images,
        change,
        exit_code,
        input,
        progress,
        ..
    } = item
    else {
        return;
    };
    *result = Some(
        match display.and_then(|display| display.background.as_ref()) {
            Some(started) => background_row(started),
            None => text,
        },
    );
    *result_images = images;
    *state = ToolState::Done { is_error };
    *progress = None;
    *change = match display {
        Some(display) => display.change.clone(),
        None => input
            .as_ref()
            .and_then(|input| change_from_input(name, input)),
    };
    *exit_code = display.and_then(|display| display.exit_code);
    if is_error {
        *change = None;
    }
}

/// What a call that went to the background shows in place of the answer it was given: the task it
/// runs as, and the sub-agent the task drives.
fn background_row(started: &meka_base::conversation::BackgroundStart) -> String {
    match started.subagent {
        Some(subagent) => format!(
            "Background task {} running sub-agent {}",
            started.short_task(),
            subagent
                .to_string()
                .get(..meka_base::text::ID_PREFIX)
                .unwrap_or_default()
        ),
        None => format!("Background task {}", started.short_task()),
    }
}

/// How late the fire whose block is at `position` among its announcement's blocks ran, when the
/// announcement says so.
#[allow(
    dead_code,
    reason = "the old translator, which only its tests call; step 4.7g deletes it"
)]
fn lateness_of(
    late: &[meka_base::frontend::LateFire],
    position: usize,
) -> Option<meka_base::frontend::FireLateness> {
    late.iter()
        .find(|fire| fire.block == position)
        .map(|fire| fire.lateness)
}

/// What a compaction's row shows it did: the checkpoint's rounds, or, on a boundary that recorded
/// none, the memories its record names, each as the call that wrote it, since a memory is the one
/// durable thing a checkpoint leaves and those names were observed from its calls.
fn compaction_steps(record: &meka_base::conversation::CompactionRecord) -> Vec<Item> {
    if !record.checkpoint.is_empty() {
        return checkpoint_items(&record.checkpoint);
    }
    record
        .memories_written
        .iter()
        .map(|name| Item::ToolCall {
            id: String::new(),
            name: "memory_write".to_string(),
            input: Some(serde_json::json!({ "name": name })),
            summary: None,
            state: ToolState::Done { is_error: false },
            output: String::new(),
            result: None,
            result_images: 0,
            activity: String::new(),
            progress: None,
            change: None,
            exit_code: None,
        })
        .collect()
}

/// The items a compaction's checkpoint rounds show, as a replay shows a turn's: its reasoning, its
/// words, and its calls with their results. The `context_replace` that handed in the summary is
/// left out, since the summary is shown under them whole.
fn checkpoint_items(rounds: &[meka_base::conversation::RecordedMessage]) -> Vec<Item> {
    let mut items: Vec<Item> = Vec::new();
    // The items of the last round's calls, by place, `None` for the call that handed the summary
    // in: a round's results answer its calls in the order they were made, whatever ids a
    // provider gave them.
    let mut calls: Vec<Option<usize>> = Vec::new();
    for message in rounds.iter().map(|round| &round.message) {
        if message.role == Role::Assistant {
            calls.clear();
        }
        let mut answered = 0;
        for block in &message.content {
            match block {
                ContentBlock::Thinking { parts, .. } => {
                    let thinking = meka_base::conversation::reasoning_text(parts);
                    if !thinking.trim().is_empty() {
                        items.push(Item::Thinking {
                            text: sanitize_stream_text(&thinking),
                            estimate: None,
                            ended: true,
                        });
                    }
                }
                ContentBlock::Text { text, .. } if message.role == Role::Assistant => {
                    if !text.trim().is_empty() {
                        items.push(Item::Text {
                            text: sanitize_stream_text(text),
                            streaming: false,
                        });
                    }
                }
                // The compaction's own call, which the live run did not draw.
                ContentBlock::ToolUse { name, .. } if name == "context_replace" => {
                    calls.push(None);
                }
                ContentBlock::ToolUse {
                    id, name, input, ..
                } => {
                    calls.push(Some(items.len()));
                    items.push(Item::ToolCall {
                        id: id.clone(),
                        name: name.clone(),
                        input: Some(input.clone()),
                        summary: None,
                        state: ToolState::Done { is_error: false },
                        output: String::new(),
                        result: None,
                        result_images: 0,
                        activity: String::new(),
                        progress: None,
                        change: change_from_input(name, input),
                        exit_code: None,
                    });
                }
                ContentBlock::ToolResult {
                    content,
                    is_error,
                    display,
                    ..
                } => {
                    let call = calls.get(answered).copied().flatten();
                    answered += 1;
                    if let Some(index) = call
                        && let Some(item) = items.get_mut(index)
                    {
                        let (text, images) = result_text(content);
                        settle_call(item, text, images, *is_error, display.as_ref());
                    }
                }
                _ => {}
            }
        }
    }
    items
}

/// Cut `text` to its last `keep` bytes, on a character boundary.
pub(super) fn keep_tail(text: &mut String, keep: usize) {
    if text.len() <= keep {
        return;
    }
    let mut cut = text.len() - keep;
    while !text.is_char_boundary(cut) {
        cut += 1;
    }
    text.drain(..cut);
}

/// The change a call stands for when its result records none, from its arguments alone: a tool
/// declared to replace one parameter's text with another's is described by the two, numbered
/// within them, since the file around them is not recorded.
fn change_from_input(name: &str, input: &serde_json::Value) -> Option<Change> {
    let &[old, new] = meka_tools::builtin_change_params(name) else {
        return None;
    };
    let text = |key: &str| input.get(key)?.as_str();
    Some(Change::between(Some(text(old)?), Some(text(new)?)))
}

/// The row a rewind leaves where the turns it took were, live and on a replay alike.
pub(crate) fn rewound_note(turns: usize) -> String {
    format!("Rewound {turns} turn{}", if turns == 1 { "" } else { "s" })
}

pub(crate) mod events;
pub(crate) mod rows;
#[cfg(test)]
mod tests;
