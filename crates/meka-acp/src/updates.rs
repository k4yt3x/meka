//! What an editor is told of a session, drawn from the runtime's events and rows. One translator a
//! session's reader owns while the editor has the session open: handed the snapshot, then each
//! event, it gives the updates to send in order, and a page of history for a replay through the
//! same functions, so a replay cannot drift from the live run. What is said only live (the echo of
//! a user row's inbox and scheduled blocks) and only on a replay (the rest of a user row, nudges,
//! invocations) is the [`Drawn`] a row is drawn under, not a second path.

use std::collections::{HashMap, HashSet};

use agent_client_protocol::v1::schema::{
    ContentBlock, CurrentModeUpdate, ImageContent, MessageId, Plan, PromptResponse, ResourceLink,
    SessionInfoUpdate, SessionUpdate, StopReason, Terminal, TextContent, ToolCall, ToolCallContent,
    ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields, Usage, UsageUpdate,
};
use base64::Engine as _;
use meka_base::{
    checklist::ChecklistItem,
    conversation::{ContentBlock as MekaBlock, InvocationKind, Message, Role, ToolResultContent},
    error::MekaError,
    image::ImageSource,
    inbox::InboxItem,
    permission::Permission,
    ports::{NoticeLevel, PromptedCall, ToolOutputMetadata},
    task::BackgroundTask,
    turn::{CancelReason, TurnError, TurnSource, TurnStatus},
    workspace::SharedCwd,
};
use meka_runtime::{
    catalog::Blob,
    event::{
        Answer, ApprovalAnswer, CheckpointCall, CompactionEvent, Event, InboxChange, MessageRef,
        Notice, NoticeKind, OpenedOn, PartDelta, PartEvent, PartKind, PartRef, Preview, Prompt,
        PromptEvent, PromptId, PromptKind, PromptOutcome, Recorded, Row, SessionRecord,
        SessionSettings, Snapshot, TurnClosing, TurnEvent, TurnOpening, Unasked, Withdrawal,
    },
    handle::SettingChange,
};
use uuid::Uuid;

use super::{
    approval::approval_arguments_block,
    cards::{
        CallIds, EditorThread, META_TERMINAL_EXIT, META_TERMINAL_INFO, background_report_calls,
        checkpoint_call, checkpoint_calls, command_exit_code, command_signal, compacted_update,
        compaction_failed_update, compaction_started_update, completion_content_after_live_text,
        live_output_update, terminal_meta, text_content_block, tool_call_title, tool_kind_for,
        tool_locations,
    },
    client::SharedClientState,
    errors::{acp_error_for, acp_error_text, internal_error},
    messages::{
        checklist_to_plan, notice_update, out_of_band_prompt_update, reply_update, row_message_id,
        stream_message_id, thought_chunk, user_chunk, words_chunk,
    },
    options::mode_id_for,
    prompt::{acp_stop_reason, usage_of},
};

/// What the translator gives its reader to do, in order.
#[derive(Debug)]
pub(crate) enum Said {
    /// A `session/update` to send.
    Update(Box<SessionUpdate>),
    /// A `config_option_update` is due for a session with these settings: the reader builds the
    /// list from what the installation serves as it sends it ([`super::options::options_update`]).
    Options(Box<SessionSettings>),
    /// A prompt to put to the editor ([`super::asks::Relay::ask`]).
    Ask(Box<Ask>),
    /// A prompt closed: the request put to the editor for it ends.
    Closed { prompt: PromptId, expired: bool },
    /// A turn ended, and what `session/prompt` is answered with when the editor opened it.
    Ended(Box<TurnAnswer>),
}

/// How a turn ended, as `session/prompt` answers it.
#[derive(Debug)]
pub(crate) struct TurnAnswer {
    pub(crate) turn: Uuid,
    pub(crate) answer: std::result::Result<PromptResponse, agent_client_protocol::Error>,
    /// What the turn's tree spent, which the prompt's answer carries also when a cancel that
    /// arrives after the turn ended, and before the answer is written, answers it `cancelled`.
    pub(crate) usage: Usage,
}

/// The answer of a prompt the editor canceled, with what its turn spent.
pub(crate) fn cancelled(usage: Usage) -> PromptResponse {
    PromptResponse::new(StopReason::Cancelled).usage(usage)
}

/// A prompt to put to the editor.
#[derive(Debug, Clone)]
pub(crate) struct Ask {
    pub(crate) prompt: Prompt,
    /// For an approval, the card it is asked on and that card's title.
    pub(crate) card: Option<(String, String)>,
}

/// One stop the host made on the editor's asking (its `session/cancel`, an approval it answered
/// `cancelled`, its `session/close`), as the translator marks it: a stop that found nothing takes
/// back its own mark and no other.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HostStop {
    id: Uuid,
}

impl HostStop {
    /// A stop the host is about to make on the editor's asking.
    pub(crate) fn new() -> Self {
        Self { id: Uuid::new_v4() }
    }
}

/// Which request of the editor's asked for a change of a setting, which decides what it pushes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AskedBy {
    /// `session/set_mode`: the mode, then the options.
    SetMode,
    /// `session/set_config_option`: the mode for the permission option, nothing for the others,
    /// whose response carries the options.
    SetConfigOption,
}

/// What a replay draws with that its rows do not hold, read by the request layer.
pub(crate) struct Stored<'a> {
    /// The bytes behind the image blocks of the page, prompts' and tool results', by hash.
    pub(crate) images: &'a HashMap<String, Blob>,
    /// The session's task rows, which a report names by id.
    pub(crate) tasks: &'a [BackgroundTask],
}

/// How a row is drawn: as the live run says it, or as a replay of history does.
#[derive(Clone, Copy)]
enum Drawn<'a> {
    Live,
    Stored(&'a Stored<'a>),
}

/// A setting the editor asked to change, with the value it asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Mark {
    Level(Permission),
    Approvals(bool),
    Profile(String),
    Project(Option<String>),
}

impl Mark {
    fn of(change: &SettingChange) -> Option<Self> {
        match change {
            SettingChange::Level(level) => Some(Self::Level(*level)),
            SettingChange::Approvals(approvals) => Some(Self::Approvals(*approvals)),
            SettingChange::Profile(profile) => Some(Self::Profile(profile.clone())),
            SettingChange::Project(project) => Some(Self::Project(project.clone())),
            SettingChange::Title(_) | SettingChange::Pinned(_) | SettingChange::Directory(_) => {
                None
            }
        }
    }

    /// Whether `settings` already say this value.
    fn holds(&self, settings: &SessionSettings) -> bool {
        match self {
            Self::Level(level) => settings.level == *level,
            Self::Approvals(approvals) => settings.approvals == *approvals,
            Self::Profile(profile) => settings.profile == *profile,
            Self::Project(project) => settings.project == *project,
        }
    }
}

/// An approval card the host opened for a prompt that named no call, closed when it closes.
#[derive(Debug)]
struct Owned {
    card: String,
    tool: String,
}

/// What an inbox turn's failure left to say once it ends: the items given up on, and those put
/// off, with what failed when no turn was running to say it.
#[derive(Debug, Default)]
struct Waiting {
    given_up: Vec<InboxItem>,
    put_off: Vec<InboxItem>,
    failure: Option<String>,
}

/// The reasoning part that is streaming, by what has been said of it.
#[derive(PartialEq)]
enum Thought {
    /// Nothing: it has opened with blank words alone, held here, which wait for words to read.
    Blank(PartRef, String),
    /// Its words, as they streamed.
    Said(PartRef),
}

/// One session as an editor is told it.
pub(crate) struct Updates {
    client: SharedClientState,
    relay_provider_errors: bool,
    call_ids: CallIds,
    /// The provider's call id of each result part that started.
    calls: HashMap<PartRef, String>,
    /// The tool each open card runs, by the id the card was sent under.
    tools: HashMap<String, String>,
    /// Each running command's live view, by its card.
    live: HashMap<String, LiveOutput>,
    /// The messages drawn from their parts, which their rows need not draw again, each with the
    /// `messageId` its chunks carry. A message of results leaves its id unused: what its row
    /// echoes goes under the row's position.
    drawn: HashMap<MessageRef, MessageId>,
    after_thought: bool,
    thought: Option<Thought>,
    /// The checkpoint calls a prompt opened a card for, which the compaction's call completes.
    prompted: HashSet<String>,
    owned: HashMap<PromptId, Owned>,
    /// The tasks told of, for the row that reports them.
    tasks: HashMap<String, BackgroundTask>,
    record: SessionRecord,
    cwd: SharedCwd,
    checklist: Vec<ChecklistItem>,
    title_told: bool,
    /// A first title published while a turn runs, said as it ends.
    held_title: Option<String>,
    turn: Option<TurnOpening>,
    /// The stops the host made of the turn running or the next to start, each until it is told to
    /// have found nothing.
    host_stops: Vec<HostStop>,
    waiting: Waiting,
    /// The changes the editor asked for that no event has told yet.
    marks: Vec<Mark>,
    /// The blocks of the last user row drawn live, which a `Join` that takes it holds again.
    last_user_row: Option<(meka_runtime::event::RowPosition, Vec<MekaBlock>)>,
    /// What a `Join` took, which the joined row that follows repeats.
    taken: Vec<MekaBlock>,
    /// The next user row's items come in behind an interrupt: a reply cut for one, or a `Join`.
    interrupted: bool,
    /// The echo of a row whose notice the engine tells after it, until the next event.
    held_echo: Option<(Vec<Said>, NoticeKind)>,
    /// The compactions whose start this reader was told, by id, until their end: one that ends
    /// with its start untold, for a reader that joined while it ran, has its card opened first.
    compactions_opened: HashSet<String>,
    /// What the snapshot holds live, the turn in flight's parts so far and the open prompts,
    /// until [`Updates::in_flight`] says it.
    unsaid: Option<(Vec<PartEvent>, Vec<Prompt>)>,
}

impl Updates {
    /// The translator of a session the editor has just been attached to, from its snapshot: what
    /// its client already shows (`thread`), what it advertised (`client`), and whether a
    /// provider's own words reach it (`relay_provider_errors`). It says nothing yet: a load's
    /// history comes first ([`Self::replay`] for each page, [`Self::replay_failed`] for one that
    /// cannot be read, then [`Self::replay_ended`]), then what the snapshot holds live
    /// ([`Self::in_flight`]), and then each event.
    pub(crate) fn new(
        snapshot: &Snapshot,
        thread: EditorThread,
        client: SharedClientState,
        relay_provider_errors: bool,
    ) -> Self {
        Self {
            client,
            relay_provider_errors,
            call_ids: CallIds::new(thread),
            calls: HashMap::new(),
            tools: HashMap::new(),
            live: HashMap::new(),
            drawn: HashMap::new(),
            after_thought: false,
            thought: None,
            prompted: HashSet::new(),
            owned: HashMap::new(),
            tasks: HashMap::new(),
            record: snapshot.session.clone(),
            cwd: SharedCwd::new(snapshot.session.settings.directory.clone()),
            checklist: snapshot.checklist.clone(),
            title_told: false,
            held_title: None,
            turn: snapshot.turn.as_ref().map(|turn| turn.opening.clone()),
            host_stops: Vec::new(),
            waiting: Waiting::default(),
            marks: Vec::new(),
            last_user_row: None,
            taken: Vec::new(),
            interrupted: false,
            held_echo: None,
            compactions_opened: HashSet::new(),
            unsaid: Some((
                snapshot
                    .turn
                    .as_ref()
                    .map(|turn| turn.reply.clone())
                    .unwrap_or_default(),
                snapshot.prompts.clone(),
            )),
        }
    }

    /// What the snapshot holds live, once: the turn in flight's reply so far and the open prompts,
    /// said after any history replayed and ahead of the events that follow.
    pub(crate) fn in_flight(&mut self) -> Vec<Said> {
        let mut said = Vec::new();
        if let Some((parts, prompts)) = self.unsaid.take() {
            for part in &parts {
                self.part(part, &mut said);
            }
            for prompt in &prompts {
                self.opened(prompt, &mut said);
            }
        }
        said
    }

    /// What `event` tells the editor.
    pub(crate) fn take(&mut self, event: &Event) -> Vec<Said> {
        let mut said = Vec::new();
        // The notice the held echo waits for is said ahead of it; any other event says it first.
        if let Some((echo, awaited)) = self.held_echo.take() {
            if let Event::Notice(notice) = event
                && std::mem::discriminant(&notice.kind) == std::mem::discriminant(&awaited)
            {
                let update = notice_update(&editor_notice(notice), self.client.renders_notices());
                self.say(update, &mut said);
                self.say_all(echo, &mut said);
                return said;
            }
            self.say_all(echo, &mut said);
        }
        let held = matches!(event, Event::Inbox(_));
        if !held && self.turn.is_none() {
            self.say_waiting(None, &mut said);
        }
        match event {
            Event::Attached(_)
            | Event::Child(_)
            | Event::HistoryChanged { .. }
            | Event::Gap { .. }
            | Event::Closed => {}
            Event::Turn(TurnEvent::Started(opening)) => {
                // What is still open belongs to a turn that never delivered it: a view, a result's
                // part, a reply whose stream failed.
                self.live.clear();
                self.calls.clear();
                self.drawn.clear();
                self.turn = Some(opening.clone());
            }
            Event::Turn(TurnEvent::Ended(closing)) => self.ended(closing, &mut said),
            Event::Part(part) => self.part(part, &mut said),
            Event::Recorded(recorded) => self.recorded(recorded, &mut said),
            Event::Compaction(CompactionEvent::Started { id, trigger }) => {
                self.compactions_opened.insert(id.clone());
                self.say(
                    compaction_started_update(&self.client, id.clone(), *trigger),
                    &mut said,
                );
            }
            Event::Compaction(CompactionEvent::Call { call }) => {
                self.checkpoint_called(call, &mut said);
            }
            // Closed as its row would close it: the store refused the row.
            Event::Compaction(CompactionEvent::Failed {
                id,
                trigger,
                error,
                interrupted,
            }) => {
                let error = if *interrupted {
                    String::new()
                } else {
                    error.sentence(MekaError::sentence)
                };
                self.open_unless_opened(id, *trigger, &mut said);
                let update = compaction_failed_update(
                    &self.client,
                    id.clone(),
                    *trigger,
                    error,
                    *interrupted,
                );
                self.say(update, &mut said);
            }
            Event::Inbox(change) => self.inbox(change),
            Event::Task(task) => {
                self.tasks.insert(task.id.clone(), task.clone());
            }
            Event::Session(record) => self.session(record, &mut said),
            Event::Checklist(items) => {
                self.checklist = items.clone();
                self.say(
                    SessionUpdate::Plan(Plan::new(checklist_to_plan(items))),
                    &mut said,
                );
            }
            Event::Context { used, window } => {
                if let Some(update) = usage(*used, *window) {
                    self.say(update, &mut said);
                }
            }
            Event::Prompt(PromptEvent::Opened(prompt)) => self.opened(prompt, &mut said),
            Event::Prompt(PromptEvent::Closed { id, outcome, .. }) => {
                self.prompt_closed(*id, outcome, &mut said);
            }
            Event::Notice(notice) => {
                let update = notice_update(&editor_notice(notice), self.client.renders_notices());
                self.say(update, &mut said);
            }
        }
        said
    }

    /// What the reader says once it has read every event published so far: the put-offs and
    /// give-ups of an opening the session refused, which no turn's end follows.
    pub(crate) fn drained(&mut self) -> Vec<Said> {
        let mut said = Vec::new();
        if let Some((echo, _)) = self.held_echo.take() {
            self.say_all(echo, &mut said);
        }
        if self.turn.is_none() {
            self.say_waiting(None, &mut said);
        }
        said
    }

    /// A page of the session's history, oldest first, drawn as a replay: through the functions
    /// the live run is drawn by, with what the rows do not hold from `stored`. The pages of one
    /// replay are drawn in order, and [`Self::replay_ended`] after the last.
    pub(crate) fn replay(&mut self, entries: &[Recorded], stored: &Stored<'_>) -> Vec<Said> {
        let mut said = Vec::new();
        for recorded in entries {
            self.row(recorded, Drawn::Stored(stored), &mut said);
        }
        said
    }

    /// A page of the history could not be read, so the replay stops short of the history's end:
    /// the editor is told, since the thread it shows looks whole.
    pub(crate) fn replay_failed(&mut self) -> Vec<Said> {
        let mut said = Vec::new();
        let notice = meka_base::ports::Notice::warn(
            "The session's history could not be read to its end; the detail is in the Meka log.",
        );
        self.say_notice(notice, &mut said);
        said
    }

    /// The replay has drawn its last page. A call no result followed is closed, so the client's
    /// indicator does not spin and a live call after the load is not reported as one of them. A
    /// call still running is in no row, since a round's reply is written with its results: the
    /// snapshot's parts open its card, after this.
    pub(crate) fn replay_ended(&mut self) -> Vec<Said> {
        let mut said = Vec::new();
        self.close_unrun(false, &mut said);
        said
    }

    // The doors of the request layer.

    /// The editor asked for `change`: the event that tells it draws nothing, whether it arrives
    /// before the answer is handed to [`Self::answered`] or after. Nothing is marked when the
    /// session already holds the value, since the runtime then publishes nothing.
    pub(crate) fn asking(&mut self, change: &SettingChange) {
        if let Some(mark) = Mark::of(change)
            && !mark.holds(&self.record.settings)
            && !self.marks.contains(&mark)
        {
            self.marks.push(mark);
        }
    }

    /// The answer to a change `asking` was told of, asked `by`: what that request pushes before
    /// its response, also for a change to the value the session held. A refused
    /// change leaves no mark, so the next change by another hand is told.
    pub(crate) fn answered(
        &mut self,
        by: AskedBy,
        change: &SettingChange,
        answer: std::result::Result<&SessionRecord, &MekaError>,
    ) -> Vec<Said> {
        let Ok(record) = answer else {
            if let Some(mark) = Mark::of(change)
                && let Some(at) = self.marks.iter().position(|marked| *marked == mark)
            {
                self.marks.remove(at);
            }
            return Vec::new();
        };
        let SettingChange::Level(level) = change else {
            return Vec::new();
        };
        let mode = Said::Update(Box::new(SessionUpdate::CurrentModeUpdate(
            CurrentModeUpdate::new(mode_id_for(*level)),
        )));
        match by {
            AskedBy::SetMode => vec![mode, Said::Options(Box::new(record.settings.clone()))],
            AskedBy::SetConfigOption => vec![mode],
        }
    }

    /// The host stopped the turn `turn` names, or with none the turn running or the next to start:
    /// the turn answers `cancelled` whatever it then ends on, and a card the host opened for a
    /// prompt is the editor's to mark. A named turn that is not the one running has ended, since a
    /// prompt's turn has started by the time it is asked, and nothing is marked for it. The mark is
    /// `stop`'s, which only [`Self::nothing_stopped`] for it and the turn's end take back.
    pub(crate) fn host_stopped(&mut self, turn: Option<Uuid>, stop: HostStop) {
        let running = self.turn.as_ref().map(|opening| opening.turn_id);
        if turn.is_none() || turn == running {
            self.host_stops.push(stop);
        }
    }

    /// The host's stop `stop` found no turn to stop: its mark is taken back, and no other,
    /// whatever turn runs now.
    pub(crate) fn nothing_stopped(&mut self, stop: HostStop) {
        self.host_stops.retain(|marked| *marked != stop);
    }

    /// Whether a stop the host made of the turn running, or of the next to start, still stands.
    fn is_host_stopped(&self) -> bool {
        !self.host_stops.is_empty()
    }

    /// The title, once, for a load, a resume or a fork, whose row already has it.
    pub(crate) fn title_now(&mut self) -> Vec<Said> {
        let mut said = Vec::new();
        if let Some(title) = self.record.row.as_ref().map(|row| row.title.clone()) {
            self.tell_title(title, &mut said);
        }
        said
    }

    /// The checklist as a plan, for a fork, when it holds anything.
    pub(crate) fn plan_now(&self) -> Option<Said> {
        (!self.checklist.is_empty()).then(|| {
            Said::Update(Box::new(SessionUpdate::Plan(Plan::new(checklist_to_plan(
                &self.checklist,
            )))))
        })
    }

    /// Refuse `images` attached to a prompt as the session's record last said of its profile.
    pub(crate) fn refuse_images(&self, images: usize) -> Result<(), MekaError> {
        self.record.refuse_images(images)
    }

    /// The gauge as a session's opening seeds it, from `used` against `window`.
    pub(crate) fn seed(used: Option<u64>, window: Option<u64>) -> Option<Said> {
        usage(used.unwrap_or(0), window).map(|update| Said::Update(Box::new(update)))
    }

    // Saying.

    /// Open the card of the compaction `id` as it ends, unless its start opened it: a reader that
    /// joined while it ran was told no start, and an end for a card it never had says nothing.
    fn open_unless_opened(
        &mut self,
        id: &str,
        trigger: meka_base::conversation::CompactionTrigger,
        said: &mut Vec<Said>,
    ) {
        if !self.compactions_opened.remove(id) {
            let update = compaction_started_update(&self.client, id.to_string(), trigger);
            self.say(update, said);
        }
    }

    fn say(&mut self, update: SessionUpdate, said: &mut Vec<Said>) {
        self.after_thought = matches!(update, SessionUpdate::AgentThoughtChunk(_));
        said.push(Said::Update(Box::new(update)));
    }

    /// Say what was held, in order.
    fn say_all(&mut self, held: Vec<Said>, said: &mut Vec<Said>) {
        for one in held {
            match one {
                Said::Update(update) => self.say(*update, said),
                other => said.push(other),
            }
        }
    }

    fn say_notice(&mut self, notice: meka_base::ports::Notice, said: &mut Vec<Said>) {
        let update = notice_update(&notice, self.client.renders_notices());
        self.say(update, said);
    }

    fn tell_title(&mut self, title: String, said: &mut Vec<Said>) {
        if self.title_told || title.is_empty() {
            return;
        }
        self.title_told = true;
        self.held_title = None;
        self.say(
            SessionUpdate::SessionInfoUpdate(SessionInfoUpdate::new().title(title)),
            said,
        );
    }

    // Turns.

    fn ended(&mut self, closing: &TurnClosing, said: &mut Vec<Said>) {
        // A call still running when its turn ends never ran. A stop the client asked for is the
        // client's to mark, as the protocol has it do for every call unfinished at a cancel.
        self.close_unrun(closing.ending.reason == Some(CancelReason::Client), said);
        self.calls.clear();
        let opening = self.turn.take();
        let stopped = !std::mem::take(&mut self.host_stops).is_empty();
        let failure = closing
            .failure
            .as_deref()
            .map(|error| acp_error_text(error, self.relay_provider_errors))
            .or_else(|| recorded_sentence(closing.ending.error.as_ref()));
        // An out-of-band turn has no `session/prompt` response to carry how it ended.
        if let Some(what) = opening.as_ref().and_then(out_of_band) {
            match closing.ending.status {
                TurnStatus::Succeeded => {}
                TurnStatus::Canceled => {
                    self.say_notice(
                        meka_base::ports::Notice::info(format!("{what} was interrupted.")),
                        said,
                    );
                }
                TurnStatus::Failed => {
                    let text = failure.clone().unwrap_or_default();
                    self.say_notice(
                        meka_base::ports::Notice::warn(format!("{what} failed: {text}")),
                        said,
                    );
                }
            }
        }
        self.say_waiting(Some(closing), said);
        if let Some(title) = self.held_title.take() {
            self.tell_title(title, said);
        }
        let usage = usage_of(&closing.tree_usage);
        let answer = match closing.ending.status {
            // A turn the editor's cancel or close stopped, a compaction a person asked for that
            // went on to its summary among them, or one that failed on its way out: the protocol
            // answers a canceled prompt `cancelled` however its work ended, and the turn's own
            // updates have told what it made.
            _ if stopped => Ok(cancelled(usage.clone())),
            TurnStatus::Succeeded => Ok(PromptResponse::new(acp_stop_reason(
                closing
                    .ending
                    .stop_reason
                    .unwrap_or(meka_base::conversation::StopReason::EndTurn),
            ))
            .usage(usage.clone())),
            TurnStatus::Canceled => Ok(cancelled(usage.clone())),
            TurnStatus::Failed => Err(match closing.failure.as_deref() {
                Some(error) => acp_error_for(error, self.relay_provider_errors),
                None => internal_error(failure.unwrap_or_default()),
            }),
        };
        said.push(Said::Ended(Box::new(TurnAnswer {
            turn: closing.turn_id,
            answer,
            usage,
        })));
    }

    /// Close every call still running as one that never ran, or, when the editor marks them
    /// itself (`quietly`), let their views go.
    fn close_unrun(&mut self, quietly: bool, said: &mut Vec<Said>) {
        for card in self.call_ids.abandon_running() {
            if quietly {
                self.tools.remove(&card);
                self.live.remove(&card);
            } else {
                self.say_unrun(card, said);
            }
        }
    }

    /// Let go of what the card of a call that never ran was drawn with, and close it as failed.
    fn say_unrun(&mut self, card: String, said: &mut Vec<Said>) {
        self.tools.remove(&card);
        let terminal = self.live.remove(&card).map(|view| view.mode);
        self.say(unrun_update(card, terminal), said);
    }

    // Parts.

    /// Mark `message` as drawn from its parts, and give the `messageId` a chunk of it carries,
    /// minted at its first part.
    fn drawing(&mut self, message: MessageRef) -> MessageId {
        self.drawn
            .entry(message)
            .or_insert_with(stream_message_id)
            .clone()
    }

    fn part(&mut self, part: &PartEvent, said: &mut Vec<Said>) {
        match part {
            PartEvent::Started { part, kind } => {
                self.drawing(part.message);
                if let PartKind::ToolResult { call } = kind {
                    self.calls.insert(*part, call.clone());
                }
            }
            PartEvent::Delta { part, delta } => {
                let message_id = self.drawing(part.message);
                self.delta(part, delta, &message_id, said);
            }
            PartEvent::Completed { part, block, live } => {
                let message_id = self.drawing(part.message);
                match (&**block, live) {
                    (
                        MekaBlock::ToolUse {
                            id, name, input, ..
                        },
                        live,
                    ) => {
                        let summary = match live {
                            Some(meka_runtime::event::LiveExtras::ToolUse { display_summary }) => {
                                display_summary.clone()
                            }
                            _ => None,
                        };
                        self.call_opened(id, name, input, summary.as_deref(), true, said);
                    }
                    (
                        MekaBlock::ToolResult {
                            tool_use_id,
                            content,
                            is_error,
                            display,
                        },
                        live,
                    ) => {
                        self.calls.remove(part);
                        let metadata = match live {
                            Some(meka_runtime::event::LiveExtras::ToolResult(metadata)) => {
                                Some(metadata.clone())
                            }
                            _ => None,
                        };
                        self.call_answered(
                            tool_use_id,
                            content,
                            *is_error,
                            display.as_ref(),
                            metadata,
                            said,
                        );
                    }
                    // Its words were said as they streamed.
                    (MekaBlock::Thinking { .. }, _)
                        if self.thought == Some(Thought::Said(*part)) =>
                    {
                        self.thought = None;
                    }
                    (block, _) => {
                        let mut after_thought = self.after_thought;
                        if let Some(update) = reply_update(block, &message_id, &mut after_thought) {
                            self.say(update, said);
                        }
                    }
                }
            }
            PartEvent::Dropped { part } => {
                // A call nothing will run: its card, when it was shown, closes as failed. Under the
                // host's stop it is the turn's end that settles it: a stop the editor asked for
                // leaves to the editor every call unfinished at it.
                if self.is_host_stopped() {
                    return;
                }
                if let Some(call) = self.calls.remove(part)
                    && let Some(card) = self.call_ids.close_running(&call)
                {
                    self.say_unrun(card, said);
                }
            }
        }
    }

    /// What `delta` of `part` tells the editor, its words and reasoning as chunks of the message
    /// `message_id`.
    fn delta(
        &mut self,
        part: &PartRef,
        delta: &PartDelta,
        message_id: &MessageId,
        said: &mut Vec<Said>,
    ) {
        match delta {
            PartDelta::Text(text) => self.say(words_chunk(text, message_id), said),
            // A thought's first words start apart from a thought before it. What it opens with
            // that is blank waits for words to read and goes with them, so a thought with none
            // says nothing, as its replay does, and one with words says all it holds.
            PartDelta::Reasoning(text) if self.thought == Some(Thought::Said(*part)) => {
                self.say(thought_chunk(text, message_id, false), said);
            }
            PartDelta::Reasoning(text) => {
                let mut words = match self.thought.take() {
                    Some(Thought::Blank(held, blank)) if held == *part => blank,
                    _ => String::new(),
                };
                words.push_str(text);
                self.thought = Some(if meka_base::text::is_blank(text) {
                    Thought::Blank(*part, words)
                } else {
                    let update = thought_chunk(&words, message_id, self.after_thought);
                    self.say(update, said);
                    Thought::Said(*part)
                });
            }
            // A running estimate drawn over and replaced would leave a trail of stale figures in a
            // thread of chunks.
            PartDelta::ReasoningEstimate(_) => {}
            PartDelta::Output(chunk) => {
                let Some(card) = self
                    .calls
                    .get(part)
                    .and_then(|call| self.call_ids.running(call))
                else {
                    return;
                };
                let Some(view) = self.live.get_mut(&card) else {
                    return;
                };
                let mode = view.mode;
                if let Some(text) = view.append(chunk) {
                    self.say(
                        SessionUpdate::ToolCallUpdate(live_output_update(&card, mode, &text)),
                        said,
                    );
                }
            }
            // ACP has no primitive for a tool's progress; `-v` shows it.
            PartDelta::Progress {
                server,
                tool,
                progress,
                total,
                message,
            } => {
                let total = total.map(|total| format!("/{total}")).unwrap_or_default();
                let message = message
                    .as_deref()
                    .map(|message| format!(", {message}"))
                    .unwrap_or_default();
                tracing::info!("MCP '{server}' {tool} progress: {progress}{total}{message}");
            }
            // A sub-agent is one call, and its progress is that call's content, which the client
            // replaces whole on each update.
            PartDelta::Activity(summary) => {
                let Some(card) = self
                    .calls
                    .get(part)
                    .and_then(|call| self.call_ids.current(call))
                else {
                    return;
                };
                let fields =
                    ToolCallUpdateFields::new().content(vec![text_content_block(summary.clone())]);
                self.say(
                    SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(card, fields)),
                    said,
                );
            }
        }
    }

    /// A call's card, as it starts: live, with its terminal claimed up front, since a terminal has
    /// to be announced before any output names it. What the card was sent as.
    fn call_opened(
        &mut self,
        id: &str,
        name: &str,
        input: &serde_json::Value,
        display_summary: Option<&str>,
        live: bool,
        said: &mut Vec<Said>,
    ) -> String {
        let card = self.call_ids.open(id);
        self.tools.insert(card.clone(), name.to_string());
        let mut call = ToolCall::new(card.clone(), tool_call_title(name, display_summary))
            .kind(tool_kind_for(name))
            .status(ToolCallStatus::InProgress)
            .locations(tool_locations(name, input, &self.cwd))
            .raw_input(input.clone());
        if live && streams_output(name) {
            let mode = if self.client.renders_agent_terminals() {
                LiveOutputMode::Terminal
            } else {
                LiveOutputMode::Text
            };
            if mode == LiveOutputMode::Terminal {
                call = call
                    .content(vec![ToolCallContent::Terminal(Terminal::new(card.clone()))])
                    .meta(terminal_meta(
                        META_TERMINAL_INFO,
                        serde_json::json!({ "terminal_id": card, "cwd": self.cwd.get() }),
                    ));
            }
            self.live.insert(card.clone(), LiveOutput::new(mode));
        }
        self.say(SessionUpdate::ToolCall(call), said);
        card
    }

    /// A call's result, closing its card: what a live view showed, and the live run's metadata,
    /// when there are any.
    fn call_answered(
        &mut self,
        id: &str,
        content: &[ToolResultContent],
        is_error: bool,
        display: Option<&meka_base::conversation::ResultDisplay>,
        metadata: Option<ToolOutputMetadata>,
        said: &mut Vec<Said>,
    ) {
        let card = self.call_ids.close(id);
        let name = self.tools.remove(&card).unwrap_or_default();
        let live = self.live.remove(&card);
        let status = if is_error {
            ToolCallStatus::Failed
        } else {
            ToolCallStatus::Completed
        };
        let mut fields = ToolCallUpdateFields::new().status(status);
        let mut meta = None;
        if let Some(LiveOutput {
            mode: LiveOutputMode::Terminal,
            ..
        }) = live
        {
            // The terminal stays the call's content: it holds the whole scrollback already.
            fields = fields.content(vec![ToolCallContent::Terminal(Terminal::new(card.clone()))]);
            meta = Some(terminal_meta(
                META_TERMINAL_EXIT,
                serde_json::json!({
                    "terminal_id": card,
                    "exit_code": command_exit_code(&metadata, is_error),
                    "signal": command_signal(&metadata),
                }),
            ));
        } else {
            fields = fields.content(completion_content_after_live_text(
                live.as_ref().map(|view| view.text.as_str()),
                &name,
                content,
                metadata,
                display,
            ));
        }
        if let Ok(raw) = serde_json::to_value(content) {
            fields = fields.raw_output(raw);
        }
        let mut update = ToolCallUpdate::new(card, fields);
        if let Some(meta) = meta {
            update = update.meta(meta);
        }
        self.say(SessionUpdate::ToolCallUpdate(update), said);
    }

    // Rows.

    fn recorded(&mut self, recorded: &Recorded, said: &mut Vec<Said>) {
        // A copy a compaction kept was drawn where it was first said.
        if recorded.written_in != recorded.turn_id {
            return;
        }
        self.row(recorded, Drawn::Live, said);
    }

    fn row(&mut self, recorded: &Recorded, drawn: Drawn<'_>, said: &mut Vec<Said>) {
        match &recorded.row {
            Row::Message { body, reply } => {
                let interrupted = std::mem::take(&mut self.interrupted);
                if body.role == Role::Assistant {
                    self.interrupted = reply.as_ref().is_some_and(|reply| {
                        reply.cut == Some(meka_base::conversation::ReplyCut::Interrupted)
                    });
                }
                let previewed = match &recorded.preview {
                    Some(Preview::Message(message)) => self.drawn.remove(message).is_some(),
                    _ => false,
                };
                match body.role {
                    Role::Assistant => {
                        if !previewed {
                            let cut = reply.as_ref().is_some_and(|reply| reply.cut.is_some());
                            self.reply_row(body, &row_message_id(recorded.position), cut, said);
                        }
                        // What the provider said about a stop that left the reply unfinished: the
                        // protocol's stop reasons are a closed set with no words beside them, so
                        // it is told as a notice, live and on a replay.
                        if let Some(explanation) = reply
                            .as_ref()
                            .and_then(|reply| reply.stop.as_ref())
                            .and_then(meka_base::conversation::Stop::said_explanation)
                        {
                            self.say_notice(meka_base::ports::Notice::warn(explanation), said);
                        }
                    }
                    Role::User => {
                        let from = said.len();
                        self.user_row(recorded, body, previewed, drawn, said);
                        // A nudge's stage direction and an interrupt's advisory are told after the
                        // row of what they brought in, and are read ahead of it.
                        let awaited = if meka_host::render::nudge_direction(body).is_some() {
                            Some(NoticeKind::StageDirection)
                        } else {
                            interrupted.then_some(NoticeKind::Advisory)
                        };
                        if let (Drawn::Live, Some(awaited)) = (drawn, awaited)
                            && said.len() > from
                        {
                            self.held_echo = Some((said.split_off(from), awaited));
                        }
                    }
                }
            }
            Row::Compaction { record, generation } => match (&recorded.preview, drawn) {
                (Some(Preview::Compaction(id)), Drawn::Live) => {
                    self.open_unless_opened(id, record.trigger, said);
                    let update =
                        compacted_update(&self.client, id.clone(), record, *generation, true);
                    self.say(update, said);
                }
                // Said as the live run said it, then the calls its checkpoint made, never as the
                // summary's words in a user turn.
                _ => {
                    let id = format!("replayed-{generation}");
                    let update =
                        compacted_update(&self.client, id.clone(), record, *generation, false);
                    self.say(update, said);
                    for call in checkpoint_calls(&id, &record.checkpoint, &self.cwd) {
                        self.say(SessionUpdate::ToolCall(call), said);
                    }
                }
            },
            Row::CompactionFailed {
                failure,
                interrupted,
            } => {
                let error = failure
                    .error
                    .as_ref()
                    .map(|error| error.sentence(MekaError::sentence))
                    .unwrap_or_default();
                let id = match (&recorded.preview, drawn) {
                    (Some(Preview::Compaction(id)), Drawn::Live) => {
                        self.open_unless_opened(id, failure.trigger, said);
                        id.clone()
                    }
                    // Opened and closed as the live run opened and closed it, with the calls its
                    // checkpoint made on the way.
                    _ => {
                        let id = format!("replayed-failed-{}", recorded.position.0);
                        let update =
                            compaction_started_update(&self.client, id.clone(), failure.trigger);
                        self.say(update, said);
                        for call in checkpoint_calls(&id, &failure.checkpoint, &self.cwd) {
                            self.say(SessionUpdate::ToolCall(call), said);
                        }
                        id
                    }
                };
                let update = compaction_failed_update(
                    &self.client,
                    id,
                    failure.trigger,
                    error,
                    *interrupted,
                );
                self.say(update, said);
            }
            // Said live by the `/rewind` that made it, and where it was on a replay, as the screen
            // says it.
            Row::Rewind { turns, .. } => {
                if let Drawn::Stored(_) = drawn {
                    let line = meka_host::rewound_note(*turns);
                    self.say(super::prompt::line_update(&line), said);
                }
            }
            Row::Join { rows } => {
                self.interrupted = true;
                if let Some((position, blocks)) = self.last_user_row.take()
                    && rows.iter().any(|taken| taken.contains(&position))
                {
                    self.taken = blocks;
                }
            }
        }
    }

    /// A reply as a replay says it, or as a live row no part drew, its words and thoughts as
    /// chunks of the message `message_id`. A call of a reply cut before it ended never ran, and no
    /// result follows it: its card opens and closes as failed here.
    fn reply_row(
        &mut self,
        body: &Message,
        message_id: &MessageId,
        cut: bool,
        said: &mut Vec<Said>,
    ) {
        // A call no result followed before this answer never got one. A reply cut for what came
        // in is written ahead of the results its turn took back to join with that, so the calls
        // open at one are not closed by it: their results follow.
        if !cut {
            self.close_unrun(false, said);
        }
        self.after_thought = false;
        for block in &body.content {
            let mut after_thought = self.after_thought;
            if let Some(update) = reply_update(block, message_id, &mut after_thought) {
                self.say(update, said);
                continue;
            }
            match block {
                // The call a cut found unfinished was never shown, a card opening once its call is
                // written. It is recorded as one whose arguments Meka could not read, and the
                // record does not tell it from a call written whole with such arguments, so
                // neither is replayed.
                MekaBlock::ToolUse {
                    unparsed: Some(_), ..
                } if cut => {}
                MekaBlock::ToolUse {
                    id, name, input, ..
                } => {
                    // The live card's title, read off the call alone.
                    let summary = meka_runtime::event::resolve_primary_param(name, input);
                    let card = self.call_opened(id, name, input, summary.as_deref(), false, said);
                    // Closed where it opened, and by its card: under the provider's id an earlier
                    // call may still await its result.
                    if cut {
                        self.call_ids.close_card(id, &card);
                        self.say_unrun(card, said);
                    }
                }
                _ => {}
            }
        }
    }

    /// A user row. Live, only what the editor did not send and has not been shown: the inbox and
    /// scheduled blocks, and the cards of what reported; its results, when no part drew them.
    /// Stored, all of it.
    fn user_row(
        &mut self,
        recorded: &Recorded,
        body: &Message,
        previewed: bool,
        drawn: Drawn<'_>,
        said: &mut Vec<Said>,
    ) {
        let mut taken = std::mem::take(&mut self.taken);
        let message_id = row_message_id(recorded.position);
        if let Drawn::Live = drawn {
            self.last_user_row = Some((recorded.position, body.content.clone()));
        }
        // A nudge is Meka's words: said as the stage direction the live screen said, on a replay.
        if let Drawn::Stored(_) = drawn
            && let Some(note) = meka_host::render::nudge_direction(body)
        {
            self.say_notice(
                meka_base::ports::Notice::stage_direction(NoticeLevel::Info, note.to_string()),
                said,
            );
        }
        for block in &body.content {
            // What the row a `Join` took held is in the editor's thread already.
            if let Some(at) = taken.iter().position(|held| held == block) {
                taken.remove(at);
                continue;
            }
            match (block, drawn) {
                (MekaBlock::BackgroundReport { task_ids, .. }, _) => {
                    let known: Vec<BackgroundTask> = match drawn {
                        Drawn::Stored(stored) => stored.tasks.to_vec(),
                        Drawn::Live => task_ids
                            .iter()
                            .filter_map(|id| self.tasks.remove(id))
                            .collect(),
                    };
                    for call in background_report_calls(&known, task_ids) {
                        self.say(SessionUpdate::ToolCall(call), said);
                    }
                }
                (
                    MekaBlock::Inbox { text, .. } | MekaBlock::Scheduled { text, .. },
                    Drawn::Live,
                ) => {
                    self.say(out_of_band_prompt_update(text, &message_id), said);
                }
                (
                    MekaBlock::ToolResult {
                        tool_use_id,
                        content,
                        is_error,
                        display,
                    },
                    drawn,
                ) if !previewed => {
                    let content = match drawn {
                        Drawn::Stored(stored) => inlined_results(content, stored.images),
                        Drawn::Live => content.clone(),
                    };
                    self.call_answered(
                        tool_use_id,
                        &content,
                        *is_error,
                        display.as_ref(),
                        None,
                        said,
                    );
                }
                (block, Drawn::Stored(stored)) => {
                    self.stored_user_block(block, &message_id, stored, said);
                }
                (_, Drawn::Live) => {}
            }
        }
    }

    /// One block of a user row on a replay, other than a report or a result: what it holds of the
    /// user's as chunks of the message `message_id`.
    fn stored_user_block(
        &mut self,
        block: &MekaBlock,
        message_id: &MessageId,
        stored: &Stored<'_>,
        said: &mut Vec<Said>,
    ) {
        let user_text =
            |text: String| user_chunk(ContentBlock::Text(TextContent::new(text)), message_id);
        match block {
            MekaBlock::Text { text, .. } => {
                if !text.is_empty() {
                    self.say(user_text(text.clone()), said);
                }
            }
            // A skill by the command an editor invokes it with; an MCP prompt, which an editor has
            // no command for, by the stage direction the screen says. The words typed with it
            // follow either way.
            MekaBlock::Invocation {
                kind,
                name,
                directive,
                ..
            } => {
                let words = match kind {
                    InvocationKind::Skill => format!("/{name} {directive}").trim_end().to_string(),
                    InvocationKind::McpPrompt => {
                        self.say_notice(
                            meka_base::ports::Notice::stage_direction(
                                NoticeLevel::Info,
                                kind.direction(name),
                            ),
                            said,
                        );
                        directive.trim().to_string()
                    }
                };
                if !words.is_empty() {
                    self.say(user_text(words), said);
                }
            }
            // The mention the editor sent, where it sent it, without the contents.
            MekaBlock::Resource { uri, name, .. } => self.say(
                user_chunk(
                    ContentBlock::ResourceLink(ResourceLink::new(name.clone(), uri.clone())),
                    message_id,
                ),
                said,
            ),
            MekaBlock::Inbox { text, .. } | MekaBlock::Scheduled { text, .. } => {
                self.say(user_text(text.clone()), said);
            }
            // An image whose bytes the store holds; one it does not is skipped rather than sent
            // empty.
            MekaBlock::Image { source } => {
                if let ImageSource::Base64 { media_type, data } = inlined(source, stored.images) {
                    self.say(
                        user_chunk(
                            ContentBlock::Image(ImageContent::new(data, media_type)),
                            message_id,
                        ),
                        said,
                    );
                }
            }
            _ => {}
        }
    }

    fn checkpoint_called(&mut self, call: &CheckpointCall, said: &mut Vec<Said>) {
        let card = checkpoint_call(
            call.id.clone(),
            &call.name,
            &call.input,
            Some((&call.content, call.is_error, call.display.as_ref())),
            &self.cwd,
        );
        // A call put to the client has the card its prompt opened.
        let update = if self.prompted.remove(call.id.as_str()) {
            SessionUpdate::ToolCallUpdate(ToolCallUpdate::from(card))
        } else {
            SessionUpdate::ToolCall(card)
        };
        self.say(update, said);
    }

    // Records.

    fn inbox(&mut self, change: &InboxChange) {
        let failure = change
            .failure
            .as_deref()
            .map(|error| acp_error_text(error, self.relay_provider_errors));
        let held = if change.withdrawal == Some(Withdrawal::GivenUp) {
            &mut self.waiting.given_up
        } else if change.is_put_off() {
            &mut self.waiting.put_off
        } else {
            return;
        };
        held.push(change.item.clone());
        if self.waiting.failure.is_none() {
            self.waiting.failure = failure;
        }
    }

    /// Say what an inbox turn's failure left, once that turn has ended (`closing`), or with none
    /// running: the failure itself when no turn's end said it, then each item given up on, then
    /// the put-offs in one notice.
    fn say_waiting(&mut self, closing: Option<&TurnClosing>, said: &mut Vec<Said>) {
        let waiting = std::mem::take(&mut self.waiting);
        if waiting.given_up.is_empty() && waiting.put_off.is_empty() {
            return;
        }
        if closing.is_none()
            && let Some(text) = waiting.failure.clone()
        {
            let items: Vec<InboxItem> = waiting
                .given_up
                .iter()
                .chain(&waiting.put_off)
                .cloned()
                .collect();
            let what = match meka_base::inbox::fired_schedules(&items) {
                Some(schedules) => scheduled(&schedules),
                None => "The inbox turn".to_string(),
            };
            self.say_notice(
                meka_base::ports::Notice::warn(format!("{what} failed: {text}")),
                said,
            );
        }
        for item in &waiting.given_up {
            let reason = item.failure.as_deref().unwrap_or_default();
            self.say_notice(
                meka_base::ports::Notice::warn(meka_host::render::give_up_notice(item, reason)),
                said,
            );
        }
        if let Some(not_before) = waiting.put_off.iter().find_map(|item| item.not_before) {
            self.say_notice(
                meka_base::ports::Notice::info(meka_host::render::deferral_notice(
                    &waiting.put_off,
                    not_before,
                )),
                said,
            );
        }
    }

    fn session(&mut self, record: &SessionRecord, said: &mut Vec<Said>) {
        let was = std::mem::replace(&mut self.record, record.clone());
        let now = &record.settings;
        if now.directory != was.settings.directory {
            self.cwd.set(now.directory.clone());
        }
        let mut changed = |mark: Mark, differs: bool| {
            if !differs {
                return false;
            }
            match self.marks.iter().position(|marked| *marked == mark) {
                Some(at) => {
                    self.marks.remove(at);
                    false
                }
                None => true,
            }
        };
        let level = changed(Mark::Level(now.level), now.level != was.settings.level);
        let approvals = changed(
            Mark::Approvals(now.approvals),
            now.approvals != was.settings.approvals,
        );
        let profile = changed(
            Mark::Profile(now.profile.clone()),
            now.profile != was.settings.profile,
        );
        let project = changed(
            Mark::Project(now.project.clone()),
            now.project != was.settings.project,
        );
        if level {
            self.say(
                SessionUpdate::CurrentModeUpdate(CurrentModeUpdate::new(mode_id_for(now.level))),
                said,
            );
        }
        if level || approvals || profile || project {
            said.push(Said::Options(Box::new(now.clone())));
        }
        // The first title, said once the turn that derived it has ended.
        let title = |record: &SessionRecord| {
            record
                .row
                .as_ref()
                .map(|row| row.title.clone())
                .unwrap_or_default()
        };
        let (before, after) = (title(&was), title(record));
        if before.is_empty() && !after.is_empty() && !self.title_told {
            if self.turn.is_some() {
                self.held_title = Some(after);
            } else {
                self.tell_title(after, said);
            }
        }
    }

    // Prompts.

    fn opened(&mut self, prompt: &Prompt, said: &mut Vec<Said>) {
        let PromptKind::Approval {
            tool_name,
            input,
            primary_param,
            call,
        } = &prompt.kind
        else {
            said.push(Said::Ask(Box::new(Ask {
                prompt: prompt.clone(),
                card: None,
            })));
            return;
        };
        // The call the editor shows turns to awaiting confirmation. One it was never shown is
        // opened first, so the request names a call the client knows: a checkpoint's, under the
        // id the compaction completes it by, or a card of the prompt's own.
        let asker = self
            .record
            .id()
            .filter(|session| *session != prompt.asked_by)
            .map(|_| prompt.asked_by);
        // A sub-agent's calls are on its own stream, never on this editor's: its prompt has a card
        // of its own.
        let call = call.as_ref().filter(|_| asker.is_none());
        let (card, announced, owned) = match call {
            Some(PromptedCall::Announced(id)) => (
                self.call_ids.current(id).unwrap_or_else(|| id.clone()),
                true,
                false,
            ),
            Some(PromptedCall::Unannounced(id)) => (id.clone(), false, false),
            None => (format!("permission-{}", prompt.id.0), false, true),
        };
        let title = format!(
            "{}{}",
            meka_base::ports::approval_asker(asker),
            tool_call_title(tool_name, primary_param.as_deref()),
        );
        if !announced {
            if owned {
                self.owned.insert(prompt.id, Owned {
                    card: card.clone(),
                    tool: tool_name.clone(),
                });
            } else {
                self.prompted.insert(card.clone());
            }
            self.say(
                SessionUpdate::ToolCall(
                    ToolCall::new(card.clone(), title.clone())
                        .kind(tool_kind_for(tool_name))
                        .status(ToolCallStatus::Pending)
                        .content(vec![text_content_block(approval_arguments_block(input))])
                        .raw_input(input.clone()),
                ),
                said,
            );
        }
        said.push(Said::Ask(Box::new(Ask {
            prompt: prompt.clone(),
            card: Some((card, title)),
        })));
    }

    fn prompt_closed(&mut self, id: PromptId, outcome: &PromptOutcome, said: &mut Vec<Said>) {
        if let Some(Owned { card, tool }) = self.owned.remove(&id) {
            // Said as the screen says the answer, since the card stands for the question. A stop
            // the host made is the editor's to mark, as it marks every call unfinished at a cancel.
            let fields = match outcome {
                PromptOutcome::Answered(Answer::Approval(answer)) => {
                    let allowed = matches!(
                        answer,
                        ApprovalAnswer::Allow | ApprovalAnswer::AllowForTheSession
                    );
                    let for_the_session = matches!(
                        answer,
                        ApprovalAnswer::AllowForTheSession | ApprovalAnswer::DenyForTheSession
                    );
                    Some(
                        ToolCallUpdateFields::new()
                            .status(if allowed {
                                ToolCallStatus::Completed
                            } else {
                                ToolCallStatus::Failed
                            })
                            .content(vec![text_content_block(
                                meka_base::ports::approval_answered(
                                    &tool,
                                    allowed,
                                    for_the_session,
                                ),
                            )]),
                    )
                }
                PromptOutcome::Canceled if self.is_host_stopped() => None,
                PromptOutcome::Answered(Answer::Elicitation(_))
                | PromptOutcome::Expired
                | PromptOutcome::Canceled => {
                    Some(ToolCallUpdateFields::new().status(ToolCallStatus::Failed))
                }
            };
            if let Some(fields) = fields {
                self.say(
                    SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(card, fields)),
                    said,
                );
            }
        }
        said.push(Said::Closed {
            prompt: id,
            expired: matches!(outcome, PromptOutcome::Expired),
        });
    }
}

/// The `usage_update` the gauge is, once the window is known: a window of zero is not a small one.
fn usage(used: u64, window: Option<u64>) -> Option<SessionUpdate> {
    window
        .filter(|window| *window > 0)
        .map(|window| SessionUpdate::UsageUpdate(UsageUpdate::new(used, window)))
}

/// The card of a call that never ran, closed as failed, with the terminal it opened ended.
fn unrun_update(card: String, view: Option<LiveOutputMode>) -> SessionUpdate {
    let mut update = ToolCallUpdate::new(
        card.clone(),
        ToolCallUpdateFields::new().status(ToolCallStatus::Failed),
    );
    if view == Some(LiveOutputMode::Terminal) {
        update = update.meta(terminal_meta(
            META_TERMINAL_EXIT,
            serde_json::json!({ "terminal_id": card, "exit_code": null, "signal": null }),
        ));
    }
    SessionUpdate::ToolCallUpdate(update)
}

/// A notice of the runtime's as the port's builders word it. A redaction is an advisory; a form or
/// a link nobody could show is declined in the port's own words for it.
fn editor_notice(notice: &Notice) -> meka_base::ports::Notice {
    let kind = match &notice.kind {
        NoticeKind::StageDirection => meka_base::ports::NoticeKind::StageDirection,
        NoticeKind::NobodyToAsk {
            unasked: Unasked::Form { server },
            ..
        } => {
            return meka_base::ports::Notice::elicitation_declined(
                server,
                "the client does not support form elicitation",
            );
        }
        NoticeKind::NobodyToAsk {
            unasked: Unasked::Url { server },
            ..
        } => {
            return meka_base::ports::Notice::elicitation_declined(
                server,
                "the client does not support url elicitation",
            );
        }
        NoticeKind::Advisory | NoticeKind::Redaction | NoticeKind::NobodyToAsk { .. } => {
            meka_base::ports::NoticeKind::Advisory
        }
    };
    meka_base::ports::Notice {
        level: notice.level,
        text: notice.text.clone(),
        kind,
        redaction: None,
    }
}

/// What a turn the editor did not open is called in the notice of how it ended; none for the
/// editor's own, whose `session/prompt` response says it.
fn out_of_band(opening: &TurnOpening) -> Option<String> {
    match (&opening.opened_on, opening.source) {
        (OpenedOn::Schedules { schedules, .. }, _) => Some(scheduled(schedules)),
        (_, TurnSource::Schedule) => Some("The scheduled turn".to_string()),
        (_, TurnSource::Inbox) => Some("The inbox turn".to_string()),
        (_, TurnSource::Background) => Some("The background outcome report".to_string()),
        (_, TurnSource::Client | TurnSource::Compaction | TurnSource::Parent) => None,
    }
}

/// A turn opened on the fires of `schedules`, as its notice names it.
fn scheduled(schedules: &[String]) -> String {
    match schedules {
        [schedule] => format!(
            "Schedule '{}'",
            schedule
                .get(..meka_base::text::ID_PREFIX)
                .unwrap_or(schedule)
        ),
        _ => "The scheduled turn".to_string(),
    }
}

/// The words a turn's record keeps of what it failed on, for an end read with no live error.
fn recorded_sentence(error: Option<&TurnError>) -> Option<String> {
    error.map(|error| error.failure.sentence(MekaError::sentence))
}

/// `source` with its bytes, when `images` holds them.
fn inlined(source: &ImageSource, images: &HashMap<String, Blob>) -> ImageSource {
    match source {
        ImageSource::Blob {
            hash, media_type, ..
        } => match images.get(hash) {
            Some(blob) => ImageSource::Base64 {
                media_type: media_type.clone(),
                data: base64::engine::general_purpose::STANDARD.encode(&blob.bytes),
            },
            None => source.clone(),
        },
        ImageSource::Base64 { .. } => source.clone(),
    }
}

/// A stored result's content with the bytes of its images, as a replay shows the picture the
/// model saw.
fn inlined_results(
    content: &[ToolResultContent],
    images: &HashMap<String, Blob>,
) -> Vec<ToolResultContent> {
    content
        .iter()
        .map(|part| match part {
            ToolResultContent::Image { source } => ToolResultContent::Image {
                source: inlined(source, images),
            },
            other => other.clone(),
        })
        .collect()
}

/// How the client shows a running command's output, which decides what one update carries.
///
/// The two modes are not cosmetic variants of each other. In [`Self::Terminal`] the client renders
/// agent-owned terminals and owns a scrollback that Meka appends to, so an update carries only the
/// bytes not yet sent and the whole output is available at the far end. In [`Self::Text`] the
/// client can only replace a block of text, so Meka keeps the running output itself and re-sends a
/// window of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LiveOutputMode {
    /// The client appends what it is sent.
    Terminal,
    /// The client replaces what it shows with what it is sent.
    Text,
}

/// Whether a tool's output is relayed while it runs. Only `shell_execute` emits
/// [`meka_base::ports::EngineEvent::ToolCallOutputDelta`], and it is the one tool whose result
/// can be minutes away; a live view opened for anything else would show nothing.
fn streams_output(tool_name: &str) -> bool {
    tool_name == "shell_execute"
}

/// Per-tool-call state for relaying a running command's output.
pub(crate) struct LiveOutput {
    mode: LiveOutputMode,
    /// Text still to show. In [`LiveOutputMode::Text`] this is the whole (tail-capped) output,
    /// re-sent with every delta. In [`LiveOutputMode::Terminal`] it holds a delta only while
    /// [`LiveOutput::append`] hands it over, and is empty between deltas, because the client keeps
    /// the scrollback.
    text: String,
}

/// How much of the tail to keep visible while a command runs, in [`LiveOutputMode::Text`] only.
/// That mode re-sends its whole buffer with every delta, so an uncapped buffer would make a chatty
/// command cost quadratic in its own output. The terminal mode appends and needs no cap.
const LIVE_OUTPUT_TAIL_BYTES: usize = 8 * meka_base::text::KIB;

impl LiveOutput {
    /// A view that holds nothing yet, for a client that shows output as `mode` says.
    pub(crate) fn new(mode: LiveOutputMode) -> Self {
        Self {
            mode,
            text: String::new(),
        }
    }

    /// Append a delta and return what to send now: in terminal mode the delta, none when it is
    /// empty; in text mode the whole tail held. There is no throttle here: the runtime's sink
    /// paces a command's output, coalescing it per call and sending what it held ahead of the
    /// call's result.
    pub(crate) fn append(&mut self, chunk: &str) -> Option<String> {
        self.keep(chunk);
        match self.mode {
            // Appending: hand over the delta and hold nothing, so the same bytes are never sent
            // twice.
            LiveOutputMode::Terminal => {
                if self.text.is_empty() {
                    None
                } else {
                    Some(std::mem::take(&mut self.text))
                }
            }
            LiveOutputMode::Text => Some(self.text.clone()),
        }
    }

    /// Hold `chunk` with what is held, keeping only the tail a text view shows.
    fn keep(&mut self, chunk: &str) {
        self.text.push_str(chunk);
        if self.mode == LiveOutputMode::Text && self.text.len() > LIVE_OUTPUT_TAIL_BYTES {
            let mut cut = self.text.len() - LIVE_OUTPUT_TAIL_BYTES;
            // A byte count can land inside a multi-byte character, and both slicing and draining
            // there panic. Advance to a boundary before either.
            while cut < self.text.len() && !self.text.is_char_boundary(cut) {
                cut += 1;
            }
            // Prefer opening the view at a line start rather than mid-line.
            if let Some(offset) = self.text[cut..].find('\n') {
                cut += offset + 1;
            }
            self.text.drain(..cut);
        }
    }
}

#[cfg(test)]
mod tests;
