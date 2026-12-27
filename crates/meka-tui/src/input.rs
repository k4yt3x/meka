//! The composer and the keys: the text area the user types into, its recall, slash completion,
//! and the one table that says what a key does.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use meka_runtime::doors::Recall;
use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Modifier, Style},
};
use ratatui_textarea::{CursorMove, TextArea, WrapMode};

/// The composer's background: a dark block that reads as "type here" on a dark theme and stays
/// quiet on a light one.
pub(crate) const COMPOSER_BACKGROUND: Color = Color::Indexed(234);

/// Entries loaded into memory when a walk through the recall entries begins.
const RECALL_WALK_ENTRIES: usize = 500;

/// Matches shown for a recall search.
const RECALL_SEARCH_MATCHES: i64 = 50;

/// Where a key lands, which decides what it means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Focus {
    /// The composer, with nothing open over it.
    Composer,
    /// The composer with the completion list open.
    Completion,
    /// The recall search.
    Search,
    /// A panel in place of the composer: a command's answer, a picker, the approval prompt.
    Panel,
    /// A question from an MCP server, answered by typing: the elicitation prompt.
    Question,
    /// The sessions screen with the cursor on its rows: every key moves or acts, and none is text.
    Sessions,
    /// The sessions screen's filter being typed: the arrows move over what it shows, Enter resumes
    /// the session under the cursor, Esc stops the typing, and every other key is text.
    SessionsFilter,
    /// The sessions screen's title field: Enter saves the title, Esc leaves the session's as it
    /// was, and every other key is text.
    SessionsTitle,
    /// The sessions screen asking whether to remove: `y` removes, and every other key keeps.
    SessionsQuestion,
    /// The view of a sub-agent, which is only read: its keys move the view, and none is text.
    Subagent,
}

/// What a key does. One table, so every binding is readable in one place and a key cannot mean
/// two things in two places.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Action {
    /// Enter: send the composer, accept a pick, answer a question.
    Submit,
    Newline,
    CyclePermission,
    /// Ctrl+C, or Esc while something runs: what the screen's `interrupt` does.
    Interrupt,
    /// Ctrl+D on an empty composer.
    Leave,
    /// Esc when nothing runs: close whatever is open, let go of the item cursor, or return to the
    /// bottom.
    Escape,
    RecallPrevious,
    RecallNext,
    /// Ctrl+R: open the recall search, or step to its next match.
    RecallSearch,
    /// Ctrl+S: open the sessions screen, which the same key closes.
    OpenSessions,
    /// Tab: fill in the picked completion, or open the list again after Esc.
    Complete,
    /// Ctrl+V: attach the image on the clipboard to the next prompt.
    PasteImage,
    /// Up and Down while a list is open.
    PickPrevious,
    PickNext,
    ScrollUp,
    ScrollDown,
    ScrollTop,
    ScrollBottom,
    /// Alt+Up and Alt+Down: walk the collapsible items.
    CursorPrevious,
    CursorNext,
    /// Enter or Space with an item picked out.
    ToggleItem,
    ToggleThinking,
    ToggleTools,
    CycleSendClass,
    Redraw,
    /// A key of the sessions screen.
    Sessions(SessionsAction),
    /// A key that leaves the view of a sub-agent.
    Subagent(SubagentAction),
    /// Anything else goes to the text in focus.
    Edit,
}

/// How a key leaves the view of a sub-agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SubagentAction {
    /// Esc: back to the list of the session's sub-agents.
    Back,
    /// `q`: back to the session.
    Close,
}

/// What a key does on the sessions screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SessionsAction {
    Previous,
    Next,
    HalfPageUp,
    HalfPageDown,
    PageUp,
    PageDown,
    First,
    Last,
    /// To the first session of the group before, or of this one from further down it.
    PreviousGroup,
    NextGroup,
    /// Enter: resume the session.
    Accept,
    /// Enter in the title field: save the title typed.
    SaveTitle,
    Rename,
    Pin,
    /// Mark the session for removal, or unmark it, and move on.
    Mark,
    /// Ask whether to remove the marked sessions, or the one under the cursor when none is.
    Remove,
    /// `y` at that question.
    Confirm,
    Filter,
    /// Esc: back out of one thing, the sessions screen itself last.
    Back,
    Close,
}

/// What the composer is like when a key arrives, for the keys whose meaning depends on it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ComposerState {
    pub(crate) empty: bool,
    /// The cursor is on the first row of the text as drawn, where a line that wraps is several.
    pub(crate) at_first_row: bool,
    /// The cursor is on the last row of the text as drawn.
    pub(crate) at_last_row: bool,
    /// The composer shows a recall entry as the walk put it there, so Up and Down walk on to the
    /// entries beside it, whatever row the cursor is on.
    pub(crate) walking: bool,
    /// An item is picked out, so Enter and Space act on it.
    pub(crate) cursor: bool,
    /// Something a stop reaches runs, the host's answer or a `!command`, so Esc stops it rather
    /// than backing out of the view.
    pub(crate) busy: bool,
}

/// The key table.
pub(crate) fn action_for(key: &KeyEvent, focus: Focus, composer: ComposerState) -> Action {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    // Held with anything but Shift, which a capital and Shift+Tab are typed with.
    let chord = !key.modifiers.difference(KeyModifiers::SHIFT).is_empty();
    match focus {
        Focus::Question => match key.code {
            KeyCode::Enter => Action::Submit,
            KeyCode::Esc => Action::Escape,
            KeyCode::Char('c') if ctrl => Action::Interrupt,
            KeyCode::Char('l') if ctrl => Action::Redraw,
            KeyCode::PageUp => Action::ScrollUp,
            KeyCode::PageDown => Action::ScrollDown,
            KeyCode::Home if ctrl => Action::ScrollTop,
            KeyCode::End if ctrl => Action::ScrollBottom,
            _ => Action::Edit,
        },
        // Typing into a panel does nothing but pick: it has no field. `j` and `k` move as the
        // arrows do, for the hands that expect them.
        Focus::Panel => match key.code {
            KeyCode::Enter => Action::Submit,
            KeyCode::Esc | KeyCode::Char('q') => Action::Escape,
            KeyCode::Char('c') if ctrl => Action::Interrupt,
            KeyCode::Char('l') if ctrl => Action::Redraw,
            KeyCode::Up | KeyCode::Char('k') => Action::PickPrevious,
            KeyCode::Down | KeyCode::Char('j') => Action::PickNext,
            KeyCode::PageUp => Action::ScrollUp,
            KeyCode::PageDown => Action::ScrollDown,
            KeyCode::Home if ctrl => Action::ScrollTop,
            KeyCode::End if ctrl => Action::ScrollBottom,
            _ => Action::Edit,
        },
        // The sessions screen is driven as a list in vim is. A chord is never the letter it
        // holds, whatever is held with it: Alt+D removes nothing.
        Focus::Sessions => match key.code {
            KeyCode::Char('c') if ctrl => Action::Interrupt,
            KeyCode::Char('l') if ctrl => Action::Redraw,
            KeyCode::Char('u') if ctrl => Action::Sessions(SessionsAction::HalfPageUp),
            KeyCode::Char('d') if ctrl => Action::Sessions(SessionsAction::HalfPageDown),
            KeyCode::Char('b') if ctrl => Action::Sessions(SessionsAction::PageUp),
            KeyCode::Char('f') if ctrl => Action::Sessions(SessionsAction::PageDown),
            KeyCode::Char('s') if ctrl => Action::Sessions(SessionsAction::Close),
            KeyCode::PageUp => Action::Sessions(SessionsAction::PageUp),
            KeyCode::PageDown => Action::Sessions(SessionsAction::PageDown),
            KeyCode::Home => Action::Sessions(SessionsAction::First),
            KeyCode::End => Action::Sessions(SessionsAction::Last),
            _ if chord => Action::Edit,
            KeyCode::Enter => Action::Sessions(SessionsAction::Accept),
            KeyCode::Esc => Action::Sessions(SessionsAction::Back),
            KeyCode::Char('q') => Action::Sessions(SessionsAction::Close),
            KeyCode::Up | KeyCode::Char('k') => Action::Sessions(SessionsAction::Previous),
            KeyCode::Down | KeyCode::Char('j') => Action::Sessions(SessionsAction::Next),
            KeyCode::Char('g') => Action::Sessions(SessionsAction::First),
            KeyCode::Char('G') => Action::Sessions(SessionsAction::Last),
            KeyCode::BackTab | KeyCode::Char('[') => {
                Action::Sessions(SessionsAction::PreviousGroup)
            }
            KeyCode::Tab | KeyCode::Char(']') => Action::Sessions(SessionsAction::NextGroup),
            KeyCode::Char('r') => Action::Sessions(SessionsAction::Rename),
            KeyCode::Char('p') => Action::Sessions(SessionsAction::Pin),
            KeyCode::Char(' ') => Action::Sessions(SessionsAction::Mark),
            KeyCode::Char('d') => Action::Sessions(SessionsAction::Remove),
            KeyCode::Char('/') => Action::Sessions(SessionsAction::Filter),
            _ => Action::Edit,
        },
        // Ctrl+C leaves either field as Esc does, as it leaves the recall search. Ctrl+S closes
        // the sessions screen from its filter as from its list; in the title field it is no key,
        // since it saves in other programs and closing would discard the title typed.
        Focus::SessionsFilter => match key.code {
            KeyCode::Enter => Action::Sessions(SessionsAction::Accept),
            KeyCode::Esc => Action::Sessions(SessionsAction::Back),
            KeyCode::Char('c') if ctrl => Action::Sessions(SessionsAction::Back),
            KeyCode::Char('s') if ctrl => Action::Sessions(SessionsAction::Close),
            KeyCode::Char('l') if ctrl => Action::Redraw,
            KeyCode::Up => Action::Sessions(SessionsAction::Previous),
            KeyCode::Down => Action::Sessions(SessionsAction::Next),
            KeyCode::PageUp => Action::Sessions(SessionsAction::PageUp),
            KeyCode::PageDown => Action::Sessions(SessionsAction::PageDown),
            _ => Action::Edit,
        },
        Focus::SessionsTitle => match key.code {
            KeyCode::Enter => Action::Sessions(SessionsAction::SaveTitle),
            KeyCode::Esc => Action::Sessions(SessionsAction::Back),
            KeyCode::Char('c') if ctrl => Action::Sessions(SessionsAction::Back),
            KeyCode::Char('l') if ctrl => Action::Redraw,
            _ => Action::Edit,
        },
        // Nothing but a bare `y` removes: a key already on its way, Enter above all, keeps.
        Focus::SessionsQuestion => match key.code {
            KeyCode::Char('y') if !chord => Action::Sessions(SessionsAction::Confirm),
            KeyCode::Char('l') if ctrl => Action::Redraw,
            _ => Action::Sessions(SessionsAction::Back),
        },
        // The transcript's own keys, and the two that leave. Esc goes back whatever runs: the
        // turn in flight is the session's, and is stopped from the session's own screen. A chord
        // is never the letter it holds.
        Focus::Subagent => match key.code {
            KeyCode::Char('c') if ctrl => Action::Interrupt,
            KeyCode::Char('l') if ctrl => Action::Redraw,
            KeyCode::Char('t') if ctrl => Action::ToggleThinking,
            KeyCode::Char('o') if ctrl => Action::ToggleTools,
            KeyCode::Home if ctrl => Action::ScrollTop,
            KeyCode::End if ctrl => Action::ScrollBottom,
            KeyCode::Up if alt => Action::CursorPrevious,
            KeyCode::Down if alt => Action::CursorNext,
            KeyCode::PageUp => Action::ScrollUp,
            KeyCode::PageDown => Action::ScrollDown,
            _ if chord => Action::Edit,
            KeyCode::Enter | KeyCode::Char(' ') if composer.cursor => Action::ToggleItem,
            KeyCode::Esc => Action::Subagent(SubagentAction::Back),
            KeyCode::Char('q') => Action::Subagent(SubagentAction::Close),
            _ => Action::Edit,
        },
        Focus::Search => match key.code {
            KeyCode::Enter => Action::Submit,
            KeyCode::Esc => Action::Escape,
            KeyCode::Char('r') if ctrl => Action::RecallSearch,
            KeyCode::Char('c') if ctrl => Action::Escape,
            KeyCode::Up => Action::PickPrevious,
            KeyCode::Down => Action::PickNext,
            _ => Action::Edit,
        },
        Focus::Completion => match key.code {
            KeyCode::Tab => Action::Complete,
            KeyCode::BackTab => Action::PickPrevious,
            KeyCode::Enter => Action::Submit,
            KeyCode::Esc => Action::Escape,
            KeyCode::Up => Action::PickPrevious,
            KeyCode::Down => Action::PickNext,
            KeyCode::Char('c') if ctrl => Action::Escape,
            _ => Action::Edit,
        },
        Focus::Composer => match key.code {
            KeyCode::Enter if alt || shift => Action::Newline,
            KeyCode::Char('j') if ctrl => Action::Newline,
            KeyCode::Enter if composer.cursor => Action::ToggleItem,
            KeyCode::Char(' ') if composer.cursor => Action::ToggleItem,
            KeyCode::Enter => Action::Submit,
            KeyCode::BackTab => Action::CyclePermission,
            KeyCode::Char('c') if ctrl => Action::Interrupt,
            KeyCode::Esc if composer.busy => Action::Interrupt,
            KeyCode::Char('d') if ctrl && composer.empty => Action::Leave,
            KeyCode::Esc => Action::Escape,
            KeyCode::Up if alt => Action::CursorPrevious,
            KeyCode::Down if alt => Action::CursorNext,
            KeyCode::Up if composer.walking || composer.at_first_row => Action::RecallPrevious,
            KeyCode::Down if composer.walking || composer.at_last_row => Action::RecallNext,
            KeyCode::Char('r') if ctrl => Action::RecallSearch,
            KeyCode::Tab => Action::Complete,
            KeyCode::PageUp => Action::ScrollUp,
            KeyCode::PageDown => Action::ScrollDown,
            KeyCode::Home if ctrl => Action::ScrollTop,
            KeyCode::End if ctrl => Action::ScrollBottom,
            KeyCode::Char('t') if ctrl => Action::ToggleThinking,
            KeyCode::Char('o') if ctrl => Action::ToggleTools,
            KeyCode::Char('s') if alt => Action::CycleSendClass,
            KeyCode::Char('s') if ctrl => Action::OpenSessions,
            KeyCode::Char('v') if ctrl => Action::PasteImage,
            KeyCode::Char('l') if ctrl => Action::Redraw,
            _ => Action::Edit,
        },
    }
}

/// A key typed into a field of one line, the recall search's, a form's or the sessions screen's:
/// a character goes on its end, Backspace takes one back, Ctrl+W a word and Ctrl+U all of it.
/// Answers whether the text changed.
pub(crate) fn edit_line(text: &mut String, key: &KeyEvent) -> bool {
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    let before = text.len();
    match key.code {
        KeyCode::Backspace => {
            text.pop();
        }
        KeyCode::Char('u') if control => text.clear(),
        KeyCode::Char('w') if control => {
            let word = |character: char| !character.is_whitespace();
            let kept = text.trim_end().trim_end_matches(word).len();
            text.truncate(kept);
        }
        KeyCode::Char(character) if !control => text.push(character),
        _ => {}
    }
    text.len() != before
}

/// A paste into a field of one line, the fields [`edit_line`] types into: it goes on the end as
/// one line, its blanks of every kind as spaces and its control characters dropped. The rest stays
/// as pasted, since what the field holds is its reader's to judge, not what a row can measure of
/// it. Answers whether the text changed.
pub(crate) fn paste_line(text: &mut String, pasted: &str) -> bool {
    let before = text.len();
    text.extend(
        pasted
            .chars()
            .map(|character| match character.is_whitespace() {
                true => ' ',
                false => character,
            })
            .filter(|character| !character.is_control()),
    );
    text.len() != before
}

/// One thing Tab can complete to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Suggestion {
    pub(crate) value: String,
    pub(crate) description: Option<String>,
    /// Whether a space follows, so the user can move on once a value is chosen.
    pub(crate) append_whitespace: bool,
    /// The byte range of the line the value replaces.
    pub(crate) start: usize,
    pub(crate) end: usize,
}

/// `/mcp` first-argument keywords, mirroring the grammar the parser accepts.
pub(crate) const MCP_SUBCOMMANDS: [&str; 4] = ["list", "reconnect", "login", "logout"];

/// Permission levels in canonical order, so the completions cannot drift from what the parser
/// accepts.
const PERMISSION_LEVELS: [meka_base::permission::Permission; 4] = [
    meka_base::permission::Permission::None,
    meka_base::permission::Permission::Read,
    meka_base::permission::Permission::Workspace,
    meka_base::permission::Permission::Unrestricted,
];

/// What Tab completes from. Snapshots rather than lookups, because completion runs on every
/// keystroke while the list is open, and a skill walk reads every `SKILL.md`.
pub(crate) struct Completer {
    pub(crate) mcp_server_names: Vec<String>,
    /// Refreshed before each prompt by the screen, since `[skills] agent_managed` lets the agent
    /// change the set mid-session.
    pub(crate) skill_names: Arc<std::sync::RwLock<Vec<String>>>,
    pub(crate) profile_names: Vec<String>,
    pub(crate) project_names: Vec<String>,
}

impl Completer {
    /// What fits the token under `pos` in `line`; a `/cd` argument completes against `cwd`, the
    /// directory of the session on screen.
    pub(crate) fn suggestions(&self, line: &str, pos: usize, cwd: &Path) -> Vec<Suggestion> {
        let Some(after_slash) = line.strip_prefix('/') else {
            return Vec::new();
        };
        let before_cursor = line.get(..pos).unwrap_or(line);

        if !before_cursor.contains(char::is_whitespace) {
            // Still in the command word: complete command names. Aliases are not offered, since
            // `/exit` and `/quit` side by side would be noise.
            let typed = line.get(1..pos).unwrap_or("");
            return meka_host::COMMANDS
                .iter()
                .filter(|command| command.name.starts_with(typed))
                .map(|command| Suggestion {
                    value: format!("/{}", command.name),
                    description: Some(command.help.to_string()),
                    append_whitespace: !command.arg_hint.is_empty(),
                    start: 0,
                    end: pos,
                })
                .collect();
        }

        let command = after_slash.split_whitespace().next().unwrap_or("");
        let token_start = before_cursor
            .char_indices()
            .rev()
            .find(|(_, character)| character.is_whitespace())
            .map_or(0, |(index, character)| index + character.len_utf8());
        let prefix = line.get(token_start..pos).unwrap_or("");
        // The command word is token 0, so the first argument is token 1.
        let argument_index = before_cursor
            .get(..token_start)
            .unwrap_or("")
            .split_whitespace()
            .count();

        match command {
            "permission" if argument_index == 1 => terminal_suggestions(
                PERMISSION_LEVELS.iter().map(|level| level.to_string()),
                prefix,
                token_start,
                pos,
            ),
            "approvals" if argument_index == 1 => terminal_suggestions(
                ["on", "off"].iter().map(|state| state.to_string()),
                prefix,
                token_start,
                pos,
            ),
            "profile" if argument_index == 1 => {
                terminal_suggestions(self.profile_names.iter().cloned(), prefix, token_start, pos)
            }
            "project" if argument_index == 1 => terminal_suggestions(
                ["open", "close"].iter().map(|verb| verb.to_string()),
                prefix,
                token_start,
                pos,
            ),
            "project" if argument_index == 2 => {
                let verb = before_cursor
                    .get(..token_start)
                    .unwrap_or("")
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("");
                if verb == "open" {
                    terminal_suggestions(
                        self.project_names.iter().cloned(),
                        prefix,
                        token_start,
                        pos,
                    )
                } else {
                    Vec::new()
                }
            }
            "skill" if argument_index == 1 => {
                let names = meka_base::sync::read(&self.skill_names).clone();
                terminal_suggestions(names, prefix, token_start, pos)
            }
            "mcp" if argument_index == 1 => terminal_suggestions(
                MCP_SUBCOMMANDS.iter().map(|keyword| keyword.to_string()),
                prefix,
                token_start,
                pos,
            ),
            "mcp" if argument_index == 2 => {
                let subcommand = before_cursor
                    .get(..token_start)
                    .unwrap_or("")
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("");
                if matches!(subcommand, "reconnect" | "login" | "logout") {
                    terminal_suggestions(
                        self.mcp_server_names.iter().cloned(),
                        prefix,
                        token_start,
                        pos,
                    )
                } else {
                    Vec::new()
                }
            }
            "cd" => complete_cd_path(cwd, prefix, token_start, pos),
            _ => Vec::new(),
        }
    }
}

/// Suggestions for a single-token argument, prefix-filtered, each followed by a space.
fn terminal_suggestions(
    candidates: impl IntoIterator<Item = String>,
    prefix: &str,
    token_start: usize,
    pos: usize,
) -> Vec<Suggestion> {
    candidates
        .into_iter()
        .filter(|candidate| candidate.starts_with(prefix))
        .map(|candidate| Suggestion {
            value: candidate,
            description: None,
            append_whitespace: true,
            start: token_start,
            end: pos,
        })
        .collect()
}

/// Complete a `/cd` argument to matching subdirectories. Only directories are offered, and each
/// value ends in `/` so Tab can keep drilling into nested directories.
fn complete_cd_path(cwd: &Path, token: &str, token_start: usize, pos: usize) -> Vec<Suggestion> {
    let (parent_portion, partial) = match token.rfind('/') {
        Some(index) => (&token[..=index], &token[index + 1..]),
        None => ("", token),
    };
    let scan_dir = if parent_portion.is_empty() {
        cwd.to_path_buf()
    } else {
        let Some(expanded) = meka_base::paths::expand_user_path(parent_portion) else {
            return Vec::new();
        };
        cwd.join(expanded)
    };
    let Ok(entries) = std::fs::read_dir(&scan_dir) else {
        return Vec::new();
    };
    let mut suggestions = Vec::new();
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|file_type| file_type.is_dir()) {
            continue;
        }
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        // Hidden unless the user has started typing a dot, as a shell completes.
        if name.starts_with('.') && !partial.starts_with('.') {
            continue;
        }
        if !name.starts_with(partial) {
            continue;
        }
        suggestions.push(Suggestion {
            value: format!("{parent_portion}{name}/"),
            description: None,
            append_whitespace: false,
            start: token_start,
            end: pos,
        });
    }
    suggestions.sort_by(|left, right| left.value.cmp(&right.value));
    suggestions
}

/// A walk through the recall entries with Up and Down: what was being typed when it began, and
/// where it is.
struct Walk {
    draft: String,
    /// Oldest first, as the store hands them back.
    entries: Vec<String>,
    /// Index into `entries`, or its length for the draft.
    index: usize,
    /// The composer's text as the walk last put it there, which tells an entry that still stands
    /// as recalled from one edited since.
    shown: String,
}

/// The recall search Ctrl+R opens.
pub(crate) struct Search {
    pub(crate) query: String,
    /// Newest first.
    pub(crate) matches: Vec<String>,
    pub(crate) picked: usize,
}

impl Search {
    pub(crate) fn picked_match(&self) -> Option<&str> {
        self.matches.get(self.picked).map(String::as_str)
    }
}

/// The completion list, open while the line has something to complete.
pub(crate) struct Completion {
    pub(crate) rows: Vec<Suggestion>,
    pub(crate) picked: usize,
}

/// A chip above the composer's text: an image being read off the screen's thread, under the id
/// its read answers with, or one ready to send.
enum Chip {
    Reading { id: u64, label: String },
    Ready(Attachment),
}

impl Chip {
    fn label(&self) -> &str {
        match self {
            Chip::Reading { label, .. } => label,
            Chip::Ready(attachment) => &attachment.label,
        }
    }
}

/// An image attached to the composer, sent with the next prompt.
pub(crate) struct Attachment {
    pub(crate) source: meka_base::image::ImageSource,
    /// What the chip says: the file's name, or the pixel size of a clipboard image.
    pub(crate) label: String,
    /// What the transcript draws of it once it is sent.
    pub(crate) picture: meka_host::render::tui::Picture,
}

/// Where the composer's text went in a frame, and how much of it the frame left out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DrawnText {
    /// The cells the text was drawn in, which [`Composer::place_cursor`] counts a click from.
    pub(crate) area: Rect,
    /// Rows of the text out of view over the first row shown.
    pub(crate) above: usize,
    /// Rows of the text out of view under the last row shown.
    pub(crate) below: usize,
}

/// The text the user is typing, with its recall and the lists that open over it.
pub(crate) struct Composer {
    area: TextArea<'static>,
    /// Images to send with the next prompt, shown as chips above the text in the order they
    /// were attached, each held in its place while it is read.
    chips: Vec<Chip>,
    /// Whether what is typed is a shell command rather than a prompt: entered by typing `!`
    /// into an empty composer, which the mode holds in place of the character, and left by
    /// Backspace on the empty composer. The `!` is the text's again in [`Self::text`], so the
    /// command runs, is remembered and is recalled as `!cmd`.
    shell_mode: bool,
    recall: Option<Recall>,
    walk: Option<Walk>,
    pub(crate) search: Option<Search>,
    pub(crate) completion: Option<Completion>,
    /// The first line as it stood when Esc closed the list, which stays closed until the line
    /// changes: a list that came straight back would make Esc mean nothing.
    dismissed: Option<String>,
    /// What the empty composer says, drawn here rather than by the text area, which puts its
    /// cursor cell ahead of its placeholder and so starts the words one column late.
    placeholder: String,
}

impl Composer {
    pub(crate) fn new(recall: Option<Recall>) -> Self {
        let mut area = TextArea::default();
        area.set_wrap_mode(WrapMode::WordOrGlyph);
        area.set_cursor_line_style(Style::default());
        area.set_style(Style::default().bg(COMPOSER_BACKGROUND));
        // Tab completes rather than indents.
        area.set_tab_length(0);
        Self {
            area,
            chips: Vec::new(),
            shell_mode: false,
            recall,
            walk: None,
            search: None,
            completion: None,
            dismissed: None,
            placeholder: String::new(),
        }
    }

    /// Hold a chip for an image being read, under `id`, in its place after the chips already
    /// there.
    pub(crate) fn attach_reading(&mut self, id: u64, label: String) {
        self.chips.push(Chip::Reading { id, label });
    }

    /// The image read under `id`, put in its chip's place; `false` when the chip has gone, which
    /// clearing the composer or dropping the chip does, and the image goes with it.
    pub(crate) fn attached(&mut self, id: u64, attachment: Attachment) -> bool {
        match self.chip_reading(id) {
            Some(index) => {
                if let Some(chip) = self.chips.get_mut(index) {
                    *chip = Chip::Ready(attachment);
                }
                true
            }
            None => false,
        }
    }

    /// Drop the chip of the image read under `id`, which did not read; `false` when it had gone.
    pub(crate) fn drop_reading(&mut self, id: u64) -> bool {
        match self.chip_reading(id) {
            Some(index) => {
                self.chips.remove(index);
                true
            }
            None => false,
        }
    }

    fn chip_reading(&self, id: u64) -> Option<usize> {
        self.chips
            .iter()
            .position(|chip| matches!(chip, Chip::Reading { id: held, .. } if *held == id))
    }

    /// Whether an image is still being read.
    pub(crate) fn is_reading(&self) -> bool {
        self.chips
            .iter()
            .any(|chip| matches!(chip, Chip::Reading { .. }))
    }

    /// The images ready to send, in the order attached, left in place.
    pub(crate) fn attachments(&self) -> Vec<&Attachment> {
        self.chips
            .iter()
            .filter_map(|chip| match chip {
                Chip::Ready(attachment) => Some(attachment),
                Chip::Reading { .. } => None,
            })
            .collect()
    }

    /// Whether a chip stands above the text, read or being read.
    pub(crate) fn has_attachments(&self) -> bool {
        !self.chips.is_empty()
    }

    /// The images ready to send, for the prompt about to be sent; the composer holds none of
    /// them afterward.
    pub(crate) fn take_attachments(&mut self) -> Vec<Attachment> {
        let (ready, reading): (Vec<Chip>, Vec<Chip>) = std::mem::take(&mut self.chips)
            .into_iter()
            .partition(|chip| matches!(chip, Chip::Ready(_)));
        self.chips = reading;
        ready
            .into_iter()
            .filter_map(|chip| match chip {
                Chip::Ready(attachment) => Some(attachment),
                Chip::Reading { .. } => None,
            })
            .collect()
    }

    /// Attachments taken for a prompt that was not sent after all, ahead of any attached since.
    pub(crate) fn give_back(&mut self, attachments: Vec<Attachment>) {
        self.chips
            .splice(0..0, attachments.into_iter().map(Chip::Ready));
    }

    /// The row the chips take above the text, when there are any.
    pub(crate) fn attachment_rows(&self) -> u16 {
        u16::from(self.has_attachments())
    }

    /// What the composer holds, the shell mode's `!` in front of it.
    pub(crate) fn text(&self) -> String {
        let text = self.area.lines().join("\n");
        if self.shell_mode {
            format!("!{text}")
        } else {
            text
        }
    }

    pub(crate) fn is_shell_mode(&self) -> bool {
        self.shell_mode
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.area.lines().iter().all(|line| line.is_empty())
    }

    pub(crate) fn state(&self) -> ComposerState {
        let row = self.area.screen_cursor().row;
        ComposerState {
            empty: self.is_empty(),
            at_first_row: row == 0,
            // The text area keeps its count of rows to itself, and resolves a row past the last
            // to the last: a next row that starts where this one does is no row.
            at_last_row: self.area.screen_to_data(row + 1, 0) == self.area.screen_to_data(row, 0),
            walking: self.is_walking(),
            cursor: false,
            busy: false,
        }
    }

    /// Whether the composer shows a recall entry as the walk put it there: the entry's text, the
    /// cursor at its end. Up and Down then walk past it in one key, however many rows it takes;
    /// an entry the cursor has moved into is text to move in.
    fn is_walking(&self) -> bool {
        let lines = self.area.lines();
        let end = ratatui_textarea::DataCursor(
            lines.len().saturating_sub(1),
            lines.last().map_or(0, |line| line.chars().count()),
        );
        self.area.cursor() == end && self.walk_stands()
    }

    /// Whether a walk is under way and the composer still holds what it last put there. Text
    /// changed since, by whichever door (a key, a paste, a line added, a completion or a
    /// search's match taken), is a draft, and the walk that showed it is over. Asked where a
    /// walk goes on, so no door has to remember to end one.
    fn walk_stands(&self) -> bool {
        self.walk
            .as_ref()
            .is_some_and(|walk| walk.shown == self.text())
    }

    pub(crate) fn focus(&self) -> Focus {
        if self.search.is_some() {
            Focus::Search
        } else if self.completion.is_some() {
            Focus::Completion
        } else {
            Focus::Composer
        }
    }

    pub(crate) fn set_text(&mut self, text: &str) {
        // A recalled `!cmd` comes back in the mode it was typed in.
        let (shell_mode, text) = match text.strip_prefix('!') {
            Some(command) => (true, command),
            None => (false, text),
        };
        self.shell_mode = shell_mode;
        self.area = {
            let mut fresh = TextArea::from(text.lines().map(str::to_string));
            fresh.set_wrap_mode(self.area.wrap_mode());
            fresh.set_cursor_line_style(self.area.cursor_line_style());
            fresh.set_style(self.area.style());
            fresh.set_tab_length(0);
            fresh.move_cursor(ratatui_textarea::CursorMove::Bottom);
            fresh.move_cursor(ratatui_textarea::CursorMove::End);
            fresh
        };
        self.completion = None;
    }

    /// What the empty composer says: nothing while the agent waits for a prompt, and while it
    /// works, what Enter will do with the next message.
    pub(crate) fn set_placeholder(&mut self, text: &str) {
        if self.placeholder != text {
            self.placeholder = text.to_string();
        }
    }

    pub(crate) fn clear(&mut self) {
        self.set_text("");
        self.chips.clear();
        self.walk = None;
        self.dismissed = None;
    }

    /// Give a key to the text area, under Emacs bindings.
    ///
    /// Bound here rather than left to the text area's own table, which puts undo on Ctrl+U and
    /// kill-to-start on Ctrl+J: the composer is a prompt line, and a prompt line answers to the
    /// keys every shell does.
    pub(crate) fn edit(&mut self, key: KeyEvent) {
        let before = self.area.lines().to_vec();
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        // `!` into an empty composer is the shell mode, not a character; Backspace with nothing
        // typed leaves the mode first, then takes the last chip, as it would the last character.
        if self.is_empty() && !ctrl && !alt {
            if key.code == KeyCode::Char('!') && !self.shell_mode {
                self.shell_mode = true;
                self.walk = None;
                return;
            }
            if key.code == KeyCode::Backspace {
                if self.shell_mode {
                    self.shell_mode = false;
                    self.walk = None;
                    return;
                }
                if self.chips.pop().is_some() {
                    self.walk = None;
                    return;
                }
            }
        }
        match (key.code, ctrl, alt) {
            (KeyCode::Char('a'), true, _) | (KeyCode::Home, ..) => {
                self.area.move_cursor(CursorMove::Head);
            }
            (KeyCode::Char('e'), true, _) | (KeyCode::End, ..) => {
                self.area.move_cursor(CursorMove::End);
            }
            (KeyCode::Char('f'), false, true) | (KeyCode::Right, true, _) => {
                self.area.move_cursor(CursorMove::WordForward);
            }
            (KeyCode::Char('b'), false, true) | (KeyCode::Left, true, _) => {
                self.area.move_cursor(CursorMove::WordBack);
            }
            (KeyCode::Char('f'), true, _) | (KeyCode::Right, ..) => {
                self.area.move_cursor(CursorMove::Forward);
            }
            (KeyCode::Char('b'), true, _) | (KeyCode::Left, ..) => {
                self.area.move_cursor(CursorMove::Back);
            }
            (KeyCode::Char('p'), true, _) | (KeyCode::Up, ..) => {
                self.area.move_cursor(CursorMove::Up);
            }
            (KeyCode::Char('n'), true, _) | (KeyCode::Down, ..) => {
                self.area.move_cursor(CursorMove::Down);
            }
            (KeyCode::Char('k'), true, _) => {
                self.area.delete_line_by_end();
            }
            (KeyCode::Char('u'), true, _) => {
                self.area.delete_line_by_head();
            }
            (KeyCode::Char('w'), true, _) | (KeyCode::Backspace, _, true) => {
                self.area.delete_word();
            }
            (KeyCode::Char('d'), false, true) => {
                self.area.delete_next_word();
            }
            (KeyCode::Char('d'), true, _) | (KeyCode::Delete, ..) => {
                self.area.delete_next_char();
            }
            (KeyCode::Char('h'), true, _) | (KeyCode::Backspace, ..) => {
                self.area.delete_char();
            }
            (KeyCode::Char('y'), true, _) => {
                self.area.paste();
            }
            (KeyCode::Char('_'), true, _) | (KeyCode::Char('z'), true, _) => {
                self.area.undo();
            }
            (KeyCode::Char(character), false, false) => self.area.insert_char(character),
            _ => {}
        }
        // A key that only moved the cursor keeps the walk: Up inside a recalled entry of several
        // rows is a step within it, and the Up that reaches its first row goes on to the entry
        // before, not back to the newest.
        if self.area.lines() != before.as_slice() {
            self.walk = None;
        }
    }

    pub(crate) fn newline(&mut self) {
        self.area.insert_newline();
    }

    pub(crate) fn insert(&mut self, text: &str) {
        self.walk = None;
        self.area.insert_str(text);
    }

    /// Put the cursor where a click landed, `row` and `column` counted from the top left of the
    /// text as [`Self::draw`] placed it. Past the end of a row is the row's end, and under the
    /// text is its last row.
    pub(crate) fn place_cursor(&mut self, row: u16, column: u16) {
        let (top, left) = self.area.scroll_offset();
        let ratatui_textarea::DataCursor(line, character) = self.area.screen_to_data(
            usize::from(row) + usize::from(top),
            usize::from(column) + usize::from(left),
        );
        self.area.move_cursor(CursorMove::Jump(
            u16::try_from(line).unwrap_or(u16::MAX),
            u16::try_from(character).unwrap_or(u16::MAX),
        ));
    }

    /// Scroll the text by `rows`, down for a positive count, within `shown`, the cells it was
    /// last drawn in: as far as its first row at their top or its last at their bottom, where
    /// the text area alone would scroll the last row up to the top. The cursor stays where it
    /// is until it would leave the rows shown, and then comes along: the text area keeps its
    /// cursor in view.
    pub(crate) fn scroll_by(&mut self, rows: isize, shown: Rect) {
        let top = i64::from(self.area.scroll_offset().0);
        let last_top = self
            .rows(shown.width)
            .saturating_sub(usize::from(shown.height));
        let last_top = i64::try_from(last_top).unwrap_or(i64::MAX);
        let rows = i64::try_from(rows).unwrap_or(if rows < 0 { i64::MIN } else { i64::MAX });
        let moved = top.saturating_add(rows).clamp(0, last_top) - top;
        let moved = moved.clamp(i64::from(i16::MIN), i64::from(i16::MAX));
        self.area.scroll((i16::try_from(moved).unwrap_or(0), 0));
    }

    /// Rows the text takes at `width`.
    fn rows(&self, width: u16) -> usize {
        let width = width.max(1) as usize;
        self.area
            .lines()
            .iter()
            .map(|line| wrapped_rows(line, width))
            .sum()
    }

    /// Rows the composer wants, between one and `most`, the chips' row included.
    pub(crate) fn height(&self, width: u16, most: u16) -> u16 {
        (self.rows(width).max(1) as u16 + self.attachment_rows()).min(most.max(1))
    }

    /// Draw the composer in `area`. Returns where its text went and how much of it shows, when
    /// there was text to draw.
    pub(crate) fn draw(&self, frame: &mut Frame<'_>, area: Rect) -> Option<DrawnText> {
        // The block spans the whole row, typed or not: the text area paints only the cells it
        // has text for.
        frame.render_widget(
            ratatui::widgets::Block::new().style(Style::default().bg(COMPOSER_BACKGROUND)),
            area,
        );
        let area = if self.has_attachments() && area.height > 0 {
            let dim = Style::default()
                .fg(meka_host::render::tui::DIM_ON_SHADE)
                .bg(COMPOSER_BACKGROUND);
            let chips: Vec<ratatui::text::Span<'static>> = self
                .chips
                .iter()
                .enumerate()
                .map(|(index, chip)| {
                    let reading = if matches!(chip, Chip::Reading { .. }) {
                        "  reading"
                    } else {
                        ""
                    };
                    ratatui::text::Span::styled(
                        format!("[image {}  {}{reading}]  ", index + 1, chip.label()),
                        dim,
                    )
                })
                .collect();
            frame.render_widget(
                ratatui::widgets::Paragraph::new(ratatui::text::Line::from(chips)),
                Rect { height: 1, ..area },
            );
            Rect {
                y: area.y + 1,
                height: area.height - 1,
                ..area
            }
        } else {
            area
        };
        if area.height == 0 {
            return None;
        }
        if self.is_empty() && !self.placeholder.is_empty() {
            // The words start where typed text starts, with the cursor on their first character
            // as it would be on a typed one.
            let mut characters = self.placeholder.chars();
            let first = characters.next().map(String::from).unwrap_or_default();
            let rest: String = characters.collect();
            let dim = Style::default()
                .fg(meka_host::render::tui::DIM_ON_SHADE)
                .bg(COMPOSER_BACKGROUND);
            frame.render_widget(
                ratatui::widgets::Paragraph::new(ratatui::text::Line::from(vec![
                    ratatui::text::Span::styled(first, dim.add_modifier(Modifier::REVERSED)),
                    ratatui::text::Span::styled(rest, dim),
                ])),
                area,
            );
            return None;
        }
        frame.render_widget(&self.area, area);
        // The text area settles its scroll as it renders, so this is the frame's own.
        let above = usize::from(self.area.scroll_offset().0);
        let shown = above + usize::from(area.height);
        Some(DrawnText {
            area,
            above,
            below: self.rows(area.width).saturating_sub(shown),
        })
    }

    /// Store what was sent, so Up recalls it next time.
    pub(crate) fn remember(&mut self, text: &str) {
        self.walk = None;
        let Some(recall) = &self.recall else {
            return;
        };
        // The newest entry is not repeated, so an answer sent twice is one row to walk past.
        if recall.latest().ok().flatten().as_deref() == Some(text) {
            return;
        }
        if let Err(error) = recall.append(text) {
            tracing::warn!("failed to record the prompt for recall: {error}");
        }
    }

    fn begin_walk(&mut self) -> bool {
        if self.walk_stands() {
            return true;
        }
        self.walk = None;
        let Some(recall) = &self.recall else {
            return false;
        };
        let entries = match recall.recent(RECALL_WALK_ENTRIES) {
            Ok(entries) => entries,
            Err(error) => {
                tracing::warn!("failed to read the recall entries: {error}");
                return false;
            }
        };
        if entries.is_empty() {
            return false;
        }
        let index = entries.len();
        self.walk = Some(Walk {
            draft: self.text(),
            entries,
            index,
            shown: String::new(),
        });
        true
    }

    /// Up at the top of the composer: the entry before the one shown.
    pub(crate) fn recall_previous(&mut self) {
        if !self.begin_walk() {
            return;
        }
        let Some(walk) = self.walk.as_mut() else {
            return;
        };
        if walk.index == 0 {
            return;
        }
        walk.index -= 1;
        let text = walk.entries.get(walk.index).cloned().unwrap_or_default();
        self.show_recalled(&text);
    }

    /// Put what the walk has reached into the composer, and keep it as shown.
    fn show_recalled(&mut self, text: &str) {
        self.set_text(text);
        let shown = self.text();
        if let Some(walk) = self.walk.as_mut() {
            walk.shown = shown;
        }
    }

    /// Down at the bottom of the composer: the entry after the one shown, or the draft.
    pub(crate) fn recall_next(&mut self) {
        if !self.walk_stands() {
            self.walk = None;
            return;
        }
        let Some(walk) = self.walk.as_mut() else {
            return;
        };
        if walk.index >= walk.entries.len() {
            return;
        }
        walk.index += 1;
        let text = if walk.index == walk.entries.len() {
            std::mem::take(&mut walk.draft)
        } else {
            walk.entries.get(walk.index).cloned().unwrap_or_default()
        };
        let finished = walk.index == walk.entries.len();
        self.show_recalled(&text);
        if finished {
            self.walk = None;
        }
    }

    /// Ctrl+R: open the search, or step to the next match of the query.
    pub(crate) fn recall_search(&mut self) {
        match self.search.as_mut() {
            Some(search) => {
                if !search.matches.is_empty() {
                    search.picked = (search.picked + 1) % search.matches.len();
                }
            }
            None => {
                self.search = Some(Search {
                    query: String::new(),
                    matches: Vec::new(),
                    picked: 0,
                });
                self.refresh_search();
            }
        }
    }

    /// A key typed into the search's query.
    pub(crate) fn edit_search(&mut self, key: KeyEvent) {
        if let Some(search) = self.search.as_mut()
            && edit_line(&mut search.query, &key)
        {
            self.refresh_search();
        }
    }

    fn refresh_search(&mut self) {
        let Some(search) = self.search.as_mut() else {
            return;
        };
        let Some(recall) = &self.recall else {
            search.matches.clear();
            return;
        };
        search.matches = match recall.search(&search.query, RECALL_SEARCH_MATCHES) {
            Ok(lines) => lines,
            Err(error) => {
                tracing::warn!("failed to search the recall entries: {error}");
                Vec::new()
            }
        };
        search.picked = 0;
    }

    pub(crate) fn pick_previous(&mut self) {
        if let Some(search) = self.search.as_mut() {
            if search.picked > 0 {
                search.picked -= 1;
            }
        } else if let Some(completion) = self.completion.as_mut() {
            if completion.picked > 0 {
                completion.picked -= 1;
            } else {
                completion.picked = completion.rows.len().saturating_sub(1);
            }
        }
    }

    pub(crate) fn pick_next(&mut self) {
        if let Some(search) = self.search.as_mut() {
            if search.picked + 1 < search.matches.len() {
                search.picked += 1;
            }
        } else if let Some(completion) = self.completion.as_mut()
            && !completion.rows.is_empty()
        {
            completion.picked = (completion.picked + 1) % completion.rows.len();
        }
    }

    /// Enter in the search: the picked match becomes the composer's text.
    pub(crate) fn accept_search(&mut self) {
        if let Some(search) = self.search.take()
            && let Some(found) = search.picked_match()
        {
            let text = found.to_string();
            self.set_text(&text);
        }
    }

    pub(crate) fn close_search(&mut self) {
        self.search = None;
    }

    /// The first line and the byte offset of the cursor in it, when the cursor is there. The
    /// list completes the command line alone.
    fn line_at_cursor(&self) -> Option<(String, usize)> {
        let ratatui_textarea::DataCursor(row, column) = self.area.cursor();
        if row != 0 {
            return None;
        }
        let line = self.area.lines().first().cloned().unwrap_or_default();
        let pos = line
            .char_indices()
            .nth(column)
            .map_or(line.len(), |(index, _)| index);
        Some((line, pos))
    }

    /// Open, narrow or close the list for the line as it now stands: there as soon as `/` is
    /// typed, gone when nothing fits. The pick follows its value, so narrowing keeps what the
    /// user moved to.
    pub(crate) fn suggest(&mut self, completer: &Completer, cwd: &Path) {
        let Some((line, pos)) = self.line_at_cursor() else {
            self.completion = None;
            return;
        };
        if self.dismissed.as_deref() == Some(line.as_str()) {
            self.completion = None;
            return;
        }
        self.dismissed = None;
        let rows = completer.suggestions(&line, pos, cwd);
        if rows.is_empty() {
            self.completion = None;
            return;
        }
        let picked = self
            .completion
            .as_ref()
            .and_then(|open| open.rows.get(open.picked))
            .and_then(|was| rows.iter().position(|row| row.value == was.value))
            .unwrap_or(0);
        self.completion = Some(Completion { rows, picked });
    }

    /// Tab: fill in the picked row and offer what comes next, or open the list again after Esc
    /// closed it.
    pub(crate) fn complete(&mut self, completer: &Completer, cwd: &Path) {
        if self.completion.is_none() {
            self.dismissed = None;
            self.suggest(completer, cwd);
        }
        self.accept_completion();
        self.suggest(completer, cwd);
    }

    /// Enter on the list: the picked row replaces the token it completes.
    pub(crate) fn accept_completion(&mut self) {
        let Some(completion) = self.completion.take() else {
            return;
        };
        let Some(picked) = completion.rows.get(completion.picked) else {
            return;
        };
        let line = self.area.lines().first().cloned().unwrap_or_default();
        let start = picked.start.min(line.len());
        let end = picked.end.min(line.len()).max(start);
        let mut rebuilt = String::new();
        rebuilt.push_str(&line[..start]);
        rebuilt.push_str(&picked.value);
        if picked.append_whitespace && !line[end..].starts_with(' ') {
            rebuilt.push(' ');
        }
        rebuilt.push_str(&line[end..]);
        let rest: Vec<String> = self.area.lines().iter().skip(1).cloned().collect();
        let mut text = rebuilt;
        for line in rest {
            text.push('\n');
            text.push_str(&line);
        }
        self.set_text(&text);
    }

    /// Esc: close the list until the line changes.
    pub(crate) fn close_completion(&mut self) {
        self.completion = None;
        self.dismissed = self.line_at_cursor().map(|(line, _)| line);
    }
}

/// The directory as the status row shows it, with the home directory as `~`.
pub(crate) fn shorten_path_with_tilde(path: &std::path::Path) -> String {
    // Resolved once: the status row asks every frame, and the home does not move under a run.
    static HOMES: std::sync::OnceLock<Option<HomeSpellings>> = std::sync::OnceLock::new();
    let homes = HOMES.get_or_init(|| dirs::home_dir().map(HomeSpellings::of));
    shorten_under_home(path, homes.as_ref())
}

/// The home directory as given and, where it differs, in its canonical spelling.
struct HomeSpellings {
    given: PathBuf,
    canonical: Option<PathBuf>,
}

impl HomeSpellings {
    fn of(home: PathBuf) -> Self {
        let canonical = std::fs::canonicalize(&home)
            .ok()
            .filter(|canonical| *canonical != home);
        Self {
            given: home,
            canonical,
        }
    }
}

/// [`shorten_path_with_tilde`] against the home as given and in its canonical spelling, since a
/// session's directory is recorded canonical and a home reached through a link (macOS keeps
/// `/var` under `/private`) would otherwise never shorten.
fn shorten_under_home(path: &std::path::Path, homes: Option<&HomeSpellings>) -> String {
    let Some(homes) = homes else {
        return path.display().to_string();
    };
    for home in std::iter::once(&homes.given).chain(homes.canonical.as_ref()) {
        if path == home {
            return "~".to_string();
        }
        if let Ok(relative) = path.strip_prefix(home) {
            // Forward slashes on every platform, so the tilde form reads the same way everywhere.
            let relative = relative.display().to_string().replace('\\', "/");
            return format!("~/{relative}");
        }
    }
    path.display().to_string()
}

/// Where a path a person typed on the screen points, for the session whose working directory is
/// `directory`: a tilde spells home, as [`meka_base::paths::expand_user_path`] has it wherever a
/// user types a path, and a relative path lands inside the session's directory, the agent's
/// current view, so `/cd subdir` and `/import a.json` read where the agent works. Refused with the
/// sentence to say when a tilde needs the home directory and it cannot be determined.
pub(crate) fn resolve_typed_path(directory: &Path, typed: &str) -> Result<PathBuf, String> {
    match meka_base::paths::expand_user_path(typed) {
        Some(expanded) => Ok(directory.join(expanded)),
        None => Err("Failed to determine the home directory".to_string()),
    }
}

/// Where `/cd` moves a session whose working directory is `cwd`, in the one spelling every door
/// records, or the failure to report.
///
/// A bare `/cd` returns to the directory Meka was started in, where a shell's `cd` would go home.
/// A resumed session opens in the directory it recorded, so "take me back to my shell" is the
/// move a user wants here, and at `workspace` the working directory is the writable boundary,
/// which makes `$HOME` the widest possible default. `~` still spells home.
pub(crate) fn handle_cd(
    cwd: &Path,
    launch_cwd: &std::path::Path,
    target: &str,
) -> Result<PathBuf, String> {
    let resolved = if target.is_empty() {
        // Joined as a typed path is, so a launch directory that could not be read (`.`) is the
        // session's own.
        cwd.join(launch_cwd)
    } else {
        resolve_typed_path(cwd, target)?
    };
    meka_base::workspace::accept_cwd(&resolved)
        .map_err(|error| format!("Cannot change the working directory: {error}"))
}

/// Rows `line` takes at `width` under the composer's wrap: a row breaks at a word boundary
/// where the next word does not fit, and a word wider than a row breaks by grapheme. The text
/// area's own rule, restated so the composer asks for the rows it is about to draw.
fn wrapped_rows(line: &str, width: usize) -> usize {
    use unicode_segmentation::UnicodeSegmentation as _;
    let width = width.max(1);
    let mut rows = 0;
    let mut row_open = false;
    let mut row_width = 0;
    for word in line.split_word_bounds() {
        let word_width = meka_base::text::display_width(word);
        if row_open && row_width + word_width > width {
            rows += 1;
            row_open = false;
            row_width = 0;
        }
        if word_width <= width {
            row_open = true;
            row_width += word_width;
            continue;
        }
        let mut used = 0;
        for grapheme in word.graphemes(true) {
            let grapheme_width = meka_base::text::display_width(grapheme);
            if used > 0 && used + grapheme_width > width {
                rows += 1;
                used = 0;
            }
            used += grapheme_width;
        }
        rows += usize::from(used > 0);
    }
    (rows + usize::from(row_open)).max(1)
}

#[cfg(test)]
mod tests;
