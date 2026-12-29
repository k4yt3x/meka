//! Rendering the hosts share: the code theme the screen draws with, built on the terminal's own
//! palette, the thinking row's preview, the stage directions a replay stands for, the status
//! lines, how a background task, a schedule and a session's export are shown, and the helpers for
//! one-off CLI messages.

use std::{
    io::{self, Write},
    sync::OnceLock,
};

mod markdown;

use crossterm::style::{Color, Stylize};
use syntect::{
    easy::HighlightLines,
    highlighting::Theme,
    parsing::{SyntaxReference, SyntaxSet},
};

pub mod export;
mod history;
mod output;
pub mod schedule;
mod status;
pub mod task;
mod tool_params;
pub mod tui;

use meka_base::text::{
    TRUNCATION_MARKER, display_width, elide_to_width, format_token_count, sanitize_to_line,
    truncate_to_width, wrap_to_width,
};

use self::tool_params::*;
pub use self::{history::nudge_direction, output::*, status::*, tool_params::render_whole_params};

/// Narrowest width at which a line can be composed at all.
///
/// Not a legibility floor. This is arithmetic. Every budget here subtracts fixed chrome first, and
/// the widest such chrome is the screen's thinking row label; below it the subtraction leaves
/// nothing, and the promise the rest of the file is built on -- that no composed line exceeds the
/// width it was handed -- stops being satisfiable at all. This leaves a few columns above that so
/// each surface can still show a truncation marker rather than only its own prefix.
///
/// A terminal this narrow wraps Meka's chrome whatever the width says, so composing at the
/// narrowest width that still works costs nothing that was not already lost.
pub(crate) const MIN_OUTPUT_WIDTH: usize = 20;

/// Which fenced code block a run of markdown lines is in, by CommonMark's rule: a fence of three
/// or more backticks or tildes opens one, and only a run of its own character at least as long
/// closes it.
#[derive(Default)]
struct Fences {
    open: Option<(char, usize)>,
}

impl Fences {
    /// Read the next line, and say whether it belongs to a fenced block, its fences included.
    fn read(&mut self, line: &str) -> bool {
        let trimmed = line.trim_start();
        let run = |marker: char| {
            trimmed
                .chars()
                .take_while(|&character| character == marker)
                .count()
        };
        match self.open {
            Some((marker, length)) => {
                if run(marker) >= length && trimmed.trim_start_matches(marker).trim().is_empty() {
                    self.open = None;
                }
                true
            }
            None => {
                self.open = ['`', '~']
                    .into_iter()
                    .map(|marker| (marker, run(marker)))
                    .find(|&(_, length)| length >= 3);
                self.open.is_some()
            }
        }
    }
}

/// Whether `markdown` ends inside a fenced code block it has not closed.
fn ends_inside_a_fence(markdown: &str) -> bool {
    let mut fences = Fences::default();
    for line in markdown.lines() {
        fences.read(line);
    }
    fences.open.is_some()
}

/// `text` with a blank line after each table that a line other than a row follows: GFM reads such
/// a line as one more row, and a model writing prose straight under a table means a paragraph. The
/// body of a fenced code block is left as written.
fn normalize_spacing(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let mut result = Vec::with_capacity(lines.len());
    let mut fences = Fences::default();
    for (index, line) in lines.iter().enumerate() {
        result.push(*line);
        if fences.read(line) {
            continue;
        }
        if is_table_line(line)
            && lines
                .get(index + 1)
                .is_some_and(|next| !next.trim().is_empty() && !next.trim_start().starts_with('|'))
        {
            result.push("");
        }
    }
    let mut output = result.join("\n");
    if text.ends_with('\n') {
        output.push('\n');
    }
    output
}

/// Holds the expensive-to-load syntect assets, a `SyntaxSet` (~1 MB bincode blob) and the code
/// theme, so subsequent highlighting calls can reuse them without paying the decode cost each
/// time. Session-resume reprint and live streaming both highlight per line;
/// initializing assets once per process turns that cost from ~50 ms/call into <1 ms/call.
struct Highlighter {
    syntax_set: SyntaxSet,
    theme: Theme,
}

static HIGHLIGHTER: OnceLock<Highlighter> = OnceLock::new();

fn highlighter() -> &'static Highlighter {
    HIGHLIGHTER.get_or_init(|| Highlighter {
        syntax_set: SyntaxSet::load_defaults_newlines(),
        theme: code_theme(),
    })
}

/// A color in the code theme: the terminal's own, by its place in the sixteen, carried in the
/// red channel with an alpha of one, or the default foreground with an alpha of zero. Syntect
/// colors are RGB; this is how a theme built on the palette rides in one, and
/// [`palette_slot`] is the one reader of the encoding.
const fn palette(index: u8) -> syntect::highlighting::Color {
    syntect::highlighting::Color {
        r: index,
        g: 0,
        b: 0,
        a: 1,
    }
}

/// The terminal's default foreground, in the same encoding.
const FOREGROUND: syntect::highlighting::Color = syntect::highlighting::Color {
    r: 0,
    g: 0,
    b: 0,
    a: 0,
};

/// The palette slot a code theme color names, or `None` for the default foreground.
pub(crate) fn palette_slot(color: syntect::highlighting::Color) -> Option<u8> {
    (color.a == 1).then_some(color.r)
}

/// The code theme: the terminal's sixteen colors, one each for the five things worth telling
/// apart in a fenced block, so code reads in the palette the rest of the output uses and follows
/// the terminal's theme as the prose does. Everything unnamed here is the plain foreground.
fn code_theme() -> Theme {
    use syntect::highlighting::{ScopeSelectors, StyleModifier, ThemeItem, ThemeSettings};
    let rules: [(&str, u8); 5] = [
        ("comment, punctuation.definition.comment", 8),
        ("string, string.quoted, string.regexp, markup.raw", 2),
        ("constant.numeric, constant.language, constant.character", 3),
        ("keyword, storage, keyword.operator.word", 4),
        (
            "entity.name.function, support.function, entity.name.type, entity.name.class, \
             support.type, support.class",
            6,
        ),
    ];
    let scopes = rules
        .iter()
        .filter_map(|(selector, index)| {
            let scope = match selector.parse::<ScopeSelectors>() {
                Ok(scope) => scope,
                Err(error) => {
                    tracing::debug!("failed to parse a code theme selector: {error:?}");
                    return None;
                }
            };
            Some(ThemeItem {
                scope,
                style: StyleModifier {
                    foreground: Some(palette(*index)),
                    background: None,
                    font_style: None,
                },
            })
        })
        .collect();
    Theme {
        name: Some("Meka terminal".to_string()),
        author: None,
        settings: ThemeSettings {
            foreground: Some(FOREGROUND),
            ..ThemeSettings::default()
        },
        scopes,
    }
}

/// Extract the language token from an opening code fence: ```` ```rust ````→`Some("rust")`,
/// ```` ``` ````→`None`, ```` ```rust,ignore ````/```` ```js title=x ````→the first token. The
/// token is whatever precedes the first whitespace or comma after the backticks.
fn parse_fence_language(fence_line: &str) -> Option<&str> {
    let after = fence_line.trim_start().trim_start_matches('`');
    let token = after
        .split(|character: char| character.is_whitespace() || character == ',')
        .next()
        .unwrap_or("")
        .trim();
    (!token.is_empty()).then_some(token)
}

/// Resolve a fence language tag to a syntect grammar, falling back to plain text for an absent or
/// unrecognized tag (which then renders uncolored rather than erroring). `find_syntax_by_token` is
/// already case-insensitive on both extension and grammar name in syntect 5.x, so lowercase tags
/// like `rust`/`python`/`json` resolve directly; the alias arm only covers tags that are neither a
/// file extension nor a grammar name.
fn syntax_for_language(lang: Option<&str>) -> &'static SyntaxReference {
    let set = &highlighter().syntax_set;
    let Some(lang) = lang.map(str::trim).filter(|value| !value.is_empty()) else {
        return set.find_syntax_plain_text();
    };
    let resolved = match lang.to_ascii_lowercase().as_str() {
        "text" | "plain" | "plaintext" => Some(set.find_syntax_plain_text()),
        "shell" | "console" => set.find_syntax_by_extension("sh"),
        _ => set.find_syntax_by_token(lang),
    };
    resolved.unwrap_or_else(|| set.find_syntax_plain_text())
}

fn is_table_line(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.starts_with('|') && trimmed.ends_with('|') && trimmed.len() > 1
}

/// `text` flattened onto one line. Reasoning tends to open with a short header (`Key facts:`,
/// `Plan:`) and put the substance on the lines below it, so words are pulled up across line breaks
/// rather than the row being spent on the header.
fn collapse_to_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The styled runs of the screen's thinking row: the block on one line, its markdown rendered to
/// styles and its escapes stripped. The row cuts the runs at its own edge, so the one marker on the
/// screen is the screen's own.
fn thinking_preview_runs(thinking: &str) -> Vec<markdown::OwnedCompound> {
    let mut runs =
        markdown::inline_runs(&sanitize_to_line(&collapse_to_line(thinking), usize::MAX));
    // The parser turns an entity back into the character it spells, `&#x202E;` into the override
    // the line was just cleared of, so each run it read is held to the rule its input was.
    for run in &mut runs {
        run.text = sanitize_to_line(&run.text, usize::MAX);
    }
    runs
}

/// What a provider said about a stop, as a row of the screen says it: on one line, its markdown
/// read as an answer's is, so a link reads as its words and then where it goes, and its escapes
/// stripped. The row wraps it in the one style it is drawn in, so emphasis is not kept.
pub fn explanation_line(explanation: &str) -> String {
    let stated = collapse_to_line(&meka_base::text::sanitize_stream_text(explanation));
    let read: String = markdown::inline_runs(&stated)
        .into_iter()
        .map(|run| run.text)
        .collect();
    // The parser turns an entity back into the character it spells, `&#x202E;` into the override
    // the text was just cleared of, so what it read is held to the rule its input was.
    let read = collapse_to_line(&meka_base::text::sanitize_stream_text(&read));
    // Words that are markdown's structure alone, a rule or an opened fence, read as nothing, and
    // are said as written.
    if read.is_empty() { stated } else { read }
}

/// How much of a schedule's prompt the stage direction quotes, in columns: enough to
/// recognize the schedule the person wrote, short enough that the line fits a terminal with the
/// lateness note on.
const FIRE_DIRECTION_PROMPT_COLUMNS: usize = 40;

/// The stage direction the screen prints where a scheduled fire lands, opening a turn or read by
/// one already running: the schedule, its lateness when that is material, and the opening of its
/// prompt, which the person wrote and needs only to recognize. A fire read back from the log
/// carries no lateness: it is news as it happens, and a replay is not the time for it.
pub fn fire_direction(
    schedule_id: &str,
    prompt: &str,
    late: Option<meka_base::ports::FireLateness>,
) -> String {
    let short_id = schedule_id
        .get(..meka_base::text::ID_PREFIX)
        .unwrap_or(schedule_id);
    let prompt = meka_base::text::sanitize_to_line(prompt, FIRE_DIRECTION_PROMPT_COLUMNS);
    match late {
        Some(late) => {
            // The occurrence being delivered counts among the ones the fire stands in for, as
            // the prompt the model gets counts it.
            let occurrences = late.coalesced + 1;
            format!(
                "Schedule {short_id} fired {} late, replacing {occurrences} missed \
                 occurrence{}: {prompt}",
                meka_base::schedule::format_late(late.late_by),
                if occurrences == 1 { "" } else { "s" }
            )
        }
        None => format!("Schedule {short_id} fired: {prompt}"),
    }
}

#[cfg(test)]
mod direction_tests;

#[cfg(test)]
mod tests;
