//! The sessions screen: every stored root session, grouped by project and newest first, to
//! resume, rename, pin or remove. It takes the whole screen while it is open.
//!
//! It holds what the listing read and what the person is doing with it, and reaches nothing: a
//! key that moves the screen to a session, or renames, pins or removes one, answers with what to
//! ask ([`SessionsAsk`]), which the screen asks of the runtime and tells back. Which sessions are
//! being removed is the screen's to know, since a removal outlasts the sessions screen that asked
//! for it; the sessions screen is shown them.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use crossterm::event::KeyEvent;
use meka_base::{
    conversation::TITLE_CHARS,
    text::{
        NAME_WIDTH, Precision, counted, display_width, format_age, format_timestamp,
        sanitize_to_line,
    },
};
use meka_host::render::{tui as draw, tui::gray};
use meka_runtime::{event::SessionRecord, handle::SettingChange};
use ratatui::{
    Frame,
    layout::{Position, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Clear, Paragraph},
};
use uuid::Uuid;

use super::{
    input::{Focus, SessionsAction, edit_line, paste_line, shorten_path_with_tilde},
    view::list_line,
};

/// The blank columns at the left edge of every row.
const MARGIN: usize = 1;
/// The columns a title keeps on a row however wide what follows it is.
const TITLE_FLOOR: usize = 16;
/// The most of a row the directory column may take, as a share of its width; a longer directory
/// is cut from its start, the end that repeats from row to row.
const DIRECTORY_SHARE: usize = 4;
/// The columns ahead of a title: the mark, which stands under the first letter of the group's
/// heading, and the blank after it.
const MARK_COLUMNS: usize = 2;
/// What stands for the title of a session nobody has said anything in.
const UNTITLED: &str = "(untitled)";
/// The columns of a session's title that the question about its removal quotes, at the most.
const MOST_QUOTED_COLUMNS: usize = 32;
/// And at the least, on a row too narrow for the question's words and its keys beside more.
const LEAST_QUOTED_COLUMNS: usize = 8;
/// What the rule under the list is drawn with.
const RULE: &str = "─";
/// The color of the mark on the session the screen is on.
const CURRENT_COLOR: Color = Color::Green;
/// The color of a session marked for removal, its mark and its title.
const MARKED_COLOR: Color = Color::Yellow;
/// The color of how the list stands on the last row (its marks, its removals, its filter),
/// which sets it apart from the keys after it.
const STATE_COLOR: Color = Color::Yellow;
/// The mark on the session the screen is on.
const CURRENT_MARK: &str = "●";
/// The mark on a session marked for removal.
const REMOVAL_MARK: &str = "+";
/// A key and what it does, as the last row labels it.
type KeyLabel = (&'static str, &'static str);
/// The keys of the list, most used first: a row too narrow for them all loses the last.
const KEYS: &[KeyLabel] = &[
    ("Enter", "resume"),
    ("r", "rename"),
    ("p", "pin"),
    ("Space", "mark"),
    ("d", "remove"),
    ("/", "filter"),
    ("[/]", "group"),
    ("q", "close"),
];
/// The keys while the filter is typed.
const FILTER_KEYS: &[KeyLabel] = &[("Enter", "resume"), ("Esc", "stop filtering")];
/// The keys of the title field.
const TITLE_KEYS: &[KeyLabel] = &[("Enter", "save"), ("Esc", "cancel")];
/// The keys the question about a removal takes.
const QUESTION_KEYS: &[KeyLabel] = &[("y", "remove"), ("any other key", "keeps")];

/// What a key asks of the screen, which alone reaches the runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SessionsAsk {
    Nothing,
    /// Close the sessions screen.
    Close,
    /// Move the screen to this session.
    Resume(Uuid),
    /// Change a label of this session: its title, or its pin.
    Change {
        id: Uuid,
        change: SettingChange,
    },
    /// Remove these sessions, in the order listed.
    Remove(Vec<Uuid>),
}

/// A stored session as the sessions screen lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Row {
    id: Uuid,
    /// Its title as stored; empty for a session nobody has said anything in.
    title: String,
    /// The title as a row draws it, on one line: what the screen can measure of it.
    title_line: String,
    /// Whether a person set the title, which is then what a rename starts from.
    title_set: bool,
    project: String,
    /// Its working directory, the home directory as `~`; empty for a session that records none.
    directory: String,
    /// The directory as a row draws it.
    directory_line: String,
    profile: String,
    created: Option<DateTime<Utc>>,
    updated: Option<DateTime<Utc>>,
    /// Whether it is pinned, which lists it among the pinned.
    pinned: bool,
    /// The time the listing orders it by among its like, as its row says it
    /// ([`meka_runtime::catalog::SessionSummary::listing_key`]).
    listed_by: String,
    turns: u64,
    /// What a filter is matched against: the title, the directory, the profile and the project
    /// as stored, in lowercase, a line each so no match runs from one into the next.
    searched: String,
}

impl Row {
    /// The row `record`'s session is listed as; none for a session whose row is not written.
    fn of(record: &SessionRecord) -> Option<Self> {
        let row = record.row.as_ref()?;
        let instant = |written: &str| {
            DateTime::parse_from_rfc3339(written)
                .ok()
                .map(|at| at.with_timezone(&Utc))
        };
        let directory = row
            .cwd
            .as_deref()
            .map(shorten_path_with_tilde)
            .unwrap_or_default();
        let (pinned, listed_by, _) = row.listing_key();
        let mut listed = Self {
            id: row.id,
            searched: String::new(),
            title_line: sanitize_to_line(&row.title, usize::MAX),
            title: row.title.clone(),
            title_set: row.title_set,
            project: row.project.clone(),
            directory_line: sanitize_to_line(&directory, usize::MAX),
            directory,
            profile: row.profile.clone(),
            created: instant(&row.created_at),
            updated: instant(&row.updated_at),
            pinned,
            listed_by: listed_by.to_string(),
            turns: row.turn_count,
        };
        listed.index();
        Some(listed)
    }

    /// Set what a filter is matched against from what the row holds.
    fn index(&mut self) {
        self.searched = [&self.title, &self.directory, &self.profile, &self.project]
            .map(|text| text.to_lowercase())
            .join("\n");
    }

    /// Keep the first words `held`, the row this one takes the place of, is labeled by: the
    /// listing read more of them than the record a change answers with carries, and no change
    /// the sessions screen makes moves them.
    fn keep_first_words_of(&mut self, held: &Self) {
        if !self.title_set && !held.title_set {
            self.title.clone_from(&held.title);
            self.title_line.clone_from(&held.title_line);
            self.index();
        }
    }

    /// Where the listing puts the row, the greatest first: the catalog's order
    /// ([`meka_runtime::catalog::SessionSummary::listing_key`]), which a row the screen changed is
    /// put back into without the listing being read again.
    fn rank(&self) -> (bool, &str, Uuid) {
        (self.pinned, &self.listed_by, self.id)
    }

    fn group(&self) -> Group {
        if self.pinned {
            Group::Pinned
        } else {
            Group::Project(self.project.clone())
        }
    }

    fn shown_title(&self) -> &str {
        if self.title_line.is_empty() {
            UNTITLED
        } else {
            &self.title_line
        }
    }

    fn age(&self, now: DateTime<Utc>) -> String {
        self.updated
            .map(|updated| format_age(updated, now))
            .unwrap_or_default()
    }

    /// Whether the row holds `words`, given in lowercase, in what a filter is matched against.
    fn holds(&self, words: &str) -> bool {
        self.searched.contains(words)
    }
}

/// What the list is grouped by.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Group {
    /// The pinned sessions, whatever project each is on.
    Pinned,
    /// The unpinned sessions on a project, by its name; on none, by the empty name.
    Project(String),
}

impl Group {
    /// Whether the group is of the sessions on no project.
    fn is_of_no_project(&self) -> bool {
        matches!(self, Self::Project(name) if name.is_empty())
    }

    fn name(&self) -> &str {
        match self {
            Self::Pinned => "Pinned",
            Self::Project(_) if self.is_of_no_project() => "No project",
            Self::Project(name) => name,
        }
    }
}

/// One line of the list.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Entry {
    /// A group's heading, with how many sessions the group holds.
    Heading { group: Group, sessions: usize },
    /// A session, by its place among the rows.
    Session(usize),
}

/// What the keys are for.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Mode {
    Browsing,
    /// The filter is being typed.
    Filtering,
    /// A title is being typed for this session.
    Renaming {
        id: Uuid,
        text: String,
    },
    /// Whether to remove these sessions is being asked.
    Confirming(Vec<Uuid>),
}

impl Mode {
    /// Whether the cursor moves over the list: not while a title is typed or a question asked,
    /// each of which is about the session it is on.
    fn moves_the_cursor(&self) -> bool {
        matches!(self, Self::Browsing | Self::Filtering)
    }
}

/// Where the cursor stood when the list was last laid out: on which line, and as which of the
/// sessions listed then. Nothing listed is the head of the list.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Place {
    line: usize,
    /// The sessions listed, in the list's order.
    listed: Vec<Uuid>,
    /// The cursor's place among them, counted from none.
    nth: usize,
}

impl Place {
    /// Which of `now`, the sessions listed in the list's order, takes the cursor's place when the
    /// session it was on has left the list, or moved to another group in it, where the cursor
    /// does not follow: the first that stood after it, or the nearest that stood before it.
    fn taken_by(&self, now: &[Uuid]) -> Option<usize> {
        let still: HashMap<Uuid, usize> = now.iter().copied().zip(0..).collect();
        let after = self.listed.iter().skip(self.nth + 1);
        let before = self.listed.iter().take(self.nth).rev();
        after.chain(before).find_map(|id| still.get(id).copied())
    }
}

/// The longest value each column holds but the age's, which the clock moves, in terminal columns.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Longest {
    title: usize,
    directory: usize,
    profile: usize,
}

/// The widths of a session row's columns, the same on every row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Columns {
    title: usize,
    /// 0 when no row has a directory or the row is too narrow for one.
    directory: usize,
    /// 0 on a row too narrow to carry one.
    profile: usize,
    /// The age column's, right-aligned.
    age: usize,
}

impl Columns {
    /// The columns of a row `width` wide whose values are at most `longest`, its ages at most
    /// `age`: the directory takes at most its share of the row, the profile at most a name's
    /// width, the age what its longest needs, and the title what its longest needs of the rest,
    /// so the facts stand beside the titles and not at the far edge of a row the titles do not
    /// fill. A title left under its floor drops the directory column, then the profile; the age
    /// stays, so a row always says when.
    fn fit(width: usize, longest: Longest, age: usize) -> Self {
        let mut columns = Self {
            title: 0,
            directory: longest.directory.min(width / DIRECTORY_SHARE),
            profile: longest.profile.min(NAME_WIDTH),
            age,
        };
        let least = longest.title.min(TITLE_FLOOR);
        if columns.title_room(width) < least {
            columns.directory = 0;
        }
        if columns.title_room(width) < least {
            columns.profile = 0;
        }
        columns.title = columns.title_room(width).max(least).min(longest.title);
        columns
    }

    /// What the title has on a row `width` wide: the rest after the margin, the mark, the two
    /// columns the facts stand off by, and the one they keep clear of the right edge.
    fn title_room(&self, width: usize) -> usize {
        let around = MARGIN + MARK_COLUMNS + 2 + draw::RIGHT_MARGIN;
        width.saturating_sub(around + self.facts_width())
    }

    /// The columns the facts take together: the ones present, two apart.
    fn facts_width(&self) -> usize {
        let present = [self.directory, self.profile, self.age]
            .into_iter()
            .filter(|columns| *columns > 0);
        present.clone().sum::<usize>() + 2 * present.count().saturating_sub(1)
    }

    /// One row's facts in their columns: the directory padded to its column, or cut from its
    /// start so its tail stays; the profile padded or cut at its end; the age right-aligned.
    fn facts(&self, directory: &str, profile: &str, age: &str) -> String {
        let blanks =
            |text: &str, columns: usize| " ".repeat(columns.saturating_sub(display_width(text)));
        let mut cells = Vec::new();
        if self.directory > 0 {
            let directory = draw::cut_text_start(directory, self.directory);
            cells.push(format!("{directory}{}", blanks(&directory, self.directory)));
        }
        if self.profile > 0 {
            let profile = draw::cut_text(profile, self.profile);
            cells.push(format!("{profile}{}", blanks(&profile, self.profile)));
        }
        cells.push(format!("{}{age}", blanks(age, self.age)));
        cells.join("  ")
    }
}

/// The sessions screen's state between frames.
pub(crate) struct Sessions {
    /// Every session read so far, in the listing's order.
    rows: Vec<Row>,
    /// The session the screen is on; none while that one has no row yet.
    current: Option<Uuid>,
    /// The sessions marked for removal.
    marked: HashSet<Uuid>,
    /// What narrows the list; nothing when it is empty.
    filter: String,
    mode: Mode,
    /// The session the cursor is on.
    cursor: Option<Uuid>,
    /// Where the cursor stood, which is where it stays when the session it was on leaves the
    /// list or its group ([`Place::taken_by`]).
    place: Place,
    /// The first line of the list on screen.
    top: usize,
    /// Where the list was last drawn: its height is how far a page moves, and a click is mapped
    /// through it.
    list: Rect,
    /// What the screen has to say back, a refusal or an answer that landed here, in place of the
    /// details of the session under the cursor until the next key or act of the pointer.
    notice: Option<String>,
    /// Whether a key or the pointer has acted on the sessions screen yet. Until one has, each page
    /// that lands places the cursor again, since a page read later can list the session the
    /// screen is on, or a group above the one the cursor stands in.
    touched: bool,
    longest: Longest,
}

impl Sessions {
    /// The sessions screen with nothing listed yet, opened from the session `current`.
    pub(crate) fn new(current: Option<Uuid>) -> Self {
        Self {
            rows: Vec::new(),
            current,
            marked: HashSet::new(),
            filter: String::new(),
            mode: Mode::Browsing,
            cursor: None,
            place: Place::default(),
            top: 0,
            list: Rect::default(),
            notice: None,
            touched: false,
            longest: Longest::default(),
        }
    }

    /// Take sessions as the store has them now, a page of the listing or the record a change
    /// answered with: each takes the place of the row listed under its id, so a session the
    /// listing reaches twice, as one unpinned between two pages is, is listed once. Until a key or
    /// the pointer has acted on the sessions screen, the cursor is on the session the screen is
    /// on, or on the first listed while that one is not. From then on a session the cursor is on
    /// that changes group is not followed there: the cursor stays in its place, unless a title is
    /// being typed for the session or a question asked about it.
    pub(crate) fn take<'record>(
        &mut self,
        records: impl IntoIterator<Item = &'record SessionRecord>,
    ) {
        let under_cursor = self.row_at_cursor().map(|row| (row.id, row.group()));
        let mut taken: HashMap<Uuid, Row> = records
            .into_iter()
            .filter_map(Row::of)
            .map(|row| (row.id, row))
            .collect();
        self.rows.retain(|held| match taken.get_mut(&held.id) {
            Some(row) => {
                row.keep_first_words_of(held);
                false
            }
            None => true,
        });
        self.rows.extend(taken.into_values());
        self.rows.sort_by(|a, b| b.rank().cmp(&a.rank()));
        self.measure();
        if !self.touched {
            let listed = self.listed();
            self.cursor = self
                .current
                .filter(|current| listed.contains(current))
                .or(listed.first().copied());
        } else if self.mode.moves_the_cursor()
            && let Some((id, group)) = under_cursor
            && self
                .rows
                .iter()
                .any(|row| row.id == id && row.group() != group)
        {
            self.cursor = None;
        }
        self.settle();
    }

    /// The screen is on the session `current` from now.
    pub(crate) fn set_current(&mut self, current: Option<Uuid>) {
        self.current = current;
    }

    /// Whether the cursor is on session `id`.
    pub(crate) fn cursor_is_on(&self, id: Uuid) -> bool {
        self.cursor == Some(id)
    }

    /// The sessions `gone` have been removed: they leave the list, and its marks.
    pub(crate) fn removed(&mut self, gone: &[Uuid]) {
        self.rows.retain(|row| !gone.contains(&row.id));
        self.marked.retain(|id| !gone.contains(id));
        self.measure();
        self.settle();
    }

    /// Say `notice`, a refusal or an answer, in place of the details of the session under the
    /// cursor until the next key or act of the pointer.
    pub(crate) fn say(&mut self, notice: String) {
        self.notice = Some(notice);
    }

    /// A key was pressed, whatever it does here: what was said has been read.
    pub(crate) fn clear_notice(&mut self) {
        self.notice = None;
    }

    /// Where a key lands.
    pub(crate) fn focus(&self) -> Focus {
        match self.mode {
            Mode::Browsing => Focus::Sessions,
            Mode::Filtering => Focus::SessionsFilter,
            Mode::Renaming { .. } => Focus::SessionsTitle,
            Mode::Confirming(_) => Focus::SessionsQuestion,
        }
    }

    /// What `action` does, and what it asks of the screen: the key table hands each focus the
    /// actions that mean something in it. The sessions in `removing`, whose removal is asked and
    /// not answered yet, take no key.
    pub(crate) fn act(&mut self, action: SessionsAction, removing: &HashSet<Uuid>) -> SessionsAsk {
        self.touch();
        let page = isize::try_from(self.room().saturating_sub(1).max(1)).unwrap_or(isize::MAX);
        let mut asked = SessionsAsk::Nothing;
        match action {
            SessionsAction::Accept => asked = self.accept(removing),
            SessionsAction::SaveTitle => asked = self.retitle(),
            SessionsAction::Confirm => asked = self.confirm(),
            SessionsAction::Back => asked = self.back(),
            SessionsAction::Close => asked = SessionsAsk::Close,
            SessionsAction::Pin => asked = self.pin(removing),
            SessionsAction::Previous => self.step(-1),
            SessionsAction::Next => self.step(1),
            SessionsAction::HalfPageUp => self.step(-(page / 2).max(1)),
            SessionsAction::HalfPageDown => self.step((page / 2).max(1)),
            SessionsAction::PageUp => self.step(-page),
            SessionsAction::PageDown => self.step(page),
            SessionsAction::First => self.step(isize::MIN),
            SessionsAction::Last => self.step(isize::MAX),
            SessionsAction::PreviousGroup => self.jump_group(false),
            SessionsAction::NextGroup => self.jump_group(true),
            SessionsAction::Rename => self.rename(removing),
            SessionsAction::Mark => self.mark(removing),
            SessionsAction::Remove => self.ask_removal(removing),
            SessionsAction::Filter => self.mode = Mode::Filtering,
        }
        self.settle();
        asked
    }

    /// A key typed into the field, the filter's or the title's, as [`edit_line`] takes one. A
    /// filter that changes puts the cursor back on its first match.
    pub(crate) fn type_key(&mut self, key: KeyEvent) {
        self.edit_field(|text| edit_line(text, &key));
    }

    /// A paste lands in the field as [`paste_line`] takes one; with no field open there is nowhere
    /// to put it.
    pub(crate) fn paste(&mut self, pasted: &str) {
        self.edit_field(|text| paste_line(text, pasted));
    }

    /// The wheel moves the cursor `rows` down, or up when negative.
    pub(crate) fn wheel(&mut self, rows: isize) {
        if self.mode.moves_the_cursor() {
            self.touch();
            self.step(rows);
            self.settle();
        }
    }

    /// A click on a line of the list puts the cursor on it.
    pub(crate) fn click(&mut self, column: u16, row: u16) {
        if !self.mode.moves_the_cursor() || !self.list.contains(Position::new(column, row)) {
            return;
        }
        let line = self.top + usize::from(row - self.list.y);
        if let Some(id) = self
            .entries()
            .get(line)
            .and_then(|entry| self.session_at(entry))
        {
            self.touch();
            self.cursor = Some(id);
            self.settle();
        }
    }

    /// Draw the sessions screen into `area`: the list, the sessions in `removing` dimmed; then a
    /// rule; then a row for the details of the session under the cursor or what was last said;
    /// then a row for the keys, the field or the question.
    pub(crate) fn draw(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        now: DateTime<Utc>,
        removing: &HashSet<Uuid>,
    ) {
        frame.render_widget(Clear, area);
        self.list = Rect {
            height: area.height.saturating_sub(3),
            ..area
        };
        let entries = self.settle();
        let width = usize::from(area.width);
        let age = self
            .rows
            .iter()
            .map(|row| display_width(&row.age(now)))
            .max()
            .unwrap_or(0);
        let columns = Columns::fit(width, self.longest, age);
        let mut lines: Vec<Line<'static>> = entries
            .iter()
            .enumerate()
            .skip(self.top)
            .take(self.room())
            .map(|(line, entry)| {
                let picked = self.cursor.is_some() && line == self.place.line;
                self.line(entry, picked, &columns, width, now, removing)
            })
            .collect();
        if entries.is_empty() {
            let nothing = if self.filter.is_empty() {
                "No sessions"
            } else {
                "No sessions match"
            };
            lines.push(edged(vec![Span::styled(nothing, gray())], width));
        }
        frame.render_widget(Paragraph::new(lines), self.list);
        self.draw_what_is_said(frame, area);
        self.draw_last_row(frame, area, removing.len());
    }

    /// Above the last row: the rule under the list, then the details of the session under the
    /// cursor, or what was last said, on as many rows as its words take. What takes more than one
    /// covers the list's last rows until the next key or act of the pointer: the list keeps its
    /// height, so a page moves as far whatever is said. On a screen with no row for both, the rule
    /// gives way.
    fn draw_what_is_said(&self, frame: &mut Frame<'_>, area: Rect) {
        let width = usize::from(area.width);
        let mut said: Vec<Line<'static>> = match &self.notice {
            Some(notice) => {
                let notice = Span::styled(notice.clone(), Style::default().fg(Color::Yellow));
                draw::wrap_line(&Line::from(notice), text_room(width).max(1))
                    .into_iter()
                    .map(|line| edged(line.spans, width))
                    .collect()
            }
            None => {
                let details = self.details().unwrap_or_default();
                vec![edged(vec![Span::styled(details, gray())], width)]
            }
        };
        let above = usize::from(area.height.saturating_sub(1));
        if said.len() < above {
            said.insert(0, Line::from(Span::styled(RULE.repeat(width), gray())));
        }
        let rows = u16::try_from(said.len().min(above)).unwrap_or(u16::MAX);
        let over = Rect {
            y: area.y + area.height.saturating_sub(1 + rows),
            height: rows,
            ..area
        };
        frame.render_widget(Clear, over);
        frame.render_widget(Paragraph::new(said), over);
    }

    /// The last row: the keys, after the field or the question when one is open, the terminal's
    /// cursor at the end of what is typed.
    fn draw_last_row(&self, frame: &mut Frame<'_>, area: Rect, removing: usize) {
        let width = usize::from(area.width);
        let last_row = Rect {
            y: area.y + area.height.saturating_sub(1),
            height: 1.min(area.height),
            ..area
        };
        let (said, keys) = self.footer(text_room(width), removing);
        let said_columns = display_width(&said);
        let said_style = match self.mode {
            Mode::Browsing => Style::default().fg(STATE_COLOR),
            _ => Style::default(),
        };
        let mut spans = vec![Span::styled(said, said_style)];
        if said_columns > 0 {
            spans.push(Span::raw("  "));
        }
        spans.extend(key_spans(keys));
        frame.render_widget(Paragraph::new(edged(spans, width)), last_row);
        if matches!(self.mode, Mode::Filtering | Mode::Renaming { .. }) {
            let column = u16::try_from(MARGIN + said_columns).unwrap_or(u16::MAX);
            frame.set_cursor_position((
                area.x
                    .saturating_add(column.min(area.width.saturating_sub(1))),
                last_row.y,
            ));
        }
    }

    /// A key or the pointer has done something here: the cursor is the person's from now on, and
    /// what was said has been read.
    fn touch(&mut self) {
        self.touched = true;
        self.clear_notice();
    }

    /// The rows the list has on screen.
    fn room(&self) -> usize {
        usize::from(self.list.height)
    }

    /// The list, line by line: each group's heading, then its sessions. The pinned come first,
    /// then each project by its newest session, as the rows' order has them, then the sessions on
    /// no project. A filter keeps the sessions that hold its words.
    fn entries(&self) -> Vec<Entry> {
        let words = self.filter.to_lowercase();
        let mut groups: Vec<(Group, Vec<usize>)> = Vec::new();
        for (index, row) in self.rows.iter().enumerate() {
            if !words.is_empty() && !row.holds(&words) {
                continue;
            }
            let group = row.group();
            match groups.iter_mut().find(|(known, _)| *known == group) {
                Some((_, members)) => members.push(index),
                None => groups.push((group, vec![index])),
            }
        }
        groups.sort_by_key(|(group, _)| group.is_of_no_project());
        let mut entries = Vec::new();
        for (group, members) in groups {
            entries.push(Entry::Heading {
                group,
                sessions: members.len(),
            });
            entries.extend(members.into_iter().map(Entry::Session));
        }
        entries
    }

    /// The session `entry` lists; none for a heading, which the cursor passes over.
    fn session_at(&self, entry: &Entry) -> Option<Uuid> {
        match entry {
            Entry::Heading { .. } => None,
            Entry::Session(index) => self.rows.get(*index).map(|row| row.id),
        }
    }

    /// The sessions listed, in the list's order.
    fn listed(&self) -> Vec<Uuid> {
        self.entries()
            .iter()
            .filter_map(|entry| self.session_at(entry))
            .collect()
    }

    /// The session listed under `id`.
    fn row(&self, id: Uuid) -> Option<&Row> {
        self.rows.iter().find(|row| row.id == id)
    }

    /// The session the cursor is on, if it is on one.
    fn row_at_cursor(&self) -> Option<&Row> {
        self.cursor.and_then(|id| self.row(id))
    }

    /// The session the cursor is on, unless it is in `removing`.
    fn row_to_act_on(&self, removing: &HashSet<Uuid>) -> Option<&Row> {
        self.row_at_cursor()
            .filter(|row| !removing.contains(&row.id))
    }

    /// Measure the columns the rows need.
    fn measure(&mut self) {
        let longest = |text: fn(&Row) -> &str| {
            self.rows
                .iter()
                .map(|row| display_width(text(row)))
                .max()
                .unwrap_or(0)
        };
        self.longest = Longest {
            title: longest(Row::shown_title),
            directory: longest(|row| &row.directory_line),
            profile: longest(|row| &row.profile),
        };
    }

    /// Lay the list out, put the cursor on a session it holds, and bring that into view, a
    /// group's heading with its first session. A cursor whose session has left the list, or
    /// moved to another group in it, stays in its place: on the first session after it that is
    /// still listed, or on the nearest before it.
    fn settle(&mut self) -> Vec<Entry> {
        let entries = self.entries();
        let (lines, listed): (Vec<usize>, Vec<Uuid>) = entries
            .iter()
            .enumerate()
            .filter_map(|(line, entry)| Some((line, self.session_at(entry)?)))
            .unzip();
        let nth = listed
            .iter()
            .position(|id| Some(*id) == self.cursor)
            .or_else(|| self.place.taken_by(&listed))
            .unwrap_or(0);
        let (Some(line), Some(id)) = (lines.get(nth).copied(), listed.get(nth).copied()) else {
            (self.cursor, self.top) = (None, 0);
            return entries;
        };
        self.cursor = Some(id);
        self.place = Place { line, listed, nth };
        let (line, room) = (self.place.line, self.room());
        let under_heading =
            line > 0 && matches!(entries.get(line - 1), Some(Entry::Heading { .. }));
        let first = line - usize::from(under_heading);
        if first < self.top {
            self.top = first;
        }
        if room > 0 && line >= self.top + room {
            self.top = line + 1 - room;
        }
        self.top = self.top.min(entries.len().saturating_sub(room));
        entries
    }

    /// Move the cursor `sessions` down the list, or up when negative, as far as the list goes.
    fn step(&mut self, sessions: isize) {
        let listed = self.listed();
        let at = listed
            .iter()
            .position(|id| Some(*id) == self.cursor)
            .unwrap_or(0);
        let to = at
            .saturating_add_signed(sessions)
            .min(listed.len().saturating_sub(1));
        self.cursor = listed.get(to).copied();
    }

    /// Move the cursor to the first session of the next group, or back to the first of the one it
    /// is in and, from there, of the one before.
    fn jump_group(&mut self, forward: bool) {
        let entries = self.entries();
        let mut headings = entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| matches!(entry, Entry::Heading { .. }))
            .map(|(line, _)| line);
        let heading = if forward {
            headings.find(|heading| *heading > self.place.line)
        } else {
            headings.rfind(|heading| heading + 1 < self.place.line)
        };
        if let Some(id) = heading
            .and_then(|heading| entries.get(heading + 1))
            .and_then(|entry| self.session_at(entry))
        {
            self.cursor = Some(id);
        }
    }

    /// Enter: resume the session under the cursor, the one the screen is on by closing. A resume
    /// asked while the filter is typed leaves the field, since the keys are the list's again
    /// while the screen moves.
    fn accept(&mut self, removing: &HashSet<Uuid>) -> SessionsAsk {
        if self.cursor.is_some() && self.cursor == self.current {
            return SessionsAsk::Close;
        }
        match self.row_to_act_on(removing).map(|row| row.id) {
            Some(id) => {
                self.mode = Mode::Browsing;
                SessionsAsk::Resume(id)
            }
            None => SessionsAsk::Nothing,
        }
    }

    /// Start typing a title for the session under the cursor: from the one a person set, or from
    /// nothing where the session is labeled by its first words, which nobody wrote as a title.
    fn rename(&mut self, removing: &HashSet<Uuid>) {
        if let Some(row) = self.row_to_act_on(removing) {
            self.mode = Mode::Renaming {
                id: row.id,
                text: if row.title_set {
                    row.title.clone()
                } else {
                    String::new()
                },
            };
        }
    }

    /// Take the title typed: an empty one labels the session by its first words again, and asks
    /// nothing where it is labeled so already.
    fn retitle(&mut self) -> SessionsAsk {
        let Mode::Renaming { id, text } = &self.mode else {
            return SessionsAsk::Nothing;
        };
        let (id, title) = (*id, text.trim().to_string());
        self.mode = Mode::Browsing;
        let set = self.row(id).is_some_and(|row| row.title_set);
        if title.is_empty() && !set {
            return SessionsAsk::Nothing;
        }
        SessionsAsk::Change {
            id,
            change: SettingChange::Title((!title.is_empty()).then_some(title)),
        }
    }

    /// Ask for the pin the session under the cursor does not have.
    fn pin(&self, removing: &HashSet<Uuid>) -> SessionsAsk {
        self.row_to_act_on(removing)
            .map_or(SessionsAsk::Nothing, |row| SessionsAsk::Change {
                id: row.id,
                change: SettingChange::Pinned(!row.pinned),
            })
    }

    /// Mark the session under the cursor for removal, or unmark it, and move on to the next.
    fn mark(&mut self, removing: &HashSet<Uuid>) {
        let Some(id) = self.row_to_act_on(removing).map(|row| row.id) else {
            return;
        };
        if !self.marked.remove(&id) {
            self.marked.insert(id);
        }
        self.step(1);
    }

    /// Ask whether to remove the marked sessions, in the order listed, or the one under the
    /// cursor when none is marked.
    fn ask_removal(&mut self, removing: &HashSet<Uuid>) {
        let targets: Vec<Uuid> = if self.marked.is_empty() {
            match self.row_to_act_on(removing) {
                Some(row) => vec![row.id],
                None => return,
            }
        } else {
            self.rows
                .iter()
                .filter(|row| self.marked.contains(&row.id))
                .map(|row| row.id)
                .collect()
        };
        if !targets.is_empty() {
            self.mode = Mode::Confirming(targets);
        }
    }

    /// `y` at the question: the sessions asked about are to be removed, and are marked no more.
    fn confirm(&mut self) -> SessionsAsk {
        let Mode::Confirming(targets) = &self.mode else {
            return SessionsAsk::Nothing;
        };
        let targets = targets.clone();
        self.mode = Mode::Browsing;
        self.marked.retain(|id| !targets.contains(id));
        SessionsAsk::Remove(targets)
    }

    /// Esc: leave the field or the question; with neither open, clear the filter, then the marks,
    /// then close the sessions screen. The cursor stays on its session as the filter goes.
    fn back(&mut self) -> SessionsAsk {
        if self.mode != Mode::Browsing {
            self.mode = Mode::Browsing;
        } else if !self.filter.is_empty() {
            self.filter.clear();
        } else if !self.marked.is_empty() {
            self.marked.clear();
        } else {
            return SessionsAsk::Close;
        }
        SessionsAsk::Nothing
    }

    /// Change the text of the field being typed, if one is, by `edit`, which answers whether it
    /// changed. A filter that changes puts the cursor back on its first match, and a title takes
    /// no more characters than a session's may have.
    fn edit_field(&mut self, edit: impl FnOnce(&mut String) -> bool) {
        self.touch();
        match &mut self.mode {
            Mode::Filtering => {
                if edit(&mut self.filter) {
                    (self.cursor, self.place) = (None, Place::default());
                }
                self.settle();
            }
            Mode::Renaming { text, .. } => {
                edit(text);
                if let Some((end, _)) = text.char_indices().nth(TITLE_CHARS) {
                    text.truncate(end);
                }
            }
            Mode::Browsing | Mode::Confirming(_) => {}
        }
    }

    /// One line of the list, `width` wide, a session in `removing` dimmed.
    fn line(
        &self,
        entry: &Entry,
        picked: bool,
        columns: &Columns,
        width: usize,
        now: DateTime<Utc>,
        removing: &HashSet<Uuid>,
    ) -> Line<'static> {
        match entry {
            Entry::Heading { group, sessions } => edged(
                vec![
                    Span::styled(
                        group.name().to_string(),
                        gray().add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(format!("  {sessions}"), gray()),
                ],
                width,
            ),
            Entry::Session(index) => {
                let Some(row) = self.rows.get(*index) else {
                    return Line::default();
                };
                let plain = Style::default();
                let (mark, mark_style, title_style) = if self.marked.contains(&row.id) {
                    let marked = plain.fg(MARKED_COLOR);
                    (REMOVAL_MARK, marked, marked)
                } else if Some(row.id) == self.current {
                    (CURRENT_MARK, plain.fg(CURRENT_COLOR), plain)
                } else {
                    (" ", plain, plain)
                };
                let title = draw::cut_text(row.shown_title(), columns.title);
                let gap = columns.title.saturating_sub(display_width(&title)) + 2;
                let facts = columns.facts(&row.directory_line, &row.profile, &row.age(now));
                let spans = vec![
                    Span::raw(" ".repeat(MARGIN)),
                    Span::styled(mark, mark_style),
                    Span::styled(format!(" {title}"), title_style),
                    Span::styled(format!("{:gap$}{facts}", ""), gray()),
                ];
                let line = list_line(spans, picked, width);
                if removing.contains(&row.id) {
                    line.patch_style(gray())
                } else {
                    line
                }
            }
        }
    }

    /// What the row above the keys says of a session: the id a command takes, and what the list
    /// has no column for. The session is the one under the cursor, or the one a title is typed
    /// for or the question is about, which the cursor is not always on: a filter lets go of a
    /// session whose title changes under it. A question about several says nothing.
    fn details(&self) -> Option<String> {
        let row = match &self.mode {
            Mode::Renaming { id, .. } => self.row(*id),
            Mode::Confirming(targets) => match targets.as_slice() {
                [id] => self.row(*id),
                _ => None,
            },
            Mode::Browsing | Mode::Filtering => self.row_at_cursor(),
        }?;
        let mut details = vec![row.id.to_string()];
        if !row.project.is_empty() {
            details.push(row.project.clone());
        }
        details.push(counted(row.turns, "turn", "turns"));
        if let Some(created) = row.created {
            details.push(format!(
                "created {}",
                format_timestamp(created, Precision::Minutes)
            ));
        }
        Some(details.join(" · "))
    }

    /// The last row, `room` columns of it: what is being typed or asked, or how the list stands,
    /// and the keys that go with it. `removing` is how many sessions are being removed. A field
    /// longer than the row shows its end, where the next key lands, and the title a question quotes
    /// gives way to the question's words and its keys.
    fn footer(&self, room: usize, removing: usize) -> (String, &'static [KeyLabel]) {
        let field = |typed: String| draw::cut_text_start(&typed, room.saturating_sub(1));
        match &self.mode {
            Mode::Browsing => {
                let mut state = Vec::new();
                if !self.marked.is_empty() {
                    state.push(format!("{} marked", self.marked.len()));
                }
                if removing > 0 {
                    state.push(format!("{removing} being removed"));
                }
                if !self.filter.is_empty() {
                    state.push(format!("/{}", self.filter));
                }
                (state.join(" · "), KEYS)
            }
            Mode::Filtering => (field(format!("/{}", self.filter)), FILTER_KEYS),
            Mode::Renaming { text, .. } => (field(format!("Title: {text}")), TITLE_KEYS),
            Mode::Confirming(targets) => {
                let question = match targets.as_slice() {
                    [id] => {
                        let about = |title: &str| format!("Remove '{title}' and its sub-agents?");
                        let title = self.row(*id).map_or(UNTITLED, Row::shown_title);
                        let keys = Line::from(key_spans(QUESTION_KEYS)).width();
                        let around = display_width(&about("")) + 2 + keys;
                        let quoted = room
                            .saturating_sub(around)
                            .clamp(LEAST_QUOTED_COLUMNS, MOST_QUOTED_COLUMNS);
                        about(&draw::cut_text(title, quoted))
                    }
                    several => {
                        format!("Remove {} sessions and their sub-agents?", several.len())
                    }
                };
                (question, QUESTION_KEYS)
            }
        }
    }
}

/// `keys` as the last row says them: each key in the terminal's foreground and what it does
/// dimmed, so the keys are what the eye finds.
fn key_spans(keys: &[KeyLabel]) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    for (index, (key, does)) in keys.iter().enumerate() {
        if index > 0 {
            spans.push(Span::styled(" · ", gray()));
        }
        spans.push(Span::raw(*key));
        spans.push(Span::styled(format!(" {does}"), gray()));
    }
    spans
}

/// The columns a row `width` wide has for text between its margins.
fn text_room(width: usize) -> usize {
    width.saturating_sub(MARGIN + draw::RIGHT_MARGIN)
}

/// `said` on a row of its own after the margin, cut a column short of the right edge.
fn edged(mut said: Vec<Span<'static>>, width: usize) -> Line<'static> {
    said.insert(0, Span::raw(" ".repeat(MARGIN)));
    draw::cut_line(Line::from(said), width.saturating_sub(draw::RIGHT_MARGIN))
}

#[cfg(test)]
mod tests;
