//! The screen: the task that owns the terminal, drains what the host and the agent send, reads the
//! keyboard and the mouse, and draws a frame when something changed.

use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use base64::Engine as _;
use crossterm::event::{Event, KeyCode, KeyEvent, MouseButton, MouseEvent, MouseEventKind};
use futures::StreamExt;
use meka_base::{
    config::PromptPadding,
    conversation::InboxClass,
    ports::{ElicitationKind, ElicitationPrompt, ElicitationResponse},
};
use meka_host::{
    render::{
        tui as draw,
        tui::{TEXT_EDGE, gray},
    },
    terminal::{Escalation, Interruption, Interruptions},
};
use meka_runtime::{
    event::{
        Answer, ChildEvent, CompactionEvent, Event as SessionEvent, HistoryChange, PromptEvent,
        PromptId, PromptKind, PromptOutcome, Recorded, Row, RowPosition, SessionRecord, Snapshot,
        TurnEvent,
    },
    handle::{SettingChange, TurnInput},
    history::{HistoryEdge, HistoryPage},
    tree::TaskFilter,
};
use ratatui::{
    DefaultTerminal, Frame,
    layout::{Position, Rect},
    style::Style,
    text::{Line, Span, Text},
    widgets::Paragraph,
};
use uuid::Uuid;

use super::{
    channel::{self, ApprovalDecision, ApprovalRequest, UiEvent, UiSender},
    commands::{Answerer, Request, SlashCommand, parse_slash_command, unknown_command_message},
    held::{Held, Posted, Read, RenderStarted, SwitchTo, Typed},
    input::{
        Action, Completer, Composer, ComposerState, DrawnText, Focus, SessionsAction, action_for,
        shorten_path_with_tilde,
    },
    model::{Item, Transcript},
    panel::{BodyScroll, Choice, Panel},
    sessions::{Sessions, SessionsAsk},
    view::{self, StatusFacts, Viewport},
};

/// Log lines kept for `/log`: enough to read back a turn's worth, little enough to hold.
const LOG_RING_LINES: usize = 500;

/// How often the screen redraws while something is changing.
const FRAME_INTERVAL: Duration = Duration::from_millis(33);

/// How often the screen asks whether its terminal has hung up.
const TERMINAL_CHECK_INTERVAL: Duration = Duration::from_secs(1);
/// How long a hint stands on the row above the composer.
const HINT_LIFETIME: Duration = Duration::from_secs(6);
/// How long the pointer is taken to be where the terminal last reported it. A terminal reports
/// the pointer while it moves inside the window and says nothing when it leaves, so a report
/// believed for longer keeps lit what a pointer long gone was over.
const POINTER_REST: Duration = Duration::from_secs(3);
/// The composer grows up to this share of the screen before it scrolls inside.
const COMPOSER_SHARE: u16 = 3;
/// A panel takes up to this share of the screen.
const PANEL_SHARE: u16 = 2;
/// Rows of the composer's block above and below its text.
const COMPOSER_PADDING: u16 = 1;
/// A drag over the transcript: where it started and where the pointer is, in the frame's
/// coordinates, and whether it moved at all, which is what tells a drag from a click.
#[derive(Debug, Clone, Copy)]
struct Selection {
    anchor: (u16, u16),
    head: (u16, u16),
    dragged: bool,
}

impl Selection {
    /// The selection's ends in reading order: the earlier row first, the earlier column on one row.
    fn ordered(self) -> ((u16, u16), (u16, u16)) {
        let (a, b) = (self.anchor, self.head);
        if (a.1, a.0) <= (b.1, b.0) {
            (a, b)
        } else {
            (b, a)
        }
    }
}
/// The hint when a question is taken off the screen unanswered.
const QUESTION_WITHDRAWN_HINT: &str = "The question was withdrawn";
/// The hint while Enter waits on an image being read; it goes when the image lands.
const IMAGE_READING_HINT: &str = "An image is still being read";
/// What the sessions screen says of a session it lists that is no longer stored.
const NO_LONGER_STORED: &str = "No longer stored";
/// The sessions the sessions screen reads at a time: the first of them are on screen while the
/// rest are read.
const SESSIONS_PAGE_ROWS: u32 = 200;
/// The characters of a title derived from a session's first words that the sessions screen asks
/// the listing to keep: more than a row holds, so the row a title is drawn on is what cuts it.
const SESSIONS_TITLE_CHARS: usize = 1000;
/// How long a finished `!command` is given to hand over the rest of its output: a process it
/// started and left behind can hold the pipe open past its own exit.
const SHELL_DRAIN_GRACE: Duration = Duration::from_secs(2);
/// What a `!command` prints is kept to this much per stream, the tail, so a command that never
/// stops printing cannot grow the screen's memory with it.
const SHELL_OUTPUT_KEEP_BYTES: usize = meka_base::text::MIB;
/// And to this many lines, since every line is a row of layout whatever its length.
const SHELL_OUTPUT_KEEP_LINES: usize = 10_000;
/// A question takes no answer this soon after opening: a key already on its way to the composer,
/// Enter above all, would otherwise land on the first choice, which allows.
const QUESTION_GRACE: Duration = Duration::from_millis(350);

/// Whether a key is held back because the question it would reach, when `asking` says one is on
/// screen, opened less than [`QUESTION_GRACE`] ago. The safe keys pass. So does text typed into a
/// form's field: it is not an answer, it shows in the field and can be taken back, where a key
/// swallowed here is gone, and the Enter that would send it is the one that waits. A panel's
/// letters are its picks, so on a panel every key but the safe ones waits.
fn held_by_question_grace(
    asking: bool,
    opened: Option<Instant>,
    focus: Focus,
    action: Action,
) -> bool {
    asking
        && opened.is_some_and(|opened| opened.elapsed() < QUESTION_GRACE)
        && !matches!(action, Action::Escape | Action::Interrupt | Action::Redraw)
        && !matches!((focus, action), (Focus::Question, Action::Edit))
}
/// A listing shown in a panel is cut to its last bytes past this; a task's outcome is the one
/// that can run to its 64 MiB bound.
const PANEL_TEXT_KEEP_BYTES: usize = meka_base::text::MIB;

/// Everything the screen is launched with: the session it holds as it attached, and what the run
/// asks of the screen, read off the configuration before the runtime took it.
pub(crate) struct ScreenLaunch {
    pub(crate) ui_receiver: tokio::sync::mpsc::UnboundedReceiver<UiEvent>,
    /// The screen's own sending half, for the reads and the answers it awaits off its task.
    pub(crate) sender: UiSender,
    /// `tracing` lines, routed here by the relay so none lands on the terminal.
    pub(crate) logs: meka_host::relay::ScreenLogs,
    pub(crate) transcript: Transcript,
    /// The session held, as the screen attached to it: taken once the history it is read up to
    /// is drawn.
    pub(crate) snapshot: Box<Snapshot>,
    /// What `--prompt` or `--skill` opens the first turn on.
    pub(crate) opening: Option<Typed>,
    pub(crate) sandbox_state: meka_base::sandbox::SandboxState,
    /// Where Meka was started, which is what a bare `/cd` returns to.
    pub(crate) launch_cwd: PathBuf,
    /// The revision the binary was built from, which the banner shows beside the version; none
    /// when the build embedded none.
    pub(crate) revision: Option<&'static str>,
    /// What the status row shows, in order.
    pub(crate) status_row: Vec<meka_base::config::StatusFact>,
    pub(crate) recall: Option<meka_runtime::doors::Recall>,
    pub(crate) completer: Completer,
    pub(crate) skill_roots: Vec<PathBuf>,
    pub(crate) send_class: InboxClass,
    pub(crate) mouse: bool,
    /// Resolved `[display].wheel_rows`: rows a wheel event moves the transcript, a panel or a
    /// composer scrolled inside.
    pub(crate) wheel_rows: usize,
}

/// The newest row history holds of the session `snapshot` was taken of, which its first page is
/// read up to; none for a session with nothing recorded yet.
fn history_end(snapshot: &Snapshot) -> Option<i64> {
    (snapshot.session.id().is_some() && snapshot.position.0 > 0).then_some(snapshot.position.0)
}

/// The banner the session `snapshot` was taken of opens on: the name and the build, for a
/// session with nothing recorded yet, and none for one with a conversation to show. `revision`
/// is the one the binary was built from.
pub(crate) fn banner(snapshot: &Snapshot, revision: Option<&'static str>) -> Option<Item> {
    history_end(snapshot).is_none().then(|| Item::Banner {
        version: env!("CARGO_PKG_VERSION").to_string(),
        revision: revision.map(str::to_string),
        debug: cfg!(debug_assertions),
    })
}

/// What a panel's pick does.
enum PanelKind {
    /// Something to read; Enter and Esc close it.
    Info,
    /// The levels offered, in the order drawn.
    Permission(Vec<meka_base::permission::Permission>),
    Approvals,
    /// The profile names offered, in the order drawn.
    Profile(Vec<String>),
    /// The projects offered, in the order drawn, the first row being "No project".
    Project(Vec<String>),
    /// A tool call waiting on the answer.
    Approval(ApprovalRequest),
    /// The command line each choice runs, in the order drawn: a skill to run, a memory, a task
    /// or a schedule to show.
    Run(Vec<String>),
    /// The configured MCP servers offered, in the order drawn; the pick offers what to do with
    /// one.
    McpServers(Vec<String>),
    /// A server asking for a URL to be opened: the pick opens it, skips it or declines.
    OpenUrl(UrlQuestion),
}

/// A URL a server wants opened, the session's prompt that asks it, and the turn whose work asks,
/// if a turn's does.
struct UrlQuestion {
    url: String,
    prompt: PromptId,
    turn: Option<Uuid>,
}

/// What the `index`th pick of the URL picker answers the server with, and whether it opens the URL.
fn url_pick(index: usize) -> (ElicitationResponse, bool) {
    match index {
        0 => (ElicitationResponse::Accept { content: None }, true),
        1 => (ElicitationResponse::Cancel, false),
        _ => (ElicitationResponse::Decline, false),
    }
}

/// Hand `link` to the system's opener, off the calling task and detached from this process: the
/// screen neither waits for a launcher that runs the browser itself nor takes the browser down
/// with its terminal.
pub(super) fn open_in_browser(link: String) {
    tokio::task::spawn_blocking(move || {
        // A launch failure on a headless host is expected noise.
        if let Err(error) = open::that_detached(&link) {
            tracing::debug!("failed to open the browser: {error}");
        }
    });
}

/// What the URL picker offers, in the order drawn, and what each answers the server with.
const URL_CHOICES: [(&str, Option<char>); 3] = [
    ("Open in the browser", Some('y')),
    ("Skip", Some('s')),
    ("Decline", Some('n')),
];

/// Who hears what a form is answered with: the session, for a prompt its work opened (a turn's,
/// or a background run's with no turn), or the screen's own MCP login, which asks for a pasted
/// callback.
enum Responder {
    Prompt {
        prompt: PromptId,
        turn: Option<Uuid>,
    },
    Login(tokio::sync::oneshot::Sender<ElicitationResponse>),
}

/// Whether a key's stop of the turn `stopped` withdraws a question the turn `asked` asks: only
/// that turn's own, never a background run's, which the stop does not reach and which waits for
/// the person.
fn is_withdrawn_by_the_stop_of(asked: Option<Uuid>, stopped: Option<Uuid>) -> bool {
    stopped.is_some() && asked == stopped
}

impl Responder {
    /// Tell whoever asked `response`.
    fn answer(self, held: &Held, response: ElicitationResponse) {
        match self {
            Self::Prompt { prompt, .. } => {
                held.answer_prompt(prompt, Answer::Elicitation(response), None, None);
            }
            Self::Login(responder) => {
                if responder.send(response).is_err() {
                    tracing::trace!("the login that asked has already ended");
                }
            }
        }
    }

    /// Answer the safe way without asking, for a question a stop withdraws.
    fn withdraw(self, held: &Held) {
        match self {
            Self::Prompt { prompt, .. } => {
                held.withdraw_prompt(prompt, Answer::Elicitation(ElicitationResponse::Decline))
            }
            Self::Login(responder) => {
                if responder.send(ElicitationResponse::Decline).is_err() {
                    tracing::trace!("the login that asked has already ended");
                }
            }
        }
    }

    /// The session's prompt this answers, if it is one.
    fn prompt(&self) -> Option<PromptId> {
        match self {
            Self::Prompt { prompt, .. } => Some(*prompt),
            Self::Login(_) => None,
        }
    }

    /// Whether a key's stop of the turn `stopped` withdraws it: the turn's own prompt, and the
    /// screen's login, which the press stops waiting on.
    fn is_withdrawn_by_the_stop_of(&self, stopped: Option<Uuid>) -> bool {
        match self {
            Self::Prompt { turn, .. } => is_withdrawn_by_the_stop_of(*turn, stopped),
            Self::Login(_) => true,
        }
    }

    /// Whether nobody waits on the answer any more: a login that has ended. A prompt that closes
    /// is told by its session.
    fn is_closed(&self) -> bool {
        match self {
            Self::Prompt { .. } => false,
            Self::Login(responder) => responder.is_closed(),
        }
    }
}

/// A question from the agent's side waiting for the one on screen to be answered: two tool calls
/// dispatched together can both ask, and a form can arrive while an approval is open, and an
/// answer meant for one must not land on another.
enum Question {
    Approval(ApprovalRequest),
    Elicitation {
        prompt: ElicitationPrompt,
        responder: Responder,
    },
}

impl Question {
    /// Answer the question the safe way without putting it, for a turn the user has stopped.
    fn withdraw(self, held: &Held) {
        match self {
            Question::Approval(request) => held.withdraw_prompt(
                request.prompt,
                Answer::Approval(ApprovalDecision::Deny.answer()),
            ),
            Question::Elicitation { responder, .. } => responder.withdraw(held),
        }
    }

    /// Whether whoever asked has moved on, so the question is not worth putting.
    fn is_withdrawn(&self) -> bool {
        match self {
            Question::Approval(_) => false,
            Question::Elicitation { responder, .. } => responder.is_closed(),
        }
    }

    /// The session's prompt the question is, if it is one.
    fn prompt(&self) -> Option<PromptId> {
        match self {
            Question::Approval(request) => Some(request.prompt),
            Question::Elicitation { responder, .. } => responder.prompt(),
        }
    }

    /// Whether a key's stop of the turn `stopped` withdraws it.
    fn is_withdrawn_by_the_stop_of(&self, stopped: Option<Uuid>) -> bool {
        match self {
            Question::Approval(request) => is_withdrawn_by_the_stop_of(request.turn, stopped),
            Question::Elicitation { responder, .. } => {
                responder.is_withdrawn_by_the_stop_of(stopped)
            }
        }
    }
}

/// The question a prompt of `session`'s puts to the person: a sub-agent's asks under its name.
fn question_of(prompt: meka_runtime::event::Prompt, session: Option<Uuid>) -> Question {
    let subagent_id = (session != Some(prompt.asked_by)).then_some(prompt.asked_by);
    match prompt.kind {
        PromptKind::Approval {
            tool_name, input, ..
        } => Question::Approval(ApprovalRequest {
            tool_name,
            input,
            subagent_id,
            prompt: prompt.id,
            turn: prompt.turn_id,
        }),
        PromptKind::Elicitation {
            server,
            message,
            kind,
        } => Question::Elicitation {
            prompt: ElicitationPrompt {
                server_name: server,
                kind,
                message,
                deadline: tokio::time::Instant::now(),
                subagent_id,
            },
            responder: Responder::Prompt {
                prompt: prompt.id,
                turn: prompt.turn_id,
            },
        },
    }
}

/// A `!command` in flight: when it started, for the status row; the token that ends it; and its
/// process id, for the kill that cannot wait on a task, the one leaving makes.
struct ShellRun {
    id: u64,
    started: Instant,
    stop: tokio_util::sync::CancellationToken,
    pid: Option<u32>,
    /// Set once the command has ended or been killed, so letting go of the run does nothing.
    ended: bool,
}

impl ShellRun {
    /// Kill the command and what it started, now. The token goes first, so the task waiting on
    /// the command reads the death that follows as a stop rather than an exit; the tree is
    /// then killed from here as well, for the leave that may not poll the task again.
    fn kill(&mut self) {
        self.ended = true;
        self.stop.cancel();
        if let Some(pid) = self.pid {
            meka_base::process::kill_tree_now(pid);
        }
    }
}

impl Drop for ShellRun {
    /// A run let go of while the command still runs is killed: the screen is going, by a key,
    /// by the host or by a panic, and nothing shows the command once it is gone.
    fn drop(&mut self) {
        if !self.ended {
            self.kill();
        }
    }
}

/// What a start of the screen's took from the composer with images, an image prompt's or an
/// invocation's: the text as typed, the images, the rows drawn for them (none for an invocation,
/// which is said where its message is appended), and whether their pictures were offered to a
/// turn's opening yet. Given back as it was when the start is refused.
struct Sent {
    text: String,
    attachments: Vec<super::input::Attachment>,
    rows: Vec<u64>,
    offered: bool,
}

impl Sent {
    fn new(text: String, attachments: Vec<super::input::Attachment>, rows: Vec<u64>) -> Self {
        Self {
            text,
            attachments,
            rows,
            offered: false,
        }
    }

    /// The pictures the composer drew of the images, in the order they were sent.
    fn pictures(&self) -> Vec<meka_host::render::tui::Picture> {
        self.attachments
            .iter()
            .map(|attachment| attachment.picture.clone())
            .collect()
    }
}

/// What is drawn in place of the composer and the status row, or of the whole screen.
enum Overlay {
    Panel {
        panel: Panel,
        kind: PanelKind,
    },
    Elicitation(Elicitation),
    /// The sessions screen, which takes the whole screen while it is open.
    Sessions(Box<Sessions>),
}

/// One field of an elicitation form.
struct Field {
    name: String,
    hint: String,
    kind: String,
}

/// A server's form, asked one field at a time in the composer's place.
struct Elicitation {
    responder: Responder,
    /// Who asks, on a row of its own that stays whatever the length of what is asked.
    attribution: Line<'static>,
    /// What the server asks, as it said it.
    body: Vec<Line<'static>>,
    /// Where the body is read from when it is longer than its rows.
    scroll: BodyScroll,
    fields: Vec<Field>,
    /// The field being asked.
    index: usize,
    filled: serde_json::Map<String, serde_json::Value>,
    answer: String,
}

impl Elicitation {
    /// Rows the question wants, between two and `most`: who asks, what it asks, and the field.
    fn height(&self, most: u16) -> u16 {
        u16::try_from(self.body.len().saturating_add(2))
            .unwrap_or(u16::MAX)
            .clamp(2, most.max(2))
    }

    fn question(&self) -> String {
        self.fields
            .get(self.index)
            .map(|field| {
                format!(
                    "{} ({}): ",
                    one_line(&field.name, 64),
                    one_line(&field.hint, 160)
                )
            })
            .unwrap_or_default()
    }
}

/// A server-supplied string on one row of Meka's own, cut at `columns` the way every cut on the
/// screen is made: at the end, with the marker.
fn one_line(text: &str, columns: usize) -> String {
    draw::cut_text(
        &meka_base::text::sanitize_to_line(text, usize::MAX),
        columns,
    )
}

/// A picker row's description: the first line of what something says about itself, or nothing
/// when it says nothing.
fn description_of(text: &str) -> Option<String> {
    let line = one_line(text, 120);
    (!line.trim().is_empty()).then_some(line)
}

/// A form field's answer as the value its type asks for; anything that does not parse stays a
/// string, which is what the server sees and can refuse.
fn field_value(kind: &str, value: String) -> serde_json::Value {
    match kind {
        "boolean" => match value.to_ascii_lowercase().as_str() {
            "true" | "yes" | "y" => serde_json::Value::Bool(true),
            "false" | "no" | "n" => serde_json::Value::Bool(false),
            _ => serde_json::Value::String(value),
        },
        // Read as an integer first, which keeps every digit, and only then as a float spelling
        // a whole number (`42.0`, `1e3`), which JSON Schema's `integer` matches too.
        "integer" => match value.parse::<i64>().ok().or_else(|| {
            let number = serde_json::Value::from(value.parse::<f64>().ok()?);
            i64::try_from(meka_base::text::whole_number(&number)?).ok()
        }) {
            Some(number) => serde_json::Value::from(number),
            None => serde_json::Value::String(value),
        },
        "number" => value
            .parse::<f64>()
            .ok()
            .and_then(serde_json::Number::from_f64)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::String(value)),
        _ => serde_json::Value::String(value),
    }
}

/// The four answers an approval prompt offers, in the order drawn.
const APPROVAL_CHOICES: [(&str, Option<char>, ApprovalDecision); 4] = [
    ("Allow", Some('y'), ApprovalDecision::Allow),
    (
        "Allow for the session",
        Some('a'),
        ApprovalDecision::AllowAlways,
    ),
    ("Deny", Some('n'), ApprovalDecision::Deny),
    ("Deny for the session", None, ApprovalDecision::DenyAlways),
];

/// The approval panel's heading, `width` columns wide: the call's row, behind the sub-agent that
/// asks when one does. The asker leads and the tool's name has what is left of the width, so a
/// narrow panel cuts the name before it.
fn approval_title(request: &ApprovalRequest, width: usize) -> Line<'static> {
    let asker = meka_base::ports::approval_asker(request.subagent_id);
    let mut title = draw::tool_row(
        &request.tool_name,
        Vec::new(),
        Vec::new(),
        width.saturating_sub(meka_base::text::display_width(&asker)),
    );
    if !asker.is_empty() {
        // After the glyph, which is the row's first span.
        title.spans.insert(1, Span::raw(asker));
    }
    title
}

/// What the screen waits on, which is what makes it busy: the answers it is owed by the holder,
/// a start of its own until its turn ends, and the turn the session runs.
#[derive(Default)]
struct Waits {
    /// The [`Posted::Done`]s owed for what the screen asked of the holder.
    done: usize,
    /// The turn a start of the screen's was admitted as, until it ends.
    ours: Option<Uuid>,
    /// The turns that ended while a `Done` was owed: an admission posted off the reader's task can
    /// come behind its own turn's end, and none can come once nothing is owed.
    ended: Vec<Uuid>,
    /// The turn the session runs, from its start to its end, whoever opened it.
    flight: Option<Uuid>,
}

impl Waits {
    fn is_busy(&self) -> bool {
        self.is_owed() || self.ours.is_some() || self.flight.is_some()
    }

    /// Whether the holder owes the screen a [`Posted::Done`].
    fn is_owed(&self) -> bool {
        self.done > 0
    }

    /// The screen asked the holder something that posts a `Done`.
    fn asked(&mut self) {
        self.done += 1;
    }

    fn done(&mut self) {
        self.done = self.done.saturating_sub(1);
        if self.done == 0 {
            self.ended.clear();
        }
    }

    fn admitted(&mut self, turn: Uuid) {
        if !self.ended.contains(&turn) {
            self.ours = Some(turn);
        }
    }

    fn started(&mut self, turn: Uuid) {
        self.flight = Some(turn);
    }

    fn ended(&mut self, turn: Uuid) {
        if self.flight == Some(turn) {
            self.flight = None;
        }
        if self.ours == Some(turn) {
            self.ours = None;
        }
        if self.done > 0 {
            self.ended.push(turn);
        }
    }
}

/// History read whole, and why: what the read does once it lands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WholeRead {
    /// The session the screen opened on: the rows the screen drew as it opened stay.
    Opening,
    /// The session a switch moved to, the one left let go of already.
    Moving,
    /// The session held, read again under a rewind or a row that could not be read back: what a
    /// turn said is drawn again from the record.
    Again,
}

/// A whole read of history on its way, and what waits for it: the snapshot to take once the page
/// it was read up to is drawn, and what the reader posted meanwhile, in order.
struct Reading {
    generation: u64,
    kind: WholeRead,
    attach: Option<Box<Snapshot>>,
    waiting: std::collections::VecDeque<Read>,
}

/// History read whole, as it lands.
struct Landed {
    generation: u64,
    log_end: Option<i64>,
    page: HistoryPage,
    turns: Vec<meka_base::turn::TurnRecord>,
    tasks: Vec<meka_base::task::BackgroundTask>,
    pictures: Option<std::collections::HashMap<String, meka_host::render::tui::Picture>>,
    /// What waits in the session's inbox.
    waiting: Vec<meka_base::inbox::InboxItem>,
}

/// The screen's state between frames.
struct Screen<'held> {
    launch: ScreenLaunch,
    /// The session the screen holds, and what is asked of it.
    held: &'held mut Held,
    viewport: Viewport,
    composer: Composer,
    overlay: Option<Overlay>,
    skill_watch: meka_base::skills::SkillNameWatch,
    /// What was logged lately, at every level the screen's layer keeps, for `/log`.
    log_ring: std::collections::VecDeque<meka_host::relay::LogLine>,
    /// What makes the screen busy.
    waits: Waits,
    /// Since when the screen has been busy, which a turn's start sets anew: the working row's
    /// clock.
    since: Option<Instant>,
    /// A switch or an invocation's render is under way: the words said meanwhile, which the holder
    /// holds for what it ends with, each with the row it waits as.
    holding: Option<Vec<(u64, String)>>,
    /// The switch under way, by what it moves to.
    switching: Option<SwitchTo>,
    /// The prompt row a start of the screen's draws its words as, until the start is answered.
    typed: Option<(u64, String)>,
    /// What a start took from the composer with images, until the start is answered.
    sent: Option<Sent>,
    /// What the screen asked of the holder last, as a refusal calls it while the screen waits on
    /// its answer and no turn runs; none for a start, whose wait is a turn's.
    waiting_on: Option<String>,
    /// Where the press waiting on its stop's answer came from: a signal's or a key's.
    presses: std::collections::VecDeque<bool>,
    /// The session held, as it last told its record.
    record: SessionRecord,
    /// The sub-agents of the session held at work, for the status row.
    children: std::collections::HashSet<Uuid>,
    /// The level Shift+Tab last asked for, until the session tells it served or refuses it.
    asked_level: Option<meka_base::permission::Permission>,
    /// What the agent is doing, as the stream last said; the working row's word.
    activity: view::Activity,
    /// A compaction is running: the word while the stream says nothing more specific, since the
    /// checkpoint turn's own thinking and calls say what they are, and the summarizer says
    /// nothing.
    compacting: bool,
    /// The seconds and the spinner frame the working row last showed, so a change redraws it.
    shown_working: (u64, usize),
    /// The questions waiting behind the one on screen.
    questions: std::collections::VecDeque<Question>,
    /// Bumped when the sessions screen opens, so a page of its listing read for one since closed
    /// is dropped when it lands rather than listed on the one open now.
    sessions_generation: u64,
    /// The sessions whose removal the sessions screen asked for and the catalog has not answered
    /// yet. The screen's, since a removal outlasts the sessions screen that asked for it: one
    /// opened meanwhile gives those sessions no key, so no resume lands on a session about to go.
    removing: std::collections::HashSet<Uuid>,
    /// A way out was asked for while sessions were being removed, and is taken once they are:
    /// what the screen said of the wait, which goes when a refusal calls the wait off.
    waiting_to_leave: Option<String>,
    /// The `!command` running, if one is.
    shell: Option<ShellRun>,
    next_shell_run: u64,
    /// The hint on the row above the composer, and when it was given.
    hint: Option<(String, Instant)>,
    /// When the open question was asked, for the grace it takes no answer in.
    question_opened: Option<Instant>,
    /// Bumped when the window is thrown away (a reload, a jump back to the bottom), so a page
    /// read for the old window is dropped when it lands rather than put into the new one.
    history_generation: u64,
    /// The drag in progress or just finished over the transcript.
    selection: Option<Selection>,
    /// Whether the pointer is on the stuck prompt's bar, which lights it.
    sticky_hovered: bool,
    /// Where the pointer was at the last mouse event, and when: the back-to-bottom pill lights
    /// when it is drawn under it, wherever the pill has moved to since and whatever brought it
    /// out. `None` once it is taken as gone; see [`Self::forget_pointer`].
    pointer: Option<((u16, u16), Instant)>,
    /// The id the next image read for the composer answers under.
    next_attachment: u64,
    /// The last frame as drawn, which is what a selection copies: the text as shown, whatever
    /// item it came from. Kept from every frame, since a press, a drag and a release can all
    /// arrive between two frames.
    drawn: ratatui::buffer::Buffer,
    /// The transcript's area in the last frame, for mapping a click.
    transcript_area: Rect,
    /// The width of the last frame, which a question that opens is laid out by.
    frame_width: u16,
    /// The cells of the back-to-bottom pill in the last frame, its foot's among them, when one
    /// was drawn.
    pill: Option<Rect>,
    /// The overlay's area in the last frame, when one was drawn.
    overlay_area: Option<Rect>,
    /// The composer's block in the last frame and, within it, its text, when text was drawn: a
    /// click in the block puts the cursor in the text, and the wheel over it scrolls a text that
    /// has rows out of view.
    composer_drawn: Option<(Rect, DrawnText)>,
    /// A page of history is on its way; one read at a time, so two scrolls do not ask twice.
    history_loading: bool,
    /// History read whole, on its way.
    reading: Option<Reading>,
    /// The background tasks and sub-agents running for this session, as last counted.
    work: view::RunningWork,
    /// Where the last frame drew multi-column emoji, so the next frame rewrites the cells after
    /// them; see [`view::wide_symbols`].
    wide_cells: Vec<(u16, u16, u16)>,
    dirty: bool,
    leaving: bool,
}

impl<'held> Screen<'held> {
    fn new(mut launch: ScreenLaunch, held: &'held mut Held) -> Self {
        let skill_watch = meka_base::skills::SkillNameWatch::new(launch.skill_roots.clone());
        let recall = launch.recall.take();
        let opening = launch.opening.take();
        let snapshot = launch.snapshot.clone();
        let mut screen = Self {
            record: snapshot.session.clone(),
            launch,
            held,
            viewport: Viewport::new(),
            composer: Composer::new(recall),
            overlay: None,
            skill_watch,
            log_ring: std::collections::VecDeque::with_capacity(LOG_RING_LINES),
            waits: Waits::default(),
            since: None,
            holding: None,
            switching: None,
            typed: None,
            sent: None,
            waiting_on: None,
            presses: std::collections::VecDeque::new(),
            children: std::collections::HashSet::new(),
            asked_level: None,
            activity: view::Activity::Working,
            compacting: false,
            shown_working: (0, 0),
            questions: std::collections::VecDeque::new(),
            sessions_generation: 0,
            removing: std::collections::HashSet::new(),
            waiting_to_leave: None,
            shell: None,
            next_shell_run: 0,
            hint: None,
            question_opened: None,
            history_generation: 0,
            selection: None,
            sticky_hovered: false,
            pointer: None,
            next_attachment: 0,
            drawn: ratatui::buffer::Buffer::default(),
            transcript_area: Rect::default(),
            frame_width: 0,
            composer_drawn: None,
            pill: None,
            overlay_area: None,
            history_loading: false,
            reading: None,
            work: view::RunningWork::default(),
            wide_cells: Vec::new(),
            dirty: true,
            leaving: false,
        };
        screen.refresh_skill_names();
        // The history the session holds up to the snapshot is what the screen opens on.
        screen.read_whole(WholeRead::Opening, Some(snapshot));
        if let Some(opening) = opening {
            screen.start(opening);
        }
        screen
    }

    /// Read the page of history above the window.
    fn request_page_above(&mut self) {
        if self.history_loading
            || self.reading.is_some()
            || !self.launch.transcript.has_more_above()
        {
            return;
        }
        let Some(session_id) = self.held.session().id() else {
            return;
        };
        let Some(before) = self
            .launch
            .transcript
            .window_floor()
            .or_else(|| self.launch.transcript.log_end().map(|end| end + 1))
        else {
            return;
        };
        self.history_loading = true;
        let generation = self.history_generation;
        let runtime = self.held.runtime().clone();
        let sender = self.launch.sender.clone();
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
                above: true,
                page,
                tasks,
                pictures,
                generation,
            });
        });
    }

    /// Read the page of history below the window, toward the row the screen opened at.
    fn request_page_below(&mut self) {
        if self.history_loading || self.reading.is_some() || self.launch.transcript.is_attached() {
            return;
        }
        let (Some(session_id), Some(ceiling)) = (
            self.held.session().id(),
            self.launch.transcript.window_ceiling(),
        ) else {
            return;
        };
        self.history_loading = true;
        let generation = self.history_generation;
        let runtime = self.held.runtime().clone();
        let sender = self.launch.sender.clone();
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
                above: false,
                page,
                tasks,
                pictures,
                generation,
            });
        });
    }

    /// Read the session's history whole, as `kind` asks: its newest page up to where the stream
    /// has handed over, or, for a session just attached to, up to `attach`'s position, and the
    /// snapshot taken once that page is drawn. What the reader posts meanwhile waits behind it.
    fn read_whole(&mut self, kind: WholeRead, attach: Option<Box<Snapshot>>) {
        self.history_generation += 1;
        self.history_loading = false;
        let generation = self.history_generation;
        let through = match &attach {
            Some(snapshot) => history_end(snapshot),
            None => self
                .launch
                .transcript
                .handed_through()
                .map(|position| position.0)
                .or_else(|| self.launch.transcript.log_end()),
        };
        // What waited behind the read this one replaces follows this one, but for a move: what
        // waited then is the session left's.
        let waiting = match (kind, self.reading.take()) {
            (WholeRead::Opening | WholeRead::Again, Some(replaced)) => replaced.waiting,
            (WholeRead::Moving, _) | (_, None) => std::collections::VecDeque::new(),
        };
        self.reading = Some(Reading {
            generation,
            kind,
            attach,
            waiting,
        });
        let (Some(session_id), Some(end)) = (self.held.session().id(), through) else {
            self.landed(Landed {
                generation,
                log_end: None,
                page: empty_page(),
                turns: Vec::new(),
                tasks: Vec::new(),
                pictures: None,
                waiting: Vec::new(),
            });
            return;
        };
        let runtime = self.held.runtime().clone();
        let sender = self.launch.sender.clone();
        tokio::spawn(async move {
            let turns = match runtime.catalog().turns(session_id, None, usize::MAX).await {
                Ok(turns) => turns.turns,
                Err(error) => {
                    tracing::warn!("failed to read the session's turns: {error}");
                    Vec::new()
                }
            };
            let page = read_page(
                &runtime,
                session_id,
                HistoryEdge::Before(Some(RowPosition(end + 1))),
            )
            .await;
            let tasks = read_tasks(&runtime, session_id).await;
            let pictures = page_pictures(&runtime, session_id, &page).await;
            let waiting = match runtime.catalog().inbox(session_id).await {
                Ok(waiting) => waiting,
                Err(error) => {
                    tracing::warn!("failed to read what waits in the session's inbox: {error}");
                    Vec::new()
                }
            };
            channel::send(&sender, UiEvent::Reloaded {
                log_end: Some(end),
                page,
                turns,
                tasks,
                pictures,
                waiting,
                generation,
            });
        });
    }

    /// History read whole has landed: drawn, then the snapshot it was read for taken, then what
    /// waited for it, and the work beside the turn counted again.
    fn landed(&mut self, landed: Landed) {
        let Landed {
            generation,
            log_end,
            page,
            turns,
            tasks,
            pictures,
            waiting,
        } = landed;
        if self
            .reading
            .as_ref()
            .is_none_or(|reading| reading.generation != generation)
        {
            return;
        }
        let Some(reading) = self.reading.take() else {
            return;
        };
        let transcript = &mut self.launch.transcript;
        match reading.kind {
            WholeRead::Again => transcript.reset(log_end),
            WholeRead::Opening | WholeRead::Moving => transcript.set_log_end(log_end),
        }
        transcript.set_turn_records(turns);
        transcript.remember_background_tasks(tasks);
        if let Some(pictures) = pictures {
            transcript.set_pictures(pictures);
        }
        transcript.load_history_above(page);
        self.viewport.scroll_to_bottom();
        if let Some(snapshot) = reading.attach {
            self.attached(*snapshot);
        }
        // What waits for a turn to read it is drawn waiting, as the words typed during a turn
        // are, whoever left it and whenever: no row holds it until a turn reads it.
        for item in waiting {
            if item.state() == meka_base::inbox::InboxState::Pending
                && matches!(item.origin, meka_base::inbox::InboxOrigin::Sent { .. })
                && !self.launch.transcript.draws_inbox_item(item.id)
            {
                self.launch.transcript.push(Item::Prompt {
                    text: item.body.trim().to_string(),
                    class: Some(item.class),
                    inbox_id: Some(item.id),
                    delivered: false,
                    ran_under: super::model::RanUnder::Pending,
                });
            }
        }
        // A read that asks for history again holds the rest behind it.
        for read in reading.waiting {
            self.take_or_hold(read);
        }
        self.count_work();
        self.settle();
        self.dirty = true;
    }

    /// Take the session as the screen attached to it, once the history it is read up to is drawn.
    fn attached(&mut self, snapshot: Snapshot) {
        self.record = snapshot.session.clone();
        self.children = snapshot.children_at_work.iter().copied().collect();
        if let Some(turn) = &snapshot.turn {
            self.waits.started(turn.opening.turn_id);
            self.mark_busy();
        }
        let prompts = snapshot.prompts.clone();
        let event = SessionEvent::Attached(Box::new(snapshot));
        self.activity.take(&event);
        self.launch.transcript.take(&event);
        for prompt in prompts {
            self.prompt_opened(prompt);
        }
    }

    /// What the screen does once nothing it waits on is left: it is free again.
    fn finish(&mut self) {
        // A start that was never answered gives back what it took.
        self.give_back_sent();
        self.launch.transcript.flush_turn_end();
        self.launch.transcript.settle_unopened_prompts();
        self.typed = None;
        self.activity = view::Activity::Working;
        self.compacting = false;
    }

    /// Whether the screen has gone free since it was last busy, which it then settles.
    fn settle(&mut self) {
        if self.since.is_some() && !self.is_busy() {
            self.since = None;
            self.finish();
        }
    }

    /// The screen is busy from now, if it was not.
    fn mark_busy(&mut self) {
        if self.since.is_none() {
            self.since = Some(Instant::now());
        }
    }

    /// History changed under the screen: read it again, up to where the stream has handed over.
    fn reload(&mut self) {
        self.read_whole(WholeRead::Again, None);
    }

    /// Ask for the page the view is about to need, if any.
    fn pump_history(&mut self) {
        if self.viewport.is_near_top() {
            self.request_page_above();
        }
        if !self.launch.transcript.is_attached() && self.viewport.is_near_bottom() {
            self.request_page_below();
        }
    }

    /// Return to the bottom: the tail under the last page of the log, following new output.
    fn back_to_bottom(&mut self) {
        if !self.launch.transcript.is_attached() {
            self.launch.transcript.drop_window();
            // A page still being read was for the window just dropped.
            self.history_generation += 1;
            self.history_loading = false;
            self.request_page_above();
        }
        self.viewport.scroll_to_bottom();
        self.dirty = true;
    }

    fn refresh_skill_names(&mut self) {
        if let Some(discovered) = self.skill_watch.refresh() {
            *meka_base::sync::write(&self.launch.completer.skill_names) = discovered;
        }
    }

    /// The list follows the line: open as `/` is typed, narrowed with every key. Skill names are
    /// re-read only when the line asks for them, since the check stats every skill root.
    fn suggest(&mut self) {
        if self.composer.text().starts_with("/skill") {
            self.refresh_skill_names();
        }
        let directory = self.directory();
        self.composer.suggest(&self.launch.completer, &directory);
    }

    /// What a command has to say back in Meka's voice that is not a fact of the session: a
    /// refusal, a failure, an empty list. The door every such answer the screen and the host say
    /// passes, so a sentence another surface shares, an error's above all, takes the screen's
    /// voice here ([`draw::screen_voice`]); see [`Self::answer`].
    fn reply(&mut self, message: impl Into<String>) {
        let message: String = message.into();
        let text: Vec<std::borrow::Cow<'_, str>> =
            message.lines().map(draw::screen_voice).collect();
        self.answer(text.join("\n"));
    }

    /// An answer a command gives: a panel until Esc, and nothing on the transcript, unless what
    /// is open is not an answer's to take away ([`Self::say_over_overlay`]).
    fn answer(&mut self, text: String) {
        if self.say_over_overlay(text.lines().next().unwrap_or_default()) {
            return;
        }
        self.open_panel(Panel::with_text(&text), PanelKind::Info);
    }

    /// Say `line` where what is open is not to be taken away by an answer, which may land long
    /// after its command: as a hint above a question, which closing would answer, or on the
    /// sessions screen's own row, whose marks and place would go with it. Answers whether it was
    /// said there. A question nobody waits on any more is closed first, so what its asker said
    /// as it went is said in its place.
    fn say_over_overlay(&mut self, line: &str) -> bool {
        self.close_stopped_question();
        if self.overlay_is_question() {
            self.show_hint(line.to_string());
            return true;
        }
        if let Some(Overlay::Sessions(sessions)) = self.overlay.as_mut() {
            sessions.say(meka_base::text::sanitize_to_line(line, usize::MAX));
            self.dirty = true;
            return true;
        }
        false
    }

    /// A picker whose every choice is a command line to run: the label and what it is, and the
    /// line Enter runs for it.
    fn open_run_picker(&mut self, rows: Vec<(String, Option<String>, String)>) {
        let lines = rows.iter().map(|(_, _, line)| line.clone()).collect();
        let choices = rows
            .into_iter()
            .map(|(label, description, _)| Choice {
                label,
                key: None,
                description,
            })
            .collect();
        self.open_panel(
            Panel::with_choices(Vec::new(), choices, 0),
            PanelKind::Run(lines),
        );
    }

    /// `/session`: the sessions screen over the stored sessions. The first page of the listing is
    /// read before the sessions screen opens, so it opens on rows, and the rest behind it.
    async fn open_sessions(&mut self) {
        match self.list_sessions(None).await {
            Ok(page) if page.sessions.is_empty() => self.reply("No sessions"),
            Ok(page) => {
                self.sessions_generation += 1;
                let sessions = Sessions::new(self.held.session().id());
                self.overlay = Some(Overlay::Sessions(Box::new(sessions)));
                self.overlay_area = None;
                self.dirty = true;
                self.take_sessions_page(self.sessions_generation, Ok(page));
            }
            Err(error) => self.reply(listing_failed(&error)),
        }
    }

    /// A page of the listing the sessions screen shows: the root sessions, from `after` on or
    /// from the first.
    fn list_sessions(
        &self,
        after: Option<meka_runtime::catalog::SessionCursor>,
    ) -> meka_runtime::handle::Pending<meka_runtime::catalog::SessionPage> {
        self.held.runtime().catalog().list(
            meka_runtime::catalog::SessionFilter::default(),
            meka_runtime::catalog::Page {
                limit: std::num::NonZeroU32::new(SESSIONS_PAGE_ROWS),
                after,
                title_chars: Some(SESSIONS_TITLE_CHARS),
            },
        )
    }

    /// A page of the sessions screen's listing has been read: taken by the sessions screen that
    /// asked for it, which then asks for the one after it, off the screen's task. One page at a
    /// time, each asked as the one before it lands, so a sessions screen that closes stops the
    /// reading.
    fn take_sessions_page(
        &mut self,
        generation: u64,
        page: meka_base::error::Result<meka_runtime::catalog::SessionPage>,
    ) {
        if generation != self.sessions_generation {
            return;
        }
        let Some(Overlay::Sessions(sessions)) = self.overlay.as_mut() else {
            return;
        };
        let page = match page {
            Ok(page) => page,
            Err(error) => {
                self.reply(listing_failed(&error));
                return;
            }
        };
        sessions.take(page.sessions.iter().map(|listed| &listed.record));
        let Some(after) = page.next else {
            return;
        };
        let listed = self.list_sessions(Some(after));
        let sender = self.launch.sender.clone();
        tokio::spawn(async move {
            let page = listed.await;
            channel::send(&sender, UiEvent::SessionsPage { generation, page });
        });
    }

    /// A key of the sessions screen: what it does there, and what it asks of the runtime, each
    /// asked off the screen's task and told back to the sessions screen. The sessions screen
    /// stays until the screen has moved, so a refusal of a resume is said on it. It takes no key
    /// while the screen moves: the session moved to is by then the one the screen is on, which a
    /// removal asked meanwhile would take from under it.
    fn act_on_sessions(&mut self, action: SessionsAction) {
        if self.switching.is_some() {
            return;
        }
        let Some(Overlay::Sessions(sessions)) = self.overlay.as_mut() else {
            return;
        };
        match sessions.act(action, &self.removing) {
            SessionsAsk::Nothing => {}
            SessionsAsk::Close => self.close_overlay(),
            SessionsAsk::Resume(id) => self.move_to(SwitchTo::Resume(id)),
            SessionsAsk::Change { id, change } => self.change_listed(id, change),
            SessionsAsk::Remove(ids) => self.remove_listed(ids),
        }
    }

    /// Remove the sessions `ids`, which the sessions screen lists. The session the screen is on
    /// is removed once the screen has moved off it to a new one ([`Self::switch_ended`]): the
    /// conversation on screen is not removed from under it. A move refused leaves that session
    /// as it was, and the others go all the same.
    fn remove_listed(&mut self, mut ids: Vec<Uuid>) {
        let held = self.held.session().id();
        let on_screen = held.is_some_and(|held| ids.contains(&held));
        ids.retain(|id| Some(*id) != held);
        if !ids.is_empty() {
            self.remove(ids);
        }
        if on_screen {
            self.move_to(SwitchTo::Remove);
        }
    }

    /// Ask the catalog to remove the sessions `ids`, none of them the one the screen is on, off
    /// the screen's task: what it came to is told to [`Self::sessions_removed`].
    fn remove(&mut self, ids: Vec<Uuid>) {
        self.removing.extend(&ids);
        let removed = self.held.runtime().catalog().delete_each(ids.clone());
        let sender = self.launch.sender.clone();
        tokio::spawn(async move {
            let removed = removed.await;
            channel::send(&sender, UiEvent::SessionsRemoved { ids, removed });
        });
    }

    /// Change a label of session `id`, which the sessions screen lists, through the catalog: it
    /// reaches the session the screen holds by that session's own command, and any other by its
    /// row. Why it was not changed is said as an answer is.
    fn change_listed(&mut self, id: Uuid, change: SettingChange) {
        let titles = matches!(change, SettingChange::Title(_));
        let changed = self.held.runtime().catalog().set(id, change);
        let sender = self.launch.sender.clone();
        tokio::spawn(async move {
            let event = match changed.await {
                Ok(record) => UiEvent::SessionChanged(Box::new(record)),
                Err(meka_base::error::MekaError::SessionNotFound(_)) => {
                    UiEvent::Posted(Posted::Gone(id))
                }
                Err(error) => {
                    let refusal = if titles {
                        Some(title_refusal(&error))
                    } else {
                        super::held::refusal_about_listed(&error)
                    };
                    match refusal {
                        Some(refusal) => UiEvent::Posted(Posted::Reply(refusal)),
                        None => return,
                    }
                }
            };
            channel::send(&sender, event);
        });
    }

    /// A session the sessions screen renamed or pinned is listed as it is now.
    fn session_changed(&mut self, record: &meka_runtime::event::SessionRecord) {
        if let Some(Overlay::Sessions(sessions)) = self.overlay.as_mut() {
            sessions.take([record]);
        }
    }

    /// The session `id`, which the sessions screen lists, is no longer stored, as a resume, a
    /// rename or a pin of it found: another process removed it since it was listed. It leaves
    /// the list, and that is said: without its id where its row said which it was, and as the
    /// runtime says it anywhere else.
    fn session_gone(&mut self, id: Uuid) {
        let said = match self.is_under_cursor(id) {
            true => NO_LONGER_STORED.to_string(),
            false => meka_base::error::MekaError::SessionNotFound(id).to_string(),
        };
        if let Some(Overlay::Sessions(sessions)) = self.overlay.as_mut() {
            sessions.removed(&[id]);
        }
        self.reply(said);
    }

    /// Whether the sessions screen is open with its cursor on session `id`, whose row then says
    /// which session a sentence without an id is about.
    fn is_under_cursor(&self, id: Uuid) -> bool {
        matches!(&self.overlay, Some(Overlay::Sessions(sessions)) if sessions.cursor_is_on(id))
    }

    /// What removing `ids` came to: the sessions gone leave the sessions screen, one already gone
    /// among them, and what refused the first of the others is said: alone for the one session
    /// asked about while the cursor is still on it, and after a count of the sessions that stay
    /// otherwise, since nothing else says which the sentence is about. A way out asked for
    /// meanwhile is taken once every removal is answered, unless a session stays that was to go:
    /// then the screen stays, to say why.
    fn sessions_removed(
        &mut self,
        ids: Vec<Uuid>,
        removed: meka_base::error::Result<meka_runtime::catalog::Deletions>,
    ) {
        for id in &ids {
            self.removing.remove(id);
        }
        let alone = matches!(ids.as_slice(), [id] if self.is_under_cursor(*id));
        let outcomes = match removed {
            Ok(deletions) => {
                if let Err(error) = deletions.merged {
                    tracing::warn!("failed to merge the search index after a removal: {error}");
                }
                deletions.outcomes
            }
            // None was tried: each stays, for the one reason.
            Err(error) => ids.iter().map(|_| Err(error.clone())).collect(),
        };
        let (mut gone, mut kept, mut why) = (Vec::new(), 0_u64, None);
        for (id, outcome) in ids.into_iter().zip(outcomes) {
            match outcome {
                Ok(()) | Err(meka_base::error::MekaError::SessionNotFound(_)) => gone.push(id),
                Err(error) => {
                    kept += 1;
                    why = why.or_else(|| super::held::refusal_about_listed(&error));
                }
            }
        }
        if let Some(Overlay::Sessions(sessions)) = self.overlay.as_mut() {
            sessions.removed(&gone);
        }
        // The wait is called off ahead of saying why, which may be said where the wait was.
        if kept > 0
            && let Some(waiting) = self.waiting_to_leave.take()
            && self.hint.as_ref().is_some_and(|(hint, _)| *hint == waiting)
        {
            self.hint = None;
        }
        match why {
            None => {}
            Some(why) if alone => self.reply(why),
            Some(why) => self.reply(format!(
                "{} not removed: {why}",
                meka_base::text::counted(kept, "session", "sessions")
            )),
        }
        if self.removing.is_empty() && self.waiting_to_leave.is_some() {
            self.leave_now();
        }
    }

    /// What can be done with one MCP server, under its name: the three verbs `/mcp` takes.
    fn open_mcp_actions(&mut self, server: String) {
        let actions = [
            ("Reconnect", "Connect to the server again", "reconnect"),
            ("Login", "Run the OAuth flow", "login"),
            ("Logout", "Clear the stored credentials", "logout"),
        ];
        let lines = actions
            .iter()
            .map(|(_, _, verb)| format!("/mcp {verb} {server}"))
            .collect();
        let choices = actions
            .iter()
            .map(|(label, description, _)| Choice {
                label: (*label).to_string(),
                key: None,
                description: Some((*description).to_string()),
            })
            .collect();
        self.open_panel(
            Panel::with_choices(Vec::new(), choices, 0)
                .with_heading(Line::from(Span::styled(server, gray()))),
            PanelKind::Run(lines),
        );
    }

    fn show_hint(&mut self, hint: impl Into<String>) {
        self.hint = Some((hint.into(), Instant::now()));
        self.dirty = true;
    }

    fn push(&mut self, item: Item) {
        self.launch.transcript.push(item);
        self.dirty = true;
    }

    fn open_panel(&mut self, panel: Panel, kind: PanelKind) {
        self.overlay = Some(Overlay::Panel { panel, kind });
        self.dirty = true;
    }

    fn close_overlay(&mut self) {
        self.overlay = None;
        self.overlay_area = None;
        self.dirty = true;
    }

    fn is_busy(&self) -> bool {
        self.waits.is_busy() || self.waits_on_its_own()
    }

    /// Whether the screen waits on something of its own that a command the holder answers would
    /// cross: an answer the holder owes it, a switch's and a render's among them, or a whole read
    /// that is not the opening one.
    fn waits_on_its_own(&self) -> bool {
        self.waits.is_owed()
            || self
                .reading
                .as_ref()
                .is_some_and(|reading| reading.kind != WholeRead::Opening)
    }

    /// The session held, as it runs now.
    fn live(&self) -> meka_runtime::handle::Live {
        self.held.session().live()
    }

    /// The working directory of the session held, or where the screen was started while it opens.
    fn directory(&self) -> PathBuf {
        self.live()
            .settings
            .map(|settings| settings.directory)
            .unwrap_or_else(|| self.record.settings.directory.clone())
    }

    fn context_gauge(&self) -> Option<String> {
        let gauge = self.live().gauge;
        super::view::context_gauge_text(gauge.used.unwrap_or(0), gauge.window.unwrap_or(0))
    }

    /// The name of the profile the session on screen names, whether or not a fallback serves in
    /// its place.
    fn profile_name(&self) -> String {
        self.live()
            .settings
            .map(|settings| settings.profile)
            .unwrap_or_else(|| self.record.settings.profile.clone())
    }

    /// The profile the session runs on, by name, for the status row.
    fn profile_fact(&self) -> Option<String> {
        let name = self.profile_name();
        (!name.is_empty()).then_some(name)
    }

    /// The model the session's profile runs, for the status row; `None` for a profile whose
    /// model the config leaves to the backend.
    fn model_fact(&self) -> Option<String> {
        let name = self.profile_name();
        self.held
            .runtime()
            .installation()
            .profiles()
            .profiles
            .get(&name)
            .and_then(|profile| profile.model.clone())
    }

    fn focus(&self) -> Focus {
        match &self.overlay {
            Some(Overlay::Panel { .. }) => Focus::Panel,
            Some(Overlay::Elicitation(_)) => Focus::Question,
            Some(Overlay::Sessions(sessions)) => sessions.focus(),
            None => self.composer.focus(),
        }
    }

    fn composer_state(&self) -> ComposerState {
        ComposerState {
            cursor: self.viewport.cursor().is_some(),
            busy: self.working_since().is_some(),
            ..self.composer.state()
        }
    }

    /// Since when something the screen started has been running: the host's answer, or a
    /// `!command`. What the status row counts and what Esc stops.
    fn working_since(&self) -> Option<Instant> {
        self.since
            .filter(|_| self.is_busy())
            .or_else(|| self.shell.as_ref().map(|run| run.started))
    }

    /// Whether what is open is a question from the agent's side, which another waits behind.
    fn overlay_is_question(&self) -> bool {
        matches!(
            &self.overlay,
            Some(Overlay::Panel {
                kind: PanelKind::Approval(_) | PanelKind::OpenUrl(_),
                ..
            }) | Some(Overlay::Elicitation(_))
        )
    }

    /// Put a question to the user, or hold it until the one on screen is answered.
    fn ask(&mut self, question: Question) {
        if self.overlay_is_question() {
            self.questions.push_back(question);
        } else {
            self.open_question(question);
        }
    }

    fn open_question(&mut self, question: Question) {
        match question {
            Question::Approval(request) => self.open_approval(request),
            Question::Elicitation { prompt, responder } => {
                self.open_elicitation(prompt, responder);
            }
        }
        self.question_opened = Some(Instant::now());
    }

    /// Open the next question waiting, once nothing is being asked; one whose turn has moved on
    /// is dropped unasked.
    fn open_pending_question(&mut self) {
        while !self.overlay_is_question() {
            let Some(question) = self.questions.pop_front() else {
                return;
            };
            if question.is_withdrawn() {
                continue;
            }
            self.open_question(question);
            self.dirty = true;
        }
    }

    fn handle_ui(&mut self, event: UiEvent) {
        self.dirty = true;
        match event {
            UiEvent::Posted(posted) => self.take_posted(posted),
            UiEvent::LevelRefused(level) => {
                if self.asked_level == Some(level) {
                    self.asked_level = None;
                }
            }
            UiEvent::LoginQuestion { prompt, responder } => self.ask(Question::Elicitation {
                prompt,
                responder: Responder::Login(responder),
            }),
            UiEvent::ShellFinished { run, output } => self.finish_shell(run, output),
            UiEvent::SessionsPage { generation, page } => {
                self.take_sessions_page(generation, page);
            }
            UiEvent::SessionChanged(record) => self.session_changed(&record),
            UiEvent::SessionsRemoved { ids, removed } => self.sessions_removed(ids, removed),
            // An image read for the composer takes its chip's place, unless the chip has gone.
            UiEvent::Attached { id, attached } => {
                match attached {
                    Ok(attachment) => {
                        self.composer.attached(id, attachment);
                    }
                    Err(error) => {
                        if self.composer.drop_reading(id) {
                            self.reply(error);
                        }
                    }
                }
                if !self.composer.is_reading()
                    && self
                        .hint
                        .as_ref()
                        .is_some_and(|(hint, _)| hint == IMAGE_READING_HINT)
                {
                    self.hint = None;
                }
                self.dirty = true;
            }
            UiEvent::McpServers(servers) => {
                // Answered off the screen's task, so a question or the sessions screen may have
                // opened meanwhile: the picker never takes its place, and the servers are said
                // there instead, as an answer is ([`Self::answer`]).
                let listed: Vec<String> = servers
                    .iter()
                    .map(|server| format!("{} ({})", server.name, server.state))
                    .collect();
                if self.say_over_overlay(&format!("MCP servers: {}", listed.join(", "))) {
                    return;
                }
                let names = servers.iter().map(|server| server.name.clone()).collect();
                let choices = servers
                    .into_iter()
                    .map(|server| Choice {
                        label: server.name,
                        key: None,
                        description: Some(server.state),
                    })
                    .collect();
                self.open_panel(
                    Panel::with_choices(Vec::new(), choices, 0),
                    PanelKind::McpServers(names),
                );
            }
            UiEvent::Reloaded {
                log_end,
                page,
                turns,
                tasks,
                pictures,
                waiting,
                generation,
            } => self.landed(Landed {
                generation,
                log_end,
                page,
                turns,
                tasks,
                pictures: Some(pictures),
                waiting,
            }),
            UiEvent::HistoryPage {
                above,
                page,
                tasks,
                pictures,
                generation,
            } => {
                if generation != self.history_generation {
                    return;
                }
                self.history_loading = false;
                self.launch.transcript.remember_background_tasks(tasks);
                self.launch.transcript.set_pictures(pictures);
                if above {
                    self.launch.transcript.load_history_above(page);
                } else {
                    self.launch.transcript.load_history_below(page);
                }
            }
        }
    }

    /// Take what the holder posted.
    fn take_posted(&mut self, posted: Posted) {
        match posted {
            // What a session let go of says late is no news of the one held.
            Posted::Read { generation, read } if generation == self.held.generation() => {
                self.take_or_hold(read);
            }
            Posted::Read { .. } => {}
            Posted::Admitted(turn) => {
                // The words drawn for the start are the turn's now, whose opening row takes them,
                // and so are its images, whose pictures it draws unless the turn's start offered
                // them already.
                self.typed = None;
                if let Some(sent) = self.sent.take().filter(|sent| !sent.offered) {
                    self.launch.transcript.offer_pictures(sent.pictures());
                }
                self.waits.admitted(turn);
            }
            Posted::StartRefused => self.give_back_sent(),
            Posted::Queued(item) => self.queued(*item),
            Posted::Stopped(found) => self.climb(found),
            Posted::Done => self.waits.done(),
            Posted::Reply(text) => self.reply(text),
            Posted::Show(text) => self.answer(text),
            Posted::Hint(text) => self.show_hint(text),
            Posted::Item(item) => self.push(*item),
            Posted::SwitchEnded(moved) => self.switch_ended(moved),
            Posted::Gone(id) => self.session_gone(id),
            Posted::Rendered(rendered) => self.rendered(rendered),
        }
        self.settle();
    }

    /// Take what the reader of the session held posted, or hold it behind the whole read on its
    /// way, which it follows: the one door a read passes, whether it arrives or waited.
    fn take_or_hold(&mut self, read: Read) {
        match self.reading.as_mut() {
            Some(reading) => reading.waiting.push_back(read),
            None => self.take_read(read),
        }
    }

    /// Take what the reader of the session held posted, in the order it read it.
    fn take_read(&mut self, read: Read) {
        match read {
            Read::Note(note) => self.push(Item::note(note)),
            Read::Event(event) => self.take_event(&event),
        }
    }

    /// Take one event the session held told: drawn, and what it says of the work the screen
    /// waits on, the questions it asks and the work beside the turn.
    fn take_event(&mut self, event: &SessionEvent) {
        match event {
            SessionEvent::Turn(TurnEvent::Started(opening)) => {
                // The opening of a start's turn draws its images as the composer did. The turn
                // read starting may be one that took the start's place, so the start keeps them
                // until it is answered.
                if let Some(sent) = self.sent.as_mut().filter(|sent| !sent.offered) {
                    sent.offered = true;
                    let pictures = sent.pictures();
                    self.launch.transcript.offer_pictures(pictures);
                }
                self.waits.started(opening.turn_id);
                // Each turn's clock starts at its own start.
                self.since = Some(Instant::now());
                if opening.source == meka_base::turn::TurnSource::Compaction {
                    self.compacting = true;
                }
            }
            SessionEvent::Compaction(CompactionEvent::Started { .. }) => self.compacting = true,
            SessionEvent::Recorded(Recorded {
                row: Row::Compaction { .. } | Row::CompactionFailed { .. },
                ..
            })
            | SessionEvent::Compaction(CompactionEvent::Failed { .. }) => self.compacting = false,
            SessionEvent::Prompt(PromptEvent::Opened(prompt)) => self.prompt_opened(prompt.clone()),
            SessionEvent::Prompt(PromptEvent::Closed { id, outcome, .. }) => {
                self.prompt_closed(*id, outcome);
            }
            SessionEvent::Child(ChildEvent::Started { child, .. }) => {
                self.children.insert(*child);
            }
            SessionEvent::Child(ChildEvent::Ended { child }) => {
                self.children.remove(child);
            }
            SessionEvent::Session(record) => {
                if self
                    .asked_level
                    .is_some_and(|level| level == record.settings.level)
                {
                    self.asked_level = None;
                }
                self.record = SessionRecord::clone(record);
            }
            _ => {}
        }
        self.activity.take(event);
        self.launch.transcript.take(event);
        match event {
            SessionEvent::Turn(TurnEvent::Ended(closing)) => {
                self.waits.ended(closing.turn_id);
                // The word the turn left, whatever it streamed last, goes with it.
                self.activity = view::Activity::Working;
                self.compacting = false;
            }
            // Rows the stream did not hand over, or taken back: read again up to where it has.
            SessionEvent::HistoryChanged {
                because: HistoryChange::Rewound | HistoryChange::Unread,
                ..
            } => self.reload(),
            _ => {}
        }
        self.count_work();
    }

    /// The work beside the turn, for the status row: the session's background tasks, a sub-agent
    /// run in the background counted as the sub-agent it is, and its sub-agents at work.
    fn count_work(&mut self) {
        let work = view::RunningWork {
            tasks: self.launch.transcript.background_tasks_running(),
            subagents: self.children.len(),
        };
        if work != self.work {
            self.work = work;
            self.dirty = true;
        }
    }

    /// A question the session's work asks, put to the person.
    fn prompt_opened(&mut self, prompt: meka_runtime::event::Prompt) {
        let question = question_of(prompt, self.held.session().id());
        self.ask(question);
    }

    /// A question the session closed: one answered goes without a word, and one that expired or
    /// whose work was stopped is said to be withdrawn while it was on screen.
    fn prompt_closed(&mut self, id: PromptId, outcome: &PromptOutcome) {
        self.questions
            .retain(|question| question.prompt() != Some(id));
        let on_screen = match &self.overlay {
            Some(Overlay::Panel {
                kind: PanelKind::Approval(request),
                ..
            }) => request.prompt == id,
            Some(Overlay::Panel {
                kind: PanelKind::OpenUrl(question),
                ..
            }) => question.prompt == id,
            Some(Overlay::Elicitation(elicitation)) => elicitation.responder.prompt() == Some(id),
            _ => false,
        };
        if on_screen {
            self.close_overlay();
            if !matches!(outcome, PromptOutcome::Answered(_)) {
                self.show_hint(QUESTION_WITHDRAWN_HINT);
            }
        }
    }

    /// The followup the session's inbox took words as, drawn where it waits: in place of the
    /// words a start drew, when a turn the session opened itself took that start's place. An item
    /// a whole read already drew waiting is drawn once.
    fn queued(&mut self, item: meka_base::inbox::InboxItem) {
        if let Some((row, _)) = self.typed.take_if(|(_, words)| *words == item.body) {
            self.launch.transcript.remove_item(row);
        }
        if self.launch.transcript.draws_inbox_item(item.id) {
            return;
        }
        self.push(Item::Prompt {
            text: item.body.trim().to_string(),
            class: Some(item.class),
            inbox_id: Some(item.id),
            delivered: false,
            ran_under: super::model::RanUnder::Pending,
        });
    }

    /// The words held through a switch or a render, now that the holder has left them for what
    /// it ended with: their waiting rows go, the first drawn as the prompt it now opens a turn on
    /// when `first_starts`, and the rest drawn from the inbox's answers as the followups they are.
    fn let_go_of_held_words(&mut self, first_starts: bool) {
        let mut held = self.holding.take().unwrap_or_default().into_iter();
        let first = first_starts.then(|| held.next()).flatten();
        for (row, _) in held {
            self.launch.transcript.remove_item(row);
        }
        if let Some((row, words)) = first {
            self.launch.transcript.remove_item(row);
            let row = self.launch.transcript.push(Item::Prompt {
                text: words.clone(),
                class: None,
                inbox_id: None,
                delivered: true,
                ran_under: super::model::RanUnder::Pending,
            });
            self.typed = Some((row, words));
        }
    }

    /// A switch has ended, on the session it moved to or, refused, on the one held. One that
    /// moved for a removal left the session the sessions screen asked to remove, which is removed
    /// now that the screen is off it.
    fn switch_ended(&mut self, moved: Option<Box<super::held::Switched>>) {
        let removes = self.switching.take() == Some(SwitchTo::Remove);
        let left = self.held.session().id();
        let snapshot = moved.as_ref().map(|moved| moved.snapshot.clone());
        let words_start = self.held.switch_ended(moved);
        if words_start {
            self.waits.asked();
        }
        if let Some(snapshot) = snapshot {
            // The session let go of closed what it asked, and says nothing more of it here. The
            // sessions screen that asked for a resume goes with it; one that asked to remove it
            // stays, to go on from, with no session of its list the one the screen is on.
            self.questions.clear();
            let on = self.held.session().id();
            if removes && let Some(Overlay::Sessions(sessions)) = self.overlay.as_mut() {
                sessions.set_current(on);
            } else if self.overlay_is_question()
                || matches!(self.overlay, Some(Overlay::Sessions(_)))
            {
                self.close_overlay();
            }
            self.children.clear();
            self.waits.flight = None;
            self.waits.ours = None;
            self.launch.transcript.forget_session();
            if let Some(banner) = banner(&snapshot, self.launch.revision) {
                self.launch.transcript.open_on(banner);
            }
            self.read_whole(WholeRead::Moving, Some(snapshot));
            if removes && let Some(left) = left {
                self.remove(vec![left]);
            }
        }
        self.launch.transcript.settle_switch();
        self.let_go_of_held_words(words_start);
    }

    /// An invocation's render has ended: its turn started, the words said meanwhile behind it, or,
    /// refused, those words started as a switch refused starts them.
    fn rendered(&mut self, rendered: Option<Box<Typed>>) {
        let started = self.held.rendered(rendered);
        if started != RenderStarted::Nothing {
            self.waits.asked();
        }
        // An invocation that will not start gives back what it took, before a start of the words
        // held through its render is answered.
        if started != RenderStarted::Invocation {
            self.give_back_sent();
        }
        self.let_go_of_held_words(started == RenderStarted::Words);
    }

    /// The approval prompt as a panel: the call's row as its heading, its arguments under it, the
    /// four answers below.
    fn open_approval(&mut self, request: ApprovalRequest) {
        // The call's own row heads the panel and its arguments stand under it, the way the
        // transcript draws the call once it is expanded: with the arguments shown, the row
        // carries no summary, which would say the same thing twice. Laid out a column short of the
        // right edge, where the panel's body stops, so the panel draws the rows as they are.
        let width = (self.frame_width.max(20) as usize).saturating_sub(draw::RIGHT_MARGIN);
        let title = approval_title(&request, width);
        let body = draw::approval_rows(&request.tool_name, &request.input, width);
        let choices = APPROVAL_CHOICES
            .iter()
            .map(|(label, key, _)| Choice {
                label: (*label).to_string(),
                key: *key,
                description: None,
            })
            .collect();
        self.open_panel(
            Panel::with_choices(body, choices, 0).with_heading(title),
            PanelKind::Approval(request),
        );
    }

    fn open_elicitation(&mut self, prompt: ElicitationPrompt, responder: Responder) {
        // Who asks stands on a row of its own, which neither a panel nor a question scrolls
        // away, so a message of any length is read under the name of the server that sent it.
        // The message is flattened to one line before it wraps: a newline in it could paint rows
        // that look like Meka's own, enough to forge an approval block. Laid out a column short
        // of the right edge, where the panel's body and the question's stop, so both draw the
        // rows as they are.
        let width = (self.frame_width.max(20) as usize).saturating_sub(draw::RIGHT_MARGIN);
        let attribution = draw::glyph_text_rows(
            draw::ACT_GLYPH,
            gray(),
            &format!("{}:", prompt.attribution()),
            Style::default(),
            usize::MAX,
        )
        .into_iter()
        .next()
        .unwrap_or_default();
        let message = prompt.message_line();
        let message_rows = if message.trim().is_empty() {
            Vec::new()
        } else {
            draw::edge_rows(draw::plain_lines(
                &message,
                width.saturating_sub(TEXT_EDGE),
                Style::default(),
            ))
        };
        let fields = match prompt.kind {
            // A URL is a pick, not a typed answer: the three things that can be done with it are
            // the choices, the way the approval prompt's are. The URL is wrapped whole, since what
            // is cut from a URL is what the browser is about to open, and laid out as it came,
            // the one string that is then opened. It stands ahead of the message, which is the
            // server's to make as long as it likes: the panel opens on the top of its body, so no
            // message pushes the URL out of view.
            ElicitationKind::Url { url } => {
                let mut body = draw::edge_rows(draw::plain_lines(
                    &url,
                    width.saturating_sub(TEXT_EDGE),
                    gray(),
                ));
                body.extend(message_rows);
                let choices = URL_CHOICES
                    .iter()
                    .map(|(label, key)| Choice {
                        label: (*label).to_string(),
                        key: *key,
                        description: None,
                    })
                    .collect();
                let Responder::Prompt { prompt, turn } = responder else {
                    // Only a session's prompt asks a link to be visited.
                    responder.answer(self.held, ElicitationResponse::Decline);
                    return;
                };
                self.open_panel(
                    Panel::with_choices(body, choices, 0).with_heading(attribution),
                    PanelKind::OpenUrl(UrlQuestion { url, prompt, turn }),
                );
                return;
            }
            ElicitationKind::Form { schema } => {
                let fields: Vec<Field> = schema
                    .get("properties")
                    .and_then(|properties| properties.as_object())
                    .map(|properties| {
                        properties
                            .iter()
                            .map(|(name, field)| {
                                let description = field
                                    .get("description")
                                    .and_then(|value| value.as_str())
                                    .unwrap_or("");
                                let kind = field
                                    .get("type")
                                    .and_then(|value| value.as_str())
                                    .unwrap_or("string")
                                    .to_string();
                                Field {
                                    name: name.clone(),
                                    hint: if description.is_empty() {
                                        kind.clone()
                                    } else {
                                        description.to_string()
                                    },
                                    kind,
                                }
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                // A form with nothing to fill in asks the user nothing, so there is no answer to
                // send back and accepting it would consent on the user's behalf.
                if fields.is_empty() {
                    responder.answer(self.held, ElicitationResponse::Decline);
                    return;
                }
                fields
            }
        };
        self.overlay = Some(Overlay::Elicitation(Elicitation {
            responder,
            attribution,
            body: message_rows,
            scroll: BodyScroll::default(),
            fields,
            index: 0,
            filled: serde_json::Map::new(),
            answer: String::new(),
        }));
    }

    /// Enter on the elicitation prompt.
    fn answer_elicitation(&mut self) {
        let Some(Overlay::Elicitation(mut elicitation)) = self.overlay.take() else {
            return;
        };
        self.overlay_area = None;
        let answer = std::mem::take(&mut elicitation.answer);
        let value = answer.trim().to_string();
        if !value.is_empty()
            && let Some(field) = elicitation.fields.get(elicitation.index)
        {
            elicitation
                .filled
                .insert(field.name.clone(), field_value(&field.kind, value));
        }
        elicitation.index += 1;
        if elicitation.index < elicitation.fields.len() {
            self.overlay = Some(Overlay::Elicitation(elicitation));
            return;
        }
        let content = serde_json::Value::Object(std::mem::take(&mut elicitation.filled));
        elicitation
            .responder
            .answer(self.held, ElicitationResponse::Accept {
                content: Some(content),
            });
    }

    /// What was picked for a URL a server wants opened: the server is answered, and the URL opened
    /// once the session has taken the answer.
    fn answer_url(&self, question: UrlQuestion, index: usize) {
        let (response, opens) = url_pick(index);
        self.held.answer_prompt(
            question.prompt,
            Answer::Elicitation(response),
            opens.then_some(question.url),
            None,
        );
    }

    /// Enter on a panel: apply the pick, or close what is only there to be read.
    async fn pick_panel(&mut self) {
        let Some(Overlay::Panel { panel, .. }) = &self.overlay else {
            return;
        };
        match panel.picked() {
            Some(index) => self.apply_pick(index).await,
            None => self.close_overlay(),
        }
    }

    /// What picking the `index`th choice of the open panel does.
    async fn apply_pick(&mut self, index: usize) {
        let Some(Overlay::Panel { kind, .. }) = self.overlay.take() else {
            return;
        };
        self.overlay_area = None;
        self.dirty = true;
        match kind {
            PanelKind::Info => {}
            PanelKind::Permission(levels) => {
                if let Some(level) = levels.get(index).copied() {
                    self.set_permission(level);
                }
            }
            PanelKind::Approvals => self.set_approvals(index == 0),
            PanelKind::Profile(names) => {
                if let Some(name) = names.get(index) {
                    self.run_command_line(format!("/profile {name}")).await;
                }
            }
            PanelKind::Project(names) => match (index, names.get(index)) {
                (0, _) => self.run_command_line("/project close".to_string()).await,
                (_, Some(name)) => {
                    self.run_command_line(format!("/project open {name}")).await;
                }
                (_, None) => {}
            },
            PanelKind::Approval(request) => {
                if let Some((_, _, decision)) = APPROVAL_CHOICES.get(index) {
                    self.decide(request, *decision);
                }
            }
            PanelKind::Run(lines) => {
                if let Some(line) = lines.get(index) {
                    self.run_command_line(line.clone()).await;
                }
            }
            PanelKind::McpServers(names) => {
                if let Some(name) = names.get(index) {
                    self.open_mcp_actions(name.clone());
                }
            }
            PanelKind::OpenUrl(question) => self.answer_url(question, index),
        }
    }

    fn set_permission(&mut self, level: meka_base::permission::Permission) {
        self.change(
            SettingChange::Level(level),
            Some(format!("Permission level set to: {level}")),
        );
    }

    fn set_approvals(&mut self, approvals: bool) {
        self.change(
            SettingChange::Approvals(approvals),
            Some(format!(
                "Approvals set to: {}",
                if approvals { "on" } else { "off" }
            )),
        );
    }

    /// Change a setting of the session held, sent now so that what is sent after it is served
    /// after it, and answered off the screen's task with `note`, or why it was refused. The screen
    /// is not busy with it: it waits on nothing the session does. A level refused is told first,
    /// ahead of why, so no press that follows the refusal steps from a level the session never
    /// took.
    fn change(&mut self, change: SettingChange, note: Option<String>) {
        let level = match &change {
            SettingChange::Level(level) => Some(*level),
            _ => None,
        };
        let changed = self.held.session().set(change);
        let sender = self.launch.sender.clone();
        tokio::spawn(async move {
            let posted = match changed.await {
                Ok(_) => note.map(|note| Posted::Item(Box::new(Item::note(note)))),
                Err(error) => {
                    if let Some(level) = level {
                        channel::send(&sender, UiEvent::LevelRefused(level));
                    }
                    super::held::refusal(&error).map(Posted::Reply)
                }
            };
            if let Some(posted) = posted {
                channel::send(&sender, UiEvent::Posted(posted));
            }
        });
    }

    /// Answer an approval as the person decided: the row that says so is drawn once the session
    /// has taken the answer, since a prompt that closed meanwhile was answered by nobody here.
    fn decide(&mut self, request: ApprovalRequest, decision: ApprovalDecision) {
        let said = Item::note(meka_base::ports::approval_answered(
            &one_line(&request.tool_name, 64),
            decision.allows(),
            matches!(
                decision,
                ApprovalDecision::AllowAlways | ApprovalDecision::DenyAlways
            ),
        ));
        self.held.answer_prompt(
            request.prompt,
            Answer::Approval(decision.answer()),
            None,
            Some(said),
        );
    }

    /// Esc on an overlay: close it, which is the safe answer where one is owed.
    fn dismiss_overlay(&mut self) {
        let Some(overlay) = self.overlay.take() else {
            return;
        };
        self.overlay_area = None;
        self.dirty = true;
        match overlay {
            Overlay::Panel {
                kind: PanelKind::Approval(request),
                ..
            } => self.decide(request, ApprovalDecision::Deny),
            Overlay::Panel {
                kind: PanelKind::OpenUrl(question),
                ..
            } => self.answer_url(question, 2),
            Overlay::Panel { .. } | Overlay::Sessions(_) => {}
            Overlay::Elicitation(elicitation) => elicitation
                .responder
                .answer(self.held, ElicitationResponse::Decline),
        }
    }

    /// A key typed into the elicitation's answer.
    fn edit_question(&mut self, key: KeyEvent) {
        if let Some(Overlay::Elicitation(elicitation)) = self.overlay.as_mut() {
            super::input::edit_line(&mut elicitation.answer, &key);
        }
    }

    /// A key typed at a panel: the letter or digit that picks a choice.
    async fn edit_panel(&mut self, key: KeyEvent) {
        let KeyCode::Char(character) = key.code else {
            return;
        };
        if key
            .modifiers
            .contains(crossterm::event::KeyModifiers::CONTROL)
        {
            return;
        }
        let Some(Overlay::Panel { panel, .. }) = &self.overlay else {
            return;
        };
        if let Some(index) = panel.choice_for_key(character) {
            self.apply_pick(index).await;
        }
    }

    /// The questions a key's stop of the turn `stopped` withdraws, open or waiting, each with its
    /// safe answer: the turn's own, which its stop closes only once the turn has ended, and the
    /// screen's login form. A background run's question is left for the person, since the stop
    /// does not reach the run.
    fn withdraw_questions(&mut self, stopped: Option<Uuid>) {
        let on_screen = match &self.overlay {
            Some(Overlay::Panel {
                kind: PanelKind::Approval(request),
                ..
            }) => is_withdrawn_by_the_stop_of(request.turn, stopped),
            Some(Overlay::Panel {
                kind: PanelKind::OpenUrl(question),
                ..
            }) => is_withdrawn_by_the_stop_of(question.turn, stopped),
            Some(Overlay::Elicitation(elicitation)) => {
                elicitation.responder.is_withdrawn_by_the_stop_of(stopped)
            }
            _ => false,
        };
        if on_screen && let Some(overlay) = self.overlay.take() {
            self.overlay_area = None;
            match overlay {
                Overlay::Panel {
                    kind: PanelKind::Approval(request),
                    ..
                } => Question::Approval(request).withdraw(self.held),
                Overlay::Panel {
                    kind: PanelKind::OpenUrl(question),
                    ..
                } => self.held.withdraw_prompt(
                    question.prompt,
                    Answer::Elicitation(ElicitationResponse::Decline),
                ),
                Overlay::Elicitation(elicitation) => elicitation.responder.withdraw(self.held),
                Overlay::Panel { .. } | Overlay::Sessions(_) => {}
            }
            self.show_hint(QUESTION_WITHDRAWN_HINT);
        }
        for question in std::mem::take(&mut self.questions) {
            if question.is_withdrawn_by_the_stop_of(stopped) {
                question.withdraw(self.held);
            } else {
                self.questions.push_back(question);
            }
        }
    }

    /// A question whose asker has gone is withdrawn, and said to be when nothing else was said
    /// of it: the screen's login, which ended. A prompt of the session's is closed by its own word.
    fn withdraw_stopped_questions(&mut self) {
        if self.close_stopped_question() {
            self.show_hint(QUESTION_WITHDRAWN_HINT);
        }
    }

    /// Close the question on screen whose asker has gone, if it is one: answers whether it was.
    fn close_stopped_question(&mut self) -> bool {
        let gone = match &self.overlay {
            Some(Overlay::Elicitation(elicitation)) => elicitation.responder.is_closed(),
            _ => false,
        };
        if gone {
            self.close_overlay();
        }
        gone
    }

    async fn handle_key(&mut self, key: KeyEvent, terminal: &mut DefaultTerminal) {
        if key.kind == crossterm::event::KeyEventKind::Release {
            return;
        }
        self.dirty = true;
        self.selection = None;
        if let Some(Overlay::Sessions(sessions)) = self.overlay.as_mut() {
            sessions.clear_notice();
        }
        let focus = self.focus();
        let action = action_for(&key, focus, self.composer_state());
        if held_by_question_grace(
            self.overlay_is_question(),
            self.question_opened,
            focus,
            action,
        ) {
            return;
        }
        match action {
            Action::Submit => match focus {
                Focus::Panel => self.pick_panel().await,
                Focus::Question => self.answer_elicitation(),
                Focus::Search => self.composer.accept_search(),
                // Enter on the list runs the pick, as the command palettes people know do; Tab
                // is the key that fills it in to go on typing.
                Focus::Completion => {
                    self.composer.accept_completion();
                    self.submit().await;
                }
                Focus::Composer => self.submit().await,
                // The sessions screen's Enter is an action of its own.
                Focus::Sessions
                | Focus::SessionsFilter
                | Focus::SessionsTitle
                | Focus::SessionsQuestion => {}
            },
            Action::Newline => self.composer.newline(),
            Action::CyclePermission => self.cycle_permission(),
            Action::Interrupt => {
                if !self.is_busy()
                    && matches!(
                        self.overlay,
                        Some(Overlay::Panel { .. } | Overlay::Sessions(_))
                    )
                {
                    self.dismiss_overlay();
                } else {
                    self.interrupt();
                }
            }
            Action::Leave => self.leave(),
            Action::Escape => match focus {
                Focus::Panel | Focus::Question => self.dismiss_overlay(),
                Focus::Search => self.composer.close_search(),
                Focus::Completion => self.composer.close_completion(),
                Focus::Composer => {
                    if self.viewport.cursor().is_some() {
                        self.viewport.set_cursor(None);
                    } else {
                        self.back_to_bottom();
                    }
                }
                // The sessions screen's Esc is an action of its own.
                Focus::Sessions
                | Focus::SessionsFilter
                | Focus::SessionsTitle
                | Focus::SessionsQuestion => {}
            },
            Action::RecallPrevious => self.composer.recall_previous(),
            Action::RecallNext => self.composer.recall_next(),
            Action::RecallSearch => self.composer.recall_search(),
            Action::OpenSessions => self.run_command_line("/session".to_string()).await,
            Action::PasteImage => self.attach_clipboard_image(),
            Action::Complete => {
                self.refresh_skill_names();
                let directory = self.directory();
                self.composer.complete(&self.launch.completer, &directory);
            }
            Action::PickPrevious => match self.overlay.as_mut() {
                Some(Overlay::Panel { panel, .. }) => panel.pick_previous(),
                _ => self.composer.pick_previous(),
            },
            Action::PickNext => match self.overlay.as_mut() {
                Some(Overlay::Panel { panel, .. }) => panel.pick_next(),
                _ => self.composer.pick_next(),
            },
            // A panel takes the page keys, and so does a question whose message runs past its
            // rows, since what is out of view there is what the answer is given to. A question
            // that shows all of its message leaves them to the transcript.
            Action::ScrollUp => match self.overlay.as_mut() {
                Some(Overlay::Panel { panel, .. }) => {
                    panel.page_previous(self.viewport.page().unsigned_abs());
                }
                Some(Overlay::Elicitation(elicitation)) if elicitation.scroll.is_scrollable() => {
                    elicitation
                        .scroll
                        .page_up(self.viewport.page().unsigned_abs());
                }
                _ => self.viewport.scroll_by(-self.viewport.page()),
            },
            Action::ScrollDown => match self.overlay.as_mut() {
                Some(Overlay::Panel { panel, .. }) => {
                    panel.page_next(self.viewport.page().unsigned_abs());
                }
                Some(Overlay::Elicitation(elicitation)) if elicitation.scroll.is_scrollable() => {
                    elicitation
                        .scroll
                        .page_down(self.viewport.page().unsigned_abs());
                }
                _ => self.viewport.scroll_by(self.viewport.page()),
            },
            Action::ScrollTop => match self.overlay.as_mut() {
                Some(Overlay::Panel { panel, .. }) => panel.pick_first(),
                Some(Overlay::Elicitation(elicitation)) if elicitation.scroll.is_scrollable() => {
                    elicitation.scroll.scroll_to_top();
                }
                _ => self.viewport.scroll_to_top(),
            },
            Action::ScrollBottom => match self.overlay.as_mut() {
                Some(Overlay::Panel { panel, .. }) => panel.pick_last(),
                Some(Overlay::Elicitation(elicitation)) if elicitation.scroll.is_scrollable() => {
                    elicitation.scroll.scroll_to_end();
                }
                _ => self.back_to_bottom(),
            },
            Action::CursorPrevious => {
                let next = self
                    .viewport
                    .cursor_before(&self.launch.transcript, self.viewport.cursor());
                if next.is_some() {
                    self.viewport.set_cursor(next);
                }
            }
            Action::CursorNext => {
                if let Some(current) = self.viewport.cursor() {
                    let next = self.viewport.cursor_after(&self.launch.transcript, current);
                    self.viewport.set_cursor(next);
                }
            }
            Action::ToggleItem => {
                if let Some(stop) = self.viewport.cursor() {
                    match self.viewport.run_under_cursor() {
                        Some(run) => self.viewport.toggle_run(run),
                        None => {
                            if let Some(id) = self.viewport.id_at(stop.index)
                                && self.launch.transcript.toggle_item(id)
                            {
                                self.viewport.keep_in_place(stop.index);
                            }
                        }
                    }
                }
            }
            Action::ToggleThinking => {
                let shown = !self.launch.transcript.thinking_shown();
                self.launch.transcript.set_thinking_shown(shown);
            }
            Action::ToggleTools => {
                let expanded = !self.launch.transcript.tools_expanded();
                self.launch.transcript.set_tools_expanded(expanded);
                self.viewport.forget_run_choices();
            }
            Action::CycleSendClass => {
                self.launch.send_class = match self.launch.send_class {
                    InboxClass::Steer => InboxClass::Followup,
                    InboxClass::Followup => InboxClass::Interrupt,
                    InboxClass::Interrupt => InboxClass::Steer,
                };
                // The composer's placeholder says what the new class does.
            }
            Action::Redraw => {
                // Not ratatui's own `clear`: it first asks the terminal where the cursor is and
                // waits for the answer, and a terminal that gives none (a harness, some links)
                // leaves the screen stuck until the next key. The terminal is cleared outright
                // and a blank frame drawn, so the next frame rewrites every cell.
                use ratatui::backend::Backend as _;
                let cleared = terminal
                    .backend_mut()
                    .clear_region(ratatui::backend::ClearType::All)
                    .and_then(|()| terminal.draw(|_| {}).map(|_| ()));
                if let Err(error) = cleared {
                    tracing::debug!("failed to clear the screen: {error}");
                }
            }
            Action::Sessions(action) => self.act_on_sessions(action),
            Action::Edit => match focus {
                Focus::Panel => self.edit_panel(key).await,
                Focus::Question => self.edit_question(key),
                Focus::Search => self.composer.edit_search(key),
                Focus::Completion | Focus::Composer => {
                    self.viewport.set_cursor(None);
                    self.composer.edit(key);
                    self.suggest();
                }
                Focus::SessionsFilter | Focus::SessionsTitle => {
                    if let Some(Overlay::Sessions(sessions)) = self.overlay.as_mut() {
                        sessions.type_key(key);
                    }
                }
                // A key the sessions screen gives no meaning to does nothing there.
                Focus::Sessions | Focus::SessionsQuestion => {}
            },
        }
    }

    fn cycle_permission(&mut self) {
        let current = self.asked_level.unwrap_or_else(|| {
            self.live()
                .settings
                .map_or(self.record.settings.level, |settings| settings.level)
        });
        let levels = self.held.runtime().installation().levels();
        let level = meka_base::permission::SharedPermission::new(current, levels.enabled).cycle();
        tracing::debug!("permission cycled to {level}");
        self.asked_level = Some(level);
        // On the row, not just in this process: a scheduled gate is re-checked at fire time
        // against the row, so a `meka serve` sharing the data directory would keep firing a gate
        // the user has just withdrawn here.
        self.change(SettingChange::Level(level), None);
        // Re-said at the moment the user enters the read level, so a misconfigured sandbox
        // surfaces now instead of at the first `shell_execute` failure.
        if level == meka_base::permission::Permission::Read {
            meka_base::sandbox::warn_if_sandbox_issues(
                &self.launch.sandbox_state,
                meka_base::sandbox::WarnContext::ReadModeEntry,
            );
        }
    }

    /// Esc or Ctrl+C while something runs: climb the ladder a turn climbs, so the second press
    /// stops the background tasks and the third leaves. Ctrl+C when idle clears a composer with
    /// text in it.
    fn interrupt(&mut self) {
        // A running command is the first thing a stop reaches; the ladder is the turn's.
        if let Some(mut run) = self.shell.take() {
            run.kill();
            return;
        }
        if !self.is_busy() && !self.composer.is_empty() && self.overlay.is_none() {
            self.composer.clear();
            return;
        }
        self.press(false);
    }

    /// A press, from a key or a signal: the stop is sent now, and the ladder climbed on what it
    /// found once it is answered; at once, with the press still waiting, when that one's stop has
    /// not been answered yet.
    fn press(&mut self, signaled: bool) {
        let climbed = self.held.press();
        if climbed.is_empty() {
            self.presses.push_back(signaled);
            return;
        }
        let waiting = (climbed.len() > 1).then(|| self.presses.pop_front().unwrap_or(false));
        for (rung, signaled) in climbed
            .into_iter()
            .zip(waiting.into_iter().chain([signaled]))
        {
            self.climb_to(rung, None, signaled);
        }
    }

    /// Climb the ladder on what a press's stop found, unless the press was counted already.
    fn climb(&mut self, found: Option<Uuid>) {
        if let Some(rung) = self.held.stopped(found) {
            let signaled = self.presses.pop_front().unwrap_or(false);
            self.climb_to(rung, found, signaled);
        }
    }

    /// Go on from the rung a press climbed to, on the turn its stop `found`, if any.
    fn climb_to(&mut self, rung: Escalation, found: Option<Uuid>, signaled: bool) {
        match rung {
            // A key's stop withdraws the questions, which a turn's stop does not all reach.
            Escalation::CancelTurn if !signaled => {
                self.withdraw_questions(found);
                // Nothing ran, so the press stopped nothing; what the next ones do is said.
                if found.is_none() && !self.is_busy() {
                    self.show_hint("Ctrl+C again stops background tasks, a third leaves");
                }
            }
            Escalation::CancelTurn | Escalation::CancelBackgroundTasks => {}
            // The holder has bounded the way out from this press: a removal is not waited for.
            Escalation::Leave => {
                if signaled {
                    self.push(Item::note("Interrupted"));
                }
                self.leave_now();
            }
        }
    }

    /// A way out a person takes that interrupts nothing: Ctrl+D, `/exit`, the word typed. A
    /// removal under way is waited for, since the process leaving cuts it short where it stands
    /// and nothing says which sessions stayed: the first ask says so, and the screen leaves when
    /// the removal is answered ([`Self::sessions_removed`]); a second ask leaves at once.
    fn leave(&mut self) {
        if self.removing.is_empty() || self.waiting_to_leave.is_some() {
            self.leave_now();
            return;
        }
        let waiting = format!(
            "Removing {} before leaving; ask again to leave now",
            meka_base::text::counted(self.removing.len() as u64, "session", "sessions")
        );
        if !self.say_over_overlay(&waiting) {
            self.show_hint(waiting.clone());
        }
        self.waiting_to_leave = Some(waiting);
    }

    /// Where every way out ends. A `!command` still running is killed: nothing shows it once the
    /// screen is gone, and the process is about to exit. A turn still running is stopped by the
    /// way out.
    fn leave_now(&mut self) {
        if let Some(mut run) = self.shell.take() {
            run.kill();
        }
        self.leaving = true;
    }

    /// A hangup or a termination, or the terminal found gone, noticed by a read or a write that
    /// failed rather than by the signal the screen listens for: macOS reports a closed pty to the
    /// write first, and a terminal held through another process sends no signal at all. Every way
    /// of noticing ends the same way, as the signal does: the process begins leaving before the
    /// turn is stopped, so the inbox items a stopped turn was opened on wait for the next start.
    fn hang_up(&mut self) {
        self.held.hear(Interruption::Signal);
        self.leave_now();
    }

    /// Enter on the composer.
    async fn submit(&mut self) {
        // An image pasted a moment ago goes with the prompt it was pasted for, so the prompt
        // waits for it, kept in the composer.
        if self.composer.is_reading() {
            self.show_hint(IMAGE_READING_HINT);
            return;
        }
        let text = self.composer.text();
        let trimmed = text.trim().to_string();
        if trimmed.is_empty() && !self.composer.has_attachments() {
            return;
        }
        // A shell command is what the shell mode shows, never a `!` pasted or typed after a space;
        // a line opening with a space is words, whatever follows it.
        let shell_mode = self.composer.is_shell_mode();
        let literal = !shell_mode && text.starts_with(char::is_whitespace);
        // The shell mode with nothing typed yet: Enter runs nothing and leaves the mode on.
        if shell_mode && trimmed == "!" {
            return;
        }
        // Leaving and a shell command take no image: the one leaves, and the other runs with the
        // images left for the next prompt.
        let leaves = !shell_mode
            && !literal
            && (trimmed.eq_ignore_ascii_case("exit") || trimmed.eq_ignore_ascii_case("quit"));
        let shell = shell_mode
            .then(|| trimmed.strip_prefix('!').map(str::to_string))
            .flatten();
        let command_line = !shell_mode && super::commands::opens_command(&text);
        // An image rides on a prompt that opens a turn; the inbox a busy turn reads carries
        // words alone.
        if self.is_busy() && self.composer.has_attachments() && !leaves && shell.is_none() {
            self.reply(super::held::an_image_waits(self.own_wait().as_deref()));
            return;
        }
        // Asked ahead of taking anything, so a command that takes no image leaves the line and the
        // image where they were.
        let routed = if self.composer.has_attachments() && command_line {
            let images: Vec<meka_base::image::ImageSource> = self
                .composer
                .attachments()
                .iter()
                .map(|attachment| attachment.source.clone())
                .collect();
            match super::commands::with_images(&trimmed, images) {
                super::commands::WithImages::TakesNone => {
                    self.reply(
                        "An image goes with a prompt, a skill or an MCP prompt; send this command \
                         without it",
                    );
                    return;
                }
                super::commands::WithImages::Unknown => {
                    self.reply(unknown_command_message(&trimmed));
                    return;
                }
                super::commands::WithImages::Invocation(command) => Some(command),
            }
        } else {
            None
        };
        let attachments = self.composer.take_attachments();
        if !trimmed.is_empty() {
            // Words that would read, recalled bare, as the shell mode, a command or the exit are
            // recalled behind the space that keeps them words.
            let words = !leaves && shell.is_none() && !command_line;
            let reads_as_more = trimmed.starts_with(['!', '/'])
                || trimmed.eq_ignore_ascii_case("exit")
                || trimmed.eq_ignore_ascii_case("quit");
            if words && reads_as_more {
                self.composer.remember(&format!(" {trimmed}"));
            } else {
                self.composer.remember(&trimmed);
            }
        }
        self.composer.clear();
        self.back_to_bottom();
        // Not echoed here, as no command line is: the appended message says it.
        if let Some(command) = routed {
            self.sent = Some(Sent::new(text, attachments, Vec::new()));
            self.ask_command(command, trimmed);
            return;
        }
        if leaves {
            self.leave();
            return;
        }
        if let Some(command) = shell {
            self.composer.give_back(attachments);
            if !command.trim().is_empty() {
                self.run_shell(&command);
            }
            return;
        }
        if !attachments.is_empty() {
            let mut rows = Vec::new();
            if !trimmed.is_empty() {
                rows.push(self.launch.transcript.push(Item::Prompt {
                    text: trimmed.clone(),
                    class: None,
                    inbox_id: None,
                    delivered: true,
                    ran_under: super::model::RanUnder::Pending,
                }));
            }
            for attachment in &attachments {
                rows.push(
                    self.launch
                        .transcript
                        .push(Item::Image(attachment.picture.clone())),
                );
            }
            self.dirty = true;
            let parts = if trimmed.is_empty() {
                Vec::new()
            } else {
                vec![meka_base::conversation::ContentBlock::Text {
                    text: trimmed,
                    provider_fields: None,
                }]
            };
            let images = attachments
                .iter()
                .map(|attachment| attachment.source.clone())
                .collect();
            match TurnInput::sent(parts, images) {
                Ok(input) => {
                    self.sent = Some(Sent::new(text, attachments, rows));
                    self.start(Typed::Images(input));
                }
                Err(empty) => self.push(Item::Error(empty.to_string())),
            }
            return;
        }

        if command_line {
            self.run_command_line(trimmed).await;
            return;
        }
        if self.is_busy() {
            self.send_while_busy(trimmed);
            return;
        }
        self.start(Typed::Words(trimmed));
    }

    /// Give what a start took from the composer back to it, the start refused or never asked,
    /// and take away the rows drawn for it: the refusal says to send it again. Words typed since
    /// stay, what was sent being in recall.
    fn give_back_sent(&mut self) {
        let Some(sent) = self.sent.take() else {
            return;
        };
        for row in sent.rows {
            self.launch.transcript.remove_item(row);
        }
        self.composer.give_back(sent.attachments);
        if self.composer.text().is_empty() {
            self.composer.set_text(&sent.text);
        }
        self.dirty = true;
    }

    /// Open a turn on what the person typed: words are drawn as the prompt they are before the
    /// start is asked, and the turn's opening row takes them once it lands.
    fn start(&mut self, typed: Typed) {
        self.waiting_on = None;
        if let Typed::Words(words) = &typed {
            let row = self.launch.transcript.push(Item::Prompt {
                text: words.clone(),
                class: None,
                inbox_id: None,
                delivered: true,
                ran_under: super::model::RanUnder::Pending,
            });
            self.typed = Some((row, words.clone()));
            self.dirty = true;
        }
        self.held.start(typed);
        self.waits.asked();
        self.mark_busy();
    }

    /// Ask the holder for what a command typed as `line` does: a change of session and an
    /// invocation are the holder's own to run, and the rest is answered off the screen's task, its
    /// answer posted and then its `Done`.
    fn ask_command(&mut self, command: SlashCommand, line: String) {
        self.waiting_on = Some(Request::Command(&line).named());
        let runtime = self.held.runtime().clone();
        match command {
            SlashCommand::Fork => self.switch(SwitchTo::Fork),
            SlashCommand::SkillInvoke {
                name,
                extra,
                images,
            } => self.invoke(
                line,
                super::commands::render_skill(runtime, name, extra, images),
            ),
            SlashCommand::McpPrompt {
                server,
                prompt,
                args,
                images,
            } => self.invoke(
                line,
                super::commands::render_mcp_prompt(runtime, server, prompt, args, images),
            ),
            command => {
                let asking = super::commands::Asking {
                    runtime,
                    session: self.held.session().clone(),
                    sender: self.launch.sender.clone(),
                    launch_cwd: self.launch.launch_cwd.clone(),
                    directory: self.directory(),
                };
                self.held.answer(super::commands::answer(command, asking));
                self.waits.asked();
                self.mark_busy();
            }
        }
    }

    /// Move to the session the sessions screen asks for, a stored one or a new one in place of
    /// the one the screen is on, refused while the screen is busy as a command that changes the
    /// session is.
    fn move_to(&mut self, to: SwitchTo) {
        let request = to.request();
        match self.refusal_while_busy(request, self.is_busy()) {
            Some(refusal) => self.reply(refusal),
            None => {
                self.waiting_on = Some(request.named());
                self.switch(to);
            }
        }
    }

    /// Move to another session: words said until the switch ends wait for the session it ends on.
    fn switch(&mut self, to: SwitchTo) {
        self.switching = Some(to);
        self.holding = Some(Vec::new());
        // What opening the session says may be drawn before the switch.
        self.launch.transcript.expect_switch();
        self.held.switch(to);
        self.waits.asked();
        self.mark_busy();
    }

    /// Open a turn on an invocation once `render` has rendered it: words said until then wait
    /// behind it.
    fn invoke(
        &mut self,
        line: String,
        render: impl std::future::Future<Output = std::result::Result<TurnInput, Option<String>>>
        + Send
        + 'static,
    ) {
        self.holding = Some(Vec::new());
        self.held.invoke(line, render);
        self.waits.asked();
        self.mark_busy();
    }

    /// A slash command line, typed or picked. Not echoed as a prompt: a command is not something
    /// said to the agent, and what it shows or does is its own record. The door every command line
    /// passes but an invocation typed with an image, which `submit` routes after the same busy
    /// check, so the rule for a busy screen is asked here ([`Self::refusal_now`]).
    async fn run_command_line(&mut self, line: String) {
        let Some(command) = parse_slash_command(&line) else {
            self.reply(unknown_command_message(&line));
            return;
        };
        match (self.refusal_now(&command, &line), command.answered_by()) {
            (Some(refusal), _) => self.reply(refusal),
            (None, Answerer::Screen) => self.answer_locally(command).await,
            (None, Answerer::Host) => self.ask_command(command, line),
        }
    }

    /// Why `line` is refused as it is typed, if it is. A command the holder answers: while the
    /// screen waits on something of its own the command would cross, and a change of session or
    /// an invocation while a turn runs as well, since the holder refuses either only once it has
    /// looked (a switch at the session's state, an invocation at its start once rendered) and the
    /// words typed meanwhile would wait for it rather than reach the turn. A command the screen
    /// answers: never, but `/session` while the screen moves, since the sessions screen takes no
    /// key until it has.
    fn refusal_now(&self, command: &SlashCommand, line: &str) -> Option<String> {
        let busy = match command {
            SlashCommand::Fork
            | SlashCommand::SkillInvoke { .. }
            | SlashCommand::McpPrompt { .. } => self.is_busy(),
            SlashCommand::Session => self.switching.is_some(),
            command => command.answered_by() == Answerer::Host && self.waits_on_its_own(),
        };
        self.refusal_while_busy(Request::Command(line), busy)
    }

    /// The refusal of `request` when the screen is `busy` in the way that refuses it: while what
    /// the screen waits on of its own is under way, or else while a turn runs.
    fn refusal_while_busy(&self, request: Request<'_>, busy: bool) -> Option<String> {
        busy.then(|| match self.own_wait() {
            Some(waited_on) => request.refusal_while(&waited_on),
            None => request.busy_refusal(),
        })
    }

    /// What the screen waits on of its own while no turn runs, as a refusal calls it: what it
    /// asked last, or the transcript it reads again; none while a turn runs or starts.
    fn own_wait(&self) -> Option<String> {
        if self.waits.ours.is_some() || self.waits.flight.is_some() {
            return None;
        }
        if self.waits.is_owed() {
            return self.waiting_on.clone();
        }
        self.reading
            .as_ref()
            .is_some_and(|reading| reading.kind != WholeRead::Opening)
            .then(|| "a reload of the transcript".to_string())
    }

    /// Enter while a turn runs: the words are left for the session, of the class the screen sends,
    /// where the turn reads them, and drawn from the item the inbox answers with. During a switch
    /// or a render nothing runs to steer, and the inbox the words would go to may be the session's
    /// being let go, so the holder holds them, and they wait here as followups, for what it ends
    /// with.
    fn send_while_busy(&mut self, text: String) {
        if let Some(holding) = &mut self.holding {
            let row = self.launch.transcript.push(Item::Prompt {
                text: text.clone(),
                class: Some(InboxClass::Followup),
                inbox_id: None,
                delivered: false,
                ran_under: super::model::RanUnder::Pending,
            });
            holding.push((row, text.clone()));
            self.held.enqueue(InboxClass::Followup, text);
            self.dirty = true;
            return;
        }
        self.held.enqueue(self.launch.send_class, text);
    }

    /// A listing a CLI handler prints, as a panel titled with the command that asked for it. A
    /// failure is part of the body: it is what the command has to show.
    fn listing_panel(&mut self, printed: String, outcome: Result<(), impl std::fmt::Display>) {
        let mut body = printed;
        if body.len() > PANEL_TEXT_KEEP_BYTES {
            super::model::keep_tail(&mut body, PANEL_TEXT_KEEP_BYTES);
            body.insert_str(
                0,
                &format!(
                    "(cut to the last {})\n",
                    meka_base::text::format_size(PANEL_TEXT_KEEP_BYTES)
                ),
            );
        }
        if let Err(error) = outcome {
            if !body.is_empty() && !body.ends_with('\n') {
                body.push('\n');
            }
            body.push_str(&draw::screen_voice(&error.to_string()));
        }
        self.answer(body);
    }

    /// The commands the screen answers itself: what it holds the answer to, and the listings and
    /// cancels it awaits, which are reachable mid-turn because nothing waits on the turn for them.
    async fn answer_locally(&mut self, command: SlashCommand) {
        let session_id = self.held.session().id();
        match command {
            SlashCommand::Exit => self.leave(),
            SlashCommand::Log => self.open_log_panel(),
            SlashCommand::Help => self.open_panel(
                Panel::with_text(&super::commands::help_text()),
                PanelKind::Info,
            ),
            SlashCommand::Session => self.open_sessions().await,
            SlashCommand::Permission(None) => {
                let current = self
                    .live()
                    .settings
                    .map_or(self.record.settings.level, |settings| settings.level);
                let levels: Vec<meka_base::permission::Permission> = self
                    .held
                    .runtime()
                    .installation()
                    .levels()
                    .enabled
                    .iter()
                    .collect();
                let choices = levels
                    .iter()
                    .map(|level| Choice {
                        label: level.to_string(),
                        key: None,
                        description: None,
                    })
                    .collect();
                let picked = levels
                    .iter()
                    .position(|level| *level == current)
                    .unwrap_or(0);
                self.open_panel(
                    Panel::with_choices(Vec::new(), choices, picked),
                    PanelKind::Permission(levels),
                );
            }
            SlashCommand::Permission(Some(level)) => {
                match level.parse::<meka_base::permission::Permission>() {
                    Ok(permission) => self.set_permission(permission),
                    Err(error) => self.reply(error),
                }
            }
            SlashCommand::Approvals(argument) => match argument.as_deref().map(str::trim) {
                None | Some("") => {
                    let approvals = self
                        .live()
                        .settings
                        .map_or(self.record.settings.approvals, |settings| {
                            settings.approvals
                        });
                    let choices = ["on", "off"]
                        .into_iter()
                        .map(|label| Choice {
                            label: label.to_string(),
                            key: None,
                            description: None,
                        })
                        .collect();
                    self.open_panel(
                        Panel::with_choices(Vec::new(), choices, usize::from(!approvals)),
                        PanelKind::Approvals,
                    );
                }
                Some(word @ ("on" | "off")) => self.set_approvals(word == "on"),
                Some(other) => self.reply(format!(
                    "'{other}' is not a setting: `/approvals` takes on or off"
                )),
            },
            SlashCommand::Profile(None) => {
                let current = self.profile_name();
                let profiles = self.held.runtime().installation().profiles();
                let names: Vec<String> = profiles.profiles.keys().cloned().collect();
                let choices = profiles
                    .profiles
                    .iter()
                    .map(|(name, profile)| Choice {
                        label: name.clone(),
                        key: None,
                        description: Some(format!(
                            "{} on {}",
                            profile.model.as_deref().unwrap_or("-"),
                            profile.account
                        )),
                    })
                    .collect();
                let picked = names.iter().position(|name| *name == current).unwrap_or(0);
                self.open_panel(
                    Panel::with_choices(Vec::new(), choices, picked),
                    PanelKind::Profile(names),
                );
            }
            SlashCommand::Project(super::commands::ProjectVerb::Picker) => {
                let current = self
                    .live()
                    .settings
                    .map_or(self.record.settings.project.clone(), |settings| {
                        settings.project
                    });
                // The first row leaves the project: a row rather than a name, since no project is
                // named by nothing. Read now, so a project added since the screen opened is
                // offered.
                let mut names = vec![String::new()];
                match self.held.runtime().installation().projects().await {
                    Ok(projects) => names.extend(projects.into_iter().map(|project| project.name)),
                    Err(error) => {
                        self.reply(error.to_string());
                        return;
                    }
                }
                let choices = names
                    .iter()
                    .map(|name| Choice {
                        label: if name.is_empty() {
                            "No project".to_string()
                        } else {
                            name.clone()
                        },
                        key: None,
                        description: None,
                    })
                    .collect();
                let picked = current
                    .and_then(|current| names.iter().position(|name| *name == current))
                    .unwrap_or(0);
                self.open_panel(
                    Panel::with_choices(Vec::new(), choices, picked),
                    PanelKind::Project(names),
                );
            }
            // Pickers rather than listings: what each thing is, in a row, and the pick runs or
            // shows it, which is what a person who typed the command is there for. The columns a
            // terminal table carries (priority, age, tags, elapsed) are the show panel's.
            SlashCommand::SkillList => {
                let index = meka_base::skills::discover_skills_in_roots(&self.launch.skill_roots);
                if index.skills.is_empty() {
                    self.reply("No skills");
                } else {
                    let rows = index
                        .skills
                        .iter()
                        .map(|skill| {
                            (
                                skill.name.clone(),
                                description_of(&skill.description),
                                format!("/skill {}", skill.name),
                            )
                        })
                        .collect();
                    self.open_run_picker(rows);
                }
            }
            SlashCommand::MemoryList => {
                let filter = meka_runtime::doors::MemoryFilter {
                    view: self.memory_view(),
                    ..Default::default()
                };
                match self.held.runtime().memories().list(&filter).await {
                    Ok(memories) if memories.is_empty() => self.reply("No memories"),
                    Ok(memories) => {
                        let rows = memories
                            .iter()
                            .map(|memory| {
                                (
                                    memory.name.clone(),
                                    description_of(&memory.description),
                                    format!("/memory {}", memory.name),
                                )
                            })
                            .collect();
                        self.open_run_picker(rows);
                    }
                    Err(error) => self.reply(error.to_string()),
                }
            }
            SlashCommand::MemoryShow { name } => {
                let view = self.memory_view();
                match self.held.runtime().memories().show(&name, &view).await {
                    Ok(shown) => {
                        let mut body = meka_base::memory::render_for_model(
                            &shown.memory.body.unwrap_or_default(),
                        );
                        if !body.ends_with('\n') {
                            body.push('\n');
                        }
                        self.listing_panel(body, Ok::<(), String>(()));
                    }
                    Err(error) => self.listing_panel(String::new(), Err(error)),
                }
            }
            SlashCommand::ScheduleList => match session_id {
                Some(id) => match self.held.runtime().schedules().list(Some(id)).await {
                    Ok(schedules) if schedules.is_empty() => {
                        self.reply(meka_host::render::schedule::no_schedules());
                    }
                    Ok(schedules) => {
                        let shown = meka_base::text::unique_prefix_len(
                            schedules.iter().map(|listed| listed.schedule.id.as_str()),
                        );
                        let rows = schedules
                            .iter()
                            .map(|listed| {
                                let schedule = &listed.schedule;
                                let id =
                                    schedule.id.get(..shown).unwrap_or(&schedule.id).to_string();
                                // The one fact a row carries beyond what the schedule is: whether
                                // it can fire, since a schedule that cannot is the one to look at.
                                let held = match listed.withheld {
                                    meka_base::schedule::Withheld::Yes(_) => "  held",
                                    meka_base::schedule::Withheld::Undetermined => "  held?",
                                    meka_base::schedule::Withheld::No => "",
                                };
                                (
                                    id.clone(),
                                    Some(format!(
                                        "{}  {}{held}",
                                        schedule.timing.describe(),
                                        one_line(&schedule.prompt, 120)
                                    )),
                                    format!("/schedule show {id}"),
                                )
                            })
                            .collect();
                        self.open_run_picker(rows);
                    }
                    Err(error) => self.reply(error.to_string()),
                },
                None => self.reply("No active session yet"),
            },
            SlashCommand::ScheduleShow { id } => match session_id {
                Some(session) => match self
                    .held
                    .runtime()
                    .schedules()
                    .show(&id, Some(session))
                    .await
                {
                    Ok(listed) => self.listing_panel(
                        meka_host::render::schedule::show_lines(
                            &listed.schedule,
                            meka_host::render::schedule::withheld_words(
                                &listed.withheld,
                                listed.level,
                                true,
                            ),
                        ),
                        Ok::<(), String>(()),
                    ),
                    Err(error) => self.listing_panel(
                        String::new(),
                        Err(super::held::refusal(&error).unwrap_or_default()),
                    ),
                },
                None => self.reply("No active session yet"),
            },
            SlashCommand::ScheduleCancel { id } => match session_id {
                Some(session) => {
                    match self
                        .held
                        .runtime()
                        .schedules()
                        .cancel(&id, Some(session))
                        .await
                    {
                        Ok(canceled) => {
                            self.push(Item::note(meka_host::render::schedule::canceled(
                                &canceled.id,
                            )));
                        }
                        Err(error) => {
                            if let Some(sentence) = super::held::refusal(&error) {
                                self.reply(sentence);
                            }
                        }
                    }
                }
                None => self.reply("No active session yet"),
            },
            SlashCommand::TaskList => match session_id {
                Some(id) => match self
                    .held
                    .runtime()
                    .tasks()
                    .list(TaskFilter {
                        session: Some(id),
                        status: None,
                    })
                    .await
                {
                    Ok(tasks) if tasks.is_empty() => {
                        self.reply(meka_host::render::task::no_tasks());
                    }
                    Ok(tasks) => {
                        let shown = meka_base::text::unique_prefix_len(
                            tasks.iter().map(|task| task.id.as_str()),
                        );
                        let rows = tasks
                            .iter()
                            .map(|task| {
                                let id = task.id.get(..shown).unwrap_or(&task.id).to_string();
                                (
                                    id.clone(),
                                    Some(format!(
                                        "{}  {}  {}",
                                        task.status.name(),
                                        task.tool,
                                        one_line(&task.label, 120)
                                    )),
                                    format!("/task show {id}"),
                                )
                            })
                            .collect();
                        self.open_run_picker(rows);
                    }
                    Err(error) => self.reply(error.to_string()),
                },
                None => self.reply("No active session yet"),
            },
            // Answered here, awaited, so a build can be stopped while a turn runs, and a command
            // typed behind it is served behind it.
            SlashCommand::TaskCancel { id } => match session_id {
                Some(session) => self.cancel_tasks(session, id).await,
                None => self.reply("No active session yet"),
            },
            SlashCommand::TaskShow { id } => match session_id {
                Some(session) => match self
                    .held
                    .runtime()
                    .tasks()
                    .resolve(&id, Some(session))
                    .await
                {
                    Ok(task) => self.listing_panel(
                        meka_host::render::task::show_lines(&task, chrono::Utc::now()),
                        Ok::<(), String>(()),
                    ),
                    Err(error) => self.listing_panel(
                        String::new(),
                        Err(super::held::refusal(&error).unwrap_or_default()),
                    ),
                },
                None => self.reply("No active session yet"),
            },
            other => {
                debug_assert!(
                    other.answered_by() == Answerer::Screen,
                    "the holder answers this command"
                );
            }
        }
    }

    /// The tiers of memories the session held sees.
    fn memory_view(&self) -> meka_runtime::doors::MemoryView {
        let project = self
            .live()
            .settings
            .map_or(self.record.settings.project.clone(), |settings| {
                settings.project
            });
        meka_runtime::doors::MemoryView::for_session(project.as_deref())
    }

    /// `/task cancel <prefix>`, or every running task with none: each recorded canceled, then its
    /// run told to stop.
    async fn cancel_tasks(&mut self, session: Uuid, prefix: Option<String>) {
        let tasks = self.held.runtime().tasks();
        let Some(prefix) = prefix else {
            match tasks.cancel_every(session).await {
                Ok(0) => self.reply(meka_host::render::task::none_running()),
                Ok(canceled) => self.push(Item::note(meka_host::render::task::canceling(canceled))),
                Err(error) => self.reply(error.to_string()),
            }
            return;
        };
        let canceled = match tasks.resolve(&prefix, Some(session)).await {
            Ok(task) => tasks.cancel(&task.id).await,
            Err(error) => Err(error),
        };
        match canceled {
            Ok(meka_base::task::Canceled::Finished(task)) => {
                self.push(Item::note(meka_host::render::task::already_finished(&task)));
            }
            Ok(_) => self.push(Item::note(meka_host::render::task::canceling(1))),
            Err(error) => {
                if let Some(sentence) = super::held::refusal(&error) {
                    self.reply(sentence);
                }
            }
        }
    }

    /// `!command`: run it in the session's directory and show what it printed. Captured rather
    /// than given the terminal, so the output is part of the transcript and scrolls with it; a
    /// command that needs a terminal of its own belongs in a shell. It runs beside the screen,
    /// which keeps drawing and reading keys, and Esc or Ctrl+C kills it with everything it
    /// spawned.
    fn run_shell(&mut self, command: &str) {
        if self.shell.is_some() {
            self.reply("A command is still running; Esc stops it");
            return;
        }
        self.push(Item::Prompt {
            text: format!("!{command}"),
            class: None,
            inbox_id: None,
            delivered: true,
            ran_under: super::model::RanUnder::Shell,
        });
        let child = match spawn_shell_command(command, &self.directory()) {
            Ok(child) => child,
            Err(error) => {
                self.reply(format!("Failed to execute command: {error}"));
                return;
            }
        };
        let run = self.next_shell_run;
        self.next_shell_run += 1;
        let stop = tokio_util::sync::CancellationToken::new();
        self.shell = Some(ShellRun {
            id: run,
            started: Instant::now(),
            stop: stop.clone(),
            pid: child.id(),
            ended: false,
        });
        let sender = self.launch.sender.clone();
        tokio::spawn(async move {
            let output = wait_for_shell_command(child, stop).await;
            channel::send(&sender, UiEvent::ShellFinished { run, output });
        });
    }

    /// What a `!command` came to: its output on the transcript, and a row for how it ended when
    /// it did not succeed.
    fn finish_shell(&mut self, run: u64, output: Result<super::channel::ShellOutput, String>) {
        if self.shell.as_ref().is_some_and(|running| running.id == run) {
            if let Some(running) = self.shell.as_mut() {
                running.ended = true;
            }
            self.shell = None;
        }
        match output {
            Ok(output) => {
                let mut printed = String::from_utf8_lossy(&output.stdout).into_owned();
                let errors = String::from_utf8_lossy(&output.stderr);
                if !errors.trim().is_empty() {
                    if !printed.is_empty() && !printed.ends_with('\n') {
                        printed.push('\n');
                    }
                    printed.push_str(&errors);
                }
                let lines_cut = keep_last_lines(&mut printed, SHELL_OUTPUT_KEEP_LINES);
                if lines_cut || output.dropped_bytes > 0 {
                    let kept = if lines_cut {
                        format!("{SHELL_OUTPUT_KEEP_LINES} lines")
                    } else {
                        meka_base::text::format_size(SHELL_OUTPUT_KEEP_BYTES)
                    };
                    self.push(Item::note(format!("Output cut to its last {kept}")));
                }
                if !printed.trim().is_empty() {
                    self.push(Item::ShellOutput(printed));
                }
                match output.ended {
                    meka_base::process::Ended::Exited(status) => {
                        if !status.success()
                            && let Some(code) = status.code()
                        {
                            self.push(Item::note(format!("Command exited with status {code}")));
                        }
                    }
                    // A `!command` has no timeout and no budget: the stop is the one way the
                    // screen ends it.
                    meka_base::process::Ended::Stopped
                    | meka_base::process::Ended::TimedOut
                    | meka_base::process::Ended::OutputBound => self.push(Item::interrupted()),
                }
            }
            Err(error) => self.reply(format!("Failed to execute command: {error}")),
        }
    }

    /// The wheel over a composer with rows out of view. The scroll can carry the cursor off
    /// the line the completion list reads, so the list is asked for again.
    fn scroll_composer(&mut self, rows: isize) {
        if let Some((_, text)) = self.composer_drawn {
            self.composer.scroll_by(rows, text.area);
            self.suggest();
        }
    }

    fn handle_mouse(&mut self, mouse: MouseEvent) {
        // The sessions screen covers everything the pointer could be over. While the screen
        // moves it takes the pointer no more than a key: what the move says back is said of the
        // session under the cursor.
        if let Some(Overlay::Sessions(sessions)) = self.overlay.as_mut() {
            if self.switching.is_some() {
                return;
            }
            let wheel = isize::try_from(self.launch.wheel_rows).unwrap_or(isize::MAX);
            match mouse.kind {
                MouseEventKind::ScrollUp => sessions.wheel(-wheel),
                MouseEventKind::ScrollDown => sessions.wheel(wheel),
                MouseEventKind::Down(MouseButton::Left) => {
                    sessions.click(mouse.column, mouse.row);
                }
                _ => return,
            }
            self.dirty = true;
            return;
        }
        let over_overlay = self
            .overlay_area
            .is_some_and(|area| mouse.row >= area.y && mouse.row < area.y + area.height);
        // Every mouse event says where the pointer is; the item under it lights up, and only a
        // change of item is worth a frame, since motion arrives many times a second.
        let area = self.transcript_area;
        let over_transcript = (mouse.row >= area.y && mouse.row < area.y + area.height)
            .then(|| usize::from(mouse.row - area.y));
        if self.viewport.set_hover_row(over_transcript) {
            self.dirty = true;
        }
        let on_sticky = over_transcript == Some(0) && self.viewport.sticky_prompt().is_some();
        if on_sticky != self.sticky_hovered {
            self.sticky_hovered = on_sticky;
            self.dirty = true;
        }
        let on_pill = view::is_on_pill(self.pill, mouse.column, mouse.row);
        let was_on_pill = self
            .pointer
            .is_some_and(|((column, row), _)| view::is_on_pill(self.pill, column, row));
        if on_pill != was_on_pill {
            self.dirty = true;
        }
        self.pointer = Some(((mouse.column, mouse.row), Instant::now()));
        if matches!(mouse.kind, MouseEventKind::Moved) {
            return;
        }
        self.dirty = true;
        let wheel = isize::try_from(self.launch.wheel_rows).unwrap_or(isize::MAX);
        // A composer with every row in view has nothing to scroll, and the wheel over it is the
        // transcript's, as it is everywhere else.
        let over_scrolling_composer = self.composer_drawn.is_some_and(|(block, text)| {
            (text.above > 0 || text.below > 0)
                && block.contains(Position::new(mouse.column, mouse.row))
        });
        match mouse.kind {
            MouseEventKind::ScrollUp => match self.overlay.as_mut() {
                Some(Overlay::Panel { panel, .. }) if over_overlay => panel.scroll_by(-wheel),
                Some(Overlay::Elicitation(elicitation))
                    if over_overlay && elicitation.scroll.is_scrollable() =>
                {
                    elicitation.scroll.scroll_by(-wheel);
                }
                _ if over_scrolling_composer => self.scroll_composer(-wheel),
                _ => self.viewport.scroll_by(-wheel),
            },
            MouseEventKind::ScrollDown => match self.overlay.as_mut() {
                Some(Overlay::Panel { panel, .. }) if over_overlay => panel.scroll_by(wheel),
                Some(Overlay::Elicitation(elicitation))
                    if over_overlay && elicitation.scroll.is_scrollable() =>
                {
                    elicitation.scroll.scroll_by(wheel);
                }
                _ if over_scrolling_composer => self.scroll_composer(wheel),
                _ => self.viewport.scroll_by(wheel),
            },
            // A press starts a selection; whether it was a click is known at the release.
            MouseEventKind::Down(MouseButton::Left) => {
                if on_pill {
                    self.back_to_bottom();
                    return;
                }
                // The bar at the top: a click brings its prompt to the row under it, and the
                // prompt before takes the bar, so clicking on walks back prompt by prompt.
                if on_sticky && let Some((_, start)) = self.viewport.sticky_prompt() {
                    self.viewport.scroll_to(start.saturating_sub(1));
                    self.selection = None;
                    return;
                }
                // Anywhere in the composer's block: its padding and its gutter are the text's
                // margin, and a press there means the nearest cell of the text.
                if let Some((block, DrawnText { area: text, .. })) = self.composer_drawn
                    && block.contains(Position::new(mouse.column, mouse.row))
                {
                    let last_row = (text.y + text.height).saturating_sub(1).max(text.y);
                    self.selection = None;
                    self.viewport.set_cursor(None);
                    self.composer.place_cursor(
                        mouse.row.clamp(text.y, last_row) - text.y,
                        mouse.column.saturating_sub(text.x),
                    );
                    self.suggest();
                    return;
                }
                self.selection = over_transcript.map(|_| Selection {
                    anchor: (mouse.column, mouse.row),
                    head: (mouse.column, mouse.row),
                    dragged: false,
                });
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if let Some(selection) = self.selection.as_mut() {
                    let last_row = (area.y + area.height).saturating_sub(1).max(area.y);
                    selection.head = (mouse.column, mouse.row.clamp(area.y, last_row));
                    selection.dragged = true;
                }
            }
            // Released after a drag: the selection is copied and stays lit until the next key
            // or press. Released where it was pressed: the click toggles the item under it.
            MouseEventKind::Up(MouseButton::Left) => {
                let Some(selection) = self.selection else {
                    return;
                };
                if selection.dragged {
                    let text = self.selected_text(selection);
                    let rows = text.lines().count();
                    if rows > 0 {
                        copy_to_clipboard(&text);
                        self.show_hint(format!(
                            "Copied {rows} row{}",
                            if rows == 1 { "" } else { "s" }
                        ));
                    }
                } else {
                    self.selection = None;
                    if let Some(row) = over_transcript {
                        if let Some(run) = self.viewport.run_at_row(row) {
                            self.viewport.toggle_run(run);
                        } else if let Some(index) = self.viewport.item_at_row(row)
                            && let Some(id) = self.viewport.id_at(index)
                            && self.launch.transcript.toggle_item(id)
                        {
                            self.viewport.keep_in_place(index);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    /// The text under a selection, from the cells of the last frame, each row cut as the
    /// viewport says it copies: see [`text_between`].
    fn selected_text(&self, selection: Selection) -> String {
        let area = self.transcript_area;
        let (from, to) = selection.ordered();
        let column_of = |column: u16| usize::from(column.saturating_sub(area.x));
        let rows: Vec<(Vec<String>, draw::RowCopy)> = (from.1..=to.1)
            .filter(|&y| y >= area.y && y < area.y + area.height)
            .map(|y| {
                // The cells a wide character covers past its first hold a space the terminal
                // never shows, which a copy leaves out; each still counts as a column.
                let mut covered = 0;
                let cells = (area.x..area.x + area.width)
                    .map(|x| {
                        if covered > 0 {
                            covered -= 1;
                            return String::new();
                        }
                        let Some(cell) = self.drawn.cell((x, y)) else {
                            return String::new();
                        };
                        // Measured as the frame laid the symbol out, which is how many cells it
                        // took.
                        use ratatui::buffer::CellWidth as _;
                        covered = usize::from(cell.cell_width()).saturating_sub(1);
                        cell.symbol().to_string()
                    })
                    .collect();
                (cells, self.viewport.row_copy(usize::from(y - area.y)))
            })
            .collect();
        text_between(&rows, column_of(from.0), column_of(to.0))
    }

    /// Keep the frame just drawn, for the selection that may follow.
    fn remember_drawn(&mut self, buffer: &ratatui::buffer::Buffer) {
        self.drawn = buffer.clone();
    }

    /// Light the selection on the frame: the cells between its ends, reversed.
    fn light_selection(&self, frame: &mut Frame<'_>) {
        let Some(selection) = self.selection.filter(|selection| selection.dragged) else {
            return;
        };
        let area = self.transcript_area;
        let (from, to) = selection.ordered();
        let right = (area.x + area.width).saturating_sub(1);
        for y in from.1..=to.1 {
            if y < area.y || y >= area.y + area.height {
                continue;
            }
            let first = if y == from.1 {
                from.0.max(area.x)
            } else {
                area.x
            };
            let last = if y == to.1 { to.0.min(right) } else { right };
            for x in first..=last {
                if let Some(cell) = frame.buffer_mut().cell_mut((x, y)) {
                    view::light_selected(cell);
                }
            }
        }
    }

    /// Take what was logged since the last frame: a row for what the user's filter shows, and
    /// a place in the ring for everything, which is what `/log` reads.
    fn drain_logs(&mut self) {
        while let Some(line) = self.launch.logs.try_recv() {
            if line.shown {
                self.push(log_item(line.clone()));
            }
            if self.log_ring.len() == LOG_RING_LINES {
                self.log_ring.pop_front();
            }
            self.log_ring.push_back(line);
        }
    }

    /// Ctrl+V: the image on the clipboard, attached to the next prompt. Read from the process's
    /// own clipboard, since a terminal pastes text alone; over SSH, or without a display, there
    /// is none to read and the reply says so.
    fn attach_clipboard_image(&mut self) {
        self.attach_image(ImageOrigin::Clipboard, "clipboard".to_string());
    }

    /// Attach the image `origin` holds to the next prompt, through the same door the HTTP API's
    /// images take, so the limits and the format rules are one set.
    ///
    /// Read off the screen's thread, the bytes as much as the decode, since a large image takes
    /// longer than a frame to read, to encode and to draw; its chip, `label` until the read says
    /// better, holds its place, marked as being read, until the read answers.
    fn attach_image(&mut self, origin: ImageOrigin, label: String) {
        // As the session's own profile is fit to, whatever fallback serves in its place.
        if let Err(refusal) = self.record.refuse_images(1) {
            self.reply(refusal.to_string());
            return;
        }
        let sender = self.launch.sender.clone();
        self.next_attachment += 1;
        let id = self.next_attachment;
        self.composer.attach_reading(id, label.clone());
        self.dirty = true;
        tokio::spawn(async move {
            let read = tokio::task::spawn_blocking(move || {
                let (bytes, label) = match origin {
                    ImageOrigin::File(path) => match std::fs::read(&path) {
                        Ok(bytes) => (bytes, label),
                        Err(error) => {
                            return Err(format!("Cannot read '{}': {error}", path.display()));
                        }
                    },
                    ImageOrigin::Clipboard => match clipboard_image() {
                        Ok(Some((label, bytes))) => (bytes, label),
                        Ok(None) => return Err("No image on the clipboard".to_string()),
                        Err(error) => return Err(format!("Cannot read the clipboard: {error}")),
                    },
                };
                meka_base::image::prepare_image_source(
                    meka_base::image::classify_bytes(&bytes),
                    &bytes,
                )
                .map(|source| super::input::Attachment {
                    source,
                    label,
                    picture: draw::Picture::from_bytes(&bytes),
                })
                .map_err(|error| format!("Cannot attach the image: {error}"))
            })
            .await;
            // Answered whatever happened to the read, since its chip stands until it is.
            let attached = read.unwrap_or_else(|error| {
                tracing::warn!("failed to read an attached image: {error}");
                Err("Failed to read the image".to_string())
            });
            channel::send(&sender, UiEvent::Attached { id, attached });
        });
    }

    /// A paste. A single path to an image file attaches the file, which is how a drag from a
    /// file manager arrives; anything else is text for the composer.
    fn paste(&mut self, text: String) {
        // A terminal pastes a line break as the carriage return Enter sends, inside a bracketed
        // paste as much as outside one; the composer's lines end in `\n`.
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        // A form's field takes the paste as one line, and so does the sessions screen's while one
        // is being typed; a panel has nowhere to put one.
        match self.overlay.as_mut() {
            Some(Overlay::Elicitation(elicitation)) => {
                super::input::paste_line(&mut elicitation.answer, &text);
                self.dirty = true;
                return;
            }
            Some(Overlay::Sessions(sessions)) => {
                sessions.paste(&text);
                self.dirty = true;
                return;
            }
            Some(Overlay::Panel { .. }) => return,
            None => {}
        }
        self.dirty = true;
        if let Some(path) = pasted_image_path(&text) {
            let label = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string());
            self.attach_image(ImageOrigin::File(path), label);
            return;
        }
        self.composer.insert(&text);
        self.suggest();
    }

    /// `/log`: the lines kept, newest last, each with its time, level and target.
    fn open_log_panel(&mut self) {
        if self.log_ring.is_empty() {
            self.reply("No log lines yet");
            return;
        }
        let body: String = self
            .log_ring
            .iter()
            .map(|line| {
                // Two spaces after the level, a listing's gap between columns, so a long line of
                // any level wraps under its target.
                format!(
                    "{} {:<5}  {}: {}\n",
                    meka_base::text::format_timestamp(line.at, meka_base::text::Precision::Seconds),
                    line.level,
                    line.target,
                    line.message
                )
            })
            .collect();
        self.open_panel(Panel::with_text(&body).scrolled_to_end(), PanelKind::Info);
    }

    fn expire_hint(&mut self) {
        if let Some((_, since)) = &self.hint
            && since.elapsed() > HINT_LIFETIME
        {
            self.hint = None;
            self.dirty = true;
        }
    }

    /// Take the pointer as gone from the screen: what it lit goes dark until the terminal reports
    /// it again.
    fn forget_pointer(&mut self) {
        if self.pointer.take().is_none() {
            return;
        }
        self.viewport.set_hover_row(None);
        self.sticky_hovered = false;
        self.dirty = true;
    }

    /// Forget a pointer the terminal has not reported for [`POINTER_REST`].
    fn rest_pointer(&mut self) {
        if let Some((_, reported)) = &self.pointer
            && reported.elapsed() > POINTER_REST
        {
            self.forget_pointer();
        }
    }

    /// The working row's word and how long the work has run, while something runs: the turn's
    /// activity, stilled to a wait while a question is open, or the `!command`.
    fn working_row(&self) -> Option<(view::Activity, Duration)> {
        let since = self.working_since()?;
        let activity = if !self.is_busy() {
            view::Activity::Shell
        } else if self.overlay_is_question() {
            view::Activity::Waiting
        } else if self.compacting && self.activity == view::Activity::Working {
            view::Activity::Compacting
        } else {
            self.activity
        };
        Some((activity, since.elapsed()))
    }

    /// A new second of work, or a new frame of the spinner, is a reason to draw the working row.
    fn tick_working(&mut self) {
        if let Some((activity, elapsed)) = self.working_row() {
            let spinner = if activity.is_waiting() {
                self.shown_working.1
            } else {
                view::spinner_frame(elapsed)
            };
            let shown = (elapsed.as_secs(), spinner);
            if shown != self.shown_working {
                self.shown_working = shown;
                self.dirty = true;
            }
        }
    }

    fn draw(&mut self, frame: &mut Frame<'_>) {
        self.composer_drawn = None;
        let area = frame.area();
        self.frame_width = area.width;
        if area.height < 4 || area.width < 4 {
            return;
        }
        if let Some(Overlay::Sessions(sessions)) = self.overlay.as_mut() {
            sessions.draw(frame, area, chrono::Utc::now(), &self.removing);
            self.pill = None;
            self.refresh_wide_symbols(frame);
            return;
        }
        let status_height = 1;
        // A blank row between the transcript and what sits under it, always, so neither the field
        // nor the working row sits flush against the last line of the answer; the back-to-bottom
        // pill lives on the blank row, and the working row has one of its own under it while the
        // agent works.
        let working = self.working_row();
        // On a screen too short for everything, the composer's padding gives way first, then the
        // working row's own row, which moves onto the blank one, then the blank row with the
        // working row and the pill on it, so a row of transcript, the composer's text with its
        // chips and the status row stay; what still does not fit is the composer's to lose.
        let least_composer = 1 + self.composer.attachment_rows();
        let fits = |gap: u16, padding: u16| {
            1 + gap + least_composer + 2 * padding + status_height <= area.height
        };
        let gap = 1 + u16::from(working.is_some());
        let prompt_padding = self.launch.transcript.prompt_padding();
        let padding = if prompt_padding != PromptPadding::None && fits(gap, COMPOSER_PADDING) {
            COMPOSER_PADDING
        } else {
            0
        };
        let chrome_rows = 2 * padding;
        // Whether the composer's block stands under the gap and starts half a row down its first
        // row. The completion list sits on the block's top edge, so the row under it stays whole
        // rather than leaving the terminal's half between the two.
        let half_row_above = self.overlay.is_none()
            && prompt_padding == PromptPadding::Half
            && padding > 0
            && self.composer.focus() != Focus::Completion;
        let gap = if fits(gap, padding) {
            gap
        } else if fits(1, padding) {
            1
        } else {
            0
        };
        let most_composer = (area.height / COMPOSER_SHARE).max(1);
        // The width the composer is asked its height at and the field it is drawn in, one value
        // so its words wrap where its height counted them.
        let lead = TEXT_EDGE as u16;
        let composer_width = area.width.saturating_sub(lead + draw::RIGHT_MARGIN as u16);
        let most_panel = (area.height / PANEL_SHARE).max(2);
        let bottom_height = match &mut self.overlay {
            Some(Overlay::Panel { panel, .. }) => panel.height(area.width as usize, most_panel),
            Some(Overlay::Elicitation(elicitation)) => elicitation.height(most_panel),
            // Drawn above, in place of everything laid out here.
            Some(Overlay::Sessions(_)) => return,
            None if self.composer.search.is_some() => 1 + chrome_rows + status_height,
            None => {
                self.composer.height(
                    composer_width,
                    most_composer
                        .saturating_sub(chrome_rows)
                        .max(least_composer),
                ) + chrome_rows
                    + status_height
            }
        };
        let bottom_height = bottom_height.min(area.height.saturating_sub(gap + 1));
        let transcript_height = area.height.saturating_sub(bottom_height + gap);
        let transcript_area = Rect {
            x: area.x,
            y: area.y,
            width: area.width,
            height: transcript_height,
        };
        let gap_area = Rect {
            x: area.x,
            y: area.y + transcript_height,
            width: area.width,
            height: gap,
        };
        let bottom_area = Rect {
            x: area.x,
            y: area.y + transcript_height + gap,
            width: area.width,
            height: bottom_height,
        };
        self.transcript_area = transcript_area;

        self.viewport
            .draw(frame, transcript_area, &self.launch.transcript);
        if let Some((line, _)) = self.viewport.sticky_prompt() {
            view::draw_sticky_prompt(
                frame,
                Rect {
                    height: 1.min(transcript_area.height),
                    ..transcript_area
                },
                line,
                self.sticky_hovered,
            );
        }
        // The pill sits on the blank row, or on the working row while there is one, so it never
        // hangs in the air above the words that say the agent is at work.
        let mut pill_row = Rect {
            height: 1,
            ..gap_area
        };
        let mut taken = 0;
        if let Some((activity, elapsed)) = working.as_ref().filter(|_| gap > 0) {
            pill_row.y = gap_area.y + gap_area.height.saturating_sub(1);
            taken =
                view::draw_working_row(frame, pill_row, activity, *elapsed, self.shown_working.1);
        }
        self.pill = (gap > 0 && !self.viewport.is_following()).then(|| {
            let mut pill = view::draw_back_to_bottom(frame, pill_row, taken, false);
            // Over a block that starts half a row down, the cells under the pill are its foot,
            // and the pointer and a press there are on the pill.
            pill.height += u16::from(half_row_above);
            pill
        });
        let pill_hovered = self
            .pointer
            .is_some_and(|((column, row), _)| view::is_on_pill(self.pill, column, row));
        if pill_hovered {
            view::draw_back_to_bottom(frame, pill_row, taken, true);
        }
        // On the same row, clear of the status row's readings, and of whatever panel or question
        // stands in the composer's place.
        if let Some((hint, _)) = self.hint.as_ref().filter(|_| gap > 0) {
            let taken = self.pill.map_or(taken, |pill| {
                taken.max((pill.x + pill.width).saturating_sub(pill_row.x))
            });
            view::draw_hint(frame, pill_row, hint, taken);
        }

        match &mut self.overlay {
            Some(Overlay::Panel { panel, .. }) => {
                panel.draw(frame, bottom_area);
                self.overlay_area = Some(bottom_area);
            }
            Some(Overlay::Elicitation(elicitation)) => {
                let question = elicitation.question();
                view::draw_question(
                    frame,
                    bottom_area,
                    &elicitation.attribution,
                    &elicitation.body,
                    &mut elicitation.scroll,
                    &question,
                    &elicitation.answer,
                );
                self.overlay_area = Some(bottom_area);
            }
            Some(Overlay::Sessions(_)) => {}
            None => {
                self.overlay_area = None;
                let composer_area = Rect {
                    height: bottom_height - status_height,
                    ..bottom_area
                };
                let status_area = Rect {
                    y: bottom_area.y + composer_area.height,
                    height: status_height,
                    ..bottom_area
                };
                let settings = self
                    .live()
                    .settings
                    .unwrap_or_else(|| self.record.settings.clone());
                let facts = StatusFacts {
                    shown: &self.launch.status_row,
                    permission: settings.level,
                    path: Some(shorten_path_with_tilde(&settings.directory)),
                    project: settings.project,
                    profile: self.profile_fact(),
                    model: self.model_fact(),
                    context: self.context_gauge(),
                    work: self.work,
                    shell_mode: self.composer.is_shell_mode(),
                };
                // The block is the composer's gray across the row, padded as a sent prompt is; the
                // recall search takes the text's place, on one row. A bar of the permission level's
                // color runs down its left edge.
                let block = Style::default().bg(super::input::COMPOSER_BACKGROUND);
                frame.render_widget(ratatui::widgets::Block::new().style(block), composer_area);
                // The bar runs down the rows the gray covers whole.
                let mut barred = composer_area;
                if prompt_padding == PromptPadding::Half && padding > 0 {
                    let width = composer_area.width as usize;
                    let mut half_row = |side, y| {
                        frame.render_widget(
                            Paragraph::new(view::half_padding_row(side, width)),
                            Rect {
                                y,
                                height: 1,
                                ..composer_area
                            },
                        );
                    };
                    half_row(
                        view::PaddingSide::Below,
                        (composer_area.y + composer_area.height).saturating_sub(1),
                    );
                    barred.height = barred.height.saturating_sub(padding);
                    if half_row_above {
                        half_row(view::PaddingSide::Above, composer_area.y);
                        barred.y += padding;
                        barred.height = barred.height.saturating_sub(padding);
                        if let Some(pill) = self.pill {
                            view::draw_pill_foot(frame, pill, pill_hovered);
                        }
                    }
                }
                let field = Rect {
                    x: composer_area.x + lead,
                    y: composer_area.y + padding,
                    width: composer_width,
                    height: composer_area.height.saturating_sub(chrome_rows).max(1),
                };
                if let Some(search) = &self.composer.search {
                    let shown = search.picked_match().unwrap_or("");
                    let line = Line::from(vec![
                        Span::styled(
                            format!("(reverse-i-search) '{}': ", search.query),
                            Style::default()
                                .fg(draw::DIM_ON_SHADE)
                                .bg(super::input::COMPOSER_BACKGROUND),
                        ),
                        Span::styled(shown.to_string(), block),
                    ]);
                    frame.render_widget(Paragraph::new(Text::from(line)), field);
                } else {
                    // While the agent works, the empty composer says what Enter does with the
                    // next message, which is where a person about to type looks.
                    self.composer.set_placeholder(if self.is_busy() {
                        send_class_placeholder(self.launch.send_class)
                    } else {
                        ""
                    });
                    self.composer_drawn = self
                        .composer
                        .draw(frame, field)
                        .map(|text| (composer_area, text));
                    if let Some((_, text)) = self.composer_drawn {
                        // In the margin the text stops short of, beside the rows it has.
                        let margin = Rect {
                            x: text.area.x + text.area.width,
                            width: draw::RIGHT_MARGIN as u16,
                            ..text.area
                        };
                        view::draw_scroll_thumb(frame, margin, text.above, text.below);
                    }
                    if let Some(completion) = &self.composer.completion {
                        let rows: Vec<view::ListRow> = completion
                            .rows
                            .iter()
                            .map(|row| view::ListRow {
                                value: row.value.clone(),
                                description: row.description.clone(),
                            })
                            .collect();
                        // Over the gap row too, so the list sits flush on the composer.
                        let above = Rect {
                            height: transcript_area.height + gap_area.height,
                            ..transcript_area
                        };
                        view::draw_completions(frame, above, &rows, completion.picked);
                    }
                }
                // Last, so nothing drawn in the block covers it.
                let bar: Vec<Line<'static>> = (0..barred.height)
                    .map(|_| {
                        Line::from(Span::styled(
                            draw::COMPOSER_BAR.to_string(),
                            block.fg(view::composer_bar_color(&facts)),
                        ))
                    })
                    .collect();
                frame.render_widget(Paragraph::new(Text::from(bar)), Rect {
                    width: 1.min(barred.width),
                    ..barred
                });
                frame.render_widget(
                    Paragraph::new(Text::from(view::status_line(
                        &facts,
                        status_area.width as usize,
                    ))),
                    status_area,
                );
            }
        }
        self.light_selection(frame);
        self.refresh_wide_symbols(frame);
    }

    /// Rewrite the cells after the multi-column emoji the last frame drew, and note where this
    /// one drew them; see [`view::wide_symbols`].
    fn refresh_wide_symbols(&mut self, frame: &mut Frame<'_>) {
        view::refresh_after_wide_symbols(frame.buffer_mut(), &self.wide_cells);
        self.wide_cells = view::wide_symbols(frame.buffer_mut());
    }
}

/// What the screen says of a page of the sessions screen's listing that could not be read.
fn listing_failed(error: &meka_base::error::MekaError) -> String {
    format!("Failed to list sessions: {error}")
}

/// What the screen says of a title a session did not take: the store's own sentence where the
/// title itself is refused, and what failed otherwise.
fn title_refusal(error: &meka_base::error::MekaError) -> String {
    match error {
        meka_base::error::MekaError::Usage(_) => error.to_string(),
        other => format!("Cannot set the title: {other}"),
    }
}

/// What the empty composer says while a turn runs: what Enter does with the next message under
/// the send class in force.
fn send_class_placeholder(class: InboxClass) -> &'static str {
    match class {
        InboxClass::Steer => "Steer the agent",
        InboxClass::Followup => "Queue a followup",
        InboxClass::Interrupt => "Interrupt the agent",
    }
}

/// The text of selected rows, each with how it copies, from column `from` of the first to column
/// `to` of the last. A row starts where its text does: at the text edge, past the gutter's marks,
/// or at a code row's first column, past its margin. A text row loses its trailing blanks; a code
/// row is its code exactly, glued to the row above when it continues a line folded there, so a
/// copied line is the line that was written; a code block's padding is nothing.
fn text_between(rows: &[(Vec<String>, draw::RowCopy)], from: usize, to: usize) -> String {
    let mut text = String::new();
    let mut started = false;
    let last = rows.len().saturating_sub(1);
    for (index, (cells, copy)) in rows.iter().enumerate() {
        let (start, end, glued) = match *copy {
            draw::RowCopy::Padding => continue,
            draw::RowCopy::Text => (draw::TEXT_EDGE, cells.len(), false),
            draw::RowCopy::Code {
                from,
                columns,
                continues,
            } => (from, from + columns, continues),
        };
        let start = if index == 0 { start.max(from) } else { start };
        let end = if index == last { end.min(to + 1) } else { end };
        let row: String = cells
            .get(start.min(cells.len())..end.min(cells.len()).max(start.min(cells.len())))
            .map(|cells| cells.concat())
            .unwrap_or_default();
        if started && !glued {
            text.push('\n');
        }
        match copy {
            draw::RowCopy::Text => text.push_str(row.trim_end()),
            _ => text.push_str(&row),
        }
        started = true;
    }
    text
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

/// Put `text` on the clipboard, both ways there are: an OSC 52 sequence, which the terminal
/// applies to its own clipboard and which carries over SSH and through tmux where they allow it,
/// and the operating system's clipboard where this process can reach it.
fn copy_to_clipboard(text: &str) {
    use std::io::Write as _;
    let encoded = base64::engine::general_purpose::STANDARD.encode(text);
    let mut out = std::io::stdout();
    if let Err(error) = out
        .write_all(format!("\x1b]52;c;{encoded}\x07").as_bytes())
        .and_then(|()| out.flush())
    {
        tracing::debug!("failed to write the clipboard sequence: {error}");
    }
    match arboard::Clipboard::new().and_then(|mut clipboard| clipboard.set_text(text.to_string())) {
        Ok(()) => {}
        Err(error) => tracing::debug!("the system clipboard did not take the text: {error}"),
    }
}

/// Where an image the composer attaches comes from, read off the screen's thread.
enum ImageOrigin {
    /// A file a paste named.
    File(PathBuf),
    /// The operating system's clipboard.
    Clipboard,
}

/// The image on the clipboard as PNG bytes with its pixel size, `None` when the clipboard holds
/// no image. The terminal cannot paste one: a paste is text, so this asks the operating system.
fn clipboard_image() -> Result<Option<(String, Vec<u8>)>, String> {
    let mut clipboard = arboard::Clipboard::new().map_err(|error| error.to_string())?;
    let image = match clipboard.get_image() {
        Ok(image) => image,
        Err(arboard::Error::ContentNotAvailable) => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    let (width, height) = (image.width, image.height);
    let label = format!("{width}x{height}");
    let png = png_from_rgba(width, height, image.bytes.into_owned())?;
    Ok(Some((label, png)))
}

/// RGBA pixels as a PNG, the one format every provider takes.
fn png_from_rgba(width: usize, height: usize, pixels: Vec<u8>) -> Result<Vec<u8>, String> {
    let (width, height) = (
        u32::try_from(width).map_err(|_| "image too wide".to_string())?,
        u32::try_from(height).map_err(|_| "image too tall".to_string())?,
    );
    let image = image::RgbaImage::from_raw(width, height, pixels)
        .ok_or_else(|| "the clipboard image's size does not match its pixels".to_string())?;
    let mut png = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(image)
        .write_to(&mut png, image::ImageFormat::Png)
        .map_err(|error| error.to_string())?;
    Ok(png.into_inner())
}

/// The image file a paste names, when the whole paste is one path to one: a drag from a file
/// manager lands as the path, quoted or escaped where it has spaces, and a typed path is the
/// same thing on purpose.
fn pasted_image_path(text: &str) -> Option<PathBuf> {
    let text = text.trim();
    if text.is_empty() || text.contains('\n') {
        return None;
    }
    let unquoted = text
        .strip_prefix('\'')
        .and_then(|rest| rest.strip_suffix('\''))
        .or_else(|| {
            text.strip_prefix('"')
                .and_then(|rest| rest.strip_suffix('"'))
        })
        .unwrap_or(text)
        .replace("\\ ", " ");
    let expanded = match unquoted.strip_prefix("~/") {
        Some(rest) => dirs::home_dir()?.join(rest),
        None => PathBuf::from(unquoted),
    };
    let extension = expanded.extension()?.to_str()?.to_ascii_lowercase();
    if !matches!(
        extension.as_str(),
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp"
    ) {
        return None;
    }
    expanded.is_file().then_some(expanded)
}

/// A log line as the row its level asks for: a warning and an error in their glyphs, the rest,
/// which only `-v` lets through, dimmed with the module that wrote them.
fn log_item(line: meka_host::relay::LogLine) -> Item {
    match line.level {
        tracing::Level::ERROR => Item::Error(line.message),
        tracing::Level::WARN => Item::Notice {
            level: meka_base::ports::NoticeLevel::Warn,
            text: line.message,
        },
        _ => Item::Log {
            target: line.target,
            message: line.message,
        },
    }
}

/// Start `command` through the shell in `working_dir`, its output captured and its input closed:
/// the terminal is the screen's, so the command gets no stdin to read from it.
fn spawn_shell_command(
    command: &str,
    working_dir: &Path,
) -> std::io::Result<meka_base::process::Tree> {
    #[cfg(windows)]
    let mut shell = {
        let mut shell = tokio::process::Command::new("powershell");
        shell.arg("-Command");
        shell
    };
    #[cfg(not(windows))]
    let mut shell = {
        let mut shell = tokio::process::Command::new("sh");
        shell.arg("-c");
        shell
    };
    shell
        .arg(command)
        .current_dir(working_dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    // A tree of its own, so a stop reaches what the command started and not only the shell.
    meka_base::process::spawn_tree(&mut shell)
}

/// Wait for a started command to exit, or for `stop` to fire, which kills it with every process
/// it started; then what it printed, each stream cut to its tail.
async fn wait_for_shell_command(
    child: meka_base::process::Tree,
    stop: tokio_util::sync::CancellationToken,
) -> Result<super::channel::ShellOutput, String> {
    let capture = meka_base::process::Capture {
        stdout: meka_base::process::Keep::Tail(SHELL_OUTPUT_KEEP_BYTES),
        stderr: meka_base::process::Keep::Tail(SHELL_OUTPUT_KEEP_BYTES),
        sink: None,
    };
    // Killed at once on a stop: the screen has signaled the tree itself by then, and a grace
    // would only hold back the row that says so.
    let stop = meka_base::process::Stop::AtOnce(&stop);
    let finished = meka_base::process::run(child, capture, None, Some(stop), SHELL_DRAIN_GRACE)
        .await
        .map_err(|error| error.to_string())?;
    if finished.drained.stopped_early {
        tracing::debug!(
            "gave up on the rest of the command's output after {seconds}s; something it \
             started still holds the pipe",
            seconds = SHELL_DRAIN_GRACE.as_secs()
        );
    }
    let meka_base::process::Drained { stdout, stderr, .. } = finished.drained;
    Ok(super::channel::ShellOutput {
        ended: finished.ended,
        dropped_bytes: stdout.dropped + stderr.dropped,
        stdout: stdout.bytes,
        stderr: stderr.bytes,
    })
}

/// Cut `text` to its last `keep` lines; whether anything was cut.
fn keep_last_lines(text: &mut String, keep: usize) -> bool {
    let body = text.len() - usize::from(text.ends_with('\n'));
    let Some((at, _)) = text[..body].rmatch_indices('\n').nth(keep.max(1) - 1) else {
        return false;
    };
    text.drain(..=at);
    true
}

/// The modes the screen takes beyond raw mode and the alternate screen, which ratatui gives back
/// itself. Process-wide, because the panic hook has to give them back too: a panic that left the
/// mouse captured would type every movement of it into the shell.
static MOUSE_TAKEN: AtomicBool = AtomicBool::new(false);
static KEYBOARD_ENHANCED: AtomicBool = AtomicBool::new(false);

/// Draw the screen as one frame, inside a synchronized update, so a terminal that honors one shows
/// the whole redraw at once rather than tearing between the rows: whether the terminal took it,
/// which one that is gone does not.
fn draw_screen(screen: &mut Screen<'_>, terminal: &mut DefaultTerminal) -> bool {
    screen.dirty = false;
    // Ahead of the layout, so the frame in which a thinking block ends draws it folded; and only
    // while the view follows the bottom, so a block a reader scrolled up to stays under them.
    if screen.viewport.is_following() {
        screen.launch.transcript.fold_streamed_thinking();
    }
    // The frame's slow part, laying the transcript out at the width it is drawn at, is done before
    // the update opens. At a new size ratatui clears the terminal ahead of the frame, inside the
    // update, and a terminal holds an update only so long before it shows what it has, which
    // would be the cleared screen while the layout ran.
    screen.viewport.set_working_directory(screen.directory());
    match terminal.size() {
        Ok(size) => screen
            .viewport
            .lay_out_all(&screen.launch.transcript, usize::from(size.width)),
        Err(error) => tracing::debug!("failed to read the terminal's size: {error}"),
    }
    let mut out = std::io::stdout();
    let synchronized =
        crossterm::execute!(out, crossterm::terminal::BeginSynchronizedUpdate).is_ok();
    let drawn = terminal.draw(|frame| screen.draw(frame));
    if let Ok(completed) = &drawn {
        screen.remember_drawn(completed.buffer);
    }
    if synchronized
        && let Err(error) = crossterm::execute!(out, crossterm::terminal::EndSynchronizedUpdate)
    {
        tracing::debug!("failed to end the synchronized update: {error}");
    }
    // After the draw, so the page asked for is the one the frame on screen is next to, not the
    // one a stale layout would have named.
    screen.pump_history();
    match drawn {
        Ok(_) => true,
        Err(error) => {
            tracing::error!("failed to draw the screen: {error}");
            false
        }
    }
}

/// Give back what [`enter_terminal`] took beyond what ratatui restores. Safe to call twice: a
/// mode is given back once.
fn give_back_terminal_modes() {
    let mut out = std::io::stdout();
    if KEYBOARD_ENHANCED.swap(false, Ordering::SeqCst)
        && let Err(error) = crossterm::execute!(out, crossterm::event::PopKeyboardEnhancementFlags)
    {
        tracing::debug!("failed to disable the keyboard enhancement: {error}");
    }
    if MOUSE_TAKEN.swap(false, Ordering::SeqCst)
        && let Err(error) = crossterm::execute!(
            out,
            crossterm::event::DisableFocusChange,
            crossterm::event::DisableMouseCapture
        )
    {
        tracing::debug!("failed to disable mouse capture: {error}");
    }
    if let Err(error) = crossterm::execute!(out, crossterm::event::DisableBracketedPaste) {
        tracing::debug!("failed to disable bracketed paste: {error}");
    }
}

/// Take the terminal: raw mode, the alternate screen, a panic hook that gives it all back, and
/// the mouse and paste modes the screen reads.
fn enter_terminal(mouse: bool) -> std::io::Result<std::mem::ManuallyDrop<DefaultTerminal>> {
    // ratatui's own `init` is not used: it installs a panic hook that reports a failed restore
    // with a macro that panics when stderr is gone, as it is after a hangup, which turns the
    // leave into an abort. The three steps it takes are taken here, with a hook of this one's.
    crossterm::terminal::enable_raw_mode()?;
    let terminal =
        crossterm::execute!(std::io::stdout(), crossterm::terminal::EnterAlternateScreen).and_then(
            |()| ratatui::Terminal::new(ratatui::backend::CrosstermBackend::new(std::io::stdout())),
        );
    let terminal = match terminal {
        Ok(terminal) => terminal,
        // Raw mode is given back before the failure is reported, or the shell this returns to
        // gets no echo and no line editing.
        Err(error) => {
            if let Err(restore) = ratatui::try_restore() {
                tracing::debug!("failed to give the terminal back: {restore}");
            }
            return Err(error);
        }
    };
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        give_back_terminal_modes();
        if let Err(error) = ratatui::try_restore() {
            tracing::debug!("failed to give the terminal back: {error}");
        }
        previous(info);
    }));
    let mut out = std::io::stdout();
    if let Err(error) = crossterm::execute!(out, crossterm::event::EnableBracketedPaste) {
        tracing::debug!("failed to enable bracketed paste: {error}");
    }
    if mouse {
        // Focus reports come and go with the mouse: the pointer's light is all that reads them.
        match crossterm::execute!(
            out,
            crossterm::event::EnableMouseCapture,
            crossterm::event::EnableFocusChange
        ) {
            Ok(()) => MOUSE_TAKEN.store(true, Ordering::SeqCst),
            Err(error) => tracing::debug!("failed to enable mouse capture: {error}"),
        }
    }
    // The kitty keyboard protocol tells Shift+Enter from Enter, and a lone Esc from the start of
    // a sequence. Asked for only where the terminal says it speaks it: the legacy codes stay
    // everywhere else, and a terminal that never answers is treated as one that does not.
    match crossterm::terminal::supports_keyboard_enhancement() {
        Ok(true) => match crossterm::execute!(
            out,
            crossterm::event::PushKeyboardEnhancementFlags(
                crossterm::event::KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
            )
        ) {
            Ok(()) => KEYBOARD_ENHANCED.store(true, Ordering::SeqCst),
            Err(error) => tracing::debug!("failed to enable the keyboard enhancement: {error}"),
        },
        Ok(false) => {}
        Err(error) => tracing::debug!("failed to ask about the keyboard enhancement: {error}"),
    }
    Ok(std::mem::ManuallyDrop::new(terminal))
}

/// Give the terminal back, in the reverse order it was taken.
fn leave_terminal(mut terminal: std::mem::ManuallyDrop<DefaultTerminal>) {
    give_back_terminal_modes();
    match terminal.show_cursor() {
        // Nothing is left for the terminal's drop to do, so it is let run.
        Ok(()) => drop(std::mem::ManuallyDrop::into_inner(terminal)),
        // The drop would show the cursor again and report the failure with a macro that panics
        // when stderr is gone, as it is after a hangup; a terminal leaked here is a few buffers
        // in a process about to exit.
        Err(error) => tracing::debug!("failed to show the cursor: {error}"),
    }
    if let Err(error) = ratatui::try_restore() {
        tracing::debug!("failed to give the terminal back: {error}");
    }
}

/// Run the screen until the user leaves or the host loop ends.
pub(crate) async fn run_screen(
    launch: ScreenLaunch,
    held: &mut Held,
    interruptions: &mut Interruptions,
) -> anyhow::Result<()> {
    run_screen_on(launch, held, interruptions, enter_terminal).await
}

/// [`run_screen`] on the terminal `enter` takes, which it takes before anything starts: a screen
/// that cannot take it starts no turn, and its failure is the run's.
async fn run_screen_on(
    launch: ScreenLaunch,
    held: &mut Held,
    interruptions: &mut Interruptions,
    enter: impl FnOnce(bool) -> std::io::Result<std::mem::ManuallyDrop<DefaultTerminal>>,
) -> anyhow::Result<()> {
    let mut terminal = enter(launch.mouse)?;
    let mut screen = Screen::new(launch, held);
    let mut events = crossterm::event::EventStream::new();
    let mut tick = tokio::time::interval(FRAME_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut terminal_check = tokio::time::interval(TERMINAL_CHECK_INTERVAL);
    terminal_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    while !screen.leaving {
        tokio::select! {
            event = events.next() => match event {
                Some(Ok(Event::Key(key))) => screen.handle_key(key, &mut terminal).await,
                Some(Ok(Event::Mouse(mouse))) => screen.handle_mouse(mouse),
                Some(Ok(Event::Paste(text))) => screen.paste(text),
                // Focus going to another window is the one sign a terminal gives that the
                // pointer went with it; a pointer still here says so with its next move.
                Some(Ok(Event::FocusLost)) => screen.forget_pointer(),
                // Drawn at once rather than at the next tick, while the terminal shows its own
                // idea of the old rows at the new size; but only at the size the window has: a
                // drag sends one event a step, and a step it has moved past is left to the tick.
                Some(Ok(Event::Resize(columns, rows))) => {
                    screen.dirty = true;
                    if crossterm::terminal::size().is_ok_and(|size| size == (columns, rows))
                        && !draw_screen(&mut screen, &mut terminal)
                    {
                        screen.hang_up();
                    }
                }
                Some(Ok(_)) => {}
                Some(Err(error)) => {
                    tracing::error!("failed to read the terminal: {error}");
                    screen.hang_up();
                }
                None => screen.hang_up(),
            },
            // In raw mode Ctrl+C is a key; a SIGINT is sent from outside, and climbs the same
            // ladder. A hangup or a termination leaves.
            heard = interruptions.next() => match heard {
                Interruption::Press => screen.press(true),
                Interruption::Signal => screen.hang_up(),
            },
            event = screen.launch.ui_receiver.recv() => match event {
                Some(event) => screen.handle_ui(event),
                None => screen.leaving = true,
            },
            _ = tick.tick() => {
                screen.drain_logs();
                screen.expire_hint();
                screen.rest_pointer();
                screen.tick_working();
                screen.withdraw_stopped_questions();
                screen.open_pending_question();
                if screen.dirty && !draw_screen(&mut screen, &mut terminal) {
                    screen.hang_up();
                }
            }
            // A terminal that goes with no signal is otherwise noticed by a write that fails, and
            // a screen at rest writes nothing; the read that would tell answers with no bytes from
            // then on, which the event reader takes for nothing typed and asks again at once.
            _ = terminal_check.tick() => if meka_base::streams::input_hung_up() {
                screen.hang_up();
            },
        }
    }
    leave_terminal(terminal);
    // The log queue goes back to stderr with the screen, as `launch` drops: a turn the exit cut
    // short logs after this, and the screen that would have shown the line is gone.
    Ok(())
}

#[cfg(test)]
mod tests;
