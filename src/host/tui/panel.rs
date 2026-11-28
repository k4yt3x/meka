//! The bottom panel: what a slash command shows, or a question asks, in place of the composer and
//! the status row until it is closed. Nothing drawn here enters the transcript, which is what
//! keeps a `/status` from being a row of history every time it is asked.
//!
//! One shape serves two uses: a body to read (`/help`, `/status`, a listing, a refusal) and a
//! body with choices to pick from (`/permission`, `/profile`, the approval prompt). It wears the
//! composer's background, since it stands where the composer stood and is a layer over the
//! transcript, not part of it.
//!
//! A body longer than its rows is read through a [`BodyScroll`], here and in the question that
//! takes a typed answer, so whatever cuts a body can scroll it and says how much is out of view.

use meka_host::render::{
    tui as draw,
    tui::{TEXT_EDGE, gray},
};
use ratatui::{
    Frame,
    layout::Rect,
    style::Style,
    text::{Line, Span, Text},
    widgets::{Clear, Paragraph},
};

/// One thing a panel offers to pick.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Choice {
    pub(crate) label: String,
    /// The letter that picks it without moving the cursor, shown after the label.
    pub(crate) key: Option<char>,
    /// What it is, shown after the label in place of a key.
    pub(crate) description: Option<String>,
}

/// Where a body longer than its rows is read from.
#[derive(Debug, Default)]
pub(crate) struct BodyScroll {
    /// The first body row on screen.
    first: usize,
    /// The body rows the last frame had room for: the most a page moves, so paging skips none.
    room: usize,
    /// The rows the body had on the last frame.
    rows: usize,
}

impl BodyScroll {
    /// `delta` rows down, or up when it is negative.
    pub(crate) fn scroll_by(&mut self, delta: isize) {
        self.first = if delta < 0 {
            self.first.saturating_sub(delta.unsigned_abs())
        } else {
            self.first.saturating_add(delta.unsigned_abs())
        };
    }

    /// A page of `rows` up, or of the rows on screen where those are fewer.
    pub(crate) fn page_up(&mut self, rows: usize) {
        self.first = self.first.saturating_sub(self.page(rows));
    }

    /// A page of `rows` down, or of the rows on screen where those are fewer.
    pub(crate) fn page_down(&mut self, rows: usize) {
        self.first = self.first.saturating_add(self.page(rows));
    }

    fn page(&self, rows: usize) -> usize {
        rows.min(self.room).max(1)
    }

    /// The top of the body.
    pub(crate) fn scroll_to_top(&mut self) {
        self.first = 0;
    }

    /// The end of the body, which the next frame clamps to.
    pub(crate) fn scroll_to_end(&mut self) {
        self.first = usize::MAX;
    }

    /// The rows a frame with `room` for a body of `rows` shows, the position held inside the
    /// body.
    pub(crate) fn window(&mut self, rows: usize, room: usize) -> std::ops::Range<usize> {
        self.room = room;
        self.rows = rows;
        self.first = self.first.min(rows.saturating_sub(room));
        self.first..self.first.saturating_add(room).min(rows)
    }

    /// Whether a key that scrolls the body has anything to bring into view: the last frame
    /// showed some of it and not all.
    pub(crate) fn is_scrollable(&self) -> bool {
        self.room > 0 && self.rows > self.room
    }
}

/// What a footer says of a body of `rows` with only `shown` on screen: the keys that bring the
/// rest in, and how many rows there are each way. `None` for a body all in view, and for one
/// with no row on screen, where no key brings one in.
pub(crate) fn out_of_view_note(
    keys: &str,
    rows: usize,
    shown: &std::ops::Range<usize>,
) -> Option<String> {
    let (above, below) = (shown.start, rows.saturating_sub(shown.end));
    if shown.is_empty() || (above == 0 && below == 0) {
        return None;
    }
    let mut note = format!("{keys} scroll");
    if above > 0 {
        note.push_str(&format!(" · {above} above"));
    }
    if below > 0 {
        note.push_str(&format!(" · {below} below"));
    }
    Some(note)
}

/// The panel's state between frames.
pub(crate) struct Panel {
    /// A first row naming what the panel is about, where the user did not type it: the approval
    /// prompt's call.
    heading: Option<Line<'static>>,
    /// Whether the body's rows are set in from the edge when drawn: a text panel's are, where
    /// a picker's body comes as rows drawn the way the transcript draws them.
    body_at_edge: bool,
    /// What has been typed to filter the choices, for a picker that can be filtered; `None` for
    /// one that cannot, where a typed letter or digit is a pick.
    filter: Option<String>,
    /// Whether typed keys go to the filter. A picker that can filter opens browsing, where keys
    /// move and pick as in any panel; `/` starts typing and Esc stops it, keeping the text.
    typing: bool,
    /// Where each choice's description stands.
    facts: super::view::ListLayout,
    /// The choice rows the last frame had room for: the page PgUp and PgDn move the pick by.
    page_rows: usize,
    body: Vec<Line<'static>>,
    /// The body wrapped at the width it was last drawn at.
    wrapped: Option<(usize, Vec<Line<'static>>)>,
    choices: Vec<Choice>,
    picked: usize,
    scroll: BodyScroll,
}

impl Panel {
    /// A panel over text as a command printed it, escapes included. An indent the whole body
    /// shares is taken off, since the panel supplies the edge: a report printed for a terminal
    /// indents its rows under a heading the panel does without.
    pub(crate) fn with_text(text: &str) -> Self {
        let text = text.trim_end_matches('\n');
        let shared = text
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| line.len() - line.trim_start_matches(' ').len())
            .min()
            .unwrap_or(0);
        let dedented: Vec<&str> = text
            .lines()
            .map(|line| line.get(shared..).unwrap_or(""))
            .collect();
        Self {
            heading: None,
            body: draw::ansi_lines(&dedented.join("\n"), usize::MAX),
            body_at_edge: true,
            filter: None,
            typing: false,
            facts: super::view::ListLayout::Column,
            page_rows: 1,
            wrapped: None,
            choices: Vec::new(),
            picked: 0,
            scroll: BodyScroll::default(),
        }
    }

    /// A panel over rows with something to pick under them, the cursor on `picked`.
    pub(crate) fn with_choices(
        body: Vec<Line<'static>>,
        choices: Vec<Choice>,
        picked: usize,
    ) -> Self {
        Self {
            heading: None,
            body,
            body_at_edge: false,
            filter: None,
            typing: false,
            facts: super::view::ListLayout::Column,
            page_rows: 1,
            wrapped: None,
            picked: picked.min(choices.len().saturating_sub(1)),
            choices,
            scroll: BodyScroll::default(),
        }
    }

    /// The same panel opened at the end of its body, where the newest of a log is.
    pub(crate) fn scrolled_to_end(mut self) -> Self {
        self.scroll.scroll_to_end();
        self
    }

    /// The same panel with a first row naming what it is about.
    pub(crate) fn with_heading(mut self, heading: impl Into<Line<'static>>) -> Self {
        self.heading = Some(heading.into());
        self
    }

    /// The same panel with a filter `/` starts typing into, for a list too long to pick from by
    /// eye.
    pub(crate) fn with_filter(mut self) -> Self {
        self.filter = Some(String::new());
        self
    }

    /// Whether `/` has a filter to start typing into.
    pub(crate) fn can_filter(&self) -> bool {
        self.filter.is_some()
    }

    /// Whether typed keys go to the filter now.
    pub(crate) fn is_typing(&self) -> bool {
        self.typing
    }

    /// `/`: typed keys go to the filter from here, on a panel that has one.
    pub(crate) fn start_filtering(&mut self) {
        if self.can_filter() {
            self.typing = true;
        }
    }

    /// Stop typing; what was typed stays and keeps filtering.
    pub(crate) fn stop_filtering(&mut self) {
        self.typing = false;
    }

    /// The same panel with each choice's description flush with the right edge, for facts read
    /// as a column of their own beside a title of any length.
    pub(crate) fn with_facts_at_the_edge(mut self) -> Self {
        self.facts = super::view::ListLayout::Edge;
        self
    }

    /// Whether there is something to pick, as against a body only read.
    pub(crate) fn has_choices(&self) -> bool {
        !self.choices.is_empty()
    }

    /// The choices the typed text lets through, as their places among all of them; every choice
    /// where nothing filters.
    fn shown(&self) -> Vec<usize> {
        match self.filter.as_deref().filter(|filter| !filter.is_empty()) {
            None => (0..self.choices.len()).collect(),
            Some(filter) => {
                let filter = filter.to_lowercase();
                self.choices
                    .iter()
                    .enumerate()
                    .filter(|(_, choice)| {
                        choice.label.to_lowercase().contains(&filter)
                            || choice.description.as_deref().is_some_and(|description| {
                                description.to_lowercase().contains(&filter)
                            })
                    })
                    .map(|(index, _)| index)
                    .collect()
            }
        }
    }

    /// Filter by one more typed character; the cursor goes back to the first match.
    pub(crate) fn filter_type(&mut self, character: char) {
        if let Some(filter) = &mut self.filter {
            filter.push(character);
            self.picked = 0;
        }
    }

    /// Take back the last typed character.
    pub(crate) fn filter_erase(&mut self) {
        if let Some(filter) = &mut self.filter {
            filter.pop();
            self.picked = 0;
        }
    }

    /// The choice under the cursor, by its place among all of them, if the panel has any.
    pub(crate) fn picked(&self) -> Option<usize> {
        self.shown().get(self.picked).copied()
    }

    /// Whether the page keys and the wheel move the pick: where choices are all there is. Under a
    /// body they scroll it, with choices or without, since the arrows are what move a pick and a
    /// body cut short with no key to scroll it is one answered unread.
    fn pages_the_pick(&self) -> bool {
        self.body.is_empty()
    }

    /// Up: the pick one back, or the body one row up where there is nothing to pick.
    pub(crate) fn pick_previous(&mut self) {
        if self.has_choices() {
            self.picked = self.picked.saturating_sub(1);
        } else {
            self.scroll.scroll_by(-1);
        }
    }

    /// Down: the pick one on, among what is shown, or the body one row down where there is
    /// nothing to pick.
    pub(crate) fn pick_next(&mut self) {
        if self.has_choices() {
            self.picked = (self.picked + 1).min(self.shown().len().saturating_sub(1));
        } else {
            self.scroll.scroll_by(1);
        }
    }

    /// PgUp: the body a page of `rows` up, or the pick a page of choices up where there is no
    /// body.
    pub(crate) fn page_previous(&mut self, rows: usize) {
        if self.pages_the_pick() {
            self.picked = self.picked.saturating_sub(self.page_rows.max(1));
        } else {
            self.scroll.page_up(rows);
        }
    }

    /// PgDn: the body a page of `rows` down, or the pick a page of choices down where there is
    /// no body.
    pub(crate) fn page_next(&mut self, rows: usize) {
        if self.pages_the_pick() {
            self.picked =
                (self.picked + self.page_rows.max(1)).min(self.shown().len().saturating_sub(1));
        } else {
            self.scroll.page_down(rows);
        }
    }

    /// Ctrl+Home: the top of the body, or the first choice where there is no body.
    pub(crate) fn pick_first(&mut self) {
        if self.pages_the_pick() {
            self.picked = 0;
        } else {
            self.scroll.scroll_to_top();
        }
    }

    /// Ctrl+End: the end of the body, or the last choice where there is no body.
    pub(crate) fn pick_last(&mut self) {
        if self.pages_the_pick() {
            self.picked = self.shown().len().saturating_sub(1);
        } else {
            self.scroll.scroll_to_end();
        }
    }

    /// The choice a typed letter or digit picks, if one does: a digit counts the choices shown,
    /// and nothing picks while the keys are the filter's.
    pub(crate) fn choice_for_key(&self, key: char) -> Option<usize> {
        if self.typing {
            return None;
        }
        if let Some(digit) = key.to_digit(10)
            && digit >= 1
        {
            return self.shown().get(digit as usize - 1).copied();
        }
        self.choices
            .iter()
            .position(|choice| choice.key == Some(key.to_ascii_lowercase()))
    }

    /// The wheel: the body by `delta` rows, or the pick where there is no body.
    pub(crate) fn scroll_by(&mut self, delta: isize) {
        if !self.pages_the_pick() {
            self.scroll.scroll_by(delta);
            return;
        }
        self.picked = if delta < 0 {
            self.picked.saturating_sub(delta.unsigned_abs())
        } else {
            (self.picked + delta.unsigned_abs()).min(self.shown().len().saturating_sub(1))
        };
    }

    fn footer(&self) -> String {
        if !self.has_choices() {
            return "Esc to close".to_string();
        }
        match &self.filter {
            None => "Enter to select · Esc to close".to_string(),
            Some(filter) if self.typing => {
                format!("Enter to select · Esc to stop filtering · /{filter}")
            }
            Some(filter) if filter.is_empty() => {
                "Enter to select · Esc to close · / to filter".to_string()
            }
            Some(filter) => format!("Enter to select · Esc to close · /{filter}"),
        }
    }

    /// The body wrapped to stop a column short of the right edge: a text panel's under its rows'
    /// own columns, since what a command printed is a listing, and a picker's body, laid out
    /// that far already with its own edge, only where the width has narrowed since.
    fn wrapped_body(&mut self, width: usize) -> &[Line<'static>] {
        let edge = if self.body_at_edge { TEXT_EDGE } else { 0 };
        let inner = width.saturating_sub(edge + draw::RIGHT_MARGIN).max(1);
        if self.wrapped.as_ref().is_none_or(|(at, _)| *at != inner) {
            let at_edge = self.body_at_edge;
            let rows = self
                .body
                .iter()
                .flat_map(|line| {
                    if at_edge {
                        draw::wrap_listing_line(line, inner)
                    } else {
                        draw::wrap_line(line, inner)
                    }
                })
                .collect();
            self.wrapped = Some((inner, rows));
        }
        self.wrapped
            .as_ref()
            .map(|(_, rows)| rows.as_slice())
            .unwrap_or_default()
    }

    /// The rows that are not body: the heading, the choices, the footer.
    fn fixed_rows(&self) -> usize {
        usize::from(self.heading.is_some()) + self.shown().len() + 1
    }

    /// Rows the panel wants at `width`, between two and `most`.
    pub(crate) fn height(&mut self, width: usize, most: u16) -> u16 {
        let body = self.wrapped_body(width).len();
        let rows = self.fixed_rows().saturating_add(body);
        u16::try_from(rows)
            .unwrap_or(u16::MAX)
            .clamp(2, most.max(2))
    }

    /// Draw the panel into `area`, on the composer's background: the heading when there is one,
    /// the body and the choices at the text edge, the footer on the terminal's background, as the
    /// status row is.
    pub(crate) fn draw(&mut self, frame: &mut Frame<'_>, area: Rect) {
        frame.render_widget(Clear, area);
        let width = area.width as usize;
        let mut lines = Vec::new();
        if let Some(heading) = &self.heading {
            lines.push(draw::cut_line(
                heading.clone(),
                width.saturating_sub(draw::RIGHT_MARGIN),
            ));
        }
        // The choices come first and scroll to keep the pick in view; the body takes the rest,
        // and a row at the least where there are two to share, so paging can bring any of it
        // into view however many choices there are.
        let frame_rows = usize::from(self.heading.is_some()) + 1;
        let offered = self.shown();
        let available = (area.height as usize).saturating_sub(frame_rows);
        let body_rows = self.wrapped_body(width).len();
        let kept_for_body = usize::from(body_rows > 0 && available > 1);
        let choice_rows = offered.len().min(available - kept_for_body);
        self.page_rows = choice_rows;
        let in_view = self.scroll.window(body_rows, available - choice_rows);
        let at_edge = self.body_at_edge;
        let shown: Vec<Line<'static>> = self
            .wrapped_body(width)
            .get(in_view.clone())
            .unwrap_or_default()
            .iter()
            .cloned()
            .map(|mut line| {
                if at_edge {
                    line.spans.insert(0, Span::raw(" ".repeat(TEXT_EDGE)));
                }
                line
            })
            .collect();
        lines.extend(shown);
        let rows: Vec<super::view::ListRow> = offered
            .iter()
            .filter_map(|&index| self.choices.get(index))
            .map(|choice| super::view::ListRow {
                value: choice.label.clone(),
                description: choice
                    .description
                    .clone()
                    .or_else(|| choice.key.map(|key| key.to_string())),
            })
            .collect();
        let first_choice = self.picked.saturating_sub(choice_rows.saturating_sub(1));
        lines.extend(
            super::view::list_lines(&rows, self.picked, width, self.facts)
                .into_iter()
                .skip(first_choice)
                .take(choice_rows),
        );
        // The keys named are the ones that scroll what is cut: the arrows move the pick where
        // there is one, and with it the choices, so under choices the body is the page keys'.
        let mut footer = self.footer();
        let body_keys = if self.has_choices() {
            "PgUp PgDn"
        } else {
            "↑↓"
        };
        if let Some(note) = out_of_view_note(body_keys, body_rows, &in_view) {
            footer.push_str(" · ");
            footer.push_str(&note);
        } else if choice_rows < offered.len() {
            footer.push_str(" · ↑↓ scroll");
        }
        let footer = draw::cut_text(
            &footer,
            width.saturating_sub(TEXT_EDGE + draw::RIGHT_MARGIN),
        );
        let footer_row = Rect {
            y: area.y + area.height.saturating_sub(1),
            height: 1.min(area.height),
            ..area
        };
        let lines: Vec<Line<'static>> = lines.into_iter().map(draw::on_shade).collect();
        frame.render_widget(
            Paragraph::new(Text::from(lines))
                .style(Style::default().bg(super::input::COMPOSER_BACKGROUND)),
            Rect {
                height: area.height.saturating_sub(1),
                ..area
            },
        );
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::raw(" ".repeat(TEXT_EDGE)),
                Span::styled(footer, gray()),
            ])),
            footer_row,
        );
    }
}

#[cfg(test)]
mod tests;
