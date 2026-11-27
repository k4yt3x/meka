//! How the transcript is drawn: each item as lines at a width, cached by the item's revision; the
//! viewport that scrolls them and maps a click to an item; the status row; and the rows the
//! screen draws between and under the transcript.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::Duration,
};

use meka_base::{
    config::PromptPadding,
    conversation::InboxClass,
    frontend::FrontendEvent,
    text::{display_width, wrap_to_width},
};
use ratatui::{
    Frame,
    buffer::{Buffer, Cell, CellDiffOption},
    layout::{Position, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::{Clear, Paragraph},
};

use super::{
    input::COMPOSER_BACKGROUND,
    model::{Entry, Item, RanUnder, ToolState, Transcript},
};
use crate::render::tui::{self as draw, ACT_GLYPH, ERROR_GLYPH, TEXT_EDGE, WARNING_GLYPH, gray};

/// Rows left between two items.
const ITEM_GAP: usize = 1;
/// The icon on a compaction's boundary row: two arrows pressing in, as Zed's icon of four does.
const COMPACTION_ICON: &str = "→←";
/// The words on a compaction's boundary row.
const COMPACTION_LABEL: &str = "Context compacted";
/// What the gap row says while the view is scrolled up from the bottom.
pub(crate) const BACK_TO_BOTTOM: &str = "↓ back to bottom";
/// Meka's mark, the slanted `M` of its icon in quadrant-block pixels with a shadow one pixel to
/// its right: three rows of runs, one beside each of the banner's lines.
const BANNER_MARK: [&[(&str, MarkTone)]; 3] = [
    &[
        (" ██", MarkTone::Face),
        ("▖", MarkTone::FaceOnShadow),
        (" ▗██", MarkTone::Face),
        ("▌", MarkTone::Shadow),
    ],
    &[
        ("▐█", MarkTone::Face),
        ("▝▙", MarkTone::FaceOnShadow),
        ("▟", MarkTone::Face),
        ("▘", MarkTone::FaceOnShadow),
        ("█", MarkTone::Face),
        ("▌", MarkTone::FaceOnShadow),
    ],
    &[
        ("█", MarkTone::Face),
        ("▌", MarkTone::FaceOnShadow),
        (" ▀", MarkTone::Face),
        ("▘", MarkTone::Shadow),
        ("▐█", MarkTone::Face),
        ("▌", MarkTone::Shadow),
    ],
];
/// The mark's shadow, a deep blue that reads as depth beside the terminal's cyan.
const BANNER_SHADOW: Color = Color::Indexed(24);

/// How a run of the banner's mark is drawn: the letter's face, its shadow, or the face over the
/// shadow where one cell holds both, since a cell has one foreground.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MarkTone {
    Face,
    Shadow,
    FaceOnShadow,
}

impl MarkTone {
    fn style(self) -> Style {
        match self {
            Self::Face => Style::default().fg(Color::Cyan),
            Self::Shadow => Style::default().fg(BANNER_SHADOW),
            Self::FaceOnShadow => Style::default().fg(Color::Cyan).bg(BANNER_SHADOW),
        }
    }
}
/// The columns between the banner and the left edge of the screen; one row stands above it.
const BANNER_GAP: usize = 2;

/// The answer's text as rows, laid out as markdown, while it streams too.
fn text_rows(text: &str, streaming: bool, width: usize, reasoning: bool) -> Vec<draw::Row> {
    match (streaming, reasoning) {
        (true, _) => draw::streaming_rows(text, width, reasoning),
        (false, true) => draw::thinking_rows(text, width),
        (false, false) => draw::markdown_rows(text, width),
    }
}

/// A document under its label: the label, a blank row, then the document at the text edge. The
/// document starts in the label's own column, so with no row between them the label reads as the
/// document's first line. A document of no rows is the label alone.
fn rows_under_label(label: Line<'static>, document: Vec<draw::Row>) -> Vec<draw::Row> {
    let mut rows = vec![(label, draw::RowCopy::Text)];
    if !document.is_empty() {
        rows.push((Line::default(), draw::RowCopy::Text));
        rows.extend(draw::edge_copy_rows(document));
    }
    rows
}

/// The rows of an item some of whose rows do not copy as text, with how each copies: an answer,
/// an opened thinking block and a compaction's summary, drawn as markdown, a prompt, whose
/// padding copies as nothing, and a picture, whose half blocks are no text. `None` for any other
/// item, whose rows all copy as text. `prompt_padding` is `[display].prompt_padding`.
fn copied_rows_of(
    entry: &Entry,
    width: usize,
    prompt_padding: PromptPadding,
) -> Option<Vec<draw::Row>> {
    let inner = width.max(1).saturating_sub(TEXT_EDGE).max(1);
    match &entry.item {
        Item::Prompt {
            text,
            class,
            inbox_id: _,
            delivered,
            ran_under,
        } => Some(prompt_rows(
            text,
            *class,
            *delivered,
            *ran_under,
            width.max(1),
            prompt_padding,
        )),
        Item::Text { text, streaming } => Some(draw::edge_copy_rows(text_rows(
            text, *streaming, inner, false,
        ))),
        Item::Thinking { text, ended, .. } if entry.expanded && !text.trim().is_empty() => {
            Some(rows_under_label(
                draw::thinking_label_row(),
                text_rows(text, !*ended, inner, true),
            ))
        }
        Item::Image(picture) => {
            let rows = draw::picture_rows(picture, inner)?;
            Some(
                draw::edge_rows(rows)
                    .into_iter()
                    .map(|row| (row, draw::RowCopy::Padding))
                    .collect(),
            )
        }
        Item::CompactionSummary { text } => {
            let label = Line::from(vec![
                Span::styled(format!("{ACT_GLYPH:<TEXT_EDGE$}"), gray()),
                Span::styled("Summary".to_string(), gray()),
            ]);
            Some(rows_under_label(label, draw::markdown_rows(text, inner)))
        }
        _ => None,
    }
}

/// The color of the bar down a sent prompt's left edge: its turn's permission level, as the
/// composer's bar is the level's now; red for a `!command`, as the composer's is in the shell
/// mode; and gray while nothing says the level, for a turn the log has no record of or one that
/// has not opened yet.
fn ran_under_color(ran_under: RanUnder) -> Color {
    match ran_under {
        RanUnder::Level(level) => color(level.indicator_color()),
        RanUnder::Shell => Color::Red,
        RanUnder::Unrecorded | RanUnder::Pending => draw::DIM_ON_SHADE,
    }
}

/// A sent prompt's block: the composer's gray, the words in white rather than the terminal's
/// foreground so they stand out of it.
const PROMPT_BLOCK: Style = Style::new().fg(draw::WHITE).bg(COMPOSER_BACKGROUND);
/// The glyph of a half padding row above the words: the cell's lower half, next to them.
const HALF_PADDING_ABOVE: &str = "▄";
/// The glyph of a half padding row below the words: the cell's upper half.
const HALF_PADDING_BELOW: &str = "▀";
/// A half padding row's cells: the glyph's half in the composer's gray, the other half the
/// terminal's own background.
const HALF_PADDING: Style = Style::new().fg(COMPOSER_BACKGROUND).bg(Color::Reset);

/// Which side of the words a padding row is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PaddingSide {
    Above,
    Below,
}

/// A padding row of `PromptPadding::Half` at `width`: the half of each cell next to the words in
/// the composer's gray, the other half left to the terminal, so the block seems to start half a
/// row from the words.
pub(crate) fn half_padding_row(side: PaddingSide, width: usize) -> Line<'static> {
    let glyph = match side {
        PaddingSide::Above => HALF_PADDING_ABOVE,
        PaddingSide::Below => HALF_PADDING_BELOW,
    };
    Line::from(Span::styled(glyph.repeat(width), HALF_PADDING))
}

/// Light `cell` as part of a selection, its colors swapped. A cell of a half padding row is lit as
/// a cell of a whole one: swapped as drawn, its gray would move to the half away from the words and
/// leave a dark line across the selection.
pub(crate) fn light_selected(cell: &mut Cell) {
    if matches!(cell.symbol(), HALF_PADDING_ABOVE | HALF_PADDING_BELOW)
        && Some(cell.fg) == HALF_PADDING.fg
        && Some(cell.bg) == HALF_PADDING.bg
    {
        cell.set_symbol(" ");
        cell.set_style(PROMPT_BLOCK);
    }
    cell.modifier |= Modifier::REVERSED;
}

/// A prompt as the block the composer is, kept once sent: the composer's bar down its left edge
/// in the color of what it ran under, and the words, with padding above and below them as
/// `padding` draws it, which copies as nothing. A half row carries no bar, since a cell that is
/// half the terminal's and half gray has no third color for it.
fn prompt_rows(
    text: &str,
    class: Option<InboxClass>,
    delivered: bool,
    ran_under: RanUnder,
    width: usize,
    padding: PromptPadding,
) -> Vec<draw::Row> {
    let inner = width.saturating_sub(TEXT_EDGE + draw::RIGHT_MARGIN).max(1);
    // The same gray across the whole row, so a prompt is told from the answer under it at a
    // glance.
    let block = PROMPT_BLOCK;
    let bar = Span::styled(
        format!("{:<TEXT_EDGE$}", draw::COMPOSER_BAR),
        block.fg(ran_under_color(ran_under)),
    );
    let block_row = |row: String, style: Style| {
        let fill = width.saturating_sub(TEXT_EDGE + display_width(&row));
        Line::from(vec![
            bar.clone(),
            Span::styled(row, style),
            Span::styled(" ".repeat(fill), block),
        ])
    };
    let mut lines = Vec::new();
    for source in text.lines() {
        // The user's own words, sanitized as an answer is: the joiners that build an
        // emoji or a conjunct stay, where the one-row sanitizer for a server's strings
        // would drop them.
        let source = meka_base::text::expand_tabs(&meka_base::text::sanitize_stream_text(source));
        for row in wrap_to_width(&source, inner, usize::MAX) {
            lines.push((block_row(row, block), draw::RowCopy::Text));
        }
    }
    if let Some(class) = class {
        let word = match class {
            InboxClass::Steer => "steer",
            InboxClass::Followup => "followup",
            InboxClass::Interrupt => "interrupt",
        };
        let note = if delivered {
            format!("({word})")
        } else {
            format!("({word}, waiting)")
        };
        // The screen's word on the prompt, not part of it, so it copies as nothing.
        lines.push((
            block_row(
                note,
                Style::default()
                    .fg(draw::DIM_ON_SHADE)
                    .bg(COMPOSER_BACKGROUND),
            ),
            draw::RowCopy::Padding,
        ));
    }
    let (above, below) = match padding {
        PromptPadding::None => return lines,
        PromptPadding::Half => (
            half_padding_row(PaddingSide::Above, width),
            half_padding_row(PaddingSide::Below, width),
        ),
        PromptPadding::Full => {
            let pad = block_row(String::new(), block);
            (pad.clone(), pad)
        }
    };
    std::iter::once((above, draw::RowCopy::Padding))
        .chain(lines)
        .chain(std::iter::once((below, draw::RowCopy::Padding)))
        .collect()
}

/// One item as the lines it occupies at `width` and how each copies, its paths shown against
/// `working_directory`. How a row copies is said only where it differs from text.
/// `prompt_padding` is `[display].prompt_padding`.
pub(crate) fn entry_rows(
    entry: &Entry,
    width: usize,
    working_directory: &Path,
    prompt_padding: PromptPadding,
) -> (Vec<Line<'static>>, Vec<draw::RowCopy>) {
    let (lines, copies): (Vec<Line<'static>>, Vec<draw::RowCopy>) =
        match copied_rows_of(entry, width, prompt_padding) {
            Some(rows) => rows.into_iter().unzip(),
            None => (
                entry_lines(entry, width, working_directory, prompt_padding),
                Vec::new(),
            ),
        };
    // A row an item cannot lay out within a width too narrow for its fixed words (a note, a
    // count, a lead) is cut at the edge, as every other row is, rather than left to the terminal
    // to clip without a mark.
    let lines = lines
        .into_iter()
        .map(|line| {
            let text: String = line
                .spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect();
            if display_width(&text) <= width {
                return line;
            }
            Line {
                spans: draw::cut_spans(line.spans, width),
                ..line
            }
        })
        .collect();
    (lines, copies)
}

/// Whether a tool's result is drawn as an item of its own, so the call's row shows nothing of it.
fn result_is_its_own_item(name: &str) -> bool {
    name.starts_with("checklist_")
}

/// What a call's row says after its name. A program's first line, highlighted, with a leading `cd`
/// into the working directory dimmed, since it does nothing there; a path as the status row shows
/// a directory, relative to the working directory under it; otherwise the call's summary.
fn call_summary(
    name: &str,
    input: &serde_json::Value,
    summary: Option<&str>,
    working_directory: &Path,
    width: usize,
) -> Vec<Span<'static>> {
    if let Some((key, language)) = meka_tools::builtin_code_param(name)
        && let Some(command) = input.get(key).and_then(serde_json::Value::as_str)
    {
        let first = draw::command_lines(command, language, 1, width)
            .into_iter()
            .next()
            .map(|line| line.spans)
            .unwrap_or_default();
        return draw::dim_front(first, idle_cd_columns(command, working_directory));
    }
    let Some(text) = draw::tool_summary(name, input, summary) else {
        return Vec::new();
    };
    let text = if meka_tools::builtin_path_param(name) {
        shown_path(&text, working_directory)
    } else {
        text
    };
    vec![Span::styled(text, Style::default().fg(Color::Gray))]
}

/// The columns of a command's opening `cd` into `working_directory` and the `&&` or `;` after it,
/// which change nothing for a command that already runs there; 0 when it opens otherwise.
fn idle_cd_columns(command: &str, working_directory: &Path) -> usize {
    let Some(rest) = command.strip_prefix("cd ") else {
        return 0;
    };
    let target = rest.trim_start();
    let Some(end) = target.find(|character: char| character.is_whitespace() || character == ';')
    else {
        return 0;
    };
    let (path, after) = target.split_at(end);
    let path = path.trim_matches(|quote| quote == '\'' || quote == '"');
    if working_directory.as_os_str().is_empty()
        || Path::new(path.trim_end_matches('/')) != working_directory
    {
        return 0;
    }
    let after_path = after.trim_start();
    let Some(after_separator) = after_path
        .strip_prefix("&&")
        .or_else(|| after_path.strip_prefix(';'))
    else {
        return 0;
    };
    let idle = command.len() - after_separator.trim_start().len();
    display_width(&command[..idle])
}

/// A path a call names, as the status row shows a directory: relative to the working directory
/// under it, `~` for the home directory, and as written otherwise.
fn shown_path(value: &str, working_directory: &Path) -> String {
    let path = Path::new(value);
    if !path.is_absolute() {
        return value.to_string();
    }
    match path.strip_prefix(working_directory) {
        Ok(rest) if working_directory.as_os_str().is_empty() => rest.display().to_string(),
        Ok(rest) if rest.as_os_str().is_empty() => ".".to_string(),
        Ok(rest) => rest.display().to_string(),
        Err(_) => super::input::shorten_path_with_tilde(path),
    }
}

/// A collapsed call's program after its first line, which its row holds: the next
/// [`draw::COMMAND_PREVIEW_ROWS`] lines cut at the edge and a count of the rest, or every line
/// when only one more would be left to count.
fn command_continuation(command: &str, language: &str, width: usize) -> Vec<Line<'static>> {
    let rest = command.lines().count().saturating_sub(1);
    let shown = if rest > draw::COMMAND_PREVIEW_ROWS + 1 {
        draw::COMMAND_PREVIEW_ROWS
    } else {
        rest
    };
    // Highlighted from the first line, which the row holds, so the lines under it are read in
    // the state it leaves.
    let mut rows: Vec<Line<'static>> = draw::command_lines(command, language, 1 + shown, width)
        .into_iter()
        .skip(1)
        .map(|line| draw::cut_line(line, width))
        .collect();
    if shown < rest {
        rows.push(Line::from(Span::styled(
            format!("… +{} lines", rest - shown),
            gray(),
        )));
    }
    rows
}

/// `text` without the blank lines it opens with.
fn without_leading_blank_lines(text: &str) -> &str {
    let mut rest = text;
    while let Some((line, after)) = rest.split_once('\n') {
        if !line.trim().is_empty() {
            break;
        }
        rest = after;
    }
    rest
}

/// The rows under a tool call's row: what it is doing or what it produced. Nothing for any other
/// item.
fn tool_body(item: &Item, expanded: bool, width: usize) -> Vec<Line<'static>> {
    let Item::ToolCall {
        name,
        state,
        output,
        result,
        result_images,
        activity,
        progress,
        change,
        exit_code,
        ..
    } = item
    else {
        return Vec::new();
    };
    let (state, result_images) = (*state, *result_images);
    let inner = width.saturating_sub(draw::connector_indent()).max(1);
    // Expanded, every line wraps whole; collapsed, a line is one row cut at the edge, since a
    // preview is a glance at how the result opens and its count is then a count of lines.
    let wrap = if expanded { inner } else { usize::MAX };
    let mut rows = Vec::new();
    // Whether the rows are a change's preview already, which counts what it leaves out itself.
    let mut previewed = false;
    if let Some(progress) = progress.as_deref() {
        rows.extend(draw::plain_lines(progress, wrap, gray()));
    }
    if !activity.is_empty() {
        rows.extend(draw::plain_lines(activity.trim_end(), wrap, gray()));
    }
    let failed = state == ToolState::Done { is_error: true };
    let streamed = Some(output.as_str()).filter(|text| !text.is_empty());
    // A finished call shows what the log keeps of it, which is what a replay shows; what it wrote
    // as it ran stands in until then.
    let shown = match state {
        ToolState::Done { .. } => result
            .as_deref()
            .filter(|text| !text.trim().is_empty())
            .or(streamed),
        _ => streamed,
    };
    match (shown, change) {
        // What the call changed is the result worth reading; the words the tool wrote about it
        // are the model's.
        (Some(_), Some(change)) if !failed => {
            if expanded {
                rows.extend(draw::change_rows(change, inner));
                let left_out = change.lines_left_out();
                if left_out > 0 {
                    rows.push(Line::from(Span::styled(
                        format!("… +{left_out} line{}", if left_out == 1 { "" } else { "s" }),
                        gray(),
                    )));
                }
            } else {
                rows.extend(draw::change_preview(change, inner, draw::DIFF_PREVIEW_ROWS));
                previewed = true;
            }
        }
        (Some(text), _) if failed || !result_is_its_own_item(name) => {
            let mut text = text.trim_end_matches('\n');
            // The row states the code, so the line the output ends with to say it is not shown.
            if let Some(code) = exit_code
                && let Some(output) = text.strip_suffix(&meka_tools::shell::exit_line(*code))
            {
                text = output.trim_end_matches('\n');
            }
            let mut lines = draw::ansi_lines(without_leading_blank_lines(text), wrap);
            // What a tool or Meka said of a failure is the failure, in red; what a program wrote
            // is its output, however it exited.
            let color = if failed && exit_code.is_none() {
                Color::Red
            } else {
                Color::DarkGray
            };
            for line in &mut lines {
                for span in &mut line.spans {
                    if span.style.fg.is_none() {
                        span.style = span.style.fg(color);
                    }
                }
            }
            rows.extend(lines);
        }
        _ => {}
    }
    if state == ToolState::Running && rows.is_empty() {
        rows.push(Line::from(Span::styled("Running".to_string(), gray())));
    }
    if result_images > 0 {
        rows.push(Line::from(Span::styled(
            format!(
                "{result_images} image{}",
                if result_images == 1 { "" } else { "s" }
            ),
            gray(),
        )));
    }
    if expanded {
        return rows;
    }
    let rows = if previewed {
        rows
    } else {
        draw::preview_rows(rows, draw::PREVIEW_ROWS)
    };
    rows.into_iter()
        .map(|row| draw::cut_line(row, inner))
        .collect()
}

/// One item as the lines it occupies at `width`, its paths shown against `working_directory`.
/// `prompt_padding` is `[display].prompt_padding`.
pub(crate) fn entry_lines(
    entry: &Entry,
    width: usize,
    working_directory: &Path,
    prompt_padding: PromptPadding,
) -> Vec<Line<'static>> {
    let width = width.max(1);
    let inner = width.saturating_sub(TEXT_EDGE).max(1);
    match &entry.item {
        Item::Prompt { .. } => copied_rows_of(entry, width, prompt_padding)
            .unwrap_or_default()
            .into_iter()
            .map(|(line, _)| line)
            .collect(),
        Item::Text { .. } | Item::CompactionSummary { .. } => {
            copied_rows_of(entry, width, prompt_padding)
                .unwrap_or_default()
                .into_iter()
                .map(|(line, _)| line)
                .collect()
        }
        Item::Thinking {
            text,
            estimate,
            ended,
        } => match copied_rows_of(entry, width, prompt_padding) {
            Some(rows) => rows.into_iter().map(|(line, _)| line).collect(),
            None => vec![draw::thinking_row(text, *estimate, !*ended, width)],
        },
        Item::ToolCall {
            name,
            input,
            summary,
            state,
            change,
            exit_code,
            ..
        } => {
            let empty = serde_json::Value::Null;
            let input = input.as_ref().unwrap_or(&empty);
            let failed = *state == ToolState::Done { is_error: true };
            let tag = if failed {
                draw::failure_tag(*exit_code)
            } else {
                change.as_ref().map(draw::change_tag).unwrap_or_default()
            };
            // The arguments are shown in full under the row when the call is expanded; the row
            // then carries no summary, which would say the same thing twice.
            let head = match state {
                ToolState::Composing => vec![Span::styled("…".to_string(), gray())],
                _ if entry.expanded => Vec::new(),
                _ => call_summary(name, input, summary.as_deref(), working_directory, width),
            };
            // A command's next lines follow its first, and stand without it as a command that
            // starts at its second line, so a row too narrow for the first shows neither.
            let first_shown = draw::summary_room(name, &tag, width) > 0;
            let mut lines = vec![draw::tool_row(name, head, tag, width)];
            if *state == ToolState::Composing {
                return lines;
            }
            let own_width = width.saturating_sub(draw::connector_indent()).max(1);
            let code = meka_tools::builtin_code_param(name);
            let command =
                code.and_then(|(key, language)| Some((key, input.get(key)?.as_str()?, language)));
            let mut own = Vec::new();
            let mut program_first = false;
            if entry.expanded {
                // A change drawn as a diff says what the two texts were; their keys would say it
                // again.
                let mut omit: Vec<&str> = if change.is_some() && !failed {
                    meka_tools::builtin_change_params(name).to_vec()
                } else {
                    Vec::new()
                };
                if let Some((key, command, language)) = command {
                    own.extend(draw::command_rows(command, language, own_width));
                    omit.push(key);
                    program_first = true;
                }
                own.extend(draw::argument_rows(input, &omit, gray(), own_width));
            } else if let Some((_, command, language)) = command
                && first_shown
            {
                own.extend(command_continuation(command, language, own_width));
            }
            lines.extend(draw::tree_rows(
                own,
                program_first,
                tool_body(&entry.item, entry.expanded, width),
            ));
            lines
        }
        Item::Compaction {
            headline,
            departures,
            ..
        } => {
            let glyph = if entry.expanded {
                draw::OPENED_GLYPH
            } else {
                draw::FOLDED_GLYPH
            };
            let mut lines = vec![draw::boundary_row(
                glyph,
                COMPACTION_ICON,
                COMPACTION_LABEL,
                width,
            )];
            if entry.expanded {
                for sentence in std::iter::once(headline).chain(departures) {
                    lines.push(Line::default());
                    lines.extend(draw::glyph_text_rows(
                        ACT_GLYPH,
                        gray(),
                        &draw::screen_voice(sentence),
                        gray(),
                        width,
                    ));
                }
            }
            lines
        }
        Item::Checklist { items } => draw::checklist_rows(items, width),
        Item::Notice { level, text } => {
            let text = &draw::screen_voice(text);
            match level {
                meka_base::frontend::NoticeLevel::Info => {
                    draw::glyph_text_rows(ACT_GLYPH, gray(), text, gray(), width)
                }
                meka_base::frontend::NoticeLevel::Warn => {
                    let yellow = Style::default().fg(Color::Yellow);
                    draw::glyph_text_rows(WARNING_GLYPH, yellow, text, yellow, width)
                }
            }
        }
        Item::Log { target, message } => draw::glyph_text_rows(
            ACT_GLYPH,
            gray(),
            &format!("{target}: {}", message.trim_end()),
            gray(),
            width,
        ),
        Item::Error(text) => {
            let red = Style::default().fg(Color::Red);
            draw::glyph_text_rows(ERROR_GLYPH, red, &draw::screen_voice(text), red, width)
        }
        Item::ShellOutput(text) => {
            draw::edge_rows(draw::ansi_lines(text.trim_end_matches('\n'), inner))
        }
        Item::SessionId { label, id } => {
            draw::glyph_text_rows(ACT_GLYPH, gray(), &format!("{label} {id}"), gray(), width)
        }
        Item::TurnEnd(text) => {
            draw::glyph_text_rows(ACT_GLYPH, gray(), &draw::screen_voice(text), gray(), width)
        }
        Item::Image(picture) => match draw::picture_rows(picture, inner) {
            Some(rows) => draw::edge_rows(rows),
            None => draw::glyph_text_rows(ACT_GLYPH, gray(), &picture.label(), gray(), width),
        },
        // The mark beside three lines, in no box: a box of the composer's gray was painted short
        // by tmux under Alacritty, which drops the background of the spaces after a foreground
        // reset, and a box with no padding is no box. For the same reason the shadow's
        // background lies under a glyph only, never a space.
        Item::Banner {
            version,
            revision,
            debug,
            mcp_servers,
            skills,
            memories,
            instructions,
        } => {
            let mark_width = BANNER_MARK
                .iter()
                .map(|row| row.iter().map(|(run, _)| display_width(run)).sum::<usize>())
                .max()
                .unwrap_or(0);
            let lead = BANNER_GAP + mark_width + 2;
            let room = width.saturating_sub(lead).max(1);
            // The name bold and white, so it is what the eye lands on, the version dimmed beside
            // it; the facts a step down from the name, in the palette's plain white, which most
            // themes set to a light gray, rather than the bright one.
            // The build beside the version, dimmed with it: a release built from its tag says
            // nothing more, since the version is the revision.
            let build: Vec<&str> = revision
                .iter()
                .map(String::as_str)
                .chain(debug.then_some("debug"))
                .collect();
            let build = if build.is_empty() {
                String::new()
            } else {
                format!(" ({})", build.join(", "))
            };
            let title = vec![
                Span::styled(
                    "Meka".to_string(),
                    Style::default()
                        .fg(draw::WHITE)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(format!(" v{version}{build}"), gray()),
            ];
            let fact = |text: &str| {
                vec![Span::styled(
                    draw::cut_text(text, room),
                    Style::default().fg(Color::Gray),
                )]
            };
            // What the agent can do on one line and what it knows on the next.
            let rows = [
                draw::cut_spans(title, room),
                fact(&format!(
                    "{} · {}",
                    counted(*mcp_servers, "MCP server", "MCP servers"),
                    counted(*skills, "skill", "skills")
                )),
                fact(&format!(
                    "{} · {}",
                    counted(*memories, "memory", "memories"),
                    counted(*instructions, "instructions", "instructions")
                )),
            ];
            let mut lines = vec![Line::default()];
            lines.extend(BANNER_MARK.iter().zip(rows).map(|(mark, text)| {
                let mut spans = vec![Span::raw(" ".repeat(BANNER_GAP))];
                let mut drawn = 0;
                for (run, tone) in mark.iter() {
                    drawn += display_width(run);
                    spans.push(Span::styled((*run).to_string(), tone.style()));
                }
                spans.push(Span::raw(" ".repeat(mark_width.saturating_sub(drawn) + 2)));
                spans.extend(text);
                Line::from(spans)
            }));
            lines
        }
    }
}

/// What an item is to folding: a step of the agent's work (counted as `Some` kind, or uncounted),
/// a change it made, its words, the edge of a turn, or anything else shown. Steps fold; the
/// rest stand on their own, and only words or a turn's edge finish the steps before them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Part {
    Step(Option<StepKind>),
    Change,
    Words,
    TurnEdge,
    Other,
}

/// What a step did, as a folded run counts it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StepKind {
    Thought,
    Command,
    Read,
    Search,
    Fetch,
    Tool,
}

impl StepKind {
    /// What `count` steps of this kind did, as the run's row says it.
    fn phrase(self, count: usize) -> String {
        let times = || match count {
            1 => "once".to_string(),
            2 => "twice".to_string(),
            _ => format!("{count} times"),
        };
        let counted = |one: &str, many: &str| {
            if count == 1 {
                one.to_string()
            } else {
                format!("{count} {many}")
            }
        };
        match self {
            Self::Thought => format!("thought {}", times()),
            Self::Command => format!("ran {}", counted("a command", "commands")),
            Self::Read => format!("read {}", counted("a file", "files")),
            Self::Search => format!("searched {}", times()),
            Self::Fetch => format!("fetched {}", counted("a page", "pages")),
            Self::Tool => format!("used {}", counted("a tool", "tools")),
        }
    }
}

/// What `item` is to folding. A call that changed a file, a memory or a skill shows the change
/// rather than folding, and a sub-agent's call shows what it does.
fn part_of(item: &Item) -> Part {
    match item {
        Item::Thinking { .. } => Part::Step(Some(StepKind::Thought)),
        Item::Checklist { .. } => Part::Step(None),
        Item::ToolCall {
            name,
            change,
            state,
            ..
        } => {
            if change.is_some() && *state != (ToolState::Done { is_error: true }) {
                Part::Change
            } else if matches!(name.as_str(), "agent_spawn" | "agent_followup") {
                Part::Other
            } else {
                Part::Step(Some(match name.as_str() {
                    "shell_execute" => StepKind::Command,
                    "file_read" => StepKind::Read,
                    "web_fetch" => StepKind::Fetch,
                    name if name == "file_find" || name.ends_with("_search") => StepKind::Search,
                    _ => StepKind::Tool,
                }))
            }
        }
        // Words of spaces alone say nothing yet.
        Item::Text { text, .. } if text.trim().is_empty() => Part::Other,
        Item::Text { .. } => Part::Words,
        // A prompt waiting to be delivered, and a `!command` beside the session, are not said to
        // the agent, so the run before them goes on.
        Item::Prompt {
            delivered: false, ..
        }
        | Item::Prompt {
            ran_under: RanUnder::Shell,
            ..
        } => Part::Other,
        Item::Prompt { .. } | Item::TurnEnd(_) => Part::TurnEdge,
        _ => Part::Other,
    }
}

/// A run of steps among the items drawn, `from` to `to` inclusive, and whether it is finished:
/// the agent has said something after it, or its turn has ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Run {
    from: usize,
    to: usize,
    finished: bool,
}

/// The runs of steps among `parts`, in order. `idle` says no turn is running, which finishes
/// every run.
fn runs_of(parts: &[Part], idle: bool) -> Vec<Run> {
    let last_close = parts
        .iter()
        .rposition(|part| matches!(part, Part::Words | Part::TurnEdge));
    let mut runs = Vec::new();
    let mut from = None;
    for (index, part) in parts.iter().enumerate() {
        match (part, from) {
            (Part::Step(_), None) => from = Some(index),
            (Part::Step(_), Some(_)) => {}
            (_, Some(start)) => {
                runs.push(Run {
                    from: start,
                    to: index - 1,
                    finished: idle || last_close.is_some_and(|close| close > index - 1),
                });
                from = None;
            }
            (_, None) => {}
        }
    }
    if let Some(start) = from {
        let to = parts.len() - 1;
        runs.push(Run {
            from: start,
            to,
            finished: idle || last_close.is_some_and(|close| close > to),
        });
    }
    runs
}

/// The row a run of steps is drawn as when it can fold: what it did, in the order it first did
/// each, as "Ran 5 commands, read 2 files, thought 3 times", and how many of its calls failed, in
/// red, behind the glyph that says whether it is folded or open.
fn run_row(entries: &[&Entry], open: bool, width: usize) -> Line<'static> {
    let mut counts: Vec<(StepKind, usize)> = Vec::new();
    let mut failed = 0;
    for entry in entries {
        if let Part::Step(Some(kind)) = part_of(&entry.item) {
            match counts.iter_mut().find(|(held, _)| *held == kind) {
                Some((_, count)) => *count += 1,
                None => counts.push((kind, 1)),
            }
        }
        if matches!(entry.item, Item::ToolCall {
            state: ToolState::Done { is_error: true },
            ..
        }) {
            failed += 1;
        }
    }
    let said = counts
        .iter()
        .map(|(kind, count)| kind.phrase(*count))
        .collect::<Vec<_>>()
        .join(", ");
    let mut said_characters = said.chars();
    let said = match said_characters.next() {
        Some(first) => first.to_uppercase().chain(said_characters).collect(),
        None => "Updated the checklist".to_string(),
    };
    let failure = (failed > 0).then(|| format!("{failed} failed"));
    let failure_width = failure.as_deref().map_or(0, |text| display_width(text) + 2);
    let budget = width.saturating_sub(TEXT_EDGE + failure_width).max(1);
    let glyph = if open {
        draw::OPENED_GLYPH
    } else {
        draw::FOLDED_GLYPH
    };
    let mut spans = vec![
        Span::styled(format!("{glyph:<TEXT_EDGE$}"), gray()),
        Span::styled(draw::cut_text(&said, budget), gray()),
    ];
    if let Some(failure) = failure {
        spans.push(Span::raw("  ".to_string()));
        spans.push(Span::styled(failure, Style::default().fg(Color::Red)));
    }
    // Cut whole where the width leaves the count no room either.
    draw::cut_line(Line::from(spans), width)
}

/// What the viewport keeps of a run of steps, under the id of each of the run's items.
#[derive(Debug, Clone, Copy, Default)]
struct RunState {
    /// Opened (`true`) or folded (`false`) by hand, which holds whatever else changes.
    choice: Option<bool>,
    /// Folded on its own once finished.
    settled: bool,
    /// Drawn while unfinished: such a run waits to fold until the view is back at the bottom, so
    /// what the reader is looking at does not move under them.
    seen_unfinished: bool,
    /// Whether the last frame drew it open.
    open: bool,
}

/// How an item is drawn in this frame: as itself, hidden in a folded run, or heading a run with
/// the run's row, open or folded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Placement {
    Itself,
    Hidden,
    Heading { run: u64, open: bool },
}

/// The width `entry` is laid out at on a transcript `width` wide: a column short of the right
/// edge, which no words reach, so an open run's shade runs past them as a prompt's gray does; a
/// prompt itself takes the whole width, its gray running to the edge with the column kept inside.
fn item_width(entry: &Entry, width: usize) -> usize {
    if matches!(entry.item, Item::Prompt { .. }) {
        width
    } else {
        width.saturating_sub(draw::RIGHT_MARGIN)
    }
}

/// What one item was last drawn as.
struct Cached {
    revision: u64,
    width: usize,
    lines: Vec<Line<'static>>,
    /// How each line copies, where that differs from text; empty when no line does.
    copies: Vec<draw::RowCopy>,
}

/// The transcript on screen: which lines are visible, and what sits where.
pub(crate) struct Viewport {
    /// What each resident item was last drawn as, by the item's id.
    cache: HashMap<u64, Cached>,
    /// The first visible line, counted over every item and the gaps between them.
    scroll: usize,
    /// Whether the view sticks to the bottom as items arrive.
    follow: bool,
    /// Where the keyboard's cursor stands, if anywhere: held by the item's id rather than its
    /// place, which a page loaded above moves, and checked against the stops at every frame,
    /// since a fold or an item gone can take its stop away.
    cursor: Option<HeldCursor>,
    /// Where each item's lines start and how many there are, as of the last draw.
    layout: Vec<(usize, usize)>,
    /// The item at the top of the view and how far into it the view starts, so a change above
    /// it (a page loaded, a re-wrap) leaves what is on screen where it is. Cleared by every
    /// scroll the user makes, and set again by the draw that follows.
    anchor: Option<(u64, isize)>,
    /// Whether the anchor holds a row the user opened or closed in place, so the draw that
    /// places it follows the bottom again when that is where it leaves the view.
    holding: bool,
    /// The row of the view the mouse is over, when it is over the view: a collapsible item
    /// drawn there lights up, which is the hint that a click would open it.
    hover_row: Option<usize>,
    /// The nearest prompt scrolled off the top, by id and first row, for the bar that brings
    /// it back.
    sticky: Option<(u64, usize)>,
    total: usize,
    height: usize,
    /// The directory the session works in, which the paths calls name are shown against.
    working_directory: PathBuf,
    /// What is kept of each run of steps, under the id of each of its items.
    runs: HashMap<u64, RunState>,
    /// How each item was placed in the last frame, by its place on screen.
    placements: Vec<Placement>,
    /// The rows of each folded run, by run, as of the last frame.
    run_rows: HashMap<u64, Line<'static>>,
    /// The first and last item of each open run or compaction, by place on screen, as of the last
    /// frame.
    open_runs: Vec<(usize, usize)>,
    /// The id of each item drawn in the last frame, by place on screen.
    ids: Vec<u64>,
    /// How each row of the last frame copies, from the top of the view.
    copies: Vec<draw::RowCopy>,
}

impl Viewport {
    pub(crate) fn new() -> Self {
        Self {
            working_directory: PathBuf::new(),
            runs: HashMap::new(),
            placements: Vec::new(),
            run_rows: HashMap::new(),
            open_runs: Vec::new(),
            ids: Vec::new(),
            copies: Vec::new(),
            cache: HashMap::new(),
            scroll: 0,
            follow: true,
            cursor: None,
            layout: Vec::new(),
            anchor: None,
            holding: false,
            sticky: None,
            hover_row: None,
            total: 0,
            height: 0,
        }
    }

    /// Show the paths calls name against `directory` from the next frame, laying every item out
    /// again when it moved.
    pub(crate) fn set_working_directory(&mut self, directory: PathBuf) {
        if directory != self.working_directory {
            self.working_directory = directory;
            self.cache.clear();
        }
    }

    /// Say which row of the view the mouse is over, or that it is not over the view; whether
    /// that moves the light to another item.
    pub(crate) fn set_hover_row(&mut self, row: Option<usize>) -> bool {
        let at = |viewport: &Self, row: Option<usize>| {
            let row = row?;
            let index = viewport.item_at_row(row)?;
            Some((index, viewport.run_at_row(row).is_some()))
        };
        let before = at(self, self.hover_row);
        self.hover_row = row;
        before != at(self, row)
    }

    /// Where the keyboard's cursor stands, as of the last frame: on the item, under its run's row
    /// when it heads a run, or on that row.
    pub(crate) fn cursor(&self) -> Option<CursorStop> {
        let held = self.cursor?;
        let index = self.ids.iter().position(|&id| id == held.id)?;
        let heads = matches!(self.placements.get(index), Some(Placement::Heading { .. }));
        Some(CursorStop {
            index,
            under_run: heads && !held.run_row,
        })
    }

    /// The cursor held at `stop` of the last frame, by what it names.
    fn held_at(&self, stop: CursorStop) -> Option<HeldCursor> {
        let heads = matches!(
            self.placements.get(stop.index),
            Some(Placement::Heading { .. })
        );
        Some(HeldCursor {
            id: *self.ids.get(stop.index)?,
            run_row: heads && !stop.under_run,
        })
    }

    /// The prompt stuck at the top, as its first line of words and the row it starts on: the
    /// nearest one scrolled off above, so a click can bring it back.
    pub(crate) fn sticky_prompt(&self) -> Option<(Line<'static>, usize)> {
        let (id, start) = self.sticky?;
        let cached = self.cache.get(&id)?;
        let line = cached
            .lines
            .iter()
            .enumerate()
            .find(|(index, _)| cached.copies.get(*index) != Some(&draw::RowCopy::Padding))?
            .1
            .clone();
        Some((line, start))
    }

    /// Put `row` at the top, and stop following the bottom unless that is where it lands.
    pub(crate) fn scroll_to(&mut self, row: usize) {
        let bottom = self.total.saturating_sub(self.height);
        self.scroll = row.min(bottom);
        self.follow = self.scroll >= bottom;
        self.anchor = None;
    }

    pub(crate) fn is_following(&self) -> bool {
        self.follow
    }

    /// Whether the view is within a screen of the top, where the page above would be read.
    pub(crate) fn is_near_top(&self) -> bool {
        self.scroll < self.height
    }

    /// Whether the view is within a screen of the bottom, where the page below would be read.
    pub(crate) fn is_near_bottom(&self) -> bool {
        self.scroll + self.height.saturating_mul(2) >= self.total
    }

    /// Scroll by `delta` rows; scrolling up stops following, reaching the bottom resumes it.
    pub(crate) fn scroll_by(&mut self, delta: isize) {
        let bottom = self.total.saturating_sub(self.height);
        let target = if delta < 0 {
            self.scroll.saturating_sub(delta.unsigned_abs())
        } else {
            self.scroll.saturating_add(delta as usize).min(bottom)
        };
        self.scroll = target;
        self.follow = target >= bottom;
        self.anchor = None;
    }

    pub(crate) fn scroll_to_top(&mut self) {
        self.scroll = 0;
        self.follow = self.total <= self.height;
        self.anchor = None;
    }

    pub(crate) fn scroll_to_bottom(&mut self) {
        self.follow = true;
        self.anchor = None;
    }

    /// Half a screen, the page size every scroll key uses.
    pub(crate) fn page(&self) -> isize {
        (self.height / 2).max(1) as isize
    }

    /// Point the cursor at an item, or clear it.
    pub(crate) fn set_cursor(&mut self, cursor: Option<CursorStop>) {
        self.cursor = cursor.and_then(|stop| self.held_at(stop));
        if let Some(stop) = cursor
            && let Some(&(start, _)) = self.layout.get(stop.index)
        {
            // The row it lights brought into view rather than the item centered: the items
            // above and below stay where they were, which is what keeps a walk through the list
            // legible. A row below the top one, which the stuck prompt's bar may cover.
            let row = start + if stop.under_run { 2 } else { 0 };
            let bottom = self.total.saturating_sub(self.height);
            let margin = usize::from(self.height > 1);
            if row < self.scroll + margin {
                self.scroll = row.saturating_sub(margin);
            } else if row >= self.scroll + self.height {
                self.scroll = (row + 1).saturating_sub(self.height).min(bottom);
            } else {
                return;
            }
            self.follow = self.scroll >= bottom;
            self.anchor = None;
        }
    }

    /// The id of the item at `index` of the last frame, which names it whatever moves it before
    /// the next.
    pub(crate) fn id_at(&self, index: usize) -> Option<u64> {
        self.ids.get(index).copied()
    }

    /// How `row` of the last frame copies: as text, unless an item said otherwise, and as nothing
    /// under the stuck prompt's bar, which covers the row it is drawn on.
    pub(crate) fn row_copy(&self, row: usize) -> draw::RowCopy {
        if row == 0 && self.sticky_prompt().is_some() {
            return draw::RowCopy::Padding;
        }
        self.copies.get(row).copied().unwrap_or(draw::RowCopy::Text)
    }

    /// The item drawn on `row` of the last frame, if any, by its place on screen.
    pub(crate) fn item_at_row(&self, row: usize) -> Option<usize> {
        let line = self.scroll.checked_add(row)?;
        self.layout
            .iter()
            .position(|&(start, len)| line >= start && line < start + len)
    }

    /// Lay `entry` out on a transcript `width` wide unless the cache already has it, and say how
    /// many rows it is. `prompt_padding` is the transcript's, which never changes under the cache.
    fn lay_out(&mut self, entry: &Entry, width: usize, prompt_padding: PromptPadding) -> usize {
        let width = item_width(entry, width);
        let stale = self
            .cache
            .get(&entry.id)
            .is_none_or(|cached| cached.revision != entry.revision || cached.width != width);
        if stale {
            let (lines, copies) = entry_rows(entry, width, &self.working_directory, prompt_padding);
            self.cache.insert(entry.id, Cached {
                revision: entry.revision,
                width,
                lines,
                copies,
            });
        }
        self.cache
            .get(&entry.id)
            .map_or(0, |cached| cached.lines.len())
    }

    /// Lay every item out at `width`, so a frame drawn at it does no more than place the rows. An
    /// item a folded run hides is laid out when the run opens, since a session's history is mostly
    /// steps and most of them are never opened.
    pub(crate) fn lay_out_all(&mut self, transcript: &Transcript, width: usize) {
        self.place(transcript, width);
        for (index, entry) in transcript.drawn().enumerate() {
            if self.placements.get(index) != Some(&Placement::Hidden) {
                self.lay_out(entry, width, transcript.prompt_padding());
            }
        }
    }

    /// How each drawn item is placed this frame, and the row of each run that has one. A run of
    /// steps folds once it is finished and holds two or more, at once when it was first drawn
    /// finished, otherwise once the view follows the bottom again; a run the user opened or
    /// folded stays as they left it, and showing every call expanded opens them all. A
    /// compaction's contents show while it is open and are hidden while it is not, and never fold
    /// into a run, which would hide them behind a second row.
    fn place(&mut self, transcript: &Transcript, width: usize) {
        let entries: Vec<&Entry> = transcript.drawn().collect();
        let parts: Vec<Part> = entries
            .iter()
            .map(|entry| match entry.compaction {
                Some(_) => Part::Other,
                None => part_of(&entry.item),
            })
            .collect();
        let mut placements = vec![Placement::Itself; entries.len()];
        let mut run_rows = HashMap::new();
        let mut open_runs = Vec::new();
        let mut kept = HashMap::new();
        let folds = transcript.folds_steps();
        let idle = !transcript.turn_running();
        for run in runs_of(&parts, idle) {
            let Some(first) = entries.get(run.from) else {
                continue;
            };
            let members = entries.get(run.from..=run.to).unwrap_or_default();
            // Found by any of its steps, being kept under every one below: a page read above the
            // run, or a first step that turns out to be a change, moves which step is first.
            let mut state = members
                .iter()
                .find_map(|entry| self.runs.get(&entry.id))
                .copied()
                .unwrap_or_default();
            // A call still at work keeps its run open, whatever has been said after it, so what
            // it writes stays in view.
            let working = !idle
                && members.iter().any(|entry| {
                    matches!(entry.item, Item::ToolCall {
                        state: ToolState::Running | ToolState::Composing,
                        ..
                    })
                });
            let finished = run.finished && !working;
            if !finished {
                state.seen_unfinished = true;
            }
            let foldable = finished && run.to > run.from;
            if foldable && !state.settled && (!state.seen_unfinished || self.follow) {
                state.settled = true;
            }
            // A run that finished while the view was up the transcript waits to fold until it
            // settles, drawn as it was, so the rows the reader is on do not move.
            let foldable = foldable && state.settled;
            if foldable {
                state.open = state.choice.unwrap_or(!folds);
                run_rows.insert(
                    first.id,
                    run_row(
                        members,
                        state.open,
                        width.saturating_sub(draw::RIGHT_MARGIN),
                    ),
                );
                if state.open {
                    open_runs.push((run.from, run.to));
                }
                if let Some(placement) = placements.get_mut(run.from) {
                    *placement = Placement::Heading {
                        run: first.id,
                        open: state.open,
                    };
                }
                if !state.open {
                    for placement in placements.iter_mut().take(run.to + 1).skip(run.from + 1) {
                        *placement = Placement::Hidden;
                    }
                }
            }
            // Under every step, so the state is found again by whichever step stays in the run.
            for member in members {
                kept.insert(member.id, state);
            }
        }
        let mut compactions: HashMap<u64, (usize, bool)> = HashMap::new();
        for (index, entry) in entries.iter().enumerate() {
            if matches!(entry.item, Item::Compaction { .. }) {
                let open = entry.expanded && entry.is_collapsible();
                compactions.insert(entry.id, (open_runs.len(), open));
                if open {
                    open_runs.push((index, index));
                }
            } else if let Some(owner) = entry.compaction
                && let Some(&(run, open)) = compactions.get(&owner)
            {
                if !open {
                    if let Some(placement) = placements.get_mut(index) {
                        *placement = Placement::Hidden;
                    }
                } else if let Some((_, to)) = open_runs.get_mut(run) {
                    *to = index;
                }
            }
        }
        self.runs = kept;
        self.placements = placements;
        self.run_rows = run_rows;
        self.open_runs = open_runs;
    }

    /// Draw the transcript into `area`.
    pub(crate) fn draw(&mut self, frame: &mut Frame<'_>, area: Rect, transcript: &Transcript) {
        self.height = area.height as usize;
        let width = area.width as usize;
        self.place(transcript, width);

        // Lay every item out first, so the scroll position is clamped against the whole.
        self.layout.clear();
        let mut ids: Vec<u64> = Vec::with_capacity(transcript.drawn_len());
        let mut prompts: Vec<(u64, usize)> = Vec::new();
        let mut total = 0;
        for (index, entry) in transcript.drawn().enumerate() {
            ids.push(entry.id);
            let hidden = self.placements.get(index) == Some(&Placement::Hidden);
            let own = if hidden {
                0
            } else {
                self.lay_out(entry, width, transcript.prompt_padding())
            };
            let len = match self.placements.get(index) {
                Some(Placement::Hidden) => 0,
                Some(Placement::Heading { open: false, .. }) => 1,
                // The run's row, a blank under it, then the first step.
                Some(Placement::Heading { open: true, .. }) => 2 + own,
                _ => own,
            };
            if len == 0 {
                self.layout.push((total, 0));
                continue;
            }
            if total > 0 {
                total += ITEM_GAP;
            }
            if matches!(entry.item, Item::Prompt { .. }) {
                prompts.push((entry.id, total));
            }
            self.layout.push((total, len));
            total += len;
        }
        // Only what is on the list stays laid out: a page the window dropped takes its rows
        // with it.
        {
            let resident: std::collections::HashSet<u64> = ids.iter().copied().collect();
            self.cache.retain(|id, _| resident.contains(id));
        }
        self.ids.clone_from(&ids);
        self.total = total;
        self.settle_cursor(transcript);
        let bottom = total.saturating_sub(self.height);
        let holding = std::mem::take(&mut self.holding);
        if self.follow {
            self.scroll = bottom;
        } else if let Some((id, offset)) = self.anchor
            && let Some(position) = ids.iter().position(|&held| held == id)
            && let Some(&(start, len)) = self.layout.get(position)
        {
            // An item a run has folded over since is held by the row of what hides it, the last
            // item drawn before it.
            let (start, offset) = if len > 0 {
                (start, offset)
            } else {
                let shown = self
                    .layout
                    .get(..position)
                    .unwrap_or_default()
                    .iter()
                    .rev()
                    .find(|(_, len)| *len > 0)
                    .map_or(0, |(start, _)| *start);
                (shown, 0)
            };
            let start = start as isize;
            self.scroll = ((start + offset).max(0) as usize).min(bottom);
            // A row closed at the bottom, or one opened in a transcript that still fits, leaves
            // the view at the bottom, where it goes on following what comes.
            if holding {
                self.follow = self.scroll >= bottom;
            }
        } else {
            self.scroll = self.scroll.min(bottom);
        }
        let scroll = self.scroll;
        // The offset is signed: a top row that is the gap above an item anchors to that item
        // one row early, which a saturated zero would quietly undo on the next frame.
        self.anchor = self
            .layout
            .iter()
            .zip(&ids)
            .find(|((start, len), _)| *len > 0 && scroll < start + len)
            .map(|((start, _), id)| (*id, scroll as isize - *start as isize));
        // The bar covers the top row, so it is not drawn while a prompt's own first row is there:
        // nothing is hidden, and one more row of scrolling makes that prompt the bar's. Nor where
        // the top row is the only one, which the bar would leave no transcript in.
        self.sticky = if self.height <= 1 || prompts.iter().any(|&(_, start)| start == scroll) {
            None
        } else {
            prompts
                .iter()
                .rev()
                .find(|&&(_, start)| start < scroll)
                .copied()
        };

        // The light goes on what a click under the mouse would open, resolved against the layout
        // of this frame, so it follows the transcript as it scrolls under a still pointer: a run's
        // row, or the collapsible item drawn there.
        let lit = self
            .hover_row
            .and_then(|row| self.target_at_row(row, transcript));

        let cursor = self.cursor();
        let mut rows: Vec<Line<'static>> = Vec::with_capacity(self.height);
        let mut copies: Vec<draw::RowCopy> = Vec::with_capacity(self.height);
        let first = self.scroll;
        let last = first + self.height;
        for (index, &(start, len)) in self.layout.iter().enumerate() {
            if len == 0 || start + len <= first {
                continue;
            }
            if start >= last {
                break;
            }
            // The row the cursor lights: a run's own, or under an open run's row and the gap after
            // it, the first step's.
            let picked = cursor
                .filter(|stop| stop.index == index)
                .map(|stop| if stop.under_run { 2 } else { 0 });
            let cached = ids.get(index).and_then(|id| self.cache.get(id));
            let own = cached
                .map(|cached| cached.lines.as_slice())
                .unwrap_or_default();
            let own_copies = cached
                .map(|cached| cached.copies.as_slice())
                .unwrap_or_default();
            let copy_of =
                |line: usize| own_copies.get(line).copied().unwrap_or(draw::RowCopy::Text);
            let heading = match self.placements.get(index) {
                Some(Placement::Heading { run, open }) => {
                    Some((self.run_rows.get(run).cloned().unwrap_or_default(), *open))
                }
                _ => None,
            };
            // The run's row and the gap under it when the item heads a run, then the item's own
            // rows unless the run is folded; only the rows in view are copied out of the cache,
            // since an item can be thousands of rows long and this runs every frame.
            let own_shown = !matches!(heading, Some((_, false)));
            let head: Vec<(Line<'static>, Target)> = match heading {
                Some((row, false)) => vec![(row, Target::Run(index))],
                Some((row, true)) => vec![
                    (row, Target::Run(index)),
                    (Line::default(), Target::Item(index)),
                ],
                None => Vec::new(),
            };
            let (from, to) = (first.saturating_sub(start), last.saturating_sub(start));
            let own_from = from.saturating_sub(head.len());
            let own_to = if own_shown {
                to.saturating_sub(head.len())
            } else {
                0
            };
            let head_rows = head.len();
            let visible =
                head.into_iter()
                    .enumerate()
                    .filter(|(offset, _)| (from..to).contains(offset))
                    .map(|(offset, (line, target))| (offset, line, target, draw::RowCopy::Text))
                    .chain(own.iter().enumerate().take(own_to).skip(own_from).map(
                        |(line, row)| {
                            (
                                head_rows + line,
                                row.clone(),
                                Target::Item(index),
                                copy_of(line),
                            )
                        },
                    ));
            for (offset, line, target, copy) in visible {
                let at = start + offset;
                let mut line = line;
                if lit == Some(target) {
                    line = lit_up(line);
                }
                if picked == Some(offset) {
                    line = line.patch_style(Style::default().add_modifier(Modifier::REVERSED));
                }
                while rows.len() < at - first {
                    rows.push(Line::default());
                    copies.push(draw::RowCopy::Text);
                }
                rows.push(line);
                copies.push(copy);
            }
        }
        self.copies = copies;
        // An open run is one block on its shade, from its row through its last step and the gaps
        // between them.
        let shaded: Vec<(usize, usize)> = self
            .open_runs
            .iter()
            .filter_map(|&(from, to)| {
                let &(start, _) = self.layout.get(from)?;
                let &(last, len) = self.layout.get(to)?;
                Some((start, last + len))
            })
            .collect();
        if !shaded.is_empty() {
            while rows.len() < self.height {
                rows.push(Line::default());
            }
            for (offset, row) in rows.iter_mut().enumerate() {
                let at = first + offset;
                if shaded.iter().any(|&(start, end)| at >= start && at < end) {
                    *row = draw::shaded_row(std::mem::take(row), draw::RUN_BACKGROUND, width);
                }
            }
        }
        frame.render_widget(Paragraph::new(Text::from(rows)), area);
    }

    /// What a click on `row` of the last frame would open or close: the run whose row is drawn
    /// there, or the collapsible item, by its place on screen.
    fn target_at_row(&self, row: usize, transcript: &Transcript) -> Option<Target> {
        let index = self.item_at_row(row)?;
        let (start, _) = *self.layout.get(index)?;
        match self.placements.get(index) {
            Some(Placement::Heading { open: false, .. }) => Some(Target::Run(index)),
            Some(Placement::Heading { open: true, .. }) if self.scroll + row == start => {
                Some(Target::Run(index))
            }
            _ => transcript
                .drawn()
                .nth(index)
                .is_some_and(Entry::is_collapsible)
                .then_some(Target::Item(index)),
        }
    }

    /// The run whose row is drawn on `row` of the last frame, if any.
    pub(crate) fn run_at_row(&self, row: usize) -> Option<u64> {
        let index = self.item_at_row(row)?;
        let (start, _) = *self.layout.get(index)?;
        match self.placements.get(index) {
            Some(Placement::Heading { run, open: false }) => Some(*run),
            Some(Placement::Heading { run, open: true }) if self.scroll + row == start => {
                Some(*run)
            }
            _ => None,
        }
    }

    /// Keep the cursor on a stop of this frame: the item's own row when the run it stood under
    /// has folded, else the nearest stop before it, else after it, else none; an item gone takes
    /// the cursor with it.
    fn settle_cursor(&mut self, transcript: &Transcript) {
        let Some(stop) = self.cursor() else {
            self.cursor = None;
            return;
        };
        let stops = self.cursor_stops(transcript);
        if stops.contains(&stop) {
            return;
        }
        let nearest = stops
            .iter()
            .rev()
            .find(|held| held.index <= stop.index)
            .or_else(|| stops.iter().find(|held| held.index > stop.index))
            .copied();
        self.cursor = nearest.and_then(|stop| self.held_at(stop));
    }

    /// The run whose row the keyboard's cursor stands on, if it stands on one.
    pub(crate) fn run_under_cursor(&self) -> Option<u64> {
        let stop = self.cursor().filter(|stop| !stop.under_run)?;
        match self.placements.get(stop.index) {
            Some(Placement::Heading { run, .. }) => Some(*run),
            _ => None,
        }
    }

    /// Open a folded run, or fold an open one, and keep it that way, its row where it is.
    pub(crate) fn toggle_run(&mut self, run: u64) {
        let Some(state) = self.runs.get_mut(&run) else {
            return;
        };
        state.choice = Some(!state.open);
        if let Some(index) = self.placements.iter().position(
            |placement| matches!(placement, Placement::Heading { run: held, .. } if *held == run),
        ) {
            self.keep_in_place(index);
        }
    }

    /// Hold the item at `index` on the screen row it is on through the next frame, so what opens
    /// under it grows below it rather than pushing it out of view, and what closes draws the rows
    /// under it up to it.
    pub(crate) fn keep_in_place(&mut self, index: usize) {
        if let (Some(&id), Some(&(start, _))) = (self.ids.get(index), self.layout.get(index)) {
            self.anchor = Some((id, self.scroll as isize - start as isize));
            self.follow = false;
            self.holding = true;
        }
    }

    /// Forget which runs the user opened or folded, so every run follows the screen's setting
    /// again: what showing every call expanded, or hiding them again, asks of them.
    pub(crate) fn forget_run_choices(&mut self) {
        for state in self.runs.values_mut() {
            state.choice = None;
        }
    }

    /// The stop the cursor moves to before `from`, or the last one when `from` is none: a run's
    /// row, or a collapsible item outside a folded run.
    pub(crate) fn cursor_before(
        &self,
        transcript: &Transcript,
        from: Option<CursorStop>,
    ) -> Option<CursorStop> {
        let stops = self.cursor_stops(transcript);
        let end = from
            .and_then(|from| stops.iter().position(|stop| *stop == from))
            .unwrap_or(stops.len());
        stops.get(..end)?.last().copied()
    }

    /// The stop the cursor moves to after `from`.
    pub(crate) fn cursor_after(
        &self,
        transcript: &Transcript,
        from: CursorStop,
    ) -> Option<CursorStop> {
        let stops = self.cursor_stops(transcript);
        let at = stops.iter().position(|stop| *stop == from)?;
        stops.get(at + 1).copied()
    }

    /// Every stop of the cursor, in order, as of the last frame: a run's row, then, when the run
    /// is open, its first step where that step is collapsible, which shares its place on screen.
    fn cursor_stops(&self, transcript: &Transcript) -> Vec<CursorStop> {
        let mut stops = Vec::new();
        for (index, entry) in transcript.drawn().enumerate() {
            let on = |under_run| CursorStop { index, under_run };
            match self.placements.get(index) {
                Some(Placement::Hidden) => {}
                Some(Placement::Heading { open, .. }) => {
                    stops.push(on(false));
                    if *open && entry.is_collapsible() {
                        stops.push(on(true));
                    }
                }
                _ if entry.is_collapsible() => stops.push(on(false)),
                _ => {}
            }
        }
        stops
    }
}

/// The cursor as the viewport holds it: the item by its id, and whether it stands on the row of
/// the run the item heads rather than on the item. What it names holds as runs form and fold
/// around the item; where the cursor is drawn follows from it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct HeldCursor {
    id: u64,
    run_row: bool,
}

/// A place the keyboard's cursor stands: an item, by its place on screen, or, under the row of
/// the open run it heads, the item itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CursorStop {
    /// The item's place on screen.
    pub(crate) index: usize,
    /// Whether the cursor stands on the item under the row of the open run it heads, rather
    /// than on that row.
    pub(crate) under_run: bool,
}

/// What a click opens or closes: the run an item heads, or the item itself, by its place on
/// screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target {
    Run(usize),
    Item(usize),
}

/// The prompt stuck at the top of the transcript: its first line, cut at the edge, dimmed and on
/// the composer's shade so it reads as a reminder over the rows rather than the prompt itself,
/// which matters where it sits right above another prompt; it lights under the mouse, since a
/// click on it brings the prompt back.
pub(crate) fn draw_sticky_prompt(
    frame: &mut Frame<'_>,
    area: Rect,
    line: Line<'static>,
    hovered: bool,
) {
    if area.height == 0 {
        return;
    }
    let mut spans = draw::cut_spans(line.spans, area.width as usize);
    let tone = if hovered {
        draw::WHITE
    } else {
        draw::DIM_ON_SHADE
    };
    for span in &mut spans {
        span.style = span.style.fg(tone);
    }
    frame.render_widget(Clear, area);
    frame.render_widget(
        Paragraph::new(Line::from(spans))
            .style(Style::default().bg(super::input::COMPOSER_BACKGROUND)),
        area,
    );
}

/// A line with its dimmed text lit to white, the way a collapsible item answers the mouse over
/// it; what is colored already keeps its color.
fn lit_up(mut line: Line<'static>) -> Line<'static> {
    for span in &mut line.spans {
        if span.style.fg == Some(Color::DarkGray) {
            span.style = span.style.fg(draw::WHITE);
        }
    }
    line
}

/// Where a frame drew a symbol wider than one column out of more than one code point: a flag, a
/// keycap, a joined emoji. Each entry is the cell and the columns the symbol covers.
///
/// ratatui rewrites the cell after a wide symbol only when the symbol carries a variation
/// selector or the old cell had a visible background. A terminal that keeps a flag's second code
/// point in a cell of its own then shows that letter after the flag has scrolled away, because the
/// cell under it compares equal between the two frames. These positions let the next frame force
/// those cells out again.
pub(crate) fn wide_symbols(buffer: &Buffer) -> Vec<(u16, u16, u16)> {
    use unicode_width::UnicodeWidthStr;
    let area = buffer.area();
    let mut found = Vec::new();
    for y in area.top()..area.bottom() {
        for x in area.left()..area.right() {
            let symbol = buffer[(x, y)].symbol();
            if symbol.chars().nth(1).is_some() {
                let width = symbol.width();
                if width > 1 {
                    found.push((x, y, width as u16));
                }
            }
        }
    }
    found
}

/// Make the cells that followed the last frame's wide symbols rewrite themselves, whether or not
/// the frame's own contents changed there. See [`wide_symbols`].
pub(crate) fn refresh_after_wide_symbols(buffer: &mut Buffer, previous: &[(u16, u16, u16)]) {
    let area = *buffer.area();
    for &(x, y, width) in previous {
        for dx in 1..width {
            let column = x.saturating_add(dx);
            if column < area.right() && y < area.bottom() {
                buffer[(column, y)].set_diff_option(CellDiffOption::AlwaysUpdate);
            }
        }
    }
}

/// What runs beside the turn: the session's background tasks and the sub-agents of this process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct RunningWork {
    pub(crate) tasks: usize,
    pub(crate) subagents: usize,
}

/// The status row's context gauge: tokens in context, the model's window and the share used, as
/// `128.4k / 1.0M (13%)`, the short form of `/status`'s line. Shown from the first frame, at zero
/// occupancy, since the window is known at launch and a fact in the default row that appears only
/// after the first turn reads as missing; `None` only while the window is unknown, as `/status`
/// omits its line then.
pub(crate) fn context_gauge_text(tokens: u64, window: u64) -> Option<String> {
    if window == 0 {
        return None;
    }
    let percent = ((tokens as f64 / window as f64) * 100.0).round() as u64;
    Some(format!(
        "{} / {} ({}%)",
        meka_base::text::format_token_count(tokens),
        meka_base::text::format_token_count(window),
        percent
    ))
}

/// The facts the status row can show, and which of them it shows, in order.
pub(crate) struct StatusFacts<'a> {
    /// `[display].status_row`.
    pub(crate) shown: &'a [meka_base::config::StatusFact],
    pub(crate) permission: meka_base::permission::Permission,
    pub(crate) path: Option<String>,
    /// The project the session is on, while it is on one.
    pub(crate) project: Option<String>,
    /// The profile the session runs on, by name.
    pub(crate) profile: Option<String>,
    /// The model the profile runs, when the config names one.
    pub(crate) model: Option<String>,
    pub(crate) context: Option<String>,
    /// Background tasks and sub-agents, shown while any run.
    pub(crate) work: RunningWork,
    /// Whether the composer is in its shell mode, which the row says in red in place of the level
    /// and every fact on the left, so what Enter will do is never a surprise; the readings stay.
    pub(crate) shell_mode: bool,
}

/// A crossterm color as ratatui's.
pub(crate) fn color(color: crossterm::style::Color) -> Color {
    use ratatui::backend::FromCrossterm;
    Color::from_crossterm(color)
}

/// What the status row says, alone and in red, while the composer is in its shell mode.
pub(crate) const SHELL_MODE_LABEL: &str = "Run command in shell";

/// `count` of a noun as the banner and the status row say it: `0 skills`, `1 skill`, `2 skills`.
fn counted(count: usize, singular: &str, plural: &str) -> String {
    let noun = if count == 1 { singular } else { plural };
    format!("{count} {noun}")
}

/// The color of the bar down the composer's left edge: the permission level's, or red in the
/// shell mode, so what Enter will do is never a surprise.
pub(crate) fn composer_bar_color(facts: &StatusFacts<'_>) -> Color {
    if facts.shell_mode {
        Color::Red
    } else {
        color(facts.permission.indicator_color())
    }
}

/// The fewest columns a cut text on a row keeps, its ellipsis included, below which it is left
/// out.
const LEAST_CUT_COLUMNS: usize = 4;

/// The status row under the composer, on the terminal's background in its own colors. Against the
/// left, after a dot each, what the next prompt goes under: the permission level in its color, the
/// profile, and the model dimmed, then where the session works, the path and the project, dimmed;
/// in the shell mode, what Enter does instead, in red. Against the right edge, the session's live
/// readings, the context gauge and the work running. Each fact as the config lists it.
///
/// Where the row is narrow, the level stays whole and the readings give way to it; the facts after
/// the level give way from the last, the one that no longer fits cut to what is left (a path from
/// its start, whose tail tells it apart) when enough is left to read, and dropped with its dot
/// otherwise.
pub(crate) fn status_line(facts: &StatusFacts<'_>, width: usize) -> Line<'static> {
    use meka_base::config::StatusFact;
    /// The dot each fact after the level stands behind.
    const DOT: &str = " · ";
    let level = if facts.shell_mode {
        Span::styled(
            SHELL_MODE_LABEL.to_string(),
            Style::default().fg(Color::Red),
        )
    } else {
        Span::styled(
            facts.permission.to_string(),
            Style::default().fg(composer_bar_color(facts)),
        )
    };
    // Each fact after the level, in the order the config lists them, and whether a cut keeps its
    // start or its end.
    let mut after: Vec<(Span<'static>, bool)> = Vec::new();
    let mut readings: Vec<String> = Vec::new();
    for fact in facts.shown {
        match fact {
            _ if facts.shell_mode
                && matches!(
                    fact,
                    StatusFact::Profile
                        | StatusFact::Model
                        | StatusFact::Path
                        | StatusFact::Project
                ) => {}
            StatusFact::Profile => after.extend(
                facts
                    .profile
                    .clone()
                    .map(|profile| (Span::raw(profile), false)),
            ),
            StatusFact::Model => after.extend(
                facts
                    .model
                    .clone()
                    .map(|model| (Span::styled(model, gray()), false)),
            ),
            StatusFact::Path => after.extend(
                facts
                    .path
                    .clone()
                    .map(|path| (Span::styled(path, gray()), true)),
            ),
            StatusFact::Project => after.extend(
                facts
                    .project
                    .clone()
                    .map(|project| (Span::styled(project, gray()), false)),
            ),
            StatusFact::Context => readings.extend(facts.context.clone()),
            StatusFact::Tasks => readings.extend(
                (facts.work.tasks > 0)
                    .then(|| counted(facts.work.tasks, "background task", "background tasks")),
            ),
            StatusFact::Subagents => readings.extend(
                (facts.work.subagents > 0)
                    .then(|| counted(facts.work.subagents, "sub-agent", "sub-agents")),
            ),
        }
    }
    // A column clear at the right edge, and two between the sides. The right side has what the
    // level leaves: the readings that fit whole, in order, up to the first that does not, since a
    // reading cut short reads as another number.
    let level_width = TEXT_EDGE + display_width(&level.content);
    let room = width.saturating_sub(level_width + 2 + draw::RIGHT_MARGIN);
    let mut shown = String::new();
    for reading in &readings {
        let dot = if shown.is_empty() { "" } else { DOT };
        let left = room.saturating_sub(display_width(&shown) + display_width(dot));
        if display_width(reading) > left {
            break;
        }
        shown.push_str(dot);
        shown.push_str(reading);
    }
    let right = Span::styled(shown, gray());
    let right_width = display_width(&right.content);
    // The gap between the sides only when there is a right side to keep apart.
    let reserved = if right_width == 0 {
        draw::RIGHT_MARGIN
    } else {
        right_width + 2 + draw::RIGHT_MARGIN
    };
    let mut budget = width.saturating_sub(reserved + level_width);
    let mut left = vec![Span::raw(" ".repeat(TEXT_EDGE)), level];
    for (fact, from_start) in after {
        let wanted = display_width(DOT) + display_width(&fact.content);
        if wanted <= budget {
            budget -= wanted;
            left.push(Span::styled(DOT.to_string(), gray()));
            left.push(fact);
            continue;
        }
        let room = budget.saturating_sub(display_width(DOT));
        if room >= LEAST_CUT_COLUMNS {
            let cut = if from_start {
                draw::cut_text_start(&fact.content, room)
            } else {
                draw::cut_text(&fact.content, room)
            };
            left.push(Span::styled(DOT.to_string(), gray()));
            left.push(Span::styled(cut, fact.style));
        }
        break;
    }
    let left = draw::cut_line(Line::from(left), width.saturating_sub(reserved));
    let left_width: usize = left
        .spans
        .iter()
        .map(|span| display_width(&span.content))
        .sum();
    let fill = width.saturating_sub(left_width + right_width + 1);
    let mut spans = left.spans;
    spans.push(Span::raw(" ".repeat(fill)));
    spans.push(right);
    Line::from(spans)
}

/// What the agent is doing, as the stream says it: the word on the working row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Activity {
    /// Busy with nothing said yet about what: the request is on its way, or a result is.
    Working,
    Thinking,
    Answering,
    /// A tool call is being written or runs; which tool, and which of the two, the call's own
    /// row on the transcript says.
    UsingTool,
    /// The turn waits on the user: an approval or a question is open.
    Waiting,
    /// A `!command` runs beside the screen.
    Shell,
    /// A compaction runs and nothing more specific has been said: the summarizer, or the
    /// checkpoint turn between the things it says.
    Compacting,
}

impl Activity {
    /// What the agent is doing once `event` has passed: the stream names the thinking, the
    /// answer and the calls as they start, and a call's end or a thinking block's leaves the
    /// agent at work with nothing said yet about what comes next.
    pub(crate) fn note(&mut self, event: &FrontendEvent) {
        match event {
            FrontendEvent::TurnStarted { .. }
            | FrontendEvent::TurnFinished
            | FrontendEvent::ThinkingEnded
            | FrontendEvent::ToolCallCompleted { .. } => *self = Self::Working,
            FrontendEvent::ThinkingDelta(_)
            | FrontendEvent::ThinkingProgress { .. }
            | FrontendEvent::ThinkingBlock { .. } => *self = Self::Thinking,
            FrontendEvent::AssistantTextDelta(_) => *self = Self::Answering,
            FrontendEvent::ToolCallComposing { .. } | FrontendEvent::ToolCallStarted { .. } => {
                *self = Self::UsingTool;
            }
            _ => {}
        }
    }

    /// What the agent is doing once the runtime's `event` has passed, as [`Self::note`] reads the
    /// engine's event it stands for: a thought completed with no words is the end of one, and only
    /// a turn that succeeded leaves the agent at work as it ends.
    #[allow(
        dead_code,
        reason = "the working row reads the engine's events through note until step 4.7f calls this"
    )]
    pub(crate) fn take(&mut self, event: &crate::runtime::event::Event) {
        use meka_base::conversation::ContentBlock;

        use crate::runtime::event::{Event, PartDelta, PartEvent, PartKind, TurnEvent};
        *self = match event {
            Event::Turn(TurnEvent::Started(_)) => Self::Working,
            Event::Turn(TurnEvent::Ended(closing))
                if closing.ending.status == meka_base::turn::TurnStatus::Succeeded =>
            {
                Self::Working
            }
            Event::Part(PartEvent::Delta { delta, .. }) => match delta {
                PartDelta::Reasoning(_) | PartDelta::ReasoningEstimate(_) => Self::Thinking,
                PartDelta::Text(_) => Self::Answering,
                _ => return,
            },
            Event::Part(PartEvent::Started {
                kind: PartKind::ToolUse { .. },
                ..
            }) => Self::UsingTool,
            Event::Part(PartEvent::Completed { block, .. }) => match &**block {
                ContentBlock::Thinking { parts, .. } if parts.is_empty() => Self::Working,
                ContentBlock::Thinking { .. } => Self::Thinking,
                ContentBlock::ToolUse { .. } => Self::UsingTool,
                ContentBlock::ToolResult { .. } => Self::Working,
                _ => return,
            },
            _ => return,
        };
    }

    /// Whether nothing moves until the user answers, which stills the spinner.
    pub(crate) fn is_waiting(&self) -> bool {
        matches!(self, Self::Waiting)
    }
}

/// The spinner's frames, one cell wide in every font, in the order they turn.
const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
/// How long each frame of the spinner stands.
const SPINNER_STEP: Duration = Duration::from_millis(100);

/// The spinner's frame at `elapsed` into the work.
pub(crate) fn spinner_frame(elapsed: Duration) -> usize {
    ((elapsed.as_millis() / SPINNER_STEP.as_millis()) % SPINNER.len() as u128) as usize
}

/// The working row: the spinner in column 0 (the agent's glyph, still, while the turn waits on
/// the user), what the agent is doing at the text edge, then the seconds and the key that stops
/// it, dimmed. What does not fit at `width` goes from the end.
pub(crate) fn working_line(
    activity: &Activity,
    elapsed: Duration,
    frame: usize,
    width: usize,
) -> Line<'static> {
    let glyph = if activity.is_waiting() {
        draw::ACT_GLYPH
    } else {
        SPINNER
            .get(frame % SPINNER.len())
            .copied()
            .unwrap_or_default()
    };
    let mut spans = vec![Span::styled(
        format!("{glyph:<TEXT_EDGE$}"),
        Style::default().add_modifier(Modifier::BOLD),
    )];
    let word = match activity {
        Activity::Working => "Working",
        Activity::Thinking => "Thinking",
        Activity::Answering => "Answering",
        Activity::UsingTool => "Using a tool",
        Activity::Waiting => "Waiting for your answer",
        Activity::Shell => "Running command",
        Activity::Compacting => "Compacting the conversation",
    };
    spans.push(Span::raw(word.to_string()));
    let mut tail = vec![Span::styled(format!(" · {}s", elapsed.as_secs()), gray())];
    if !activity.is_waiting() {
        tail.push(Span::styled(" · Esc to stop".to_string(), gray()));
    }
    let used = |spans: &[Span<'static>]| -> usize {
        spans.iter().map(|span| display_width(&span.content)).sum()
    };
    while !tail.is_empty() && used(&spans) + used(&tail) > width {
        tail.pop();
    }
    spans.extend(tail);
    Line::from(spans)
}

/// The working row, its own under the blank one: [`working_line`] from the left edge.
pub(crate) fn draw_working_row(
    frame: &mut Frame<'_>,
    area: Rect,
    activity: &Activity,
    elapsed: Duration,
    spinner: usize,
) -> u16 {
    let line = working_line(activity, elapsed, spinner, area.width as usize);
    let width = line.width() as u16;
    frame.render_widget(Paragraph::new(line), area);
    width
}

/// A hint on the row above the composer, against its right edge a column clear of it, past the
/// first `taken` columns, which the working row's words and the pill cover: cut to the room left
/// when enough of it is left to read, and left out otherwise.
pub(crate) fn draw_hint(frame: &mut Frame<'_>, area: Rect, hint: &str, taken: u16) {
    let start = if taken == 0 {
        0
    } else {
        usize::from(taken) + 2
    };
    let room = usize::from(area.width).saturating_sub(start + draw::RIGHT_MARGIN);
    if display_width(hint) > room && room < LEAST_CUT_COLUMNS {
        return;
    }
    let shown = draw::cut_text(hint, room);
    let width = u16::try_from(display_width(&shown)).unwrap_or(u16::MAX);
    let x = area
        .width
        .saturating_sub(width.saturating_add(draw::RIGHT_MARGIN as u16));
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            shown,
            Style::default().fg(Color::Yellow),
        ))),
        Rect {
            x: area.x + x,
            width,
            height: 1.min(area.height),
            ..area
        },
    );
}

/// The pill while the view is scrolled up: the words on the composer's gray, as a pill the
/// mouse can hit, centered on the row it is given, or against the right edge where the center
/// would cover the row's first `taken` columns (the working row's words); `hovered`, the gray and
/// the words swap, which is the hint that a click goes there. Returns the cells it covers.
pub(crate) fn draw_back_to_bottom(
    frame: &mut Frame<'_>,
    area: Rect,
    taken: u16,
    hovered: bool,
) -> Rect {
    let label = format!(" {BACK_TO_BOTTOM} ");
    let label_width = display_width(&label).min(area.width as usize) as u16;
    let centered = area.width.saturating_sub(label_width) / 2;
    let x = if taken == 0 || centered >= taken.saturating_add(2) {
        centered
    } else {
        area.width.saturating_sub(label_width)
    };
    let pill = Rect {
        x: area.x + x,
        y: area.y,
        width: label_width,
        height: 1.min(area.height),
    };
    let (background, words) = pill_colors(hovered);
    let style = Style::default().fg(words).bg(background);
    frame.render_widget(Paragraph::new(Line::from(Span::styled(label, style))), pill);
    pill
}

/// The pill's background and the color of its words: the composer's gray under white, and the two
/// swapped while `hovered`.
fn pill_colors(hovered: bool) -> (Color, Color) {
    if hovered {
        (draw::WHITE, COMPOSER_BACKGROUND)
    } else {
        (COMPOSER_BACKGROUND, draw::WHITE)
    }
}

/// The pill's foot, where the composer's block starts half a row under the pill's words: the
/// terminal's half of each cell under them takes the pill's color, so the pill stands on the
/// block with none of the terminal's background between the two. `pill` is the cells the pill
/// covers, its rows past the first being the foot's, each a half padding row as drawn; a pill of
/// one row has none.
pub(crate) fn draw_pill_foot(frame: &mut Frame<'_>, pill: Rect, hovered: bool) {
    let foot = Rect {
        y: pill.y.saturating_add(1),
        height: pill.height.saturating_sub(1),
        ..pill
    };
    let (background, _) = pill_colors(hovered);
    frame.render_widget(
        ratatui::widgets::Block::new().style(Style::default().bg(background)),
        foot,
    );
}

/// The thumb of a scroll bar down `rows` rows that show part of a text, `above` of its rows out
/// of view over the first and `below` under the last: the thumb's first row and its length, or
/// `None` when the whole text shows. It is as long as the share of the text in view, a row at
/// least, and stands off an end that rows are out of view past, so that one row left out shows
/// as surely as a hundred.
pub(crate) fn scroll_thumb(rows: usize, above: usize, below: usize) -> Option<(usize, usize)> {
    if rows == 0 || above + below == 0 {
        return None;
    }
    let (clear_above, clear_below) = (usize::from(above > 0), usize::from(below > 0));
    let length = (rows * rows / (above + rows + below))
        .min(rows.saturating_sub(clear_above + clear_below))
        .max(1);
    let travel = rows - length;
    let first = (above * travel + (above + below) / 2) / (above + below);
    let last_start = travel.saturating_sub(clear_below);
    Some((first.clamp(clear_above.min(last_start), last_start), length))
}

/// Draw [`scroll_thumb`] down `column`, a strip beside the rows it speaks for, dim on the
/// composer's gray.
pub(crate) fn draw_scroll_thumb(frame: &mut Frame<'_>, column: Rect, above: usize, below: usize) {
    let column = column.intersection(frame.area());
    let Some((first, length)) = scroll_thumb(usize::from(column.height), above, below) else {
        return;
    };
    let style = Style::default()
        .fg(draw::DIM_ON_SHADE)
        .bg(COMPOSER_BACKGROUND);
    let thumb: Vec<Line<'static>> = (0..length)
        .map(|_| Line::from(Span::styled(draw::SCROLL_THUMB.to_string(), style)))
        .collect();
    frame.render_widget(Paragraph::new(Text::from(thumb)), Rect {
        y: column.y + first as u16,
        height: length as u16,
        ..column
    });
}

/// Whether the cell at `column`, `row` is on `pill`, the back-to-bottom pill of the last frame:
/// what a press there and the pointer over it both ask.
pub(crate) fn is_on_pill(pill: Option<Rect>, column: u16, row: u16) -> bool {
    pill.is_some_and(|pill| pill.contains(Position::new(column, row)))
}

/// A question drawn where the composer was: who asks, what it asks, then the prompt line with
/// the answer so far. Who asks and the prompt line keep their rows whatever the length of what
/// is asked; a body longer than the rows between them is read through `scroll`, and gives up a
/// row to a footer saying how much of it is out of view, on the terminal's background as a
/// panel's is.
pub(crate) fn draw_question(
    frame: &mut Frame<'_>,
    area: Rect,
    attribution: &Line<'static>,
    body: &[Line<'static>],
    scroll: &mut super::panel::BodyScroll,
    prompt: &str,
    answer: &str,
) {
    frame.render_widget(Clear, area);
    let width = area.width as usize;
    let between = (area.height as usize).saturating_sub(2);
    // The footer is drawn only where a row of the body still stands above it: a footer alone
    // would name keys that bring nothing into view.
    let footed = body.len() > between && between > 1;
    let in_view = scroll.window(body.len(), between - usize::from(footed));
    let mut lines = vec![draw::cut_line(
        attribution.clone(),
        width.saturating_sub(draw::RIGHT_MARGIN),
    )];
    lines.extend(
        body.get(in_view.clone())
            .unwrap_or_default()
            .iter()
            .cloned(),
    );
    let cursor_row = lines.len();
    lines.push(Line::from(vec![
        Span::raw(" ".repeat(TEXT_EDGE)),
        Span::styled(prompt.to_string(), Style::default().fg(Color::Yellow)),
        Span::raw(answer.to_string()),
    ]));
    let shown: Vec<Line<'static>> = lines.into_iter().map(draw::on_shade).collect();
    let cursor_column = TEXT_EDGE + display_width(prompt) + display_width(answer);
    // The composer's background, words a column short of its edge: the question stands where the
    // composer stood.
    let block = Style::default().bg(super::input::COMPOSER_BACKGROUND);
    let shaded = Rect {
        height: area.height.saturating_sub(u16::from(footed)),
        ..area
    };
    frame.render_widget(ratatui::widgets::Block::new().style(block), shaded);
    frame.render_widget(Paragraph::new(Text::from(shown)).style(block), Rect {
        width: area.width.saturating_sub(draw::RIGHT_MARGIN as u16),
        ..shaded
    });
    if footed && let Some(note) = super::panel::out_of_view_note("PgUp PgDn", body.len(), &in_view)
    {
        let note = draw::cut_text(&note, width.saturating_sub(TEXT_EDGE + draw::RIGHT_MARGIN));
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::raw(" ".repeat(TEXT_EDGE)),
                Span::styled(note, draw::gray()),
            ])),
            Rect {
                y: area.y + area.height.saturating_sub(1),
                height: 1,
                ..area
            },
        );
    }
    frame.set_cursor_position((
        area.x
            .saturating_add(cursor_column.min(area.width.saturating_sub(1) as usize) as u16),
        area.y.saturating_add(cursor_row as u16),
    ));
}

/// Rows the completion list shows at most; the pick scrolls the rest into view.
pub(crate) const COMPLETION_ROWS: usize = 10;

/// One row of a list to pick from, the completion list or a panel's choices: what is inserted or
/// chosen, and beside it what it is, or the key that picks it. A command's argument grammar is
/// `/help`'s to show; here it would set the column for every row.
pub(crate) struct ListRow {
    pub(crate) value: String,
    pub(crate) description: Option<String>,
}

/// Where a row's description stands: in a column after the longest value, as the key beside a
/// choice reads, or flush with the right edge, as facts read beside a title.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ListLayout {
    /// Two columns after the longest value.
    Column,
    /// One column short of the right edge.
    Edge,
}

/// The rows of a list `width` wide: values at the text edge, descriptions dim in a column after
/// the longest value, a row too long cut a column short of the right edge, the picked row one
/// reversed bar from edge to edge, nothing on it dimmed.
pub(crate) fn list_lines(
    rows: &[ListRow],
    picked: usize,
    width: usize,
    layout: ListLayout,
) -> Vec<Line<'static>> {
    let column = rows
        .iter()
        .map(|row| display_width(&row.value))
        .max()
        .unwrap_or(0);
    rows.iter()
        .enumerate()
        .map(|(index, row)| {
            let dim = if index == picked {
                Style::default()
            } else {
                gray()
            };
            let mut spans = vec![Span::raw(format!("{:TEXT_EDGE$}{}", "", row.value))];
            if let Some(description) = &row.description {
                let pad = match layout {
                    ListLayout::Column => column - display_width(&row.value) + 2,
                    // One column short of the edge, and never closer than two to the value.
                    ListLayout::Edge => width
                        .saturating_sub(
                            TEXT_EDGE
                                + display_width(&row.value)
                                + display_width(description)
                                + draw::RIGHT_MARGIN,
                        )
                        .max(2),
                };
                spans.push(Span::styled(format!("{:pad$}{description}", ""), dim));
            }
            let mut line =
                draw::cut_line(Line::from(spans), width.saturating_sub(draw::RIGHT_MARGIN));
            if index == picked {
                let used = line.width();
                line.spans
                    .push(Span::raw(" ".repeat(width.saturating_sub(used))));
                line.patch_style(Style::default().add_modifier(Modifier::REVERSED))
            } else {
                line
            }
        })
        .collect()
}

/// The completion list, drawn flush above the composer, at most `COMPLETION_ROWS` of it with the
/// picked row kept in view.
pub(crate) fn draw_completions(
    frame: &mut Frame<'_>,
    above: Rect,
    rows: &[ListRow],
    picked: usize,
) {
    if rows.is_empty() || above.height == 0 {
        return;
    }
    let shown = rows.len().min(above.height as usize).min(COMPLETION_ROWS);
    let first = picked.saturating_sub(shown.saturating_sub(1));
    let area = Rect {
        x: above.x,
        y: above.y + above.height - shown as u16,
        width: above.width,
        height: shown as u16,
    };
    frame.render_widget(Clear, area);
    let lines: Vec<Line<'static>> =
        list_lines(rows, picked, area.width as usize, ListLayout::Column)
            .into_iter()
            .skip(first)
            .take(shown)
            .map(draw::on_shade)
            .collect();
    frame.render_widget(
        Paragraph::new(Text::from(lines)).style(Style::default().bg(COMPOSER_BACKGROUND)),
        area,
    );
}

#[cfg(test)]
mod tests;
