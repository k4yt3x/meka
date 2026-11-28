//! What a session's engine, its tools and its MCP client say and ask of whoever is watching: the
//! three ports a session's runtime implements ([`Events`], [`Asks`], [`Files`]), the events and
//! questions that cross them, and [`Unattended`], the stand-in where nobody is.
//!
//! The runtime's sink is the [`Events`] every host's sessions run on, and its asker their [`Asks`]
//! and [`Files`]; every host draws from the events the runtime publishes, so a new surface observes
//! those events without touching the engine.
//!
//! The event-based shape mirrors ACP's `session/update` notification: one channel for every kind of
//! agent-emitted output, discriminated by the [`EngineEvent`] variant.

use std::{collections::HashSet, path::Path, sync::Mutex};

use async_trait::async_trait;
use uuid::Uuid;

use crate::{checklist::ChecklistItem, stats::TokenUsage};

/// How long a host with a client on the far side waits for an approval answer before denying.
///
/// One figure for ACP and HTTP, because the thing being waited on is the same on both: a human
/// reading a prompt and deciding. It is a backstop against a client that will never answer at all
/// (an editor whose UI thread has wedged, a headless harness that speaks the protocol but shows no
/// prompt), not a deadline on the user, so it is generous. A prompt still open after this long has
/// been abandoned, and the turn holding the session's runtime open for it blocks everything queued
/// behind it. The screen has no such backstop: a human is at the keyboard, and Ctrl+D or `n` is how
/// they leave a prompt.
pub const APPROVAL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30 * 60);

/// How long an MCP server's elicitation stays answerable before it is declined for the person,
/// unless its asker says otherwise ([`Asks::elicitation_timeout`]). Shorter than an approval's
/// bound: an approval pauses a turn that is already waiting, while an elicitation holds an MCP
/// request open against a server with a patience of its own.
pub const ELICITATION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// What a session's engine, its tools and its MCP calls tell as they go: each event of its turns,
/// its compactions and its calls, in the order it happens. The session's runtime implements it and
/// turns each event into what the session tells its observers; the engine does not know who, if
/// anyone, is watching.
#[async_trait]
pub trait Events: Send + Sync {
    /// Tell `event`. An implementation tolerates any order, but may rely on a turn's
    /// [`EngineEvent::TurnStarted`] coming ahead of everything the turn does and its
    /// [`EngineEvent::TurnEnded`] after it. The engine waits on the call, so an implementation that
    /// holds it back holds the turn.
    async fn emit(&self, event: EngineEvent);

    /// Whether a provider attempt that has streamed reasoning and nothing else may be retried
    /// without anyone being shown that reasoning twice: nothing these events reach keeps streamed
    /// reasoning where a person or a client still has it once the attempt fails.
    ///
    /// Asked at each streamed [`EngineEvent::ThinkingDelta`], because reasoning is the first thing
    /// a turn produces: counting every turn that reasoned as having shown output would refuse the
    /// retry for almost any mid-turn failure, which is when an overloaded provider most needs one,
    /// and retrying one whose reasoning a client is concatenating corrupts what it rebuilds. A
    /// whole [`EngineEvent::ThinkingBlock`] needs no answer here: neither of its emitters can be
    /// followed by a retry, since the streaming one marks the turn started in the same branch and
    /// the non-streaming one emits a whole message only after the provider call has returned.
    fn may_retry_silently(&self) -> bool;
}

/// What a session's work asks a person: an approval of a call the approvals switch submits, and an
/// MCP server's elicitation. The session's runtime implements it and puts each question to the
/// observers attached to the session's root, naming the sub-agent that asks.
#[async_trait]
pub trait Asks: Send + Sync {
    /// Whether the call `request` describes may run. [`PermissionOutcome::Canceled`] is not a deny:
    /// the question was withdrawn before anyone answered it, its work stopped or everyone who could
    /// answer gone.
    async fn approve(&self, request: PermissionRequest) -> PermissionOutcome;

    /// Put an MCP server's elicitation to a person, as a form to fill or a URL to visit, and answer
    /// with what they said. The MCP client declines for the person once `prompt.deadline` passes.
    async fn elicit(&self, prompt: ElicitationPrompt) -> ElicitationResponse;

    /// How long an elicitation stays answerable before the MCP client declines it for the person:
    /// [`ELICITATION_TIMEOUT`], unless the implementation knows its client comes back to answer, as
    /// a session that answers prompts on return does. The server holds its own request open for as
    /// long as it chooses, so a longer wait is an offer, not a promise.
    fn elicitation_timeout(&self) -> std::time::Duration {
        ELICITATION_TIMEOUT
    }

    /// The session whose observers answer what is asked here, once it has an id. An MCP server's
    /// question names no call, so the MCP client puts it to the calls in flight on the server, and
    /// those of one session's tree name the same root. `None` for an implementation that answers
    /// its own questions, whose route is itself.
    fn prompts_reach(&self) -> Option<Uuid> {
        None
    }
}

/// The files a client holds for a session, an editor's buffers, which the file tools read and write
/// in place of the disk. The session's runtime implements it over the file service an observer
/// attached with.
///
/// The file tools route on the answer by one rule: a read that fails as
/// [`FrontendError::is_unservable_path`] leaves the disk as the only route, and the disk is read;
/// any other failure, and any failed write, means the client may hold the file, and the operation
/// fails rather than routing around it. Which paths a client serves differs between editors, so
/// Meka models none of them: it asks per path and believes the answer.
#[async_trait]
pub trait Files: Send + Sync {
    /// Read `path` from 1-based `line`, `limit` lines, as ACP counts them: [`Delegation::Local`]
    /// when no client serves the session's files.
    async fn read(&self, path: &Path, line: Option<u32>, limit: Option<u32>) -> Delegation<String>;

    /// Write `content` to `path`, where the read it follows was served: an edit computed from one
    /// client's buffer is neither the disk's nor another client's to take.
    async fn write(&self, path: &Path, content: &str) -> Delegation<()>;

    /// Whether [`Self::write`] hands a write to the client rather than answering
    /// [`Delegation::Local`]. Asked before an edit reads, because an edit is computed from the file
    /// its write lands on: a client that serves reads but takes no writes leaves the write on disk,
    /// and a second edit computed from its buffer would undo the first.
    fn accepts_writes(&self) -> bool;
}

/// Nobody attending: what the work says goes nowhere, every approval is refused and every
/// elicitation declined, since nobody could answer either, and files are the disk's. For work Meka
/// runs with no person behind it: a schedule gate's probe, the tool listing's registry.
pub struct Unattended;

#[async_trait]
impl Events for Unattended {
    async fn emit(&self, _event: EngineEvent) {}

    fn may_retry_silently(&self) -> bool {
        true
    }
}

#[async_trait]
impl Asks for Unattended {
    async fn approve(&self, _request: PermissionRequest) -> PermissionOutcome {
        PermissionOutcome::Deny
    }

    async fn elicit(&self, _prompt: ElicitationPrompt) -> ElicitationResponse {
        ElicitationResponse::Decline
    }
}

#[async_trait]
impl Files for Unattended {
    async fn read(
        &self,
        _path: &Path,
        _line: Option<u32>,
        _limit: Option<u32>,
    ) -> Delegation<String> {
        Delegation::Local
    }

    async fn write(&self, _path: &Path, _content: &str) -> Delegation<()> {
        Delegation::Local
    }

    fn accepts_writes(&self) -> bool {
        false
    }
}

/// The allow and deny answers a user gave for the rest of the session, keyed on the tool name
/// alone.
///
/// One definition for every frontend that offers a sticky answer (`always` and `never` at the
/// screen, `allow_always` and `reject_always` on ACP, `allow_always` and `deny_always` over HTTP),
/// so what such an answer covers cannot drift between hosts: every later call to that tool,
/// whatever its arguments, until the session ends. Held in memory with the frontend and never
/// persisted.
#[derive(Debug, Default)]
pub struct StickyApprovals {
    remembered: Mutex<StickySets>,
}

#[derive(Debug, Default)]
struct StickySets {
    always_allowed: HashSet<String>,
    never_allowed: HashSet<String>,
}

impl StickyApprovals {
    /// The answer already given for `tool_name`, if any, so the user is not asked again.
    pub fn remembered(&self, tool_name: &str) -> Option<PermissionOutcome> {
        let sets = crate::sync::lock(&self.remembered);
        if sets.always_allowed.contains(tool_name) {
            Some(PermissionOutcome::Allow)
        } else if sets.never_allowed.contains(tool_name) {
            Some(PermissionOutcome::Deny)
        } else {
            None
        }
    }

    pub fn remember_allow(&self, tool_name: &str) {
        crate::sync::lock(&self.remembered)
            .always_allowed
            .insert(tool_name.to_string());
    }

    pub fn remember_deny(&self, tool_name: &str) {
        crate::sync::lock(&self.remembered)
            .never_allowed
            .insert(tool_name.to_string());
    }
}

/// Why a delegated operation failed, in the only distinction the routing rule turns on.
///
/// Editors differ in which paths they will serve -- some only the project they have open, some
/// anything absolute -- so Meka does not model any editor's rule. It asks, and this is the answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DelegateFailure {
    /// The frontend will not serve this path at all (ACP `ResourceNotFound`). It holds no buffer
    /// for the file and never will, so the local filesystem is not a degraded substitute for the
    /// delegate here -- it is the same bytes, and the only route.
    UnservablePath,
    /// Anything else: transport, timeout, an internal error inside the client. The frontend may
    /// well own this file and hold unsaved changes for it, so falling back to the local filesystem
    /// could read stale bytes or overwrite the user's unsaved work.
    Transient,
    /// The user stopped the turn while the round-trip was outstanding, so no answer is coming.
    ///
    /// Routes like [`Self::Transient`] -- the local filesystem is not a substitute for an answer
    /// the frontend never gave -- but reads differently to a caller: nothing failed, and the tool
    /// should end as an interruption rather than report the client broken.
    Canceled,
}

tokio::task_local! {
    /// The cancellation token of the *call* running on this task, when that is not the session's
    /// current turn.
    ///
    /// A frontend that races client round-trips against cancellation has only one token to hand:
    /// the session's, rewritten at every turn start. That is right for a tool call inside the turn
    /// and wrong for one the agent detached with `background: true`, which owns a token of its own
    /// and is documented to outlive the turn that started it. Reading the session cell made a
    /// `session/cancel` on any *later* turn abandon a detached call's `fs/*` request without
    /// sending it, so the task failed with "interrupted" -- the opposite of the promise in
    /// `docs/book/src/usage/background.md`.
    ///
    /// A task-local rather than a parameter because the frontend is a shared `Arc` behind a trait
    /// whose delegation methods take no token, and threading one through would touch every impl and
    /// call site to serve one caller. Mirrors the sub-agent flag on
    /// `meka_provider::Attribution`, which solves the same "which unit of work is this task"
    /// problem the same way.
    static CALL_CANCELLATION: tokio_util::sync::CancellationToken;
}

/// Run `future` with `token` as the cancellation any frontend delegation on this task should
/// honor.
pub async fn scope_call_cancellation<F: std::future::Future>(
    token: tokio_util::sync::CancellationToken,
    future: F,
) -> F::Output {
    CALL_CANCELLATION.scope(token, future).await
}

/// The detached call's token, if this task is running one.
pub fn current_call_cancellation() -> Option<tokio_util::sync::CancellationToken> {
    CALL_CANCELLATION.try_with(Clone::clone).ok()
}

/// What a frontend answered when asked to serve a file operation. The three answers route
/// differently in the file tools, so they are three variants rather than an `Option<Result>` whose
/// `None` reads as "nothing happened".
#[derive(Debug, Clone)]
pub enum Delegation<T> {
    /// The frontend served it.
    Served(T),
    /// The frontend was asked and failed; the [`DelegateFailure`] says whether the local
    /// filesystem may stand in.
    Failed(FrontendError),
    /// The frontend has no file delegate, so the local filesystem is the only route.
    Local,
}

/// Error from a file operation a client was asked to serve ([`Files::read`], [`Files::write`]).
/// Carries the underlying transport's message in a stringly form so tools can splice it into their
/// `ToolOutput` text without depending on the transport crate, plus the [`DelegateFailure`] the
/// routing rule needs.
#[derive(Debug, Clone)]
pub struct FrontendError {
    message: String,
    failure: DelegateFailure,
}

impl FrontendError {
    /// Construct a [`DelegateFailure::Transient`] error -- the conservative default, since it is
    /// the classification that never routes around the frontend.
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            failure: DelegateFailure::Transient,
        }
    }

    /// Construct a [`DelegateFailure::UnservablePath`] error. Only a transport that can tell the
    /// two apart on the wire may call this.
    pub fn unservable_path(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            failure: DelegateFailure::UnservablePath,
        }
    }

    /// Construct a [`DelegateFailure::Canceled`] error. `what` names the round-trip that was
    /// abandoned, e.g. `"fs/read_text_file"`.
    pub fn canceled(what: &str) -> Self {
        Self {
            message: format!("{what} was abandoned: the turn was canceled"),
            failure: DelegateFailure::Canceled,
        }
    }

    /// Whether the local filesystem is a safe route for this path: true only when the frontend
    /// said it cannot serve the path at all.
    pub fn is_unservable_path(&self) -> bool {
        self.failure == DelegateFailure::UnservablePath
    }

    /// Whether this is the turn being stopped rather than a delegation failing. Callers turn it
    /// into [`crate::error::MekaError::Interrupted`] instead of a tool error, so stopping a turn
    /// mid-`fs/*` reads as a stop and not as a broken client.
    pub fn is_canceled(&self) -> bool {
        self.failure == DelegateFailure::Canceled
    }
}

impl std::fmt::Display for FrontendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for FrontendError {}

/// How late a scheduled fire was, when that is worth saying: news as it happens, so it rides the
/// event that announces the fire and is written nowhere a replay would read it back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FireLateness {
    pub late_by: chrono::Duration,
    /// Occurrences this fire stands in for beyond the one delivered.
    pub coalesced: u32,
}

impl FireLateness {
    /// The lateness of `fire` when it is worth saying, to the model and on the screen alike: it
    /// ran more than a minute after it was due, or it stands for more than one occurrence. A
    /// tick's worth of delay is normal, and saying so every time would train the model to ignore
    /// the line that matters after an outage.
    pub fn of(fire: &crate::inbox::Fire) -> Option<Self> {
        let late_by = fire.fired_at - fire.due_at;
        (late_by > chrono::Duration::minutes(1) || fire.occurrences > 1).then_some(Self {
            late_by,
            coalesced: fire.occurrences.saturating_sub(1),
        })
    }
}

/// A fire with lateness worth saying, named by where its block is: two fires of one schedule can
/// be read together, when a rewind has put an older one back beside the one waiting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LateFire {
    /// The place of the fire's block among the blocks the announcing event carries, from 0.
    pub block: usize,
    pub lateness: FireLateness,
}

/// One-way UI event emitted by the agent loop.
#[derive(Debug, Clone)]
pub enum EngineEvent {
    /// A new session was created. Carries the session UUID.
    SessionStarted { id: Uuid },
    /// The agent is about to start a turn, under the id its row and every event about it carry.
    TurnStarted { turn_id: Uuid },
    /// The turn opens, under the permission level its context block tells the model and its row
    /// records: the level a surface draws the turn's messages in, the ones that join it later
    /// included. Emitted once the opening is built, whether or not its writes succeeded, since
    /// the model is told the level either way.
    TurnOpened {
        permission: crate::permission::Permission,
    },
    /// The turn ended, however it ended, with what its row records. Emitted for every turn that
    /// began, after `TurnFinished` on a turn that succeeded; a frontend that renders a turn's
    /// terminal reads it here rather than inferring one.
    TurnEnded {
        turn_id: Uuid,
        ending: crate::turn::TurnEnding,
    },
    /// The agent finished a turn cleanly. The screen closes any open streaming text block on this,
    /// as a block boundary; the closing blank belongs to the episode, not to the turn.
    TurnFinished,
    /// The turn took its own prompt back: it ended before anything from the model reached the
    /// conversation, and the prompt's retention said to; see
    /// [`crate::conversation::PromptRetention`]. Emitted from the places a prompt is withdrawn,
    /// ahead of the host's terminal event, so a client that resends can be told whether the
    /// conversation still holds the copy it sent.
    PromptWithdrawn,
    /// Inbox items added to a message the conversation holds already, as the blocks the model
    /// reads them in, where they land: behind a round's results or a nudge, ahead of the next
    /// request, or behind the prompt an interrupt cut the answer to. An item that rides a message
    /// appended whole, a turn's opening or one an interrupt appends, is announced with it
    /// ([`Self::MessageAppended`]), and every item is reported read by [`Self::InboxDelivered`].
    /// `late` is how late each fire among the blocks was, as on [`Self::MessageAppended`].
    InboxAppended {
        blocks: Vec<crate::conversation::ContentBlock>,
        late: Vec<LateFire>,
    },
    /// Inbox items the model has now been shown: the provider accepted a request carrying their
    /// text. Emitted at that request rather than when the text was appended, so whoever enqueued
    /// an item learns when it was read and not merely written down.
    InboxDelivered { item_ids: Vec<Uuid> },
    /// An inbox item a tool call took back before any turn read it: the waiting fire of a schedule
    /// the model canceled. A host's own withdrawals (a stopped turn, a give-up) are the host's to
    /// say.
    InboxWithdrawn { item_id: Uuid },
    /// A message Meka wrote into the turn in the user's role: the nudge after a reply with no
    /// visible text or with checklist items open. The conversation holds it, so a client that
    /// mirrors the conversation from the feed needs it, and the blocking turn's messages carry it
    /// where `GET /history` does; the screen says it as a stage direction and never shows the
    /// words.
    Nudged {
        kind: crate::conversation::NudgeKind,
        text: String,
    },
    /// Finished background work Meka wrote into the turn in the user's role, at a round boundary
    /// behind that round's own blocks: the tasks, for a frontend that says what reported, and
    /// `text`, what the model reads, for one that mirrors the conversation. A session with no turn
    /// running is reported to by a turn of its own instead, which the host announces.
    BackgroundReported {
        tasks: Vec<crate::task::BackgroundTask>,
        text: String,
    },
    /// A user-role message carrying words entered the conversation whole: the message a turn
    /// opens with, whoever opened it, or the one an interrupt appends after a cut answer. Emitted
    /// where the message is appended, so every door's opening is announced once and the turn it
    /// belongs to is the one running. `message` is what the conversation holds, for a frontend
    /// that mirrors it; `outcomes` are the rows behind any report block and `late` how late each
    /// fire among its blocks was, those with lateness worth saying, for a frontend that says what
    /// happened as a stage direction instead.
    MessageAppended {
        message: crate::conversation::Message,
        outcomes: Vec<crate::task::BackgroundTask>,
        late: Vec<LateFire>,
    },
    /// A streamed chunk of assistant text. Multiple deltas concatenate into one logical text run;
    /// any non-text event closes the run.
    AssistantTextDelta(String),
    /// A reply that made calls stopped for a reason that is not a round's (the output limit, a
    /// content filter, a word Meka has no class for). Its calls run and the turn goes on, so a
    /// surface that tells a person how replies end says so here rather than at the turn's end.
    ReplyStopped {
        stop_reason: crate::conversation::StopReason,
    },
    /// The reply answered nothing: no words and no call, its reasoning aside. It is recorded as it
    /// came; a surface that tells a person what happened says so in its own words, where one that
    /// relays the conversation relays what the reply held.
    NoAnswer,
    /// The model is thinking, with the server's running token estimate when it offers one.
    ///
    /// A transient indicator, not content: it is expected to be drawn in place and erased when
    /// anything else prints. Exists because thinking is frequently *silent* (under Claude's
    /// `redact-thinking` beta or display updates no thinking text is ever streamed), so without
    /// this the reasoning phase is an unexplained pause, and a long one on a hard prompt.
    ThinkingProgress { estimated_tokens: Option<u64> },
    /// A thinking block closed without any text to show for it.
    ///
    /// Emitted instead of [`Self::ThinkingBlock`] when the block carried no readable content, which
    /// is every block under Claude's `redact-thinking` beta or display updates. Frontends drawing a
    /// transient indicator use it to close that indicator out at the moment the block actually
    /// ends, rather than leaving the line open until some later event happens to arrive -- a
    /// turn that errors or is interrupted emits no further events at all, and the error text
    /// would land on the indicator's line.
    ThinkingEnded,
    /// A streamed chunk of reasoning, as text to show. Multiple deltas concatenate into one block,
    /// which [`Self::ThinkingBlock`] then closes.
    ///
    /// Emitted for **every** block that carries readable text, including the ones a non-streaming
    /// provider hands back whole, which are forwarded here as a single delta. That invariant is
    /// what lets each frontend pick a lane once and hold it: a consumer either renders the deltas
    /// or renders the block, and never has to remember which of the two a given block produced.
    ThinkingDelta(String),
    /// A thought as it ended, as text to show: the thinking block whole when the provider's
    /// `ThinkingComplete` stream event closes it, or what a block still open has shown when another
    /// part of the reply overtakes it, after which the block's own end carries only what it showed
    /// since. Always preceded by the [`Self::ThinkingDelta`]s carrying the same text.
    ///
    /// Still emitted for a consumer that wants reasoning whole -- ACP thought chunks, the blocking
    /// HTTP response, the screen's collapsed thinking row -- and as the end-of-block marker for
    /// one that streamed it.
    ///
    /// Deliberately carries no opaque half. No `signature` against a future replay: replay reads
    /// the conversation log, where the block keeps its provider-tagged
    /// [`crate::conversation::OpaqueReasoning`]. A bare blob here would be an undiscriminated
    /// Claude MAC or OpenAI sealed reasoning, which is the conflation that shape exists to
    /// prevent, and it cloned kilobytes per block for a reader that never came.
    ThinkingBlock { content: String },
    /// A thinking block whose text the provider withheld (Claude's `redacted_thinking`): there is
    /// nothing to show but that it happened, which each surface says in its own way.
    RedactedThinking,
    /// The model has started composing a tool call: the name has arrived, the arguments have not.
    ///
    /// Pairs with [`Self::ToolCallStarted`] on the same `id`, which marks the end of composition
    /// and carries the arguments. The interval between the two is the time the model spent
    /// generating them, and for a tool whose argument *is* the user-visible text -- a chat
    /// bridge's `send_message`, say -- it is the only signal on the stream that a reply is
    /// being written rather than more work being done. Nothing else distinguishes the two:
    /// assistant text is usually narration *around* a call, and `ToolCallStarted` fires once
    /// the text is already finished.
    ///
    /// Streamed turns only, and unpaired if the turn dies. Under `--no-stream` the provider hands
    /// back each call whole, so there is no composition to report and this never fires; and a turn
    /// that fails or is canceled mid-block emits this with no `ToolCallStarted` after it, so a
    /// consumer holding state per `id` has to close it on the turn's terminal event as well.
    ToolCallComposing { id: String, name: String },
    /// A tool call is about to be dispatched. `id` is the `tool_use_id` assigned by the provider;
    /// frontends use it to correlate this announcement with the matching
    /// [`Self::ToolCallCompleted`]. `display_summary` is the agent-resolved primary argument for
    /// display (e.g. the path for `file_read`, the command for `shell_execute`), pre-computed via
    /// `meka_tools::resolve_primary_param` so every frontend shows the same argument. `None`
    /// means "no obvious primary arg". Render the bare tool name. `unparsed` is what the model
    /// sent when it was not a JSON object, in which case `input` is `{}` and the call is refused.
    ToolCallStarted {
        id: String,
        name: String,
        input: serde_json::Value,
        display_summary: Option<String>,
        unparsed: Option<crate::conversation::UnparsedArguments>,
    },
    /// A call the stream announced that nothing will run: its round was cut, or ended on an error
    /// the turn recovered from, and the turn went on, or its stream was retried and the call did
    /// not come again. Nothing completes it, and the context keeps no trace of it. A call the
    /// turn's last round left is the turn's end to settle.
    ToolCallDropped {
        id: String,
        /// Whether a [`Self::ToolCallStarted`] announced it; else only its
        /// [`Self::ToolCallComposing`] did, its arguments unfinished.
        started: bool,
    },
    /// A previously-announced tool call has finished. Emitted once per tool in source order after
    /// the parallel dispatch settles. The screen closes the call's row with it; the ACP impl
    /// translates it to `session/update: tool_call_update` with `status: completed | failed`.
    ToolCallCompleted {
        id: String,
        /// Tool name (matches the [`Self::ToolCallStarted`] `name`). Lets a frontend format the
        /// output per tool, e.g. wrapping `shell_execute` output in a console code block.
        name: String,
        is_error: bool,
        /// What the call's result holds once its round has settled it, as the conversation records
        /// it: an output its call saved to an entry is the reference to that entry, and one too
        /// large to keep inline the large output naming the entry that holds it whole.
        content: Vec<crate::conversation::ToolResultContent>,
        /// Tool-specific structured side-channel. The file, memory and skill tools that change an
        /// entry populate [`ToolOutputMetadata::Diff`] so a frontend can draw the change. `None`
        /// for tools that have nothing extra.
        metadata: Option<ToolOutputMetadata>,
        /// What the call's result records for a screen to draw, made once where the result is
        /// recorded, so a screen draws the call live as a replay of the log draws it.
        display: Option<crate::conversation::ResultDisplay>,
    },
    /// Output a still-running tool has produced so far, as it arrives. `id` matches the
    /// [`Self::ToolCallStarted`] `id`. Only `shell_execute` emits these today: a build or a test
    /// run is silent for its whole duration otherwise, since [`Self::ToolCallCompleted`] can't fire
    /// until the process exits.
    ///
    /// A delta, not a snapshot, so the emitter doesn't have to hold the whole output. Frontends
    /// that render a replace-the-content protocol (ACP `tool_call_update`) accumulate it
    /// themselves, which is also where throttling belongs -- the emitter fires per read syscall
    /// and has no idea what a given transport costs.
    ///
    /// stdout and stderr arrive interleaved in production order, the way a terminal shows them.
    /// The model-facing result assembled at completion still separates the two streams.
    ToolCallOutputDelta { id: String, chunk: String },
    /// The session's checklist changed via a `checklist_*` tool. Emitted by the agent loop after
    /// the tool succeeds and only when the state actually changed; the screen renders the list.
    /// `items` is the whole open list, empty
    /// once the last item is disposed of, so a surface that shows it can clear it.
    ChecklistUpdated { items: Vec<ChecklistItem> },
    /// A sub-agent running under the `agent_spawn` tool call `tool_call_id` did something worth
    /// showing. `summary` is the *whole* rolling activity block, not a delta, because ACP's
    /// `tool_call_update` replaces a tool call's content rather than appending to it.
    ///
    /// Emitted for a sub-agent by its session's runtime, the one place that knows both the
    /// sub-agent's events and the call that runs it.
    SubAgentActivity {
        tool_call_id: String,
        summary: String,
    },
    /// End-of-turn token-usage summary.
    TokenUsage(TokenUsage),
    /// What is in context now: every input tier plus the output of the round the provider last
    /// accepted, or Meka's estimate after a rewrite (a compaction, a rewind, a resume). `window`
    /// is the profile's, zero while unknown. Emitted where the gauge is recorded, so a client that
    /// follows it moves once per provider round and on every turn, failed ones included.
    ContextMeasured { used: u64, window: u64 },
    /// User-visible advisory raised by Meka itself or by the provider layer (e.g. image redaction
    /// when the request body would exceed the API limit). The terminal frontends render it in the
    /// color its [`NoticeLevel`] asks for; ACP sends it as a `notice` to a client that
    /// advertised `session.notices`, and otherwise as an `AgentMessageChunk` with a `[Meka] ` or
    /// `[Meka warn] ` prefix so the editor's transcript records the side-effect; the HTTP and
    /// one-shot JSON surfaces carry it as a [`NoticeView`]. [`Unattended`] drops it.
    Notice(crate::frontend::Notice),
    /// Incremental progress from an in-flight MCP tool (`notifications/progress`). Routed
    /// per-session via the caller the MCP call registered with its progress token. See
    /// `meka_mcp::progress::ProgressRegistry`. The screen shows it under the running call's row;
    /// HTTP streams it as a `tool_call.progress` SSE event; ACP logs it at `info!`, having no
    /// protocol primitive for it; the one-shot and [`Unattended`] drop it.
    McpProgress(crate::frontend::ProgressUpdate),
    /// A compaction began: the checkpoint turn or the summarizer is about to run, which can take
    /// a while, and the event that next names `id` says how it ended. Emitted for every
    /// compaction whatever triggered it, including the automatic ones that fire mid-turn without
    /// anyone asking.
    CompactionStarted {
        id: String,
        trigger: crate::conversation::CompactionTrigger,
    },
    /// The conversation was just summarized and the window replaced.
    ///
    /// Compaction is the one event that takes messages out of what the model sees: a client
    /// showing the context reads it again, and a person at the screen or in an editor whose next
    /// reply forgets the morning deserves to know why.
    Compacted {
        /// The id the compaction began under.
        id: String,
        /// What the boundary recorded, which is what every surface says about the compaction.
        record: crate::conversation::CompactionRecord,
        /// Which compaction this was, counting from 1.
        generation: u64,
    },
    /// The compaction that began under `id` ended without replacing the window. `interrupted`
    /// when the user stopped it; otherwise `error` says what went wrong.
    CompactionFailed {
        id: String,
        trigger: crate::conversation::CompactionTrigger,
        error: crate::error::RecordedFailure,
        interrupted: bool,
    },
    /// A call of a compaction's checkpoint finished, under the id [`checkpoint_call_id`] gives
    /// it, as the compaction's record keeps the call and its result. A screen shows the
    /// checkpoint once the compaction lands, from the record; an editor is told each call as it
    /// finishes, since what a call wrote stays written however the compaction ends.
    CheckpointCallCompleted {
        id: String,
        name: String,
        input: serde_json::Value,
        content: Vec<crate::conversation::ToolResultContent>,
        is_error: bool,
        display: Option<crate::conversation::ResultDisplay>,
    },
}

/// Structured side-channel a tool can attach to its `meka_tools::ToolOutput` for frontends that
/// know how to render it. Frontends that don't understand a variant ignore it (the regular
/// `content` text is still the source of truth for the model and the screen).
#[derive(Debug, Clone)]
pub enum ToolOutputMetadata {
    /// What a call changed, as the whole text before and after: a file, a skill file, or a memory
    /// rendered the way `meka memory export` writes it. `path` is the file on disk, absent for a
    /// memory, which has none. `old_text == None` means the call created the entry;
    /// `new_text == None` means it deleted it. Never both: a call that changed nothing attaches
    /// nothing, and a failed call's is dropped at the one door every result leaves through.
    Diff {
        path: Option<std::path::PathBuf>,
        old_text: Option<String>,
        new_text: Option<String>,
    },
    /// How a `shell_execute` child ended. The exit code is already spelled out in the tool text
    /// for the model, but a frontend rendering a terminal needs it as a number, and parsing it back
    /// out of the prose would be a guess. `exit_code == None` with a `signal` means the process was
    /// killed; both `None` means it never got far enough to have either (timeout, spawn failure).
    /// `reason` and `closing` are what the result's text says around the command's own output,
    /// which a frontend showing the output it streamed, rather than the result's text, has nowhere
    /// else to read: `reason` why Meka ended the command or cut its output, when it did, which
    /// the text opens with; `closing` what the text adds after the output, the line for an exit
    /// other than 0 and the note that the output's pipe was left open, as the text carries them.
    CommandExit {
        exit_code: Option<i32>,
        signal: Option<String>,
        reason: Option<String>,
        closing: Option<String>,
    },
    /// The call went to the background: the task it runs as, and the sub-agent the task drives
    /// when it runs one. A screen draws the call from these rather than from the answer's words.
    BackgroundStarted {
        task: String,
        subagent: Option<uuid::Uuid>,
    },
}

impl ToolOutputMetadata {
    /// What the log records of this for a screen to draw again: a change as its diff, and the code
    /// a command exited with when it was not 0. A signal or a timeout records no code, since the
    /// result's words say how the command ended.
    pub fn display(&self) -> crate::conversation::ResultDisplay {
        match self {
            Self::Diff {
                old_text, new_text, ..
            } => crate::conversation::ResultDisplay {
                change: Some(crate::conversation::Change::between(
                    old_text.as_deref(),
                    new_text.as_deref(),
                )),
                ..Default::default()
            },
            Self::CommandExit { exit_code, .. } => crate::conversation::ResultDisplay {
                exit_code: exit_code.filter(|code| *code != 0),
                ..Default::default()
            },
            Self::BackgroundStarted { task, subagent } => crate::conversation::ResultDisplay {
                background: Some(crate::conversation::BackgroundStart {
                    task: task.clone(),
                    subagent: *subagent,
                }),
                ..Default::default()
            },
        }
    }
}

/// Round-trip request for tool-call approval.
#[derive(Debug, Clone)]
pub struct PermissionRequest {
    pub tool_name: String,
    /// The most user-meaningful argument for display in the prompt (e.g. the file path for
    /// `file_read`, the command for `shell_execute`). Resolved via
    /// `meka_tools::resolve_primary_param`. Still the right shape for a client that wants one
    /// line: the ACP frontend builds its permission title from it.
    pub primary_param: Option<String>,
    /// Every argument the tool was called with, plus `background` when the call would detach.
    ///
    /// `background` is Meka's own parameter and is taken out before any tool sees it, but it
    /// decides whether the call outlives the turn, so it is put back for the asking.
    ///
    /// `primary_param` alone is not enough to authorize a call. It resolves to the *destination*
    /// for every write-shaped tool -- `path` for `file_write` and `file_edit`, `url` for
    /// `web_fetch`, `name` for `scratchpad_write` -- so a prompt built from it asks the user
    /// to approve a write without showing them what is being written. A frontend that gates on
    /// human judgment should render this instead.
    pub input: serde_json::Value,
    /// Per-turn cancellation token. ACP frontends race their `session/request_permission`
    /// round-trip against this so a `session/cancel` during an approval prompt resolves promptly
    /// instead of hanging until the client replies.
    pub cancellation: tokio_util::sync::CancellationToken,
    /// The tool call the prompt is about, as [`PromptedCall`] names it; `None` where no call is in
    /// scope. A sub-agent's names one of its own calls, which only its own stream shows; who asks
    /// is its asker's to say.
    pub tool_call: Option<PromptedCall>,
}

/// The tool call a prompt is about, by the id a frontend shows it under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromptedCall {
    /// A call the frontend was told of before the prompt, by a `ToolCallStarted`.
    Announced(String),
    /// A call the frontend was never told of: a compaction checkpoint's, which the compaction
    /// reports once it ends, under the id [`checkpoint_call_id`] gives it.
    Unannounced(String),
}

/// The id a compaction checkpoint's call is shown under: the compaction's id and the call's place
/// among the checkpoint's calls, from 1, since a provider may use one call id in every round.
pub fn checkpoint_call_id(compaction_id: &str, place: usize) -> String {
    format!("{compaction_id}/{place}")
}

/// What an approval prompt's heading opens with when a sub-agent asks: the sub-agent, named by
/// the id prefix the screen's rows name it by, and nothing for the session's own call. Without
/// it a sub-agent's prompt reads as the session's own, and one from a background sub-agent can
/// arrive after the turn that spawned it has ended. One wording for the screen's panel and the
/// ACP card, each of which puts it ahead of its own words for the call.
pub fn approval_asker(subagent_id: Option<Uuid>) -> String {
    match subagent_id {
        Some(id) => {
            let id = id.to_string();
            let short = id.get(..crate::text::ID_PREFIX).unwrap_or(&id);
            format!("Sub-agent {short}: ")
        }
        None => String::new(),
    }
}

/// What an answer to an approval prompt is said as: the tool, then what was decided.
pub fn approval_answered(tool_name: &str, allowed: bool, for_the_session: bool) -> String {
    let word = match (allowed, for_the_session) {
        (true, false) => "allowed",
        (true, true) => "allowed for the session",
        (false, false) => "denied",
        (false, true) => "denied for the session",
    };
    format!("{tool_name} {word}")
}

/// What an approval was answered ([`Asks::approve`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermissionOutcome {
    Allow,
    Deny,
    /// The enclosing turn was canceled while the request was in flight. The ACP frontend surfaces
    /// this as `{outcome: canceled}`; the screen collapses it to a deny-shaped tool error.
    Canceled,
}

/// Severity hint for a provider-emitted [`Notice`]. Frontends can map these to per-level styling
/// (a dim hint for `Info`, a warn-colored line for `Warn`). `Info` carries the image-redaction
/// notice; `Warn` carries recoverable conditions the user should see.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeLevel {
    Info,
    Warn,
}
impl NoticeLevel {
    /// The level's spelling on every JSON surface (HTTP responses, SSE events, one-shot reports).
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warn => "warn",
        }
    }
}
/// A [`Notice`] as every JSON surface serializes it: `level` is [`NoticeLevel::name`].
#[derive(Debug, Clone, serde::Serialize)]
#[cfg_attr(feature = "serve", derive(utoipa::ToSchema))]
pub struct NoticeView {
    pub level: String,
    pub text: String,
}
impl From<Notice> for NoticeView {
    fn from(notice: Notice) -> Self {
        Self {
            level: notice.level.name().to_string(),
            text: notice.text,
        }
    }
}
/// What a notice is, to a surface that draws in more than one register. The wire carries the
/// level and the text alone; this is for the terminal, which sets the two apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeKind {
    /// Meka or a provider saying something to the user: a hint or a warning, printed as chrome
    /// between the model's blocks.
    Advisory,
    /// A note on the transcript about the turn itself, in the register of `(interrupted)`: the
    /// model's reply ended and Meka did something with it. A block of its own, set off from what
    /// it annotates on both sides, because it marks a boundary between rounds.
    StageDirection,
}

/// User-visible advisory surfaced during a request. Frontends format the message themselves; the
/// one structured payload is for the agent, not for display.
#[derive(Debug, Clone)]
pub struct Notice {
    pub level: NoticeLevel,
    pub text: String,
    pub kind: NoticeKind,
    /// Set when the advisory reports an image-redaction pass, so the agent can count it against
    /// the session the request belonged to.
    pub redaction: Option<crate::stats::Redaction>,
}
impl Notice {
    pub fn info(text: impl Into<String>) -> Self {
        Self {
            level: NoticeLevel::Info,
            text: text.into(),
            kind: NoticeKind::Advisory,
            redaction: None,
        }
    }

    pub fn warn(text: impl Into<String>) -> Self {
        Self {
            level: NoticeLevel::Warn,
            text: text.into(),
            kind: NoticeKind::Advisory,
            redaction: None,
        }
    }

    /// A [`NoticeKind::StageDirection`] at `level`. Without a final stop, since the terminal wraps
    /// it in parentheses.
    pub fn stage_direction(level: NoticeLevel, text: String) -> Self {
        Self {
            level,
            text,
            kind: NoticeKind::StageDirection,
            redaction: None,
        }
    }

    pub fn reporting(mut self, redaction: crate::stats::Redaction) -> Self {
        self.redaction = Some(redaction);
        self
    }

    /// What a session says when a call needs approval and nobody attached to it can be asked: a
    /// one-shot run, a session no client attends.
    ///
    /// A `warn`, and a notice rather than a log line, because the run is otherwise
    /// indistinguishable from a model that chose not to use its tools, and that has sent people
    /// debugging the prompt instead of the flag.
    pub fn approval_refused_without_asking(tool_name: &str) -> Self {
        Self::warn(format!(
            "{}.",
            Self::approval_refused_without_asking_text(tool_name)
        ))
    }

    /// [`Self::approval_refused_without_asking`] with the host's reason and remedy appended, for a
    /// surface where the caller could have provided a channel and did not.
    pub fn approval_refused_without_asking_because(tool_name: &str, reason: &str) -> Self {
        Self::warn(format!(
            "{}: {reason}",
            Self::approval_refused_without_asking_text(tool_name)
        ))
    }

    fn approval_refused_without_asking_text(tool_name: &str) -> String {
        format!(
            "Approvals are on but nobody can answer here, so '{tool_name}' was refused without \
             asking"
        )
    }

    /// What every frontend says when a turn goes on past the model's answer because checklist
    /// items are open. A notice rather than a log line: without it a turn that keeps working after
    /// its answer looks like a hang, on the screen and on the feed alike.
    pub fn checklist_nudged(open: usize, nudge: u32, limit: u32) -> Self {
        Self::stage_direction(
            NoticeLevel::Info,
            format!(
                "Checklist: {open} open item{}, continuing, nudge {nudge} of {limit}",
                if open == 1 { "" } else { "s" }
            ),
        )
    }

    /// What every frontend says when a cap ends a turn with checklist items still open: the cap
    /// on nudges in a row, or with `this_turn`, the one on nudges in the turn.
    pub fn checklist_left_open(open: usize, nudges: u32, this_turn: bool) -> Self {
        Self::stage_direction(
            NoticeLevel::Warn,
            format!(
                "Checklist: {open} item{} left open after {nudges} nudges{}",
                if open == 1 { "" } else { "s" },
                if this_turn { " this turn" } else { "" }
            ),
        )
    }

    /// What every frontend says when it declines an MCP elicitation on the user's behalf. `reason`
    /// is the host's: no prompt to show, a mode the client did not advertise, a schema the
    /// protocol cannot express.
    pub fn elicitation_declined(server_name: &str, reason: &str) -> Self {
        Self::warn(format!(
            "MCP elicitation from '{server_name}' declined: {reason}"
        ))
    }
}

/// User-facing payload the frontend renders.
#[derive(Debug)]
pub struct ElicitationPrompt {
    pub server_name: String,
    pub kind: ElicitationKind,
    pub message: String,
    /// When the prompt is declined for the person unanswered: the MCP client's own bound, so a
    /// frontend that waits or counts down does so to the instant the client holds it to.
    pub deadline: tokio::time::Instant,
    /// The sub-agent whose MCP call is asking, which a surface heads the prompt with: a host sets
    /// it from the prompt's asker for what it draws. `None` for the root's own call, and in every
    /// prompt the MCP client makes, since a sub-agent's asker names the sub-agent itself.
    pub subagent_id: Option<Uuid>,
}

/// Columns of a server's name an elicitation's attribution shows.
const ATTRIBUTION_NAME_COLUMNS: usize = 64;

impl ElicitationPrompt {
    /// Who is asking, in Meka's words: what follows it is the server's, and a server's words read
    /// alone read as Meka's own.
    pub fn attribution(&self) -> String {
        format!(
            "MCP server '{}'",
            crate::text::sanitize_to_line(&self.server_name, ATTRIBUTION_NAME_COLUMNS)
        )
    }

    /// What the server asks, on one line of the screen: a newline in a server's words starts a
    /// row the attribution ahead of the first no longer covers.
    pub fn message_line(&self) -> String {
        crate::text::sanitize_to_line(&self.message, usize::MAX)
    }

    /// Who asks and what it asks as one line, for a surface with one field for both. That surface
    /// is an editor, which draws what a terminal cannot measure, so the server's words keep the
    /// combining marks and joiners [`Self::message_line`] drops for the screen, and lose only
    /// what moves a cursor, reorders a line or starts a new one.
    pub fn attributed_message(&self) -> String {
        // Flattened ahead of the sanitizer, which drops a carriage return where this keeps the
        // space between the words it stood between.
        let flattened: String = self
            .message
            .chars()
            .map(|character| {
                if character.is_whitespace() {
                    ' '
                } else {
                    character
                }
            })
            .collect();
        format!(
            "{}: {}",
            self.attribution(),
            crate::text::sanitize_stream_text(&flattened)
        )
    }
}

#[derive(Debug, Clone)]
pub enum ElicitationKind {
    /// Structured form: the server sent a JSON schema of fields to fill.
    Form { schema: serde_json::Value },
    /// URL consent: the server wants the user to visit a URL (e.g. to log in to a third-party
    /// service).
    Url { url: String },
}
/// A person's answer to an elicitation, back to the MCP client.
#[derive(Debug, Clone)]
pub enum ElicitationResponse {
    Accept { content: Option<serde_json::Value> },
    Decline,
    Cancel,
}

impl ElicitationResponse {
    /// The answer's wire word, as `POST /responses/{request_id}` takes it and
    /// `elicitation.resolved` reports it.
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Accept { .. } => "accept",
            Self::Decline => "decline",
            Self::Cancel => "cancel",
        }
    }
}

/// Single progress update forwarded to the frontend.
#[derive(Clone, Debug)]
pub struct ProgressUpdate {
    pub server_name: String,
    pub tool_name: String,
    /// The provider's `tool_use_id` for the in-flight call, so a client holding state per call
    /// (the SSE `tool_call.progress` event's readers) can attach the update to the
    /// `tool_call.executing` it belongs to. Only a call a live view is open on reports progress.
    pub tool_use_id: String,
    pub progress: f64,
    pub total: Option<f64>,
    pub message: Option<String>,
}
#[cfg(any(test, feature = "testing"))]
pub mod testing {
    use super::*;

    /// A test's stand-in for a session's runtime: records every event it is told, in order, and
    /// answers every approval with the outcome it was made with, recording the tool asked about. An
    /// elicitation is declined, since nothing here can show one, and the decline is told among its
    /// events.
    pub struct Recorder {
        events: Mutex<Vec<EngineEvent>>,
        permission_response: PermissionOutcome,
        /// Tool names this recorder was asked to approve, in order. Lets a test assert that a gate
        /// actually ran, rather than only that its outcome was survivable.
        permission_requests: Mutex<Vec<String>>,
    }

    impl Recorder {
        /// A recorder that allows every call.
        pub fn new() -> Self {
            Self::with_permission(PermissionOutcome::Allow)
        }

        /// A recorder that answers every approval with `response`.
        pub fn with_permission(response: PermissionOutcome) -> Self {
            Self {
                events: Mutex::new(Vec::new()),
                permission_response: response,
                permission_requests: Mutex::new(Vec::new()),
            }
        }

        /// What it was told, in the order it was told.
        pub fn events(&self) -> Vec<EngineEvent> {
            crate::sync::lock(&self.events).clone()
        }

        /// The tools it was asked to approve, in order.
        pub fn permission_requests(&self) -> Vec<String> {
            crate::sync::lock(&self.permission_requests).clone()
        }
    }

    impl Default for Recorder {
        fn default() -> Self {
            Self::new()
        }
    }

    #[async_trait]
    impl Events for Recorder {
        async fn emit(&self, event: EngineEvent) {
            crate::sync::lock(&self.events).push(event);
        }

        fn may_retry_silently(&self) -> bool {
            true
        }
    }

    #[async_trait]
    impl Asks for Recorder {
        async fn approve(&self, request: PermissionRequest) -> PermissionOutcome {
            crate::sync::lock(&self.permission_requests).push(request.tool_name);
            self.permission_response.clone()
        }

        async fn elicit(&self, prompt: ElicitationPrompt) -> ElicitationResponse {
            self.emit(EngineEvent::Notice(Notice::elicitation_declined(
                &prompt.server_name,
                "nothing here can show a prompt",
            )))
            .await;
            ElicitationResponse::Decline
        }
    }
}

#[cfg(test)]
mod tests;
