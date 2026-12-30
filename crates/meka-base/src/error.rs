//! Crate-wide [`MekaError`] enum and [`Result`] alias: what a refusal or a failure is, and the one
//! classification every surface reads it by ([`MekaError::kind`]). The hosts and `main` carry it
//! inside `anyhow::Result` where an error crosses code that adds context of its own.

use std::{sync::Arc, time::Duration};

use futures::StreamExt;
use thiserror::Error;

#[derive(Error, Debug, Clone)]
pub enum MekaError {
    #[error("configuration error: {0}")]
    Config(String),

    /// The caller asked for something that cannot be done as asked, in words meant for them: a
    /// malformed archive, an id that names nothing, an option that contradicts another.
    #[error("{0}")]
    Usage(String),

    #[error("database error: {0}")]
    Database(String),

    /// Shared, so a failure told to several waiters is the same error for each.
    #[error("IO error: {0}")]
    Io(#[source] Arc<std::io::Error>),

    #[error("provider error: {0}")]
    Provider(String),

    /// The provider rejected the request because the prompt exceeded the model's context window
    /// (e.g. HTTP 400 "prompt is too long" / 413 / `context_length_exceeded`). Distinct from
    /// [`Self::Provider`] so the agent loop can catch it by type and compact-and-retry once instead
    /// of matching error strings at the call site.
    #[error("context window exceeded: {0}")]
    ContextOverflow(String),

    /// The provider rejected the request as too long, and the output cap the profile states
    /// explains it: the request is under the compaction ceiling, but beside the cap it runs
    /// past the context window, which an endpoint that holds the cap back from the window refuses.
    /// Distinct from [`Self::ContextOverflow`] because compacting is no remedy: the cap is the
    /// person's choice, and lowering it is. `message` is the provider's own text, for the log and
    /// a relay.
    #[error(
        "profile '{profile}' cannot fit the conversation ({conversation_tokens} tokens) plus \
         `max_output_tokens` ({max_output_tokens}) in `context_window` ({context_window}); lower \
         `max_output_tokens`"
    )]
    OutputCapTooLarge {
        profile: String,
        /// The request's size as Meka counts it, which the provider's own count need not match.
        conversation_tokens: u64,
        max_output_tokens: u64,
        context_window: u64,
        message: String,
    },

    /// A session exists, but this door may not drive it. Carries the whole refusal, which names
    /// both why and the door that can, so every surface can relay it verbatim.
    ///
    /// Its own variant rather than [`Self::Config`] because nothing about the installation is
    /// wrong: `Config`'s `Display` opens with "configuration error", which is what a CLI user would
    /// read, and it is the wrong diagnosis. Nor is it [`Self::InvalidRequest`], which means the
    /// *provider* rejected a body and arms the turn's degrade path.
    ///
    /// Raised by the two agent builders as a backstop, and by the doors that have to refuse before
    /// they write anything. Mapped to 422 by `meka_http::sessions::agent_build_problem`.
    #[error("{0}")]
    SessionNotDrivable(String),

    /// The operator's installation is wrong in a way no caller can remedy: a `[web]` client that
    /// cannot be built from its proxy URL or CA file, or a `base_url` whose shape a backend
    /// refuses.
    ///
    /// Its own variant rather than [`Self::Config`] because the two travel differently. `Config`
    /// is a refusal the caller can act on and every host relays it verbatim: a profile with no
    /// stored credential names the login that fixes it. This one names paths and endpoints out of
    /// `config.toml`, which are for the operator's terminal and not for a remote caller, so HTTP
    /// answers a sanitized 500, ACP an `InternalError` without the text, and the screen and CLI
    /// print it. `meka_runtime::assembly::Assembly::build` raises the web client's at startup,
    /// before any session exists.
    #[error("{0}")]
    Installation(String),

    /// The provider rejected the request as malformed (HTTP 400 / 422 that isn't an overflow).
    /// Deterministic on the request body, so retrying it unchanged is pointless; distinct from
    /// [`Self::Provider`] so the agent loop can instead degrade the content it most recently
    /// appended and retry once (see `Agent::run_turn`). Without that path a single rejected block
    /// is permanent: it is already committed to the session, so every later request carries it and
    /// fails the same way.
    #[error("invalid request: {0}")]
    InvalidRequest(String),

    /// Meka's own refusal to send a body still over the profile's `max_request_bytes` once every
    /// older image has been redacted.
    ///
    /// Not [`Self::InvalidRequest`], which means the *provider* rejected a body and is published
    /// with the provider's response beside it: this request never left the process and the
    /// sentence is Meka's own, naming the ceiling and the remedy, so every host relays it verbatim
    /// as the caller's to act on. The agent loop answers it as it answers `InvalidRequest`, by
    /// degrading what the turn appended, because once the older images are gone the newest content
    /// is what is left to blame.
    #[error("{0}")]
    RequestTooLarge(String),

    /// A transient provider failure that is safe to retry with backoff. Distinct from
    /// [`Self::Provider`] so the agent loop can retry by type instead of matching error strings.
    /// Carries the provider's `Retry-After` hint when present.
    ///
    /// Two sources, and they are the same fact arriving by different routes. A response that says
    /// so (HTTP 429, any 5xx including Anthropic's 529 "overloaded", or a mid-stream
    /// `overloaded_error`/`rate_limit_error`/`api_error` SSE event), classified by
    /// [`provider_http_error`]. Or no response at all, classified by [`provider_transport_error`]:
    /// the connection failed, the request could not be delivered, or the body could not be read
    /// back.
    #[error("provider temporarily unavailable: {message}")]
    RetryableProvider {
        message: String,
        retry_after: Option<Duration>,
        /// Whether a *completion* reached the provider and the provider then failed handling it,
        /// which is exactly a 5xx from [`ProviderRequest::Completion`] and nothing else.
        ///
        /// Recorded because it is the only shape of this variant that the turn's own content could
        /// explain, and the agent loop's degrade-and-retry keys on it. A transport failure never
        /// delivered the body, so nothing judged it. A 429 is the provider declining to process
        /// the request at all, which is a statement about rate and not about what was
        /// sent. A token endpoint's 5xx concerns a request that carried no conversation.
        /// Degrading on any of those would answer an outage by deleting the user's
        /// content: the degraded retry can succeed simply because the network came back,
        /// and `TurnRecovery::persist_vindicated_repair` would then write that loss to the
        /// store as proven-good.
        server_error_on_completion: bool,
    },
    /// The account behind the profile cannot pay for the request right now: a quota or credit
    /// exhausted, a spend limit reached. Identified by status, documented codes and headers alone,
    /// never by message text; see [`exhaustion`]. Never retried in place, since nothing changes
    /// until the reset; a profile with fallbacks hands the turn to one instead.
    #[error("provider quota exhausted: {message}")]
    ProviderExhausted {
        message: String,
        /// How long until the provider said access resumes, when it said.
        resets_after: Option<Duration>,
    },

    #[error("tool execution error: {tool_name}: {message}")]
    ToolExecution { tool_name: String, message: String },

    #[error("tool registration error: {message}")]
    ToolRegistration { message: String },

    #[error("session already attached by another process: {0}")]
    SessionLocked(uuid::Uuid),

    /// The id names no session in the store. Raised by every door that looks a session up on a
    /// caller's behalf, so each host maps it once: 404 on HTTP, `InvalidParams` on ACP, a non-zero
    /// exit on the CLI.
    #[error("session '{0}' not found")]
    SessionNotFound(uuid::Uuid),

    /// A turn holds the session's conversation and what the caller asked for cannot share it.
    /// `doing` is the caller's verb phrase, so the sentence names the thing refused rather than
    /// the thing running.
    #[error("cannot {doing} while a turn is in flight; cancel it first")]
    TurnInFlight { doing: &'static str },

    /// A rewind, a fork or an export holds the session's conversation, and what the caller asked
    /// for cannot share it. No stop reaches the edit, so the remedy is to wait for it, not to
    /// cancel it; `doing` is the caller's verb phrase, as [`Self::TurnInFlight`]'s is.
    #[error(
        "cannot {doing} while the session is being rewound, forked or exported; try again once \
         that ends"
    )]
    EditInFlight { doing: &'static str },

    /// A sub-agent's session at work refuses what waits for it to stand still, as the sub-agent
    /// decides it: nothing outside its parent's call can stop its turn, so the remedy is to wait
    /// for it, not to cancel it.
    #[error("sub-agent '{id}' is still running; wait for it to finish")]
    SubagentAtWork { id: uuid::Uuid },

    /// The process runs as many turns at once as it may: a turn can start once one of them ends,
    /// and `retry_after` is how long a caller waits before it asks again.
    #[error(
        "as many turns are running as this process allows; retry in {}",
        crate::text::format_duration_words(*retry_after)
    )]
    TooManyTurns { retry_after: Duration },

    /// The process is leaving: what runs goes on, and nothing new starts.
    #[error("no turn starts while the process is shutting down")]
    Leaving,

    /// A stop named turn `named`, and `running` is the one in flight: whatever the caller aimed at
    /// has ended, and the turn running now is somebody else's.
    #[error("turn {named} is not in flight; turn {running} is")]
    TurnMismatch {
        named: uuid::Uuid,
        running: uuid::Uuid,
    },

    /// A command reached a session that is no longer served here: it was released, or its task
    /// ended.
    #[error("the session is no longer open here")]
    SessionClosed,

    /// A session was asked of a process that opens none: one that runs a command over the store
    /// and its doors, where nothing can be built to run a session.
    #[error("this process opens no session")]
    OpensNoSession,

    /// The session exists, and is not open here: what was asked reads a session's live state, and
    /// does not open one.
    #[error("session {0} is not open here")]
    SessionNotLoaded(uuid::Uuid),

    /// The session is a sub-agent's that is not at work here: its stream exists only while its
    /// parent runs it, and nothing opens it to be watched.
    #[error("sub-agent {0} is not at work here")]
    SubagentNotRunning(uuid::Uuid),

    /// What waits for a session belongs to its row, and this session's is not written yet: it is
    /// written at its first turn.
    #[error("the session is not stored yet")]
    SessionNotStored,

    /// An inbox item that is not open on this session: none by that id, another session's, or
    /// one already delivered or taken back, which is the same "nothing to take back" from outside.
    #[error("no inbox item {item} is open on this session")]
    InboxItemNotOpen { item: uuid::Uuid },

    /// An inbox item whose words are in the conversation already: only a turn can answer it now.
    #[error("inbox item {item} is already in the conversation; only a turn can answer it now")]
    InboxItemAppended { item: uuid::Uuid },

    /// Inbox items a write was to carry into the conversation were taken back since its writer
    /// read them: nothing was written, and the writer makes the write again without them. The
    /// store's answer to the engine, which no caller of either is told.
    #[error("{} inbox item(s) were taken back ahead of the write that carried them", items.len())]
    InboxItemsWithdrawn { items: Vec<uuid::Uuid> },

    /// No turn of the session has this id: none began on it, or it is another session's.
    #[error("no turn {turn} began on this session")]
    TurnNotFound { turn: uuid::Uuid },

    /// No background task has this id, or none of the session's begins with this prefix.
    #[error("no background task '{task}'")]
    TaskNotFound { task: String },

    /// No login of this process has this id: none was begun on it, or it ended and its lifetime
    /// has passed.
    #[error("no login {login} is held")]
    LoginNotFound { login: uuid::Uuid },

    /// No message of the session holds an image by this hash, so a reader of one session cannot
    /// reach another's images by theirs.
    #[error("this session has no image '{hash}'")]
    BlobNotFound { hash: String },

    /// An edit decided on a conversation that has moved since: `position` is where it is now,
    /// which the edit is decided on again.
    #[error("the conversation has changed since it was read; it is at position {position} now")]
    Precondition { position: i64 },

    /// A rewind to a turn the context does not hold: another session's, one a compaction
    /// summarized, a compaction's own, one that left nothing in it, or none at all.
    #[error("turn '{turn}' has nothing in the conversation the model sees")]
    TurnNotInContext { turn: uuid::Uuid },

    /// A rewind of more turns than the context holds, which holds `turns`.
    #[error("nothing to rewind that far: the conversation holds {turns} turn(s)")]
    TooFewTurns { turns: usize },

    /// A fork of a session whose sub-agents are at work, which would go on writing into the
    /// source and not the copy.
    #[error("cannot fork the session while {children} of its sub-agent(s) are at work")]
    ChildrenAtWork { children: usize },

    /// A prompt that is not open: it was answered or closed, or this session never opened it.
    #[error("prompt {prompt} is not open")]
    PromptGone { prompt: uuid::Uuid },

    /// An answer from an observer that is not attached, or that did not attach as one answering
    /// prompts of this prompt's kind.
    #[error("this observer did not attach as one that answers prompt {prompt}")]
    NotAnAnswerer { prompt: uuid::Uuid },

    /// An answer of the other kind than its prompt: an approval's to an elicitation, or the
    /// reverse.
    #[error("prompt {prompt} takes an answer of its own kind")]
    AnswerMismatch { prompt: uuid::Uuid },

    /// An observer attaching to serve a session's files while another one serves them.
    #[error("another observer serves this session's files")]
    FileServiceTaken,

    /// A prompt with nothing in it: no text and no image. Refused before admission, which is why
    /// it is not [`Self::InvalidRequest`]; that one means the provider rejected a body.
    #[error("the prompt must contain non-empty text, or at least one image")]
    EmptyPrompt,

    /// A level `[permissions].enabled` does not admit, named beside the ones it does.
    ///
    /// Strings rather than `Permission` and `EnabledPermissions`: this module is a leaf and may
    /// not name `crate::permission`, so the doors render both before raising it.
    #[error("permission level '{level}' is not enabled (enabled: {})", enabled.join(", "))]
    DisabledLevel { level: String, enabled: Vec<String> },

    /// A profile name `config.toml` does not have, with the names it does.
    #[error("{}", crate::text::unknown_name("profile", name, known))]
    ProfileNotConfigured { name: String, known: Vec<String> },

    /// A session's row moved, while it was resident here, onto a profile this process does not
    /// serve: another process's act, `meka profile rename` in a shell among them, onto a name it
    /// read from `config.toml` and this one has not, or a rename this process wrote and then could
    /// not serve. Only a process that reads the file again goes on. The display is the shell's
    /// sentence; a host that reads it again without a restart words it from the field.
    #[error(
        "this session was moved to profile '{name}' after Meka read `config.toml`; start Meka again"
    )]
    ProfileNotServed { name: String },

    /// A project name the store does not have, with the names it does.
    #[error("{}", crate::text::unknown_name("project", name, known))]
    UnknownProject { name: String, known: Vec<String> },

    /// A memory a write that would not overwrite found already holding its name: in `held_in`'s
    /// tier (empty for the global one), and, when the write named another tier, moving it there.
    #[error("{}", memory_exists_shell_sentence(.name, .held_in, .moving_into.as_deref()))]
    MemoryExists {
        name: String,
        held_in: String,
        moving_into: Option<String>,
    },

    /// No memory by that name within the view asked through.
    #[error("{}", crate::text::no_entry_named("memory", name))]
    MemoryNotFound { name: String },

    /// A skill a write that would not overwrite found already at its name, in Meka's own store at
    /// `at`.
    #[error("skill '{name}' already exists at {}; pass `--force` to overwrite", .at.display())]
    SkillExists {
        name: String,
        at: std::path::PathBuf,
    },

    /// No skill by that name in Meka's own store.
    #[error("{}", crate::text::no_entry_named("skill", name))]
    SkillNotFound { name: String },

    /// A skill a write or delete may not touch, because its name resolves under a root `[skills]
    /// additional_directories` names, at `source_dir`. The shell's sentence ends with that
    /// location, the one part the person who wrote the configuration can act on;
    /// [`Self::sentence`] leaves it out, since a path is the operator's.
    #[error("{}", read_only_skill_located(.name, .remedy, .source_dir))]
    SkillInReadOnlyRoot {
        name: String,
        source_dir: std::path::PathBuf,
        remedy: &'static str,
    },

    /// An MCP server name the running client has no entry for, with the names it has.
    #[error("{}", crate::text::unknown_name("MCP server", name, known))]
    UnknownMcpServer { name: String, known: Vec<String> },

    /// A reconnect of a server `config.toml` disables: nothing was attempted.
    #[error("MCP server '{name}' is disabled in config; run `meka mcp enable {name}`")]
    McpServerDisabled { name: String },

    /// A reconnect that was attempted and did not connect: `was` is the server's state before it,
    /// `cause` what the attempt failed on, the operator's to read, and typed, so a surface with a
    /// remedy of its own for a credential the server lacks can word it.
    #[error("MCP server '{name}' did not reconnect: {cause}")]
    McpReconnectFailed {
        name: String,
        was: &'static str,
        cause: Box<MekaError>,
    },

    /// A listing of a server's tools that failed: the server pending, failed or disabled, a
    /// timeout, or its `tools/list` refused. `reason` is the client's, the operator's to read.
    #[error("MCP server '{name}' could not list its tools: {reason}")]
    McpToolsFailed { name: String, reason: String },

    /// A schedule asked for where `[schedule].enabled` is off: no sweep runs here, so it would
    /// never fire.
    #[error("scheduling is disabled (`[schedule] enabled = false`)")]
    SchedulingDisabled,

    /// A schedule for a session whose level runs no tool, so nothing it fires could run. A string,
    /// as [`Self::DisabledLevel`]'s are: this module may not name `crate::permission`.
    #[error("this session is at {level}, where no tool runs")]
    UnattendedWorkRefused { level: String },

    /// A gate the session's level, or the tools this process can reach, do not let run: `detail`
    /// is the refusal explained, `the_level_lifts_it` whether raising the session's level would (a
    /// shell gate, or a tool the session is below), and `still_connecting` that the server that may
    /// serve its tool has yet to finish connecting. Its kind follows what would lift it.
    #[error("{}", gate_refused_sentence(.detail, *.still_connecting))]
    GateNotAuthorized {
        detail: String,
        the_level_lifts_it: bool,
        still_connecting: bool,
    },

    /// A session that holds as many schedules as `[schedule].max_schedules` allows.
    #[error("the session already has {existing} schedules, the configured limit")]
    ScheduleLimitReached { existing: usize },

    /// No schedule has this id, or none of those looked among begins with this prefix.
    #[error("no schedule matching '{id}'")]
    ScheduleNotFound { id: String },

    /// A prefix that begins more than one schedule's id: `matches` names two of them in full.
    #[error("ambiguous schedule id '{prefix}' matches at least: {}", .matches.join(", "))]
    AmbiguousScheduleId {
        prefix: String,
        matches: Vec<String>,
    },

    #[error("agent interrupted by user")]
    Interrupted,

    /// A logic invariant in Meka itself was violated. Used in place of `.expect()` for cases where
    /// a bug in our own code (not user input or I/O) is the only path to the error.
    #[error("internal error: {0}")]
    Internal(String),

    #[error("SSE stream error: {0}")]
    StreamError(String),

    #[error("MCP connection error: {server_name}: {message}")]
    McpConnection {
        server_name: String,
        message: String,
    },

    #[error("MCP tool error: {server_name}: {tool_name}: {message}")]
    McpToolExecution {
        server_name: String,
        tool_name: String,
        message: String,
    },

    #[error("MCP authentication error: {server_name}: {message}")]
    McpAuth {
        server_name: String,
        message: String,
    },

    /// An OAuth server has no stored credential and nobody is at hand to log it in. The display
    /// is the shell's sentence; a surface with a login of its own words it from the field.
    #[error(
        "MCP server '{server_name}' has no OAuth credentials for its URL; log in with `meka mcp login {server_name}`"
    )]
    McpLoginRequired { server_name: String },

    /// The secret stored for an MCP server was given for another endpoint, so it is not presented
    /// to the one the server's `url` names now. The display is the shell's sentence; a surface
    /// with a way of its own to store a secret words it from the fields.
    #[error("{}", .secret.shell_sentence(.server_name, .stored_for.as_deref()))]
    McpSecretForAnotherUrl {
        server_name: String,
        secret: McpSecretKind,
        /// The origin it was stored for, `None` for one stored for no configured server.
        stored_for: Option<String>,
    },

    /// `default_profile` names a profile a door was asked to remove while `remaining` would be
    /// left, so nothing would pick one. The display is the shell's sentence; a door with a remedy
    /// of its own words it from the fields.
    #[error("'{name}' is the default profile and {} would remain; point `default_profile` at one of them first with `meka profile use <name>`", .remaining.join(", "))]
    ProfileDefaultStillNeeded {
        name: String,
        remaining: Vec<String>,
    },

    /// An account no credential is stored for, which only a login supplies. The display is the
    /// shell's sentence; a surface with a login of its own words it from the field.
    #[error("account '{account}' has no stored credential; run `meka account login {account}`")]
    AccountLoginRequired { account: String },

    /// An account whose login is spent: the backend rejected a token the one refresh a rejection
    /// buys had just minted, the issuer refused the refresh itself, or there is nothing to refresh
    /// with, so only signing in again produces a credential the backend takes. `message` says what
    /// failed, in the upstream's own words where it answered, for the log and a relay. The display
    /// is the shell's sentence; a surface with a login of its own words it from the field.
    #[error("provider error: {message}; run `meka account login {account}` to sign in again")]
    AccountLoginSpent { account: String, message: String },

    /// An account whose token is due while no credential is stored under its name any more: it
    /// was renamed or removed after this process built its provider. Refreshing would spend the
    /// refresh token the row it moved to still holds, so only a process that reads the accounts
    /// again goes on. The display is the shell's sentence; a host that reads them again without a
    /// restart words it from the field.
    #[error("account '{account}' was renamed or removed while in use; start Meka again")]
    AccountCredentialGone { account: String },

    /// An account under whose name another login was stored while the one before it was in use, on
    /// a backend that keeps something of a login beside its credential: the new login may be
    /// another identity to the upstream, so what began under the old one does not go on under it.
    /// What is asked next is asked under the new login.
    #[error(
        "account '{account}' was signed in to again while in use; try again to use the new login"
    )]
    AccountSignedInAgain { account: String },

    /// An account's browser login that a server it asked rejected: the authorization server at
    /// the code's exchange or the refresh after it, or the account's endpoint at the read a login
    /// ends on. `message` is that server's own words, as the login read them, for the log and a
    /// relay.
    #[error("{message}")]
    AccountLoginRejected { account: String, message: String },

    /// An account's browser login one of whose requests got no answer Meka can use: the endpoint
    /// unreachable, silent past its bound, or replying with something that is not what the request
    /// asks for. It is said of every request a login makes, the code's exchange and what follows
    /// it, so it names none of them.
    #[error(
        "a request of the login for account '{account}' got no answer Meka can use; the reason is \
         in the Meka log"
    )]
    AccountLoginUnanswered { account: String },

    /// An archive's session names a profile this installation does not configure. The display is
    /// the shell's sentence; a surface that cannot pick another profile for the import words it
    /// from the fields.
    #[error(
        "{}; the archive names it, so import it with `meka --profile <name> session import`",
        crate::text::unknown_name("profile", name, known)
    )]
    ImportNamesUnknownProfile { name: String, known: Vec<String> },

    /// An archive's session names no profile. The display is the shell's sentence; a surface that
    /// cannot pick a profile for the import words it otherwise.
    #[error(
        "a session in this archive names no profile; import it with `meka --profile <name> session import`"
    )]
    ImportNamesNoProfile,

    /// An archive's session names a project this installation does not have. The display is the
    /// shell's sentence; a surface with a door of its own for projects words it from the fields.
    #[error(
        "{}; the archive names it, so add it with `meka project add {name}` first",
        crate::text::unknown_name("project", name, known)
    )]
    ImportNamesUnknownProject { name: String, known: Vec<String> },

    /// A credential stored for an MCP server stands in the way of what a door was asked. The
    /// display is the shell's sentence; a door with a remedy of its own words it from the
    /// obstacle.
    #[error("{}", .obstacle.shell_sentence(.server_name))]
    McpCredentialInTheWay {
        server_name: String,
        obstacle: McpCredentialObstacle,
    },

    /// What a door was handed is not what the account's backend takes: `given`, a secret it
    /// takes none of, or nothing where it takes a key. The display is the shell's sentence; a
    /// door with a remedy of its own words it from the fields.
    #[error("{}", account_credential_shell_sentence(.account, .backend, *.given))]
    AccountCredentialKind {
        account: String,
        backend: String,
        given: Option<AccountSecretKind>,
    },

    /// A credential is stored under an account name no account claims, so a door adding or
    /// renaming an account to that name would adopt or overwrite a secret nobody configured it
    /// with. The display is the shell's sentence; a door with a remedy of its own words it from
    /// the fields.
    #[error(
        "'{account}' has a stored credential left over from a removed account; clear it first with `meka account remove {account}`"
    )]
    AccountCredentialLeftOver { account: String },

    /// Another Meka is refreshing the account's credential, which a rename would move from under
    /// it. Nothing is wrong with what was asked; asked again shortly, it goes through.
    #[error("account '{account}' is refreshing its credential in another Meka; retry shortly")]
    AccountRefreshing { account: String },

    /// An account name `config.toml` does not have, with the names it does and, from a door that
    /// takes their names too, the stored credentials no account claims.
    #[error("{}", crate::text::unknown_account(name, known, orphaned))]
    UnknownAccount {
        name: String,
        known: Vec<String>,
        orphaned: Vec<String>,
    },

    /// Sessions running in this process may bill the account through a credential it refreshes,
    /// which a rename would move from under them: how many.
    #[error(
        "{sessions} session(s) running in this process may bill account '{account}'; rename it once they have closed"
    )]
    AccountInUse { account: String, sessions: usize },

    /// The profile this process was started on with `--profile`, which selects the default for as
    /// long as it runs: renamed, removed, or a default set under it.
    #[error(
        "this process runs with `--profile {profile}`, which selects the default profile; start it again without `--profile` first"
    )]
    ProfileSelectedAtStart { profile: String },

    /// The standing instructions come from a source a write of `instructions.md` does not change,
    /// and why.
    #[error("{reason}")]
    InstructionsOverridden { reason: String },

    /// A profile a door would write, or a run would use, names no model. The display is the
    /// shell's sentence; a door with a remedy of its own words it from the field.
    #[error(
        "profile '{profile}' names no model; set one with `meka profile set {profile} model <model>`"
    )]
    ProfileNamesNoModel { profile: String },

    /// A prompt carries images and the session's profile reads none, as the installation
    /// configures it now. The display is the shell's sentence; a surface with a door of its own
    /// for profiles words it from the field.
    #[error(
        "profile '{profile}' does not read images; turn its `vision` on with `meka profile set {profile} vision true`"
    )]
    ProfileReadsNoImages { profile: String },

    /// Sessions already record the name a profile would be renamed to, which the rename would
    /// adopt. The display is the shell's sentence; a door with a remedy of its own words it from
    /// the fields.
    #[error(
        "{sessions} session(s) already record the profile '{profile}'; move them first with `meka -r <id> --profile <name>`"
    )]
    ProfileRecordedBySessions { profile: String, sessions: u64 },

    /// No profile is selected for a session that names none. The display is the shell's
    /// sentence; a door with a remedy of its own words it from the refusal.
    #[error("{0}")]
    ProfileUnselected(ProfileRefusal),

    /// Sub-agents under the sessions `under` are pinned to the name a profile would be renamed
    /// to, which the rename would move them off. The display is the shell's sentence; a door with
    /// a remedy of its own words it from the fields.
    #[error("{}", profile_pinned_shell_sentence(.profile, .under))]
    ProfilePinnedBySubagents {
        profile: String,
        under: Vec<uuid::Uuid>,
    },

    /// MCP readiness gate rejected the turn: at least one server marked
    /// [`crate::config::McpServerConfig::required`] wasn't `Connected` within the configured
    /// grace period. Servers that aren't required never appear here. Turn contents haven't been
    /// sent to the provider. The screen catches this and loops back to the prompt; one-shot mode
    /// propagates to a non-zero process exit.
    #[error("mcp: {} server(s) not ready: {}", .servers.len(), .servers.iter().map(|(n, s)| format!("{n} ({s})")).collect::<Vec<_>>().join(", "))]
    McpTurnGated { servers: Vec<(String, String)> },
}

/// [`MekaError::MemoryExists`] in the shell's words: the remedy is `--force`, which overwrites the
/// memory, or moves it when the write named another tier.
fn memory_exists_shell_sentence(name: &str, held_in: &str, moving_into: Option<&str>) -> String {
    let tier = |project: &str| {
        if project.is_empty() {
            "the global tier".to_string()
        } else {
            format!("project '{project}'")
        }
    };
    match moving_into {
        Some(target) => format!(
            "memory '{name}' exists in {}; pass `--force` to move it into {}",
            tier(held_in),
            tier(target)
        ),
        None => format!("memory '{name}' already exists; pass `--force` to overwrite"),
    }
}

/// A gate refused, as [`MekaError::GateNotAuthorized`] says it.
fn gate_refused_sentence(detail: &str, still_connecting: bool) -> String {
    match still_connecting {
        true => format!("{detail}; its MCP server has not finished connecting"),
        false => detail.to_string(),
    }
}

/// [`MekaError::SkillInReadOnlyRoot`]'s sentence without its location, and
/// `skills::ForeignSkill`'s, which is the same refusal before a door raises it.
pub(crate) fn read_only_skill_sentence(name: &str, remedy: &str) -> String {
    format!(
        "skill '{name}' is in a `[skills] additional_directories` root, which Meka does not write \
         to; {remedy}"
    )
}

/// The same refusal with the skill's location, for a door whose reader is the person who wrote
/// the configuration: [`MekaError::SkillInReadOnlyRoot`]'s `Display` and
/// `skills::ForeignSkill::where_it_lives`.
pub(crate) fn read_only_skill_located(
    name: &str,
    remedy: &str,
    source_dir: &std::path::Path,
) -> String {
    format!(
        "{}: {}",
        read_only_skill_sentence(name, remedy),
        source_dir.display()
    )
}

/// [`MekaError::ProfilePinnedBySubagents`], with `remedy` as the door words removing a session.
pub fn profile_pinned_sentence(profile: &str, under: &[uuid::Uuid], remedy: &str) -> String {
    let under = under
        .iter()
        .map(uuid::Uuid::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "sub-agents under session(s) {under} are pinned to the profile '{profile}'; remove those \
         sessions first with {remedy}"
    )
}

/// [`MekaError::ProfilePinnedBySubagents`] with the shell's remedy.
fn profile_pinned_shell_sentence(profile: &str, under: &[uuid::Uuid]) -> String {
    profile_pinned_sentence(profile, under, "`meka session remove <id>`")
}

/// [`MekaError::AccountCredentialKind`] with the shell's remedy.
fn account_credential_shell_sentence(
    account: &str,
    backend: &str,
    given: Option<AccountSecretKind>,
) -> String {
    match given {
        Some(kind) => kind.refusal(account, backend, &format!("`{}`", kind.flag())),
        None => format!("'{account}' is on '{backend}', which takes an API key"),
    }
}

/// What a credential stored for an MCP server stands in the way of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpCredentialObstacle {
    /// A bearer is stored for the server, which a login would leave unsent beside the `[auth]`
    /// block it writes.
    StoredBearer,
    /// A credential is stored under a name no entry claims, which a new entry would adopt.
    LeftFromRemovedServer,
}

impl McpCredentialObstacle {
    /// The refusal, with `remedy` as the door words what clears the credential.
    pub fn sentence(self, server_name: &str, remedy: &str) -> String {
        match self {
            Self::StoredBearer => format!(
                "server '{server_name}' has a stored bearer, which a login would leave unsent; \
                 drop it first with {remedy}"
            ),
            Self::LeftFromRemovedServer => format!(
                "'{server_name}' has a stored credential left over from a removed server; clear it \
                 first with {remedy}"
            ),
        }
    }

    /// The refusal with the shell's remedy.
    pub(crate) fn shell_sentence(self, server_name: &str) -> String {
        let remedy = match self {
            Self::StoredBearer => format!("`meka mcp logout {server_name}`"),
            Self::LeftFromRemovedServer => format!("`meka mcp remove {server_name}`"),
        };
        self.sentence(server_name, &remedy)
    }
}

/// Why no profile is selected: the facts, for each host to word with its own remedy, since the
/// shell's command is the wrong advice to a client that administers the installation over HTTP.
/// `Display` is the shell's sentence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProfileRefusal {
    /// No profile is configured at all.
    NoProfiles,
    /// Several are, and `default_profile` names none of them.
    NoDefault { configured: Vec<String> },
    /// The one asked for, by `--profile` or by `default_profile`, is not configured; `configured`
    /// is what is, possibly nothing.
    Unknown {
        requested: String,
        source: ProfileRequest,
        configured: Vec<String>,
    },
}

impl std::fmt::Display for ProfileRefusal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoProfiles => formatter.write_str(
                "no profile configured; run `meka account add <name>`, then `meka profile add \
                 <name>`",
            ),
            // Names `meka profile use`, which is what actually writes `default_profile`. Saying
            // only "set `default_profile`" sends the reader to hand-edit a file for something a
            // command does, and this state is most often reached by `meka profile remove`
            // dropping a pointer to the profile it deleted.
            Self::NoDefault { configured } => write!(
                formatter,
                "multiple profiles configured ({}) and no `default_profile`; pick one with `meka \
                 profile use <name>`",
                configured.join(", ")
            ),
            // The remedy differs by where the name came from. Telling someone who just typed
            // `--profile typo` to "pass `--profile`" is advice they have already taken; telling
            // someone whose `default_profile` names a deleted profile to run `meka profile list`
            // is not enough.
            Self::Unknown {
                requested,
                source,
                configured,
            } => write!(
                formatter,
                "{}; {}",
                crate::text::unknown_name("profile", requested, configured),
                match (source, configured.is_empty()) {
                    (_, true) => "create one with `meka profile add <name>`",
                    (ProfileRequest::Flag, false) => "pass a configured name to `--profile`",
                    (ProfileRequest::DefaultProfile, false) =>
                        "point `default_profile` at one with `meka profile use <name>`",
                }
            ),
        }
    }
}

impl std::error::Error for ProfileRefusal {}

/// Which tier asked for the profile `config::select_profile` could not find.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfileRequest {
    /// `--profile <name>` on this run.
    Flag,
    /// `default_profile` in `config.toml`, which is also what `meka profile use` writes.
    DefaultProfile,
}
/// One of the two secrets a person hands an account's door, which a refusal of it names with
/// where it was given.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountSecretKind {
    /// The key an API-key backend takes.
    ApiKey,
    /// The long-lived token a subscription's issuer mints for a person to carry in place of a
    /// login.
    Token,
}

impl AccountSecretKind {
    /// What to call it when telling the user about it.
    pub const fn label(self) -> &'static str {
        match self {
            Self::ApiKey => "API key",
            Self::Token => "long-lived token",
        }
    }

    /// The `meka account` flag that says it is on stdin.
    pub const fn flag(self) -> &'static str {
        match self {
            Self::ApiKey => "--api-key-stdin",
            Self::Token => "--token-stdin",
        }
    }

    /// That an account on `backend` takes none, with `given_as` as the surface names where it
    /// was given.
    pub fn refusal(self, account: &str, backend: &str, given_as: &str) -> String {
        match self {
            Self::ApiKey => format!(
                "'{account}' is on '{backend}', which logs in through the browser and takes no \
                 API key; drop {given_as}"
            ),
            Self::Token => format!(
                "'{account}' is on '{backend}', which takes no long-lived token; drop {given_as}"
            ),
        }
    }
}

/// One of the two secrets a person stores for an MCP server by hand, which a refusal about it
/// names with the way to store it again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpSecretKind {
    Bearer,
    ClientSecret,
}

impl McpSecretKind {
    /// What to call it when telling the user about it.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Bearer => "bearer token",
            Self::ClientSecret => "client secret",
        }
    }

    /// That the stored one is not presented, with `remedy` as the surface words storing another.
    pub fn sentence(self, server_name: &str, stored_for: Option<&str>, remedy: &str) -> String {
        let label = self.label();
        match stored_for {
            Some(origin) => format!(
                "MCP server '{server_name}' holds a {label} stored for {origin}, not its URL; \
                 store one for it with {remedy}"
            ),
            None => format!(
                "MCP server '{server_name}' holds a {label} stored for no configured server; \
                 store one for its URL with {remedy}"
            ),
        }
    }

    /// The refusal with the shell's remedy.
    pub(crate) fn shell_sentence(self, server_name: &str, stored_for: Option<&str>) -> String {
        let flag = match self {
            Self::Bearer => "--auth-token-stdin",
            Self::ClientSecret => "--client-secret-stdin",
        };
        self.sentence(
            server_name,
            stored_for,
            &format!("`meka mcp login {server_name} {flag}`"),
        )
    }
}

/// The catalog every surface reports a failure under: the `type` of an HTTP Problem Detail and
/// the `error_type` a session's `last_turn` records. One vocabulary, so a client branches on the
/// same name wherever it meets the failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    Auth,
    AuthScope,
    SessionNotFound,
    /// A named resource that is not a session: a skill, a memory, an MCP server, a background
    /// task, a turn stream. Distinct from [`Self::SessionNotFound`] because `type` is the
    /// machine-readable code a client switches on, and "your session is gone" and "that skill does
    /// not exist" call for very different responses.
    NotFound,
    /// The token's scopes are sufficient, but the *session* sits at too low a permission for what
    /// was asked.
    ///
    /// Distinct from [`Self::AuthScope`], which is the same 403 with the opposite remedy. A client
    /// routing on `type` reads `auth-scope` as "get a better token" and will re-provision forever;
    /// the fix here is `PATCH /v1/sessions/{id}` with a higher `permission`.
    SessionPermission,
    SessionLocked,
    /// The session exists but is not resident in memory, and the endpoint needs live state.
    ///
    /// Distinct from [`Self::TurnInFlight`], which reads as "something is running, cancel it" and
    /// sends a client into a `POST /cancel` loop that returns 204 forever because there is no turn.
    /// The remedy here is the opposite: submit a turn, which loads the session.
    SessionNotLoaded,
    TurnInFlight,
    TurnCanceled,
    /// A re-attached stream ended with no recorded outcome, because the task that would have
    /// recorded one died. Only ever carried inside a terminal `turn.failed` SSE event, never as an
    /// HTTP response body, but cataloged here so the type URI has one definition rather than a
    /// string literal at the emitting site.
    StreamDetached,
    /// The only SSE consumer fell behind the broadcast buffer, so the turn was stopped for it.
    /// SSE-only, like [`Self::StreamDetached`]: it rides a terminal `turn.failed` and is never an
    /// HTTP response body.
    SseLag,
    RequestNotFound,
    Idempotency,
    /// The inbox item's text is already in the conversation, so only a turn can answer it now and
    /// there is nothing to take back.
    InboxAppended,
    /// The cancel named a turn that is not the one in flight. Distinct from a 204 for "no turn",
    /// because the caller was aiming at something specific and it is gone; whatever runs now is
    /// somebody else's.
    TurnMismatch,
    /// The named skill lives under a read-only root from `[skills] additional_directories`, so
    /// writing it here would create a shadowing copy in Meka's own store rather than change the
    /// file.
    ///
    /// Distinct from [`Self::InvalidBody`]: the request is well-formed and the remedy is to pick
    /// another name or edit that file directly, not to fix the payload.
    StoreReadOnly,
    /// `PUT /v1/instructions` would write `instructions.md`, which this server does not read:
    /// `--instructions`, `MEKA_INSTRUCTIONS`, `MEKA_INSTRUCTIONS_FILE` or the `instructions/`
    /// directory stands above it. Not [`Self::StoreReadOnly`], whose remedy is another name: this
    /// one's is unsetting the source in charge.
    InstructionsOverridden,
    /// The account's credential refreshes under its name while something holds it, a session
    /// resident on this server or another Meka refreshing it now: renamed under it, the next
    /// refresh would write to a row that is gone.
    AccountInUse,
    /// The server has begun shutting down and takes nothing on that would outlive it, such as a
    /// browser login whose credential would be stored after the drain.
    ShuttingDown,
    /// The id names a sub-agent's conversation, which only its parent can continue.
    ///
    /// Distinct from [`Self::InvalidBody`] for the reason [`Self::StoreReadOnly`] is: the request
    /// parsed and validated, and no edit to it will ever be accepted. A client routing on `type`
    /// reads `invalid-body` as "my payload is malformed" and rewrites the payload forever, when the
    /// remedy is to stop addressing this id and call `agent_followup` from the parent instead.
    ///
    /// Not [`Self::SessionPermission`], which is about the level a session runs at and is raised
    /// with `PATCH /v1/sessions/{id}`; no permission makes a sub-agent drivable from outside its
    /// parent. Not [`Self::SessionNotFound`] either: the session exists and every read endpoint
    /// still serves it.
    SessionNotDrivable,
    /// The id names a sub-agent this process is not running, so there is no feed to read; its
    /// feed exists while its parent runs it.
    ///
    /// Its own type rather than [`Self::SessionNotLoaded`], whose remedy is to load the session
    /// by submitting a turn: a sub-agent is never loaded that way, and a client acting on that
    /// type would be refused with [`Self::SessionNotDrivable`] for its trouble. Not that one
    /// either, since reading a sub-agent is allowed; only its feed is absent.
    SubagentNotRunning,
    InvalidBody,
    /// `If-Match` named a conversation that has since changed: a rewind or a fork decided on a
    /// conversation that is no longer the one the server holds. The remedy is to read it again and
    /// decide again, which `position` on the detail supports.
    PreconditionFailed,
    /// The conversation Meka assembled still exceeds the profile's `max_request_bytes` after every
    /// older image was redacted, so Meka refused to send it.
    ///
    /// Meka's own refusal, which is why it is a 422 and not one of the 502s: nothing was sent and
    /// no provider judged it, so there is no upstream response to relay and `detail` is the whole
    /// answer. Distinct from [`Self::PayloadTooLarge`], which is `max_body_bytes` on the HTTP
    /// request rather than the profile's ceiling on what Meka may send, and from
    /// [`Self::ContextOverflow`], which is the model's window and comes back from the provider.
    ///
    /// Resending the same turn will be refused identically; the remedy is in `detail`.
    RequestTooLarge,
    PayloadTooLarge,
    ConcurrencyLimit,
    /// An upstream call failed for a reason Meka could not place in one of the classes below.
    ///
    /// **A catch-all, not a "permanent" bucket, and the difference is worth stating because the
    /// obvious reading of the name is the wrong one.** It is the `else` arm of
    /// [`provider_http_error`] plus every site that builds a bare [`MekaError::Provider`], so a
    /// revoked credential lands here, and so do a 408, a 425, a 200 whose body was replaced by a
    /// proxy's HTML, and any mid-stream error type outside the retryable allowlists. Several of
    /// those are transient; Meka simply did not recognize them as such.
    ///
    /// So it means "not classified as transient", which is weaker than "will fail again", and the
    /// docs must not promise the stronger thing. [`Self::ProviderUnavailable`] is the positive
    /// signal and this is its absence.
    Provider,
    /// The upstream failed in a way Meka's own classifier had already labeled transient.
    ///
    /// A 502 like [`Self::Provider`], and a distinct `type` for the reason
    /// [`Self::ContextOverflow`] is one: the remedies differ. This one is worth sending again after
    /// a pause. Its absence is not the opposite claim, only the lack of this one; see
    /// [`Self::Provider`].
    ///
    /// **A relayed `Retry-After` cannot be what separates this from [`Self::Provider`].** That
    /// header is absent from most of this variant's own instances: a transport failure has no
    /// response to carry one, a mid-stream `overloaded_error` has no headers to read, and
    /// [`parse_retry_after`] reads only the delta-seconds form, so an upstream answering with an
    /// HTTP date sends none Meka can use. An overload would otherwise arrive byte-identical to a
    /// dead credential, and a client would have to choose between retrying that credential
    /// forever and dropping turns a second attempt would have completed.
    ///
    /// Claims a *class*, never an outcome, and says nothing about how many attempts Meka made.
    /// `should_retry_provider_error` declines to retry at all once any output has reached the
    /// stream or the retry budget is spent, so this can arrive after three attempts or after none.
    ProviderUnavailable,
    /// The upstream rejected the request for quota or billing, by a signal it documents: a 402, a
    /// quota code on a 429, or the Claude subscription's exhausted window.
    ///
    /// A 502 like [`Self::Provider`], and a distinct `type` because the remedy differs from both
    /// neighbors: not a resend after a pause, which [`Self::ProviderUnavailable`] invites, and not
    /// a shorter conversation. Nothing changes until the reset, which rides as `Retry-After` when
    /// the upstream stated one.
    ProviderExhausted,
    /// The conversation no longer fits the model's context window, and Meka could not compact it
    /// down far enough (or `auto_compact` is off).
    ///
    /// A 502 like [`Self::Provider`], because the upstream is what rejected the turn, but a
    /// distinct `type` so a client can tell the two apart. They call for opposite responses:
    /// `provider` is "the upstream is unwell, try the same request again", while this one will
    /// reject the same request forever. A client that cannot distinguish them retries an oversized
    /// conversation until it gives up on wall-clock, which is the failure this variant exists to
    /// prevent. The remedy is to shorten the conversation: `POST /v1/sessions/{id}/compact`, or
    /// `/rewind`, or a smaller message.
    ///
    /// Not [`Self::PayloadTooLarge`], which is Meka's own `max_body_bytes` on the HTTP request and
    /// has nothing to do with the model's window; a request well under one limit routinely exceeds
    /// the other.
    ContextOverflow,
    /// The upstream rejected the turn as too long over the output cap the profile states rather
    /// than the conversation: [`MekaError::OutputCapTooLarge`].
    ///
    /// A 502 like [`Self::ContextOverflow`], because the upstream is what rejected the turn, and a
    /// distinct `type` because the remedies differ: compacting does not help, and lowering the
    /// profile's `max_output_tokens` does.
    OutputCapTooLarge,
    /// A server marked `[mcp.servers.<name>] required` was not connected when a turn asked for it,
    /// so the turn was refused before anything reached the provider.
    ///
    /// A 503 rather than a 502: the dependency that is unwell is one Meka manages rather than the
    /// model provider, and the caller's request was never forwarded to anything. Distinct from
    /// [`Self::Internal`], which reads as "Meka broke" and sends an operator to the wrong log: Meka
    /// classified this one correctly, and the fault is in a subprocess or a remote MCP server.
    McpUnavailable,
    Internal,
}

impl ErrorKind {
    /// Every entry of the catalog, for a reader that holds a `type` and wants the kind back.
    pub(crate) const ALL: [Self; 33] = [
        Self::Auth,
        Self::AuthScope,
        Self::SessionNotFound,
        Self::NotFound,
        Self::SessionPermission,
        Self::SessionLocked,
        Self::SessionNotLoaded,
        Self::TurnInFlight,
        Self::TurnCanceled,
        Self::StreamDetached,
        Self::SseLag,
        Self::RequestNotFound,
        Self::Idempotency,
        Self::InboxAppended,
        Self::TurnMismatch,
        Self::StoreReadOnly,
        Self::InstructionsOverridden,
        Self::AccountInUse,
        Self::ShuttingDown,
        Self::SessionNotDrivable,
        Self::SubagentNotRunning,
        Self::InvalidBody,
        Self::PreconditionFailed,
        Self::RequestTooLarge,
        Self::PayloadTooLarge,
        Self::ConcurrencyLimit,
        Self::Provider,
        Self::ProviderUnavailable,
        Self::ProviderExhausted,
        Self::ContextOverflow,
        Self::OutputCapTooLarge,
        Self::McpUnavailable,
        Self::Internal,
    ];

    /// The kind a stored name denotes, for a row the store wrote with [`Self::name`].
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|kind| kind.name() == name)
    }

    /// The kind's one name, the slug its `type` URI ends in: what the store records, so a row
    /// carries the fact and not one host's spelling of it.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Auth => "auth",
            Self::AuthScope => "auth-scope",
            Self::SessionNotFound => "session-not-found",
            Self::NotFound => "not-found",
            Self::SessionPermission => "session-permission",
            Self::SessionLocked => "session-locked",
            Self::SessionNotLoaded => "session-not-loaded",
            Self::TurnInFlight => "turn-in-flight",
            Self::TurnCanceled => "turn-canceled",
            Self::StreamDetached => "stream-detached",
            Self::SseLag => "sse-lag",
            Self::RequestNotFound => "request-not-found",
            Self::Idempotency => "idempotency",
            Self::InboxAppended => "inbox-appended",
            Self::TurnMismatch => "turn-mismatch",
            Self::StoreReadOnly => "store-read-only",
            Self::InstructionsOverridden => "instructions-overridden",
            Self::AccountInUse => "account-in-use",
            Self::ShuttingDown => "shutting-down",
            Self::SessionNotDrivable => "session-not-drivable",
            Self::SubagentNotRunning => "subagent-not-running",
            Self::InvalidBody => "invalid-body",
            Self::PreconditionFailed => "precondition-failed",
            Self::RequestTooLarge => "request-too-large",
            Self::PayloadTooLarge => "payload-too-large",
            Self::ConcurrencyLimit => "concurrency-limit",
            Self::Provider => "provider",
            Self::ProviderUnavailable => "provider-unavailable",
            Self::ProviderExhausted => "provider-exhausted",
            Self::ContextOverflow => "context-overflow",
            Self::OutputCapTooLarge => "output-cap-too-large",
            Self::McpUnavailable => "mcp-unavailable",
            Self::Internal => "internal",
        }
    }

    /// The `type` URI a Problem Detail carries: [`Self::name`] under Meka's error namespace.
    pub const fn type_uri(self) -> &'static str {
        match self {
            Self::Auth => "https://meka.bot/errors/auth",
            Self::AuthScope => "https://meka.bot/errors/auth-scope",
            Self::SessionNotFound => "https://meka.bot/errors/session-not-found",
            Self::NotFound => "https://meka.bot/errors/not-found",
            Self::SessionPermission => "https://meka.bot/errors/session-permission",
            Self::SessionLocked => "https://meka.bot/errors/session-locked",
            Self::SessionNotLoaded => "https://meka.bot/errors/session-not-loaded",
            Self::TurnInFlight => "https://meka.bot/errors/turn-in-flight",
            Self::TurnCanceled => "https://meka.bot/errors/turn-canceled",
            Self::StreamDetached => "https://meka.bot/errors/stream-detached",
            Self::SseLag => "https://meka.bot/errors/sse-lag",
            Self::RequestNotFound => "https://meka.bot/errors/request-not-found",
            Self::Idempotency => "https://meka.bot/errors/idempotency",
            Self::InboxAppended => "https://meka.bot/errors/inbox-appended",
            Self::TurnMismatch => "https://meka.bot/errors/turn-mismatch",
            Self::StoreReadOnly => "https://meka.bot/errors/store-read-only",
            Self::InstructionsOverridden => "https://meka.bot/errors/instructions-overridden",
            Self::AccountInUse => "https://meka.bot/errors/account-in-use",
            Self::ShuttingDown => "https://meka.bot/errors/shutting-down",
            Self::SessionNotDrivable => "https://meka.bot/errors/session-not-drivable",
            Self::SubagentNotRunning => "https://meka.bot/errors/subagent-not-running",
            Self::InvalidBody => "https://meka.bot/errors/invalid-body",
            Self::PreconditionFailed => "https://meka.bot/errors/precondition-failed",
            Self::RequestTooLarge => "https://meka.bot/errors/request-too-large",
            Self::PayloadTooLarge => "https://meka.bot/errors/payload-too-large",
            Self::ConcurrencyLimit => "https://meka.bot/errors/concurrency-limit",
            Self::Provider => "https://meka.bot/errors/provider",
            Self::ProviderUnavailable => "https://meka.bot/errors/provider-unavailable",
            Self::ProviderExhausted => "https://meka.bot/errors/provider-exhausted",
            Self::ContextOverflow => "https://meka.bot/errors/context-overflow",
            Self::OutputCapTooLarge => "https://meka.bot/errors/output-cap-too-large",
            Self::McpUnavailable => "https://meka.bot/errors/mcp-unavailable",
            Self::Internal => "https://meka.bot/errors/internal",
        }
    }

    /// The fixed `title` a Problem Detail carries beside the `type`.
    pub const fn title(self) -> &'static str {
        match self {
            Self::Auth => "Authentication failed",
            Self::AuthScope => "Insufficient scope",
            Self::SessionNotFound => "Session not found",
            Self::NotFound => "Resource not found",
            Self::SessionPermission => "Session permission too low",
            Self::SessionLocked => "Session is locked by another process",
            Self::SessionNotLoaded => "Session is not loaded",
            Self::TurnInFlight => "Turn already in flight",
            Self::TurnCanceled => "Turn canceled",
            Self::StreamDetached => "Turn outcome unavailable",
            Self::SseLag => "SSE consumer lagged",
            Self::RequestNotFound => "Pending request not found",
            Self::Idempotency => "Idempotency-Key conflict",
            Self::InboxAppended => "Inbox item already appended",
            Self::TurnMismatch => "Turn is not the one in flight",
            Self::StoreReadOnly => "Skill is in a read-only directory",
            Self::InstructionsOverridden => "Another source overrides instructions.md",
            Self::AccountInUse => "The account's credential is in use",
            Self::ShuttingDown => "The server is shutting down",
            Self::SessionNotDrivable => "Session is a sub-agent's conversation",
            Self::SubagentNotRunning => "Sub-agent is not running here",
            Self::InvalidBody => "Invalid request body",
            Self::PreconditionFailed => "Precondition failed",
            Self::RequestTooLarge => "Request exceeds the profile's size ceiling",
            Self::PayloadTooLarge => "Request body exceeds configured limit",
            Self::ConcurrencyLimit => "Process-wide concurrency limit reached",
            Self::Provider => "Provider call failed",
            Self::ProviderUnavailable => "Provider temporarily unavailable",
            Self::ProviderExhausted => "Provider quota exhausted",
            Self::ContextOverflow => "Conversation exceeds the model's context window",
            Self::OutputCapTooLarge => {
                "Profile reserves too much of the context window for the reply"
            }
            Self::McpUnavailable => "Required MCP server is not ready",
            Self::Internal => "Internal server error",
        }
    }
}

/// The sentence for every failure that is Meka's own fault, which reaches an HTTP caller as a 500:
/// the fault is the operator's to read about, so the sentence names the log and nothing else, in
/// words that hold on a terminal and in an editor as they do over HTTP.
pub const INTERNAL_SENTENCE: &str = "internal error; the reason is in the Meka log";

/// The sentence for a transient upstream failure, the same whether or not the failure carried a
/// `Retry-After` to relay. Named rather than written twice because a caller matching on `type`
/// gets one answer and a human reading `detail` must not get two.
const PROVIDER_UNAVAILABLE_SENTENCE: &str = "the provider did not complete this turn";

impl MekaError {
    /// Where this error sits in the catalog. The one classification, so the HTTP surface and the
    /// outcome a session's row records cannot disagree about what a failure was.
    pub fn kind(&self) -> ErrorKind {
        match self {
            // The 422s whose remedy is the same: change what was sent. A `Config` refusal is
            // about what the caller sent or how the installation is set up, in its own words.
            Self::Config(_)
            | Self::Usage(_)
            | Self::EmptyPrompt
            | Self::DisabledLevel { .. }
            | Self::ProfileNotConfigured { .. }
            | Self::ProfileNotServed { .. }
            | Self::UnknownProject { .. }
            | Self::ProfileDefaultStillNeeded { .. }
            | Self::AccountLoginRequired { .. }
            | Self::AccountLoginSpent { .. }
            | Self::AccountCredentialGone { .. }
            | Self::AccountSignedInAgain { .. }
            | Self::ImportNamesUnknownProfile { .. }
            | Self::ImportNamesNoProfile
            | Self::ImportNamesUnknownProject { .. }
            | Self::AccountCredentialKind { .. }
            | Self::AccountCredentialLeftOver { .. }
            | Self::ProfileNamesNoModel { .. }
            | Self::ProfileReadsNoImages { .. }
            | Self::ProfileRecordedBySessions { .. }
            | Self::ProfilePinnedBySubagents { .. }
            | Self::ProfileUnselected(_)
            | Self::ProfileSelectedAtStart { .. }
            | Self::AccountLoginRejected { .. }
            | Self::McpCredentialInTheWay { .. } => ErrorKind::InvalidBody,
            // Its own type, as a resident session's use of the account is: the request is right
            // and the remedy is to wait, not to change it.
            Self::AccountRefreshing { .. } | Self::AccountInUse { .. } => ErrorKind::AccountInUse,
            Self::InstructionsOverridden { .. } => ErrorKind::InstructionsOverridden,
            Self::UnknownAccount { .. } => ErrorKind::NotFound,
            // Same status as the three above, different `type`, because the remedies do not
            // overlap: Meka's own ceiling, refused before anything was sent, and a permanent
            // property of the id itself.
            Self::RequestTooLarge(_) => ErrorKind::RequestTooLarge,
            Self::SessionNotDrivable(_) => ErrorKind::SessionNotDrivable,
            // Everything upstream the transient class did not claim: `provider_http_error`'s
            // `else`, so a revoked credential lands here and so does a 408, a 425 and any
            // mid-stream error type outside the retryable allowlists. `InvalidRequest` belongs
            // here despite naming a 400: what the upstream called invalid is the conversation
            // Meka assembled, which the caller neither sent nor can fix by correcting its own
            // payload, and sending it again unchanged gets the same 400 back.
            Self::Provider(_) | Self::InvalidRequest(_) | Self::AccountLoginUnanswered { .. } => {
                ErrorKind::Provider
            }
            // The transient class, recovered from the branch the retry classifier took rather
            // than guessed at here. `StreamError` belongs with it because every producer is
            // transport-shaped: an idle timeout, an `Err` from the SSE stream itself, a stream
            // that ended before its terminal event. A malformed SSE payload is not one of them,
            // being skipped with a warning, so nothing here resends into a body the provider
            // would reject identically forever.
            Self::StreamError(_) | Self::RetryableProvider { .. } => ErrorKind::ProviderUnavailable,
            Self::ProviderExhausted { .. } => ErrorKind::ProviderExhausted,
            Self::ContextOverflow(_) => ErrorKind::ContextOverflow,
            Self::OutputCapTooLarge { .. } => ErrorKind::OutputCapTooLarge,
            // A fully classified pre-flight refusal: answering "internal server error" would send
            // an operator looking for a bug in Meka instead of at the subprocess that did not
            // start.
            Self::McpTurnGated { .. }
            | Self::McpLoginRequired { .. }
            | Self::McpSecretForAnotherUrl { .. } => ErrorKind::McpUnavailable,
            // The memory and skill doors' refusals: a name taken is the caller's to change, one
            // that is not there is a resource missing, and a skill in a read-only root is the
            // store refusing the write, as `PUT /v1/skills/{name}` answers it.
            Self::MemoryExists { .. } | Self::SkillExists { .. } => ErrorKind::InvalidBody,
            Self::MemoryNotFound { .. } | Self::SkillNotFound { .. } => ErrorKind::NotFound,
            Self::SkillInReadOnlyRoot { .. } => ErrorKind::StoreReadOnly,
            // The MCP door's: a name the client lacks is a resource missing, a disabled server is
            // the caller asking what the config forbids, and an attempt that failed is upstream.
            Self::UnknownMcpServer { .. } => ErrorKind::NotFound,
            Self::McpServerDisabled { .. } => ErrorKind::InvalidBody,
            Self::McpReconnectFailed { .. } | Self::McpToolsFailed { .. } => ErrorKind::Provider,
            // The schedule door's, as `POST` and `DELETE /v1/schedules` answer them: nowhere for a
            // schedule to go and none by that id are resources missing; a level is the session's
            // to raise; a gate is either, by what would lift it.
            Self::SchedulingDisabled | Self::ScheduleNotFound { .. } => ErrorKind::NotFound,
            Self::UnattendedWorkRefused { .. } => ErrorKind::SessionPermission,
            Self::GateNotAuthorized {
                the_level_lifts_it, ..
            } => match the_level_lifts_it {
                true => ErrorKind::SessionPermission,
                false => ErrorKind::InvalidBody,
            },
            Self::ScheduleLimitReached { .. } | Self::AmbiguousScheduleId { .. } => {
                ErrorKind::InvalidBody
            }
            Self::Interrupted => ErrorKind::TurnCanceled,
            Self::SessionLocked(_) => ErrorKind::SessionLocked,
            Self::SessionNotFound(_) => ErrorKind::SessionNotFound,
            Self::TurnInFlight { .. } | Self::EditInFlight { .. } | Self::SubagentAtWork { .. } => {
                ErrorKind::TurnInFlight
            }
            Self::TooManyTurns { .. } => ErrorKind::ConcurrencyLimit,
            Self::Leaving => ErrorKind::ShuttingDown,
            Self::TurnMismatch { .. } => ErrorKind::TurnMismatch,
            Self::SessionClosed | Self::SessionNotLoaded(_) => ErrorKind::SessionNotLoaded,
            Self::SubagentNotRunning(_) => ErrorKind::SubagentNotRunning,
            Self::SessionNotStored => ErrorKind::SessionNotFound,
            Self::InboxItemNotOpen { .. } => ErrorKind::NotFound,
            Self::InboxItemAppended { .. } => ErrorKind::InboxAppended,
            Self::TurnNotFound { .. }
            | Self::TaskNotFound { .. }
            | Self::LoginNotFound { .. }
            | Self::BlobNotFound { .. } => ErrorKind::NotFound,
            Self::Precondition { .. } => ErrorKind::PreconditionFailed,
            Self::TurnNotInContext { .. } | Self::TooFewTurns { .. } => ErrorKind::InvalidBody,
            Self::ChildrenAtWork { .. } => ErrorKind::TurnInFlight,
            Self::PromptGone { .. } => ErrorKind::RequestNotFound,
            Self::NotAnAnswerer { .. } | Self::AnswerMismatch { .. } => ErrorKind::InvalidBody,
            // Something else holds what was asked for, as another process holds a locked session.
            Self::FileServiceTaken => ErrorKind::SessionLocked,
            // An installation fault is the operator's to fix and its sentence names their
            // `ca_cert_file`, their proxy URL or their `base_url`; a caller can do nothing with
            // any of it, and reading it as a 422 would have them rewriting a payload forever.
            // The same 500 every server fault gets, with the text in the log where the person
            // who wrote the file can read it.
            Self::Installation(_)
            | Self::Database(_)
            | Self::Io(_)
            | Self::ToolExecution { .. }
            | Self::ToolRegistration { .. }
            | Self::Internal(_)
            | Self::InboxItemsWithdrawn { .. }
            | Self::OpensNoSession
            | Self::McpConnection { .. }
            | Self::McpToolExecution { .. }
            | Self::McpAuth { .. } => ErrorKind::Internal,
        }
    }

    /// What Meka says about this error to a caller: what happened and, where there is exactly
    /// one, the remedy. Never the upstream's own text, which [`Self::upstream_body`] carries for
    /// the one surface configured to relay it, and never an installation fault's path, which is
    /// the operator's to read in the log.
    pub fn sentence(&self) -> String {
        match self {
            Self::Config(message)
            | Self::Usage(message)
            | Self::RequestTooLarge(message)
            | Self::SessionNotDrivable(message) => message.clone(),
            Self::EmptyPrompt
            | Self::DisabledLevel { .. }
            | Self::ProfileNotConfigured { .. }
            | Self::ProfileNotServed { .. }
            | Self::UnknownProject { .. }
            | Self::ProfileDefaultStillNeeded { .. }
            | Self::AccountLoginRequired { .. }
            | Self::AccountCredentialGone { .. }
            | Self::AccountSignedInAgain { .. }
            | Self::ImportNamesUnknownProfile { .. }
            | Self::ImportNamesNoProfile
            | Self::ImportNamesUnknownProject { .. }
            | Self::AccountCredentialKind { .. }
            | Self::AccountCredentialLeftOver { .. }
            | Self::AccountRefreshing { .. }
            | Self::UnknownAccount { .. }
            | Self::AccountInUse { .. }
            | Self::ProfileSelectedAtStart { .. }
            | Self::InstructionsOverridden { .. }
            | Self::ProfileNamesNoModel { .. }
            | Self::ProfileReadsNoImages { .. }
            | Self::ProfileRecordedBySessions { .. }
            | Self::ProfilePinnedBySubagents { .. }
            | Self::ProfileUnselected(_)
            | Self::McpCredentialInTheWay { .. }
            | Self::McpLoginRequired { .. }
            | Self::McpSecretForAnotherUrl { .. }
            | Self::OutputCapTooLarge { .. }
            | Self::SessionNotFound(_)
            | Self::TurnInFlight { .. }
            | Self::EditInFlight { .. }
            | Self::SubagentAtWork { .. }
            | Self::TooManyTurns { .. }
            | Self::Leaving
            | Self::TurnMismatch { .. }
            | Self::SessionClosed
            | Self::SessionNotLoaded(_)
            | Self::SubagentNotRunning(_)
            | Self::SessionNotStored
            | Self::InboxItemNotOpen { .. }
            | Self::InboxItemAppended { .. }
            | Self::TurnNotFound { .. }
            | Self::TaskNotFound { .. }
            | Self::LoginNotFound { .. }
            | Self::AccountLoginUnanswered { .. }
            | Self::BlobNotFound { .. }
            | Self::Precondition { .. }
            | Self::TurnNotInContext { .. }
            | Self::TooFewTurns { .. }
            | Self::ChildrenAtWork { .. }
            | Self::PromptGone { .. }
            | Self::NotAnAnswerer { .. }
            | Self::AnswerMismatch { .. }
            | Self::FileServiceTaken
            | Self::MemoryExists { .. }
            | Self::MemoryNotFound { .. }
            | Self::SkillNotFound { .. }
            | Self::SchedulingDisabled
            | Self::UnattendedWorkRefused { .. }
            | Self::GateNotAuthorized { .. }
            | Self::ScheduleLimitReached { .. }
            | Self::ScheduleNotFound { .. }
            | Self::AmbiguousScheduleId { .. } => self.to_string(),
            // The shell's sentences name where the store is, which is the operator's to read.
            Self::SkillExists { name, .. } => format!("skill '{name}' already exists"),
            Self::SkillInReadOnlyRoot { name, remedy, .. } => {
                read_only_skill_sentence(name, remedy)
            }
            Self::UnknownMcpServer { .. } => self.to_string(),
            // A connector's reason can carry a spawn command line and a URL with its key, which
            // are for the operator's terminal: the name travels and the reason stays in the log.
            Self::McpServerDisabled { name } => format!(
                "MCP server '{name}' did not reconnect; it is disabled; the reason is in the Meka \
                 log"
            ),
            Self::McpReconnectFailed { name, was, .. } => format!(
                "MCP server '{name}' did not reconnect; it is {was}; the reason is in the Meka log"
            ),
            Self::McpToolsFailed { name, .. } => format!(
                "MCP server '{name}' could not list its tools; the reason is in the Meka log"
            ),
            Self::AccountLoginSpent { account, .. } => format!(
                "account '{account}' must sign in again; run `meka account login {account}`"
            ),
            Self::AccountLoginRejected { account, .. } => format!(
                "the login for account '{account}' was rejected; the reason is in the Meka log"
            ),
            Self::Provider(_) | Self::InvalidRequest(_) => {
                "the provider rejected or failed this turn".to_string()
            }
            Self::StreamError(_) | Self::RetryableProvider { .. } => {
                PROVIDER_UNAVAILABLE_SENTENCE.to_string()
            }
            Self::ProviderExhausted { resets_after, .. } => match resets_after {
                Some(after) => format!(
                    "the profile's quota or credit is exhausted; access resumes in {}",
                    crate::text::format_duration_words(*after)
                ),
                None => "the profile's quota or credit is exhausted".to_string(),
            },
            Self::ContextOverflow(_) => {
                "the conversation exceeds the model's context window; compact it before retrying"
                    .to_string()
            }
            // The names travel and the reasons do not: a reason is the connector's own text and
            // can carry a spawn failure complete with the command line and its path; the names
            // are the operator's own configuration and the only part a caller can act on.
            Self::McpTurnGated { servers } => format!(
                "required MCP server(s) not ready: {}; each server's reason is in the Meka log",
                servers
                    .iter()
                    .map(|(name, _)| name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Self::Interrupted => {
                "turn was canceled (client cancel, shutdown, or disconnect)".to_string()
            }
            Self::SessionLocked(id) => format!("session {id} is locked by another process"),
            Self::Installation(_)
            | Self::Database(_)
            | Self::Io(_)
            | Self::ToolExecution { .. }
            | Self::ToolRegistration { .. }
            | Self::Internal(_)
            | Self::InboxItemsWithdrawn { .. }
            | Self::OpensNoSession
            | Self::McpConnection { .. }
            | Self::McpToolExecution { .. }
            | Self::McpAuth { .. } => INTERNAL_SENTENCE.to_string(),
        }
    }

    /// Whether this failure says the profile cannot serve a request right now, which is what a
    /// fallback profile is for: the transient class once its retries are spent, and a rejection for
    /// quota or billing. Not a request the upstream judged wrong, which another profile would
    /// judge the same, and not a credential it rejected, which only the operator can fix.
    pub fn is_profile_unavailable(&self) -> bool {
        matches!(
            self,
            Self::RetryableProvider { .. } | Self::StreamError(_) | Self::ProviderExhausted { .. }
        )
    }

    /// Whether Claude rejected the request over the signature of a `thinking` block it was sent
    /// back, or over a `redacted_thinking` block, which is all signature: the same conversation
    /// without its thinking answers either. Two rejections open with
    /// [`THINKING_SIGNATURE_REJECTION`]: a block whose earlier conversation has changed since it
    /// was produced (on an account that enforces the check), and one whose signature the API
    /// cannot verify at all. A redacted block it cannot verify is
    /// [`REDACTED_THINKING_REJECTION`]. The text is all there is to match: the API gives none of
    /// them a code beyond `invalid_request_error`.
    pub fn rejects_thinking_signature(&self) -> bool {
        matches!(self, Self::InvalidRequest(message)
            if message.contains(THINKING_SIGNATURE_REJECTION)
                || message.contains(REDACTED_THINKING_REJECTION))
    }

    /// When the upstream said the profile would serve again, for the breaker that skips the
    /// profile until then; `None` when it said nothing.
    pub fn resumes_after(&self) -> Option<Duration> {
        match self {
            Self::RetryableProvider { retry_after, .. } => *retry_after,
            Self::ProviderExhausted { resets_after, .. } => *resets_after,
            _ => None,
        }
    }

    /// The provider's own response text, when this error carries one. Every surface logs it;
    /// only one configured to relay it shows it, since it can name the operator's account, its
    /// rate-limit posture and, on one backend, a fragment of the request that triggered it. A
    /// length bound on the relayed copy is not a redaction: it keeps the start of the body, where
    /// every one of those identifiers lives.
    pub fn upstream_body(&self) -> Option<&str> {
        match self {
            Self::Provider(message)
            | Self::InvalidRequest(message)
            | Self::StreamError(message)
            | Self::RetryableProvider { message, .. }
            | Self::ProviderExhausted { message, .. }
            | Self::OutputCapTooLarge { message, .. }
            | Self::ContextOverflow(message)
            | Self::AccountLoginSpent { message, .. }
            | Self::AccountLoginRejected { message, .. } => Some(message),
            _ => None,
        }
    }
}

/// A refusal a record keeps by its fields rather than its sentence, since each surface words its
/// remedy with a command of its own: the ones a turn or a compaction can end on.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "refusal", rename_all = "snake_case")]
pub enum RecordedRefusal {
    /// See [`MekaError::AccountLoginSpent`].
    AccountLoginSpent { account: String },
    /// See [`MekaError::AccountCredentialGone`].
    AccountCredentialGone { account: String },
}

impl RecordedRefusal {
    /// The refusal `error` is, when a record keeps it as one.
    pub(crate) fn of(error: &MekaError) -> Option<Self> {
        match error {
            MekaError::AccountLoginSpent { account, .. } => Some(Self::AccountLoginSpent {
                account: account.clone(),
            }),
            MekaError::AccountCredentialGone { account } => Some(Self::AccountCredentialGone {
                account: account.clone(),
            }),
            _ => None,
        }
    }

    /// The refusal this records, for a surface to word with its remedy. A spent login comes back
    /// with an empty `message`: that is the upstream's own text, which no record keeps and no
    /// surface's sentence reads.
    pub(crate) fn refusal(&self) -> MekaError {
        match self {
            Self::AccountLoginSpent { account } => MekaError::AccountLoginSpent {
                account: account.clone(),
                message: String::new(),
            },
            Self::AccountCredentialGone { account } => MekaError::AccountCredentialGone {
                account: account.clone(),
            },
        }
    }
}

/// What a turn or a compaction failed on, as its record keeps it and its live event carries it: a
/// JSON string, or the refusal's object.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(untagged)]
pub enum RecordedFailure {
    /// Meka's sentence, which reads the same on every surface.
    Sentence(String),
    /// A refusal each surface words with its own remedy.
    Refusal(RecordedRefusal),
}

impl RecordedFailure {
    /// How a record keeps `error`.
    pub fn of(error: &MekaError) -> Self {
        match RecordedRefusal::of(error) {
            Some(refusal) => Self::Refusal(refusal),
            None => Self::Sentence(error.sentence()),
        }
    }

    /// The failure in a surface's words, a refusal through that surface's `wording`.
    pub fn sentence(&self, wording: impl Fn(&MekaError) -> String) -> String {
        match self {
            Self::Sentence(sentence) => sentence.clone(),
            Self::Refusal(refusal) => wording(&refusal.refusal()),
        }
    }
}

/// By hand rather than `untagged`, so an object that is no refusal Meka knows is refused naming
/// what it holds, where `untagged` says only that nothing matched.
impl<'de> serde::Deserialize<'de> for RecordedFailure {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        struct Failure;
        impl<'de> serde::de::Visitor<'de> for Failure {
            type Value = RecordedFailure;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a sentence or a recorded refusal")
            }

            fn visit_str<E: serde::de::Error>(
                self,
                sentence: &str,
            ) -> std::result::Result<Self::Value, E> {
                Ok(RecordedFailure::Sentence(sentence.to_string()))
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                serde::Deserialize::deserialize(serde::de::value::MapAccessDeserializer::new(map))
                    .map(RecordedFailure::Refusal)
            }
        }
        deserializer.deserialize_any(Failure)
    }
}

pub type Result<T> = std::result::Result<T, MekaError>;

/// How Claude's rejection of a replayed thinking block's signature opens, the backticks its own:
/// "messages.1.content.0: Invalid `signature` in `thinking` block. The block is bound to a
/// different conversation." The second sentence is absent when the signature cannot be verified.
pub(crate) const THINKING_SIGNATURE_REJECTION: &str = "Invalid `signature` in `thinking` block";

/// How Claude's rejection of a replayed `redacted_thinking` block it cannot verify opens, as
/// `claude-subscription` answered one OpenRouter returned for Gemini on 2026-11-11:
/// "messages.1.content.0: Invalid `data` in `redacted_thinking` block".
pub(crate) const REDACTED_THINKING_REJECTION: &str = "Invalid `data` in `redacted_thinking` block";

/// The message [`provider_http_error`] builds from Claude's rejection of a thinking block bound to
/// a different conversation, as `claude-subscription` answered it on 2026-10-29 for Haiku 5.5
/// after a tool joined the request.
#[cfg(any(test, feature = "testing"))]
pub const THINKING_BINDING_REJECTION_FOR_TEST: &str = "API returned status 400 Bad Request: \
    {\"type\":\"error\",\"error\":{\"type\":\"invalid_request_error\",\"message\":\"messages.1.\
    content.0: Invalid `signature` in `thinking` block. The block is bound to a different \
    conversation. Remove the block, or set `thinking.block_binding.prefix_mismatch_behavior` to \
    \\\"drop_block\\\". The `tools` list differs from the one this block was created with.\"},\
    \"request_id\":\"req_011CgWJHoMS32WKHmmHBhMZz\"}";

/// A TCP port that refuses a connection for as long as the value lives: what a test of a call that
/// got no answer points its client at. Bound and never listening, so the kernel refuses a connect
/// and can hand the port to nobody else meanwhile; a port that was bound and dropped can be given
/// to another test's listener a moment later, and then it answers.
#[cfg(any(test, feature = "testing"))]
pub struct RefusedPort {
    socket: tokio::net::TcpSocket,
}

#[cfg(any(test, feature = "testing"))]
impl RefusedPort {
    /// A port on the loopback interface, picked by the kernel.
    #[allow(
        clippy::expect_used,
        reason = "a test fixture panics on failure by design"
    )]
    pub fn for_test() -> Self {
        let socket = tokio::net::TcpSocket::new_v4().expect("a socket");
        socket
            .bind(std::net::SocketAddr::from(([127, 0, 0, 1], 0)))
            .expect("bind an ephemeral port");
        Self { socket }
    }

    /// The port's number.
    #[allow(
        clippy::expect_used,
        reason = "a test fixture panics on failure by design"
    )]
    pub fn port(&self) -> u16 {
        self.socket.local_addr().expect("the bound address").port()
    }
}

/// A failure whose message has already been printed in Meka's own format.
///
/// Returning the error itself would print it twice, since `main`'s `anyhow::Result` prints whatever
/// it is given; returning `Ok(())` tells every supervisor and wrapper script that a session Meka
/// refused to open was a successful run. This carries the exit status and nothing else, so the host
/// keeps its own rendering (color, and the provider hint underneath) and still fails.
#[derive(Debug)]
pub struct AlreadyReported;

impl std::fmt::Display for AlreadyReported {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("already reported")
    }
}

impl std::error::Error for AlreadyReported {}

impl From<std::io::Error> for MekaError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(Arc::new(error))
    }
}

impl MekaError {
    /// A file or process failure with its context, for a door that could not read, write or run
    /// what it was asked to: neither the caller's fault nor `config.toml`'s.
    pub fn io(message: impl Into<String>) -> Self {
        Self::Io(Arc::new(std::io::Error::other(message.into())))
    }
}

/// The most of an upstream's response a host will repeat to a caller, in bytes.
///
/// Not a redaction measure: a length bound keeps the *start*, which is where an identifier sits in
/// a JSON error object, so whether the text travels at all is `relay_provider_errors`'s decision
/// and this only bounds what does. Bounded at all because the text is attacker-influenced and
/// repeated to more than one reader: it arrives from `response.text()` with no cap of its own, it
/// is copied into every failure a host reports, and the HTTP host retains the terminal event
/// carrying it for reconnects. A `base_url` is user-supplied, so a misconfigured endpoint answering
/// a multi-megabyte error page should cost a truncated string rather than a copy per reader.
///
/// Far above any real provider error, which run to a few hundred bytes of JSON.
pub const RELAYED_BODY_BYTES: usize = 4 * crate::text::KIB;

/// Truncation marker, charged against [`RELAYED_BODY_BYTES`] rather than added on top of it.
pub const TRUNCATION_MARKER: &str = "… (truncated; the full text is in the log)";

/// The two constants above are subtracted from each other, so their relationship is load-bearing
/// rather than incidental. Asserted at compile time because the failure is otherwise a runtime
/// panic inside a handler, on attacker-influenced input: the subtraction underflows, and a wrapped
/// `usize` then indexes far past the end of the string.
const _: () = assert!(
    RELAYED_BODY_BYTES > TRUNCATION_MARKER.len() + 4,
    "RELAYED_BODY_BYTES must exceed the marker by at least one UTF-8 character, or \
     `bounded_upstream_body` underflows its budget"
);

/// Repeat at most [`RELAYED_BODY_BYTES`] bytes of `message`, marking the cut when one happens.
///
/// Shared by the HTTP host's `provider_response` member and the ACP host's `error.data`, so the
/// two cannot disagree about how much of an upstream a caller sees. The result never exceeds the
/// cap and is never longer than the input, because the marker comes out of the budget instead of
/// being appended to it. Added on top, a body a few bytes over the cap would come back larger than
/// it went in, while telling the reader it had been shortened.
///
/// Cuts on a character boundary. Multi-byte text is ordinary here (a provider error in Japanese,
/// an emoji in a proxy's HTML page) and slicing mid-codepoint panics.
pub fn bounded_upstream_body(message: &str) -> String {
    if message.len() <= RELAYED_BODY_BYTES {
        return message.to_string();
    }
    let mut end = RELAYED_BODY_BYTES - TRUNCATION_MARKER.len();
    while !message.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{}", &message[..end], TRUNCATION_MARKER)
}

/// What a response is answering, which decides whether a 400 or 422 is worth
/// [`MekaError::InvalidRequest`].
///
/// A parameter rather than two functions, so the choice cannot be made by omission. Every caller of
/// [`provider_http_error`] has to say which it is, and a probe added later cannot inherit the
/// completion semantics just because that was the obvious function to reach for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderRequest {
    /// A completion: the turn itself, streaming or not.
    ///
    /// Only this one lets [`provider_http_error`] answer [`MekaError::InvalidRequest`], because
    /// that variant does not mean "the request was malformed". It means "degrade the content this
    /// turn appended and try again", which is a coherent instruction only when the request carries
    /// turn content. (`meka_store::memory` constructs the variant too, for a different reason;
    /// its errors are absorbed into a tool result and never reach the agent loop's repair arm.)
    Completion,
    /// Anything else Meka asks a provider: a usage or identity probe, a history fetch.
    ///
    /// Not an OAuth token exchange, which looks like it belongs here and does not:
    /// [`oauth_refresh_error`] judges those, because a spent grant needs a remedy attached and this
    /// function's overflow sniff is meaningless coming from a token endpoint.
    ///
    /// A 400 here is permanent and there is nothing to degrade, so it stays
    /// [`MekaError::Provider`]. Classifying it as `InvalidRequest` would arm the agent loop's
    /// image-degrading repair with a failure that has nothing to do with images, and the visible
    /// result would be a turn quietly stripping the user's attachments because a *usage* endpoint
    /// returned 400.
    Auxiliary,
}

/// Classify a provider HTTP failure response: map context-window overflows to
/// [`MekaError::ContextOverflow`] (so the agent loop can compact-and-retry once), transient
/// failures (429, any 5xx including Anthropic's 529 "overloaded") to
/// [`MekaError::RetryableProvider`] (so the agent loop can retry with backoff), malformed
/// completions (400 / 422) to [`MekaError::InvalidRequest`] (so the agent loop can
/// degrade-and-retry once), and everything else to [`MekaError::Provider`]. Anthropic returns HTTP
/// 400 `invalid_request_error` with "prompt is too long"; OpenAI returns 400
/// `context_length_exceeded` (or 413); Gemini returns 400 `invalid_request` with "The input token
/// count exceeds the maximum number of tokens allowed" on the Interactions API, and
/// `generateContent` states the count between the two halves of that sentence, so they are read
/// apart. The overflow check is matched on the body, because a bare 400 is shared with many
/// unrelated errors, but only on a status that could *be* an overflow: never a 5xx, never a 429,
/// and unconditionally on a 413. See the comment on `overflow` below for why the status is the half
/// worth trusting when the two disagree.
///
/// The 400 / 422 bucket deliberately makes no attempt to tell a content problem from a parameter
/// problem: a `max_tokens` above the model's ceiling, an unknown beta header and a mislabeled
/// image all arrive in the same shape. The agent loop restores what it degraded when the retry also
/// fails, so classifying too broadly here costs one round trip and destroys nothing.
///
/// **That tolerance is why `request` exists.** It holds only where there is turn content to degrade
/// and a loop that will put it back. A usage probe answering 400 has neither, so `Auxiliary` keeps
/// it out of that bucket; see [`ProviderRequest`].
///
/// `window_reset` is the Claude subscription's statement of when its exhausted usage window
/// reopens, read off the response headers by the caller ([`parse_window_reset`]); `None` from every
/// other endpoint.
pub fn provider_http_error(
    status: reqwest::StatusCode,
    body: &str,
    retry_after: Option<Duration>,
    request: ProviderRequest,
    window_reset: Option<Duration>,
) -> MekaError {
    let lower = body.to_ascii_lowercase();
    // The body is consulted only on a 4xx that is not a 429, because a provider may echo the
    // request back in an error. Matched against any status, a turn whose own text discusses
    // `context_length_exceeded` reclassifies a blip or a rate limit as an overflow, skipping the
    // retry and running an emergency compaction. `PAYLOAD_TOO_LARGE` is a status rather than a
    // guess, so it stays unconditional.
    //
    // The cost, since the two failures are not symmetric: a gateway that re-wraps an upstream 400
    // as a 5xx turns a real overflow into a retry and then a degrade, losing the turn's attachments
    // where it should have compacted. That ends in a legible error the user can answer with
    // `/compact`, where misreading a blip destroys context silently on the common path.
    let overflow = status == reqwest::StatusCode::PAYLOAD_TOO_LARGE
        || (status.is_client_error()
            && status != reqwest::StatusCode::TOO_MANY_REQUESTS
            && (lower.contains("prompt is too long")
                || lower.contains("context_length_exceeded")
                || lower.contains("context length exceeded")
                || lower.contains("maximum context length")
                || lower.contains("exceeds the maximum context")
                || (lower.contains("input token count")
                    && lower.contains("exceeds the maximum number of tokens"))));
    let message = format!("API returned status {status}: {}", render_error_body(body));
    if overflow {
        MekaError::ContextOverflow(message)
    } else if let Some(Exhaustion { resets_after }) =
        exhaustion(status, body, retry_after, window_reset)
    {
        MekaError::ProviderExhausted {
            message,
            resets_after,
        }
    } else if status == reqwest::StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
        // A Google API states a rate limit's wait in the body's `RetryInfo`, which stands where no
        // `Retry-After` header states one.
        let retry_after = retry_after.or_else(|| {
            (status == reqwest::StatusCode::TOO_MANY_REQUESTS)
                .then(|| ProviderErrorBody::parse(body).retry_delay)
                .flatten()
        });
        MekaError::RetryableProvider {
            message,
            retry_after,
            server_error_on_completion: request == ProviderRequest::Completion
                && status.is_server_error(),
        }
    } else if request == ProviderRequest::Completion
        && (status == reqwest::StatusCode::BAD_REQUEST
            || status == reqwest::StatusCode::UNPROCESSABLE_ENTITY)
    {
        MekaError::InvalidRequest(message)
    } else {
        MekaError::Provider(message)
    }
}

/// Where the redirect these headers came with pointed, for the message that refuses it: the
/// clients follow none, so it is the one fact that corrects the URL the request went to. Through
/// the URL redaction, since a gateway may echo the request's query into it.
pub fn redirect_location(headers: &reqwest::header::HeaderMap) -> String {
    let location = headers
        .get(reqwest::header::LOCATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("nowhere");
    // The redaction reads absolute URLs alone, and a location may be relative.
    crate::text::redact_urls(location)
        .split(['?', '#'])
        .next()
        .unwrap_or_default()
        .to_string()
}

/// Classify a provider call that produced no *usable* response: the request could not be delivered,
/// the connection failed, or the response body could not be read back.
///
/// The companion to [`provider_http_error`]: a call either yields a response to judge by status,
/// which that function does, or leaves the caller nothing to act on, which this one judges. The
/// default is [`MekaError::RetryableProvider`], and an unrecognized reqwest error kind inherits it
/// rather than becoming terminal.
///
/// Retrying is not free at every site. A body read that fails on a completion was already generated
/// and charged, so the retry pays for it again. That is accepted over losing the turn, and
/// `should_retry_provider_error` bounds it with `meka_provider::retry::RETRY_BUDGET`, which is
/// the layer that knows how long the sequence has been running. Classification cannot.
///
/// One exception, a property of the request rather than of the network, so it fails identically
/// however many times it is tried: `is_builder` means the request was never constructed and nothing
/// was sent. A redirect is not one, because the provider clients follow none: a 3xx is an answer,
/// refused by `meka_provider::succeeded` with the location it named.
///
/// A timeout is not a third exception, tempting as it is: reqwest cannot tell a request that may
/// still be generating from one that delivered nothing. `is_timeout` scans the source chain for any
/// `io::ErrorKind::TimedOut` and `is_connect` matches only a failure inside the connector, so a
/// write that times out on an already-pooled connection reads as `is_timeout && !is_connect` while
/// having sent nothing at all. The same timeout mid-SSE is retried as [`MekaError::StreamError`].
///
/// `retry_after` is what the response said, when one arrived. A send failure has no headers and
/// passes `None`; a body-read failure parsed the hint before reading and passes it on.
pub fn provider_transport_error(
    context: &str,
    error: &reqwest::Error,
    retry_after: Option<Duration>,
) -> MekaError {
    let message = format!("{}: {}", context, format_reqwest_error(error));
    if error.is_builder() {
        MekaError::Provider(message)
    } else {
        MekaError::RetryableProvider {
            message,
            retry_after,
            // No response arrived, so whatever was sent was never judged.
            server_error_on_completion: false,
        }
    }
}

/// The most of one reply, or of one streamed event, Meka holds in memory; past it the request ends
/// with an error. A whole completion runs to a megabyte or two at the largest output caps and a
/// streamed event to a fraction of that, so nothing legitimate comes near. What it bounds is an
/// endpoint reached through `base_url` answering with something else, which would otherwise be read
/// to its end whatever its size.
pub const MAX_REPLY_BYTES: usize = 64 * crate::text::MIB;

/// Read a whole reply's body, or stop reading the moment the turn is canceled.
///
/// The other half of the race in `meka_provider::credential::send_with_one_refresh`. A provider
/// may answer the headers at once and spend the whole generation inside the body, which is exactly
/// what a proxy that keeps the connection warm does, so a stop that only dropped the send would
/// still wait out a reply already announced. Every whole-reply body is read here, a refused
/// status's and a token exchange's included; a stream's body is read by
/// `meka_provider::sse::drive`, which races the token on every event and bounds each the same
/// way.
pub async fn read_whole_reply(
    response: reqwest::Response,
    retry_after: Option<Duration>,
    cancellation: &tokio_util::sync::CancellationToken,
) -> Result<String> {
    read_whole_reply_within(response, MAX_REPLY_BYTES, retry_after, cancellation).await
}

/// [`read_whole_reply`] under an explicit bound.
///
/// A declared length past the bound is refused before a byte of the body is read; a body of no
/// declared length is refused the moment it passes it. Decoded as UTF-8 with replacement, which is
/// what every API Meka speaks sends and what a reply that is not JSON gets cut to anyway.
async fn read_whole_reply_within(
    response: reqwest::Response,
    max_bytes: usize,
    retry_after: Option<Duration>,
    cancellation: &tokio_util::sync::CancellationToken,
) -> Result<String> {
    let refused = || {
        MekaError::Provider(format!(
            "refused a reply larger than {}",
            crate::text::format_size(max_bytes)
        ))
    };
    if response
        .content_length()
        .is_some_and(|declared| declared > max_bytes as u64)
    {
        return Err(refused());
    }
    let mut body: Vec<u8> = Vec::new();
    let mut stream = response.bytes_stream();
    loop {
        let chunk = tokio::select! {
            biased;
            _ = cancellation.cancelled() => return Err(MekaError::Interrupted),
            chunk = stream.next() => chunk,
        };
        match chunk {
            None => break,
            Some(Ok(bytes)) => {
                if body.len().saturating_add(bytes.len()) > max_bytes {
                    return Err(refused());
                }
                body.extend_from_slice(&bytes);
            }
            Some(Err(error)) => {
                return Err(provider_transport_error(
                    "failed to read response",
                    &error,
                    retry_after,
                ));
            }
        }
    }
    Ok(String::from_utf8_lossy(&body).into_owned())
}

/// What a provider's error object says, read off an HTTP error body. Anthropic and OpenAI wrap it
/// as `{"error": {...}}`; a bare object is read too, and so is the one-element array Google's
/// gateway puts around the wrapped object when it answers ahead of the API.
#[derive(Debug, Default, PartialEq, Eq)]
struct ProviderErrorBody {
    /// The `type` of the error object.
    error_type: Option<String>,
    /// The `code`, when it is a string.
    code: Option<String>,
    /// When the ChatGPT backend says access resumes, as unix seconds, beside
    /// `usage_limit_reached`.
    resets_at: Option<i64>,
    /// The `reason` of a `google.rpc.ErrorInfo` among the object's `details`, which is where a
    /// Google API names why it rejected a request.
    reason: Option<String>,
    /// The `retryDelay` of a `google.rpc.RetryInfo` among the object's `details`: how long a
    /// Google API asks a client to wait before it sends again.
    retry_delay: Option<Duration>,
}

impl ProviderErrorBody {
    /// The error object in `body`, or an empty one for a body that is not JSON or carries none.
    fn parse(body: &str) -> Self {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(body) else {
            return Self::default();
        };
        // An array of any other length names no one error to read.
        let value = match value {
            serde_json::Value::Array(mut wrapped) if wrapped.len() == 1 => {
                wrapped.pop().unwrap_or_default()
            }
            value => value,
        };
        Self::of(value.get("error").unwrap_or(&value))
    }

    /// What the error object `object` says, wherever it arrived: in the body of a rejected
    /// request, or in a stream.
    fn of(object: &serde_json::Value) -> Self {
        // A `google.rpc.Status` keeps what a client acts on in typed `details`, each named by the
        // last segment of its `@type`.
        let detail = |message: &str, field: &str| {
            object
                .get("details")
                .and_then(|details| details.as_array())
                .into_iter()
                .flatten()
                .filter(|detail| {
                    detail
                        .get("@type")
                        .and_then(|name| name.as_str())
                        .is_some_and(|name| name.rsplit('/').next() == Some(message))
                })
                .find_map(|detail| detail.get(field)?.as_str())
        };
        Self {
            error_type: object
                .get("type")
                .and_then(|value| value.as_str())
                .map(str::to_string),
            code: object
                .get("code")
                .and_then(|value| value.as_str())
                .map(str::to_string),
            resets_at: object.get("resets_at").and_then(|value| value.as_i64()),
            reason: detail("google.rpc.ErrorInfo", "reason").map(str::to_string),
            retry_delay: detail("google.rpc.RetryInfo", "retryDelay")
                .and_then(parse_protobuf_duration),
        }
    }

    /// Whether the object's `type`, `code` or `ErrorInfo` reason is one a backend documents as
    /// quota or billing.
    fn names_exhaustion(&self) -> bool {
        [&self.error_type, &self.code, &self.reason]
            .into_iter()
            .flatten()
            .any(|word| is_exhaustion_code(word))
    }

    /// Whether the object, stated beside HTTP status `status` where one came with it, says that the
    /// account cannot pay for the request now, and when it says access resumes: its `resets_at`,
    /// else its `RetryInfo` delay. One rule for an error on a rejected request and for one in a
    /// stream:
    ///
    /// - a 402 is exhaustion whatever the object says, since Payment Required is the status's own
    ///   meaning;
    /// - a 429, or an object no status came with, is where it names a quota code, type or reason;
    /// - any other status is what it says, whatever reason rides beside it.
    fn exhaustion(&self, status: Option<u64>) -> Option<Exhaustion> {
        let exhausted = match status {
            Some(402) => true,
            Some(429) | None => self.names_exhaustion(),
            Some(_) => false,
        };
        exhausted.then(|| Exhaustion {
            resets_after: self
                .resets_at
                .and_then(duration_until_unix_seconds)
                .or(self.retry_delay),
        })
    }
}

/// A `google.protobuf.Duration` as its JSON form writes it, seconds with an `s` (`"12.5s"`); `None`
/// for anything else, a negative length included.
fn parse_protobuf_duration(text: &str) -> Option<Duration> {
    let seconds = text.strip_suffix('s')?.parse::<f64>().ok()?;
    Duration::try_from_secs_f64(seconds).ok()
}

/// The codes a backend documents as "the account cannot pay for this now": what the Codex client
/// reads off a 429 (`.local/references/codex/codex-rs/codex-api/src/api_bridge.rs`), which covers
/// the OpenAI platform's `insufficient_quota` as well; the Interactions API's `quota_exceeded`, a
/// key's daily quota spent, and its `payment_required`, a spent account, which a response states
/// as a 402 and a stream can only state as the code; and the two `ErrorInfo` reasons Cloud Code
/// rejects a Google AI subscription's request with once its window or its credits are spent. A
/// message's words are never read: an Anthropic API key over its limit answers a 400
/// `invalid_request_error` with the reset in prose alone, and that stays a permanent error.
fn is_exhaustion_code(word: &str) -> bool {
    matches!(
        word,
        "usage_limit_reached"
            | "usage_not_included"
            | "insufficient_quota"
            | "credit_balance_exhausted"
            | "organization_spend_limit_exceeded"
            | "project_spend_limit_exceeded"
            | "organization_usage_limit_exceeded"
            | "quota_exceeded"
            | "payment_required"
            | "QUOTA_EXHAUSTED"
            | "INSUFFICIENT_G1_CREDITS_BALANCE"
    )
}

/// A rejection for quota or billing, and when the upstream said access resumes.
struct Exhaustion {
    resets_after: Option<Duration>,
}

/// Whether a refused response is a documented statement that the account cannot pay for the
/// request now. Two rules, each structured, neither reading message text:
///
/// - what its error object says, by [`ProviderErrorBody::exhaustion`], with the response's
///   `Retry-After` as the reset where the object states none;
/// - a 429 beside the Claude subscription's `anthropic-ratelimit-unified-reset`, which Claude Code
///   reads off the refused response to wait for the window (`withRetry.ts`,
///   `getRateLimitResetDelayMs`). A 429 without it is an ordinary rate limit.
fn exhaustion(
    status: reqwest::StatusCode,
    body: &str,
    retry_after: Option<Duration>,
    window_reset: Option<Duration>,
) -> Option<Exhaustion> {
    let stated = ProviderErrorBody::parse(body).exhaustion(Some(u64::from(status.as_u16())));
    if let Some(Exhaustion { resets_after }) = stated {
        return Some(Exhaustion {
            resets_after: resets_after.or(retry_after),
        });
    }
    window_reset
        .filter(|_| status == reqwest::StatusCode::TOO_MANY_REQUESTS)
        .map(|reset| Exhaustion {
            resets_after: Some(reset),
        })
}

/// How long until the instant `seconds` after the epoch; `None` once it has passed, since a reset
/// in the past says nothing about when access resumes.
fn duration_until_unix_seconds(seconds: i64) -> Option<Duration> {
    let at = std::time::UNIX_EPOCH + Duration::from_secs(u64::try_from(seconds).ok()?);
    at.duration_since(std::time::SystemTime::now()).ok()
}

/// The Claude subscription's `anthropic-ratelimit-unified-reset`, unix seconds, as how long until
/// the window reopens: `None` when the header is absent, unreadable, or already past. Only that
/// endpoint sends it, so on every other response this reads nothing.
pub fn parse_window_reset(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    headers
        .get("anthropic-ratelimit-unified-reset")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<i64>().ok())
        .and_then(duration_until_unix_seconds)
}

/// A mid-stream error event, classified by the code the backend put on it. The codes each backend
/// documents as transient are retryable; anything else, including a code this build does not know,
/// is permanent, so a real problem surfaces at once instead of burning the retry budget first.
///
/// Never `server_error_on_completion`, even though a completion was in flight: the event arrives
/// on the stream, where an overload cannot be told from a failure to handle the body, so it does
/// not license deleting content.
pub fn provider_stream_error(code: &str, message: String) -> MekaError {
    if is_exhaustion_code(code) {
        return MekaError::ProviderExhausted {
            message,
            resets_after: None,
        };
    }
    match code {
        // OpenAI Responses `error.code` on a `response.failed`, which is how the ChatGPT backend
        // reports an input past the model's window: a code, so an overflow is read from structure
        // here as it is from the status on a response.
        "context_length_exceeded" => MekaError::ContextOverflow(message),
        // Anthropic `error.type`.
        "overloaded_error" | "rate_limit_error" | "api_error"
        // OpenAI Responses `error.code`; `server_is_overloaded` is the ChatGPT backend's, captured
        // on 2026-10-16 under `type: service_unavailable_error`.
        | "server_error" | "rate_limit_exceeded" | "overloaded" | "server_is_overloaded"
        // The Interactions API's `error.code`, beside the `api_error` and `rate_limit_exceeded`
        // it shares with the wires above.
        | "service_unavailable" | "deadline_exceeded" | "too_many_requests" => {
            MekaError::RetryableProvider {
                message,
                retry_after: None,
                server_error_on_completion: false,
            }
        }
        _ => MekaError::Provider(message),
    }
}

/// [`provider_stream_error`] for an OpenAI-shaped error object: `{"code", "type", "message"}`.
///
/// `code` is read as a string when it is one, and as an HTTP status when it is a number, which is
/// how OpenRouter and other gateways relay the upstream status inside a 200 stream; a numeric 429
/// or 5xx is then retried as the same status arriving as a response would be. Read as a string
/// only, every numeric code would be "unknown" and a mid-stream rate limit would end the turn where
/// the same limit on the headers backs off. `type` is the fallback when there is no string code.
///
/// A relayed 402 is exhaustion, and so is a relayed 429, or an object that relays no status, naming
/// a quota code, type or `ErrorInfo` reason, with the reset the object states: the rule a rejected
/// request is judged by too, [`ProviderErrorBody::exhaustion`]. Any other relayed 429 waits for the
/// object's `RetryInfo` delay.
///
/// The message is `what` happened, then the object as it arrived, cut by
/// [`bounded_upstream_body`], as an error on a status shows its whole body: a gateway may put the
/// cause in a field the spec does not define. A failure that states no error is `what` alone.
pub fn provider_stream_error_object(error: &serde_json::Value, what: &str) -> MekaError {
    // A failure that states no error has nothing to show beside what happened.
    let message = if error.is_null() {
        what.to_string()
    } else {
        format!("{what}: {}", bounded_upstream_body(&error.to_string()))
    };
    let stated = ProviderErrorBody::of(error);
    let status = error.get("code").and_then(|value| value.as_u64());
    if let Some(Exhaustion { resets_after }) = stated.exhaustion(status) {
        return MekaError::ProviderExhausted {
            message,
            resets_after,
        };
    }
    match status {
        Some(429) => MekaError::RetryableProvider {
            message,
            retry_after: stated.retry_delay,
            server_error_on_completion: false,
        },
        Some(status) if (500..600).contains(&status) => MekaError::RetryableProvider {
            message,
            retry_after: None,
            server_error_on_completion: false,
        },
        Some(_) => MekaError::Provider(message),
        None => {
            let code = stated
                .code
                .as_deref()
                .or(stated.error_type.as_deref())
                .unwrap_or("unknown");
            provider_stream_error(code, message)
        }
    }
}

/// Classify an OAuth token exchange the authorization server *answered*, whether by rejecting it or
/// by returning a success Meka failed to read back.
///
/// A refresh consumes its request: under RFC 9700 rotation the refresh token is single-use, so once
/// the server has read it, it is spent and its replacement is in a response Meka may not be
/// holding. Sending it again is a replay, and §4.14.2 has the server revoke the whole token family
/// on one, which costs a browser login rather than a round trip. So the split is by what the answer
/// implies about the token, not by whether one arrived: a 429 was rejected before the grant was
/// read and a 5xx usually means the server is unwell rather than that the grant is bad, so both
/// retry in the ordinary way; that accepts the issuer that rotates and *then* fails. Everything
/// else is terminal, as [`MekaError::AccountLoginSpent`], which names the login that recovers it.
/// A success whose body cannot be decoded is terminal too: the server accepted the token, so it
/// is certainly spent.
///
/// A transport failure stays with [`provider_transport_error`]: the token's fate is unknown, and a
/// token spent without Meka seeing the replacement is already dead, so retrying is right when the
/// request never landed and no worse than inaction when it did. Not [`provider_http_error`] with
/// [`ProviderRequest::Auxiliary`] either: that one sniffs the body for context-window phrases,
/// which is meaningless from a token endpoint, and has no remedy to attach.
pub fn oauth_refresh_error(
    context: &str,
    status: reqwest::StatusCode,
    detail: &str,
    retry_after: Option<Duration>,
    account: &str,
) -> MekaError {
    let message = format!("{} ({}): {}", context, status, render_error_body(detail));
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
        MekaError::RetryableProvider {
            message,
            retry_after,
            // A token exchange carries no conversation, so there is nothing to degrade.
            server_error_on_completion: false,
        }
    } else {
        MekaError::AccountLoginSpent {
            account: account.to_string(),
            message,
        }
    }
}

/// Prepare a server's error response body for display at the tail of an error message.
///
/// Bodies arrive with a trailing newline more often than not, and the body is the last thing in
/// every message that carries one, so an untrimmed one ends the console line in whitespace and
/// prints a blank line before the next prompt. A body that is only whitespace, or that failed to
/// read at all, is named as absent rather than left as a dangling colon.
pub fn render_error_body(body: &str) -> &str {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        "no response body"
    } else {
        trimmed
    }
}

/// Parse the `Retry-After` response header as a whole number of seconds. Only the delta-seconds
/// form is read; the HTTP-date form yields `None`, and so the computed backoff, rather than
/// pulling in a date parser for a form no provider has been seen to send.
pub fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map(Duration::from_secs)
}

/// Read a caught panic's payload as text.
///
/// `catch_unwind` hands back a `Box<dyn Any>` whose only useful shapes are the two the standard
/// panic machinery boxes: a `&'static str` for a literal message and a `String` for a formatted
/// one. Everything else is a payload from a hand-rolled `panic_any`, which nothing here does.
///
/// Shared because every supervised loop needs the same three lines, and a loop that catches a panic
/// and then cannot say what it was is barely better than one that dies.
pub fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|text| (*text).to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic".to_string())
}

/// Format a [`reqwest::Error`] together with its full source chain.
///
/// reqwest's outer Display string ("error sending request for url …") hides the cause (TCP reset,
/// HTTP/2 GOAWAY, TLS handshake failure, connect timeout, DNS failure). Walking
/// [`std::error::Error::source`] puts that cause inline, so the user sees what broke instead of
/// reqwest's wrapper.
///
/// A provider call that failed in transit reaches it through [`provider_transport_error`] rather
/// than directly, so that formatting the cause and deciding whether the failure is worth retrying
/// stay one step. The other callers are the web tools, MCP auth, and `exchange_refresh_token`,
/// which formats the cause itself and hands it to [`oauth_refresh_error`] because a token exchange
/// is judged by a different rule. One provider-side site still formats a `reqwest::Error` without
/// this function and loses the chain: `build_http_client`, which fails before any call exists.
pub fn format_reqwest_error(error: &reqwest::Error) -> String {
    use std::error::Error as _;
    let mut out = error.to_string();
    let mut source: Option<&dyn std::error::Error> = error.source();
    while let Some(cause) = source {
        out.push_str(": ");
        out.push_str(&cause.to_string());
        source = cause.source();
    }
    out
}

#[cfg(test)]
mod tests;
