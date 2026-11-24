//! Crate-wide [`MekaError`] enum and [`Result`] alias: what a refusal or a failure is, and the one
//! classification every surface reads it by ([`MekaError::kind`]). The hosts and `main` carry it
//! inside `anyhow::Result` where an error crosses code that adds context of its own.

use std::time::Duration;

use futures::StreamExt;
use thiserror::Error;

#[derive(Error, Debug)]
pub(crate) enum MekaError {
    #[error("configuration error: {0}")]
    Config(String),

    /// The caller asked for something that cannot be done as asked, in words meant for them: a
    /// malformed archive, an id that names nothing, an option that contradicts another.
    #[error("{0}")]
    Usage(String),

    #[error("database error: {0}")]
    Database(String),

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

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
    /// they write anything. Mapped to 422 by [`crate::host::http::reattach::agent_build_problem`].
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
    /// print it. `crate::host::build_shared_deps` raises the web client's at startup, before any
    /// session exists.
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

    /// A project name the store does not have, with the names it does.
    #[error("{}", crate::text::unknown_name("project", name, known))]
    UnknownProject { name: String, known: Vec<String> },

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

    /// An archive's session names a profile this installation does not configure. The display is
    /// the shell's sentence; a surface that cannot pick another profile for the import words it
    /// from the fields.
    #[error(
        "{}; the archive names it, so import it with `meka --profile <name> session import`",
        crate::text::unknown_name("profile", name, known)
    )]
    ImportNamesUnknownProfile { name: String, known: Vec<String> },

    /// An archive's session names no profile and none is the default. The display is the shell's
    /// sentence; a surface without `--profile` words it otherwise.
    #[error(
        "this archive names no profile and no default profile is set; import it with `meka --profile <name> session import`"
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

    /// The credential a door was handed is not the kind the account's backend takes: a key for
    /// one that logs in through the browser (`key_given`), or none for one that takes a key. The
    /// display is the shell's sentence; a door with a remedy of its own words it from the fields.
    #[error("{}", account_credential_shell_sentence(.account, .backend, *.key_given))]
    AccountCredentialKind {
        account: String,
        backend: String,
        key_given: bool,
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

    /// A profile a door would write, or a run would use, names no model. The display is the
    /// shell's sentence; a door with a remedy of its own words it from the field.
    #[error(
        "profile '{profile}' names no model; set one with `meka profile set {profile} model <model>`"
    )]
    ProfileNamesNoModel { profile: String },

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

/// [`MekaError::ProfilePinnedBySubagents`], with `remedy` as the door words removing a session.
pub(crate) fn profile_pinned_sentence(profile: &str, under: &[uuid::Uuid], remedy: &str) -> String {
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
fn account_credential_shell_sentence(account: &str, backend: &str, key_given: bool) -> String {
    if key_given {
        format!(
            "'{account}' is on '{backend}', which logs in through the browser and takes no API \
             key; drop `--api-key-stdin`"
        )
    } else {
        format!("'{account}' is on '{backend}', which takes an API key")
    }
}

/// What a credential stored for an MCP server stands in the way of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum McpCredentialObstacle {
    /// A stored bearer would override the bundle a login is about to mint.
    BearerOverridesLogin,
    /// A credential is stored under a name no entry claims, which a new entry would adopt.
    LeftFromRemovedServer,
}

impl McpCredentialObstacle {
    /// The refusal, with `remedy` as the door words what clears the credential.
    pub(crate) fn sentence(self, server_name: &str, remedy: &str) -> String {
        match self {
            Self::BearerOverridesLogin => format!(
                "server '{server_name}' has a stored bearer, which would override the login; drop \
                 it first with {remedy}"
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
            Self::BearerOverridesLogin => format!("`meka mcp logout {server_name}`"),
            Self::LeftFromRemovedServer => format!("`meka mcp remove {server_name}`"),
        };
        self.sentence(server_name, &remedy)
    }
}

/// Why no profile is selected: the facts, for each host to word with its own remedy, since the
/// shell's command is the wrong advice to a client that administers the installation over HTTP.
/// `Display` is the shell's sentence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ProfileRefusal {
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
pub(crate) enum ProfileRequest {
    /// `--profile <name>` on this run.
    Flag,
    /// `default_profile` in `config.toml`, which is also what `meka profile use` writes.
    DefaultProfile,
}
/// One of the two secrets a person stores for an MCP server by hand, which a refusal about it
/// names with the way to store it again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum McpSecretKind {
    Bearer,
    ClientSecret,
}

impl McpSecretKind {
    /// What to call it when telling the user about it.
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Bearer => "bearer token",
            Self::ClientSecret => "client secret",
        }
    }

    /// That the stored one is not presented, with `remedy` as the surface words storing another.
    pub(crate) fn sentence(
        self,
        server_name: &str,
        stored_for: Option<&str>,
        remedy: &str,
    ) -> String {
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
pub(crate) enum ErrorKind {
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
    pub(crate) fn from_name(name: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|kind| kind.name() == name)
    }

    /// The kind's one name, the slug its `type` URI ends in: what the store records, so a row
    /// carries the fact and not one host's spelling of it.
    pub(crate) const fn name(self) -> &'static str {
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
    pub(crate) const fn type_uri(self) -> &'static str {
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
    pub(crate) const fn title(self) -> &'static str {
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

/// The sentence for every failure that reaches a caller as a 500: the fault is the operator's to
/// read about, so the sentence names the log and nothing else.
pub(crate) const INTERNAL_SENTENCE: &str = "internal server error; consult server logs";

/// The sentence for a transient upstream failure, the same whether or not the failure carried a
/// `Retry-After` to relay. Named rather than written twice because a caller matching on `type`
/// gets one answer and a human reading `detail` must not get two.
const PROVIDER_UNAVAILABLE_SENTENCE: &str = "the provider did not complete this turn";

impl MekaError {
    /// Where this error sits in the catalog. The one classification, so the HTTP surface and the
    /// outcome a session's row records cannot disagree about what a failure was.
    pub(crate) fn kind(&self) -> ErrorKind {
        match self {
            // The 422s whose remedy is the same: change what was sent. A `Config` refusal is
            // about what the caller sent or how the installation is set up, in its own words.
            Self::Config(_)
            | Self::Usage(_)
            | Self::EmptyPrompt
            | Self::DisabledLevel { .. }
            | Self::ProfileNotConfigured { .. }
            | Self::UnknownProject { .. }
            | Self::ProfileDefaultStillNeeded { .. }
            | Self::AccountLoginRequired { .. }
            | Self::AccountLoginSpent { .. }
            | Self::ImportNamesUnknownProfile { .. }
            | Self::ImportNamesNoProfile
            | Self::ImportNamesUnknownProject { .. }
            | Self::AccountCredentialKind { .. }
            | Self::AccountCredentialLeftOver { .. }
            | Self::ProfileNamesNoModel { .. }
            | Self::ProfileRecordedBySessions { .. }
            | Self::ProfilePinnedBySubagents { .. }
            | Self::ProfileUnselected(_)
            | Self::McpCredentialInTheWay { .. } => ErrorKind::InvalidBody,
            // Its own type, as a resident session's use of the account is: the request is right
            // and the remedy is to wait, not to change it.
            Self::AccountRefreshing { .. } => ErrorKind::AccountInUse,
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
            Self::Provider(_) | Self::InvalidRequest(_) => ErrorKind::Provider,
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
            Self::Interrupted => ErrorKind::TurnCanceled,
            Self::SessionLocked(_) => ErrorKind::SessionLocked,
            Self::SessionNotFound(_) => ErrorKind::SessionNotFound,
            Self::TurnInFlight { .. } => ErrorKind::TurnInFlight,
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
            | Self::McpConnection { .. }
            | Self::McpToolExecution { .. }
            | Self::McpAuth { .. } => ErrorKind::Internal,
        }
    }

    /// What Meka says about this error to a caller: what happened and, where there is exactly
    /// one, the remedy. Never the upstream's own text, which [`Self::upstream_body`] carries for
    /// the one surface configured to relay it, and never an installation fault's path, which is
    /// the operator's to read in the log.
    pub(crate) fn sentence(&self) -> String {
        match self {
            Self::Config(message)
            | Self::Usage(message)
            | Self::RequestTooLarge(message)
            | Self::SessionNotDrivable(message) => message.clone(),
            Self::EmptyPrompt
            | Self::DisabledLevel { .. }
            | Self::ProfileNotConfigured { .. }
            | Self::UnknownProject { .. }
            | Self::ProfileDefaultStillNeeded { .. }
            | Self::AccountLoginRequired { .. }
            | Self::ImportNamesUnknownProfile { .. }
            | Self::ImportNamesNoProfile
            | Self::ImportNamesUnknownProject { .. }
            | Self::AccountCredentialKind { .. }
            | Self::AccountCredentialLeftOver { .. }
            | Self::AccountRefreshing { .. }
            | Self::ProfileNamesNoModel { .. }
            | Self::ProfileRecordedBySessions { .. }
            | Self::ProfilePinnedBySubagents { .. }
            | Self::ProfileUnselected(_)
            | Self::McpCredentialInTheWay { .. }
            | Self::McpLoginRequired { .. }
            | Self::McpSecretForAnotherUrl { .. }
            | Self::OutputCapTooLarge { .. }
            | Self::SessionNotFound(_)
            | Self::TurnInFlight { .. } => self.to_string(),
            Self::AccountLoginSpent { account, .. } => format!(
                "account '{account}' must sign in again; run `meka account login {account}`"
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
            | Self::McpConnection { .. }
            | Self::McpToolExecution { .. }
            | Self::McpAuth { .. } => INTERNAL_SENTENCE.to_string(),
        }
    }

    /// Whether this failure says the profile cannot serve a request right now, which is what a
    /// fallback profile is for: the transient class once its retries are spent, and a rejection for
    /// quota or billing. Not a request the upstream judged wrong, which another profile would
    /// judge the same, and not a credential it rejected, which only the operator can fix.
    pub(crate) fn is_profile_unavailable(&self) -> bool {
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
    pub(crate) fn rejects_thinking_signature(&self) -> bool {
        matches!(self, Self::InvalidRequest(message)
            if message.contains(THINKING_SIGNATURE_REJECTION)
                || message.contains(REDACTED_THINKING_REJECTION))
    }

    /// When the upstream said the profile would serve again, for the breaker that skips the
    /// profile until then; `None` when it said nothing.
    pub(crate) fn resumes_after(&self) -> Option<Duration> {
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
    pub(crate) fn upstream_body(&self) -> Option<&str> {
        match self {
            Self::Provider(message)
            | Self::InvalidRequest(message)
            | Self::StreamError(message)
            | Self::RetryableProvider { message, .. }
            | Self::ProviderExhausted { message, .. }
            | Self::OutputCapTooLarge { message, .. }
            | Self::ContextOverflow(message)
            | Self::AccountLoginSpent { message, .. } => Some(message),
            _ => None,
        }
    }
}

/// A refusal a record keeps by its fields rather than its sentence, since each surface words its
/// remedy with a command of its own: the ones a turn or a compaction can end on.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "refusal", rename_all = "snake_case")]
pub(crate) enum RecordedRefusal {
    /// See [`MekaError::AccountLoginSpent`].
    AccountLoginSpent { account: String },
}

impl RecordedRefusal {
    /// The refusal `error` is, when a record keeps it as one.
    pub(crate) fn of(error: &MekaError) -> Option<Self> {
        match error {
            MekaError::AccountLoginSpent { account, .. } => Some(Self::AccountLoginSpent {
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
        }
    }
}

/// What a turn or a compaction failed on, as its record keeps it and its live event carries it: a
/// JSON string, or the refusal's object.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(untagged)]
pub(crate) enum RecordedFailure {
    /// Meka's sentence, which reads the same on every surface.
    Sentence(String),
    /// A refusal each surface words with its own remedy.
    Refusal(RecordedRefusal),
}

impl RecordedFailure {
    /// How a record keeps `error`.
    pub(crate) fn of(error: &MekaError) -> Self {
        match RecordedRefusal::of(error) {
            Some(refusal) => Self::Refusal(refusal),
            None => Self::Sentence(error.sentence()),
        }
    }

    /// The failure in a surface's words, a refusal through that surface's `wording`.
    pub(crate) fn sentence(&self, wording: impl Fn(&MekaError) -> String) -> String {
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

pub(crate) type Result<T> = std::result::Result<T, MekaError>;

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
#[cfg(test)]
pub(crate) const THINKING_BINDING_REJECTION_FOR_TEST: &str = "API returned status 400 Bad Request: \
    {\"type\":\"error\",\"error\":{\"type\":\"invalid_request_error\",\"message\":\"messages.1.\
    content.0: Invalid `signature` in `thinking` block. The block is bound to a different \
    conversation. Remove the block, or set `thinking.block_binding.prefix_mismatch_behavior` to \
    \\\"drop_block\\\". The `tools` list differs from the one this block was created with.\"},\
    \"request_id\":\"req_011CgWJHoMS32WKHmmHBhMZz\"}";

/// A failure whose message has already been printed in Meka's own format.
///
/// Returning the error itself would print it twice, since `main`'s `anyhow::Result` prints whatever
/// it is given; returning `Ok(())` tells every supervisor and wrapper script that a session Meka
/// refused to open was a successful run. This carries the exit status and nothing else, so the host
/// keeps its own rendering (color, and the provider hint underneath) and still fails.
#[derive(Debug)]
pub(crate) struct AlreadyReported;

impl std::fmt::Display for AlreadyReported {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("already reported")
    }
}

impl std::error::Error for AlreadyReported {}

impl MekaError {
    /// A file or process failure with its context, for a door that could not read, write or run
    /// what it was asked to: neither the caller's fault nor `config.toml`'s.
    pub(crate) fn io(message: impl Into<String>) -> Self {
        Self::Io(std::io::Error::other(message.into()))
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
pub(crate) const RELAYED_BODY_BYTES: usize = 4 * crate::text::KIB;

/// Truncation marker, charged against [`RELAYED_BODY_BYTES`] rather than added on top of it.
pub(crate) const TRUNCATION_MARKER: &str = "… (truncated; the full text is in the log)";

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
/// being appended to it. Added on top, a body a few bytes over the cap came back larger than it
/// went in, while telling the reader it had been shortened.
///
/// Cuts on a character boundary. Multi-byte text is ordinary here (a provider error in Japanese,
/// an emoji in a proxy's HTML page) and slicing mid-codepoint panics.
pub(crate) fn bounded_upstream_body(message: &str) -> String {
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
pub(crate) enum ProviderRequest {
    /// A completion: the turn itself, streaming or not.
    ///
    /// Only this one lets [`provider_http_error`] answer [`MekaError::InvalidRequest`], because
    /// that variant does not mean "the request was malformed". It means "degrade the content this
    /// turn appended and try again", which is a coherent instruction only when the request carries
    /// turn content. (`crate::store::memory` constructs the variant too, for a different reason;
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
/// `context_length_exceeded` (or 413). The overflow check is matched on the body, because a bare
/// 400 is shared with many unrelated errors, but only on a status that could *be* an overflow:
/// never a 5xx, never a 429, and unconditionally on a 413. See the comment on `overflow` below for
/// why the status is the half worth trusting when the two disagree.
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
pub(crate) fn provider_http_error(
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
                || lower.contains("exceeds the maximum context")));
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
/// `should_retry_provider_error` bounds it with [`crate::provider::retry::RETRY_BUDGET`], which is
/// the layer that knows how long the sequence has been running. Classification cannot.
///
/// One exception, a property of the request rather than of the network, so it fails identically
/// however many times it is tried: `is_builder` means the request was never constructed and nothing
/// was sent. A redirect is not one, because the provider clients follow none: a 3xx is an answer,
/// refused by `crate::provider::succeeded` with the location it named.
///
/// A timeout is not a third exception, tempting as it is: reqwest cannot tell a request that may
/// still be generating from one that delivered nothing. `is_timeout` scans the source chain for any
/// `io::ErrorKind::TimedOut` and `is_connect` matches only a failure inside the connector, so a
/// write that times out on an already-pooled connection reads as `is_timeout && !is_connect` while
/// having sent nothing at all. The same timeout mid-SSE is retried as [`MekaError::StreamError`].
///
/// `retry_after` is what the response said, when one arrived. A send failure has no headers and
/// passes `None`; a body-read failure parsed the hint before reading and passes it on.
pub(crate) fn provider_transport_error(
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
pub(crate) const MAX_REPLY_BYTES: usize = 64 * crate::text::MIB;

/// Read a whole reply's body, or stop reading the moment the turn is canceled.
///
/// The other half of the race in `crate::provider::credential::send_with_one_refresh`. A provider
/// may answer the headers at once and spend the whole generation inside the body, which is exactly
/// what a proxy that keeps the connection warm does, so a stop that only dropped the send would
/// still wait out a reply already announced. Every whole-reply body is read here, a refused
/// status's and a token exchange's included; a stream's body is read by
/// `crate::provider::sse::drive`, which races the token on every event and bounds each the same
/// way.
pub(crate) async fn read_whole_reply(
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
/// as `{"error": {...}}`; a bare object is read too.
#[derive(Debug, Default, PartialEq, Eq)]
struct ProviderErrorBody {
    /// The `type` of the error object.
    error_type: Option<String>,
    /// The `code`, when it is a string.
    code: Option<String>,
    /// When the ChatGPT backend says access resumes, as unix seconds, beside
    /// `usage_limit_reached`.
    resets_at: Option<i64>,
}

impl ProviderErrorBody {
    /// The error object in `body`, or an empty one for a body that is not JSON or carries none.
    fn parse(body: &str) -> Self {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(body) else {
            return Self::default();
        };
        let object = value.get("error").unwrap_or(&value);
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
        }
    }

    /// Whether the object's `type` or `code` is one a backend documents as quota or billing.
    fn names_exhaustion(&self) -> bool {
        [&self.error_type, &self.code]
            .into_iter()
            .flatten()
            .any(|word| is_exhaustion_code(word))
    }
}

/// The codes a backend documents as "the account cannot pay for this now": what the Codex client
/// reads off a 429 (`.local/references/codex/codex-rs/codex-api/src/api_bridge.rs`), which covers
/// the OpenAI platform's `insufficient_quota` as well. A message's words are never read: an
/// Anthropic API key over its limit answers a 400 `invalid_request_error` with the reset in prose
/// alone, and that stays a permanent error.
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
    )
}

/// A rejection for quota or billing, and when the upstream said access resumes.
struct Exhaustion {
    resets_after: Option<Duration>,
}

/// Whether a refused response is a documented statement that the account cannot pay for the
/// request now. Three rules, each structured, none reading message text:
///
/// - a 402 on any endpoint, since Payment Required is the status's own meaning;
/// - a 429 whose error object names a quota code, with the body's `resets_at` as the reset when it
///   carries one;
/// - a 429 beside the Claude subscription's `anthropic-ratelimit-unified-reset`, which Claude Code
///   reads off the refused response to wait for the window (`withRetry.ts`,
///   `getRateLimitResetDelayMs`). A 429 without it is an ordinary rate limit.
fn exhaustion(
    status: reqwest::StatusCode,
    body: &str,
    retry_after: Option<Duration>,
    window_reset: Option<Duration>,
) -> Option<Exhaustion> {
    if status == reqwest::StatusCode::PAYMENT_REQUIRED {
        return Some(Exhaustion {
            resets_after: retry_after,
        });
    }
    if status != reqwest::StatusCode::TOO_MANY_REQUESTS {
        return None;
    }
    let object = ProviderErrorBody::parse(body);
    if object.names_exhaustion() {
        return Some(Exhaustion {
            resets_after: object
                .resets_at
                .and_then(duration_until_unix_seconds)
                .or(retry_after),
        });
    }
    window_reset.map(|reset| Exhaustion {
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
pub(crate) fn parse_window_reset(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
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
pub(crate) fn provider_stream_error(code: &str, message: String) -> MekaError {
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
        | "server_error" | "rate_limit_exceeded" | "overloaded" | "server_is_overloaded" => {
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
/// only, every numeric code was "unknown" and a mid-stream rate limit ended the turn where the
/// same limit on the headers would have backed off. `type` is the fallback when there is no string
/// code.
///
/// The message is `what` happened, then the object as it arrived, cut by
/// [`bounded_upstream_body`], as an error on a status shows its whole body: a gateway may put the
/// cause in a field the spec does not define. A failure that states no error is `what` alone.
pub(crate) fn provider_stream_error_object(error: &serde_json::Value, what: &str) -> MekaError {
    // A failure that states no error has nothing to show beside what happened.
    let message = if error.is_null() {
        what.to_string()
    } else {
        format!("{what}: {}", bounded_upstream_body(&error.to_string()))
    };
    if let Some(status) = error.get("code").and_then(|value| value.as_u64()) {
        return if status == 429 || (500..600).contains(&status) {
            MekaError::RetryableProvider {
                message,
                retry_after: None,
                server_error_on_completion: false,
            }
        } else {
            MekaError::Provider(message)
        };
    }
    let code = error
        .get("code")
        .and_then(|value| value.as_str())
        .or_else(|| error.get("type").and_then(|value| value.as_str()))
        .unwrap_or("unknown");
    provider_stream_error(code, message)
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
pub(crate) fn oauth_refresh_error(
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
pub(crate) fn render_error_body(body: &str) -> &str {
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
pub(crate) fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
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
pub(crate) fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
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
pub(crate) fn format_reqwest_error(error: &reqwest::Error) -> String {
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
mod tests {

    /// Every kind carries a title beside its type, and the one a rename is refused with names
    /// the cause.
    #[test]
    fn every_error_kind_has_a_title() {
        for kind in super::ErrorKind::ALL {
            assert!(!kind.title().is_empty(), "{}", kind.name());
        }
        assert_eq!(
            super::ErrorKind::AccountInUse.title(),
            "The account's credential is in use"
        );
    }
    /// The store records a kind by its name and the HTTP host spells the same kind as a URI, so
    /// the two tables have to agree kind for kind: a name is its URI's last segment, every kind
    /// reads back from its name, and no two kinds share one.
    #[test]
    fn every_kind_s_uri_is_its_name_under_the_one_namespace() {
        let mut names = std::collections::HashSet::new();
        for kind in super::ErrorKind::ALL {
            assert_eq!(
                kind.type_uri(),
                format!("https://meka.bot/errors/{}", kind.name()),
                "{kind:?}"
            );
            assert_eq!(super::ErrorKind::from_name(kind.name()), Some(kind));
            assert!(names.insert(kind.name()), "{kind:?} shares a name");
        }
        assert_eq!(
            super::ErrorKind::from_name("https://meka.bot/errors/provider"),
            None
        );
    }

    use super::*;

    /// A spent login is recorded as its refusal, without the upstream's words, and reads from the
    /// one value as the shell's sentence or as the API's; another failure is recorded as its
    /// sentence. Both come back from JSON as they went.
    #[cfg(feature = "serve")]
    #[test]
    fn a_spent_login_is_recorded_as_its_refusal_for_each_surface_to_word() {
        let api_wording = crate::host::http::errors::api_wording;
        let spent = MekaError::AccountLoginSpent {
            account: "sub".to_string(),
            message: "refresh token expired for acct-0f3c".to_string(),
        };
        let recorded = RecordedFailure::of(&spent);
        let stored = serde_json::to_string(&recorded).expect("serializes");
        assert_eq!(
            stored,
            r#"{"refusal":"account_login_spent","account":"sub"}"#
        );
        let shell = recorded.sentence(MekaError::sentence);
        assert_eq!(shell, spent.sentence());
        assert!(shell.contains("meka account login sub"), "{shell}");
        let api = recorded.sentence(api_wording);
        assert_eq!(api, api_wording(&spent));
        assert!(api.contains("POST /v1/accounts/sub/login"), "{api}");
        let provider = MekaError::Provider("rejected for acct-0f3c".to_string());
        let failed = RecordedFailure::of(&provider);
        assert_eq!(failed, RecordedFailure::Sentence(provider.sentence()));
        for failure in [recorded, failed] {
            let encoded = serde_json::to_string(&failure).expect("serializes");
            assert!(!encoded.contains("acct-0f3c"), "{encoded}");
            let read: RecordedFailure = serde_json::from_str(&encoded).expect("reads");
            assert_eq!(read, failure);
        }
    }

    /// A string is a sentence whatever it holds, and an object is a refusal Meka knows or is
    /// refused naming what it holds.
    #[test]
    fn a_recorded_failure_is_a_sentence_or_a_refusal_meka_knows() {
        let looks_like_a_refusal = r#"{"refusal":"account_login_spent","account":"sub"}"#;
        let read: RecordedFailure =
            serde_json::from_value(serde_json::Value::from(looks_like_a_refusal)).expect("reads");
        assert_eq!(
            read,
            RecordedFailure::Sentence(looks_like_a_refusal.to_string())
        );
        let error = serde_json::from_str::<RecordedFailure>(
            r#"{"refusal":"mcp_login_required","server_name":"exa"}"#,
        )
        .expect_err("no refusal Meka records")
        .to_string();
        assert!(error.contains("mcp_login_required"), "{error}");
    }

    /// Each of Claude's rejections over a thinking block's signature is recognized from the 400 it
    /// answers: one bound to a different conversation, one it cannot verify at all, and a redacted
    /// block it cannot verify. Another invalid request, or the same words on another kind of
    /// failure, is not one.
    #[test]
    fn a_rejected_thinking_signature_is_told_from_other_rejections() {
        let rejection = |body: &str| {
            provider_http_error(
                reqwest::StatusCode::BAD_REQUEST,
                body,
                None,
                ProviderRequest::Completion,
                None,
            )
        };
        let unverifiable = r#"{"type":"error","error":{"type":"invalid_request_error","message":"messages.3.content.0: Invalid `signature` in `thinking` block"}}"#;
        assert!(
            MekaError::InvalidRequest(THINKING_BINDING_REJECTION_FOR_TEST.to_string())
                .rejects_thinking_signature()
        );
        assert!(rejection(unverifiable).rejects_thinking_signature());
        let redacted = r#"{"type":"error","error":{"type":"invalid_request_error","message":"messages.1.content.0: Invalid `data` in `redacted_thinking` block"},"request_id":"req_011CgvgfGN7ezzCytXL8vfZC"}"#;
        assert!(rejection(redacted).rejects_thinking_signature());

        let other = r#"{"type":"error","error":{"type":"invalid_request_error","message":"max_tokens: 900000 > 128000"}}"#;
        assert!(!rejection(other).rejects_thinking_signature());
        let server_error = provider_http_error(
            reqwest::StatusCode::INTERNAL_SERVER_ERROR,
            unverifiable,
            None,
            ProviderRequest::Completion,
            None,
        );
        assert!(!server_error.rejects_thinking_signature());
    }

    /// A missing profile is refused in the one "no such name" sentence, with what exists beside it.
    #[test]
    fn a_missing_profile_is_refused_beside_the_configured_ones() {
        assert_eq!(
            MekaError::ProfileNotConfigured {
                name: "ghost".to_string(),
                known: vec!["work".to_string(), "personal".to_string()],
            }
            .to_string(),
            "no profile named 'ghost' (configured: work, personal)"
        );
        assert_eq!(
            MekaError::ProfileNotConfigured {
                name: "ghost".to_string(),
                known: Vec::new(),
            }
            .to_string(),
            "no profile named 'ghost' (none configured)"
        );
    }

    /// The size bound never exceeds the cap, never grows the input, and cuts on a character
    /// boundary.
    ///
    /// The four-byte case carries a one-byte prefix on purpose: `RELAYED_BODY_BYTES` is 4096, which
    /// is itself divisible by four, so an unprefixed run of four-byte characters lands the cut on a
    /// boundary already and a naive slice would pass. Only a misaligned input exercises the walk.
    #[test]
    fn the_relayed_body_is_bounded_and_cut_on_a_character_boundary() {
        for (label, body) in [
            ("three-byte", "\u{3042}".repeat(RELAYED_BODY_BYTES)),
            (
                "four-byte misaligned",
                format!("a{}", "\u{1F642}".repeat(RELAYED_BODY_BYTES)),
            ),
            (
                "mixed",
                format!(
                    "{}{}",
                    "a".repeat(RELAYED_BODY_BYTES - 1),
                    "\u{3042}".repeat(16)
                ),
            ),
            // Just over the cap, which is the one size a bound must not grow: adding a marker on
            // top would return more bytes than it was given.
            ("one byte over", "a".repeat(RELAYED_BODY_BYTES + 1)),
        ] {
            let out = bounded_upstream_body(&body);
            assert!(
                out.len() <= RELAYED_BODY_BYTES,
                "{label}: a bound that can be exceeded is not one; got {} bytes",
                out.len()
            );
            assert!(
                out.len() <= body.len(),
                "{label}: truncation must not grow the input; {} -> {}",
                body.len(),
                out.len()
            );
            assert!(out.contains("truncated"), "{label} must mark the cut");
            assert!(
                body.starts_with(&out[..out.len() - TRUNCATION_MARKER.len()]),
                "{label}: the kept part must be the input's own prefix, which is where a \
                 provider's error type sits"
            );
        }
        let exact = "x".repeat(RELAYED_BODY_BYTES);
        assert_eq!(
            bounded_upstream_body(&exact),
            exact,
            "a body exactly at the cap is relayed whole, not marked truncated"
        );
    }

    /// A gateway relaying the upstream status as a numeric `code` inside a 200 stream is read like
    /// the status itself: 429 and 5xx retry, anything else is permanent. Read as a string only,
    /// every number was "unknown" and a mid-stream rate limit ended the turn.
    #[test]
    fn a_numeric_stream_error_code_is_read_as_a_status() {
        for status in [429, 500, 502, 529] {
            let error = provider_stream_error_object(
                &serde_json::json!({"code": status, "message": "later"}),
                "fallback",
            );
            assert!(
                matches!(error, MekaError::RetryableProvider { .. }),
                "{status}: {error:?}"
            );
        }
        for status in [400, 401, 404] {
            let error = provider_stream_error_object(
                &serde_json::json!({"code": status, "message": "no"}),
                "fallback",
            );
            assert!(
                matches!(error, MekaError::Provider(_)),
                "{status}: {error:?}"
            );
        }
        // A string code goes through the documented list; `type` stands in when there is none.
        assert!(matches!(
            provider_stream_error_object(&serde_json::json!({"code": "server_error"}), "fallback"),
            MekaError::RetryableProvider { .. }
        ));
        assert!(matches!(
            provider_stream_error_object(&serde_json::json!({"type": "overloaded_error"}), "x"),
            MekaError::RetryableProvider { .. }
        ));
        assert!(matches!(
            provider_stream_error_object(
                &serde_json::json!({"type": "invalid_request_error"}),
                "x"
            ),
            MekaError::Provider(_)
        ));
    }

    /// An error inside a stream is shown as it arrived, after what happened, a field the spec does
    /// not define included, and classed by its `code` alone; one past the bound is cut as a relayed
    /// body is.
    #[test]
    fn a_stream_error_object_is_shown_as_it_arrived() {
        let error = provider_stream_error_object(
            &serde_json::json!({"message": "Provider returned error", "code": 429,
                "metadata": {"raw": "the upstream is rate-limited"}}),
            "the endpoint reported an error in the stream",
        );
        assert!(
            matches!(&error, MekaError::RetryableProvider { message, .. } if message
                == "the endpoint reported an error in the stream: {\"message\":\"Provider returned \
                    error\",\"code\":429,\"metadata\":{\"raw\":\"the upstream is rate-limited\"}}"),
            "{error:?}"
        );

        let long = serde_json::json!({"type": "invalid_request_error",
            "message": "x".repeat(RELAYED_BODY_BYTES)});
        let error = provider_stream_error_object(&long, "the response failed");
        assert!(
            matches!(&error, MekaError::Provider(message)
                if message.starts_with("the response failed: {\"type\":\"invalid_request_error\"")
                    && message.ends_with(TRUNCATION_MARKER)
                    && message.len() <= "the response failed: ".len() + RELAYED_BODY_BYTES),
            "{error:?}"
        );

        let error = provider_stream_error_object(&serde_json::Value::Null, "the response failed");
        assert!(
            matches!(&error, MekaError::Provider(message) if message == "the response failed"),
            "{error:?}"
        );
    }

    #[test]
    fn a_stream_error_is_retryable_only_for_a_documented_transient_code() {
        for code in [
            "overloaded_error",
            "rate_limit_error",
            "api_error",
            "server_error",
            "rate_limit_exceeded",
            "overloaded",
        ] {
            assert!(
                matches!(
                    provider_stream_error(code, "x".to_string()),
                    MekaError::RetryableProvider {
                        server_error_on_completion: false,
                        ..
                    }
                ),
                "{code} is documented as transient"
            );
        }
        for code in [
            "invalid_request_error",
            "authentication_error",
            "permission_error",
            "not_found_error",
            "invalid_prompt",
            "unknown",
            "",
        ] {
            assert!(
                matches!(
                    provider_stream_error(code, "x".to_string()),
                    MekaError::Provider(_)
                ),
                "{code} must not be retried"
            );
        }
    }

    #[test]
    fn provider_http_error_maps_overflow() {
        // Anthropic: 400 invalid_request_error / "prompt is too long".
        assert!(matches!(
            provider_http_error(
                reqwest::StatusCode::BAD_REQUEST,
                r#"{"error":{"type":"invalid_request_error", "message":"prompt is too long: 250000 tokens > 200000 maximum"}}"#,
                None,
                ProviderRequest::Completion,
                None
            ),
            MekaError::ContextOverflow(_)
        ));
        // OpenAI: context_length_exceeded.
        assert!(matches!(
            provider_http_error(
                reqwest::StatusCode::BAD_REQUEST,
                r#"{"error":{"code":"context_length_exceeded"}}"#,
                None,
                ProviderRequest::Completion,
                None
            ),
            MekaError::ContextOverflow(_)
        ));
        // 413 Payload Too Large is an overflow regardless of body.
        assert!(matches!(
            provider_http_error(
                reqwest::StatusCode::PAYLOAD_TOO_LARGE,
                "Request Entity Too Large",
                None,
                ProviderRequest::Completion,
                None
            ),
            MekaError::ContextOverflow(_)
        ));
    }

    /// The one flag that decides whether the agent loop may answer a failure by deleting the
    /// turn's content, pinned at the only place that can ever set it true.
    ///
    /// Nothing else covered this. `MockProvider` hard-codes `true`, so every agent-level test
    /// asserts what the mock was told rather than what the classifier decides, and both halves of
    /// this expression could be replaced by a constant with the whole suite still green. A `true`
    /// here is not a cosmetic bug: it is the data-loss shape, where a rate limit or an auxiliary
    /// call's outage licenses a degrade whose successful retry is then written to the store as
    /// proven-good.
    #[test]
    fn only_a_server_error_answering_a_completion_may_blame_the_content() {
        let flag = |status, request| match provider_http_error(
            status,
            "upstream said no",
            None,
            request,
            None,
        ) {
            MekaError::RetryableProvider {
                server_error_on_completion,
                ..
            } => Some(server_error_on_completion),
            _ => None,
        };

        assert_eq!(
            flag(
                reqwest::StatusCode::INTERNAL_SERVER_ERROR,
                ProviderRequest::Completion
            ),
            Some(true),
            "a 5xx answering a completion is the one shape the turn's own content could explain"
        );
        assert_eq!(
            flag(
                reqwest::StatusCode::SERVICE_UNAVAILABLE,
                ProviderRequest::Completion
            ),
            Some(true),
            "and every 5xx status, not just 500"
        );
        assert_eq!(
            flag(
                reqwest::StatusCode::TOO_MANY_REQUESTS,
                ProviderRequest::Completion
            ),
            Some(false),
            "a rate limit is a statement about rate, not about what was sent"
        );
        assert_eq!(
            flag(
                reqwest::StatusCode::INTERNAL_SERVER_ERROR,
                ProviderRequest::Auxiliary
            ),
            Some(false),
            "an auxiliary call carried no conversation, so there is nothing in it to degrade"
        );
    }

    /// Payment Required is the status's own meaning, so it is exhaustion from any endpoint and
    /// for any request class, with `Retry-After` as the reset when there is one.
    #[test]
    fn a_402_is_exhausted_on_any_endpoint() {
        for request in [ProviderRequest::Completion, ProviderRequest::Auxiliary] {
            match provider_http_error(
                reqwest::StatusCode::PAYMENT_REQUIRED,
                r#"{"error":{"message":"Insufficient credits","code":402}}"#,
                Some(Duration::from_secs(90)),
                request,
                None,
            ) {
                MekaError::ProviderExhausted { resets_after, .. } => {
                    assert_eq!(resets_after, Some(Duration::from_secs(90)));
                }
                other => panic!("{request:?}: {other:?}"),
            }
        }
    }

    /// The codes the Codex client reads off a 429, as `type` or as `code`, are exhaustion, and a
    /// body's `resets_at` is the reset; a 429 naming none of them is the rate limit it always was,
    /// whatever its message says.
    #[test]
    fn a_documented_quota_code_on_a_429_is_exhausted_with_its_reset() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("after the epoch")
            .as_secs();
        for code in [
            "usage_limit_reached",
            "usage_not_included",
            "insufficient_quota",
            "credit_balance_exhausted",
            "organization_spend_limit_exceeded",
            "project_spend_limit_exceeded",
            "organization_usage_limit_exceeded",
        ] {
            for key in ["type", "code"] {
                let body = format!(
                    r#"{{"error":{{"{key}":"{code}","message":"x","resets_at":{}}}}}"#,
                    now + 600
                );
                match provider_http_error(
                    reqwest::StatusCode::TOO_MANY_REQUESTS,
                    &body,
                    Some(Duration::from_secs(5)),
                    ProviderRequest::Completion,
                    None,
                ) {
                    MekaError::ProviderExhausted {
                        resets_after: Some(after),
                        ..
                    } => assert!(
                        (Duration::from_secs(590)..=Duration::from_secs(600)).contains(&after),
                        "{code} as {key}: the body's reset wins over Retry-After, got {after:?}"
                    ),
                    other => panic!("{code} as {key}: {other:?}"),
                }
            }
        }
        // Without `resets_at`, `Retry-After` is what the provider said.
        assert!(matches!(
            provider_http_error(
                reqwest::StatusCode::TOO_MANY_REQUESTS,
                r#"{"error":{"type":"insufficient_quota","message":"x"}}"#,
                Some(Duration::from_secs(5)),
                ProviderRequest::Completion,
                None,
            ),
            MekaError::ProviderExhausted { resets_after: Some(after), .. } if after == Duration::from_secs(5)
        ));
        assert!(matches!(
            provider_http_error(
                reqwest::StatusCode::TOO_MANY_REQUESTS,
                r#"{"error":{"type":"rate_limit_error","message":"You have exceeded your quota of requests"}}"#,
                None,
                ProviderRequest::Completion,
                None,
            ),
            MekaError::RetryableProvider { .. }
        ));
    }

    /// The Claude subscription states its window's reset in a header on the 429 that rejects the
    /// request; a 429 without it is an ordinary rate limit.
    #[test]
    fn a_429_beside_the_window_reset_is_exhausted() {
        assert!(matches!(
            provider_http_error(
                reqwest::StatusCode::TOO_MANY_REQUESTS,
                r#"{"error":{"type":"rate_limit_error","message":"limit reached"}}"#,
                None,
                ProviderRequest::Completion,
                Some(Duration::from_secs(300)),
            ),
            MekaError::ProviderExhausted { resets_after: Some(after), .. } if after == Duration::from_secs(300)
        ));
        assert!(matches!(
            provider_http_error(
                reqwest::StatusCode::TOO_MANY_REQUESTS,
                r#"{"error":{"type":"rate_limit_error","message":"limit reached"}}"#,
                None,
                ProviderRequest::Completion,
                None,
            ),
            MekaError::RetryableProvider { .. }
        ));
    }

    /// Captured on 2026-10-17 from a depleted Anthropic API key: the limit is stated in prose
    /// alone, on a 400 `invalid_request_error`, and no words are read, so it stays what its
    /// status says.
    #[test]
    fn a_usage_limit_stated_in_prose_alone_stays_what_its_status_says() {
        const CAPTURED: &str = r#"{"type":"error","error":{"type":"invalid_request_error","message":"You have reached your specified API usage limits. You will regain access on 2026-11-01 at 00:00 UTC."},"request_id":"req_x"}"#;
        assert!(matches!(
            provider_http_error(
                reqwest::StatusCode::BAD_REQUEST,
                CAPTURED,
                None,
                ProviderRequest::Completion,
                None,
            ),
            MekaError::InvalidRequest(_)
        ));
        assert!(matches!(
            provider_http_error(
                reqwest::StatusCode::BAD_REQUEST,
                CAPTURED,
                None,
                ProviderRequest::Auxiliary,
                None,
            ),
            MekaError::Provider(_)
        ));
    }

    /// A gateway relaying a quota code inside a 200 stream is read the way the status would be.
    #[test]
    fn a_stream_error_naming_a_quota_code_is_exhausted() {
        assert!(matches!(
            provider_stream_error("insufficient_quota", "out".to_string()),
            MekaError::ProviderExhausted { ref message, resets_after: None } if message == "out"
        ));
        assert!(matches!(
            provider_stream_error_object(
                &serde_json::json!({"type": "usage_limit_reached", "message": "out"}),
                "fallback"
            ),
            MekaError::ProviderExhausted { .. }
        ));
        assert_eq!(
            ErrorKind::from_name("provider-exhausted"),
            Some(ErrorKind::ProviderExhausted)
        );
    }

    #[test]
    fn the_window_reset_header_is_read_as_time_remaining() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("after the epoch")
            .as_secs();
        let header = |value: String| {
            let mut headers = reqwest::header::HeaderMap::new();
            headers.insert(
                "anthropic-ratelimit-unified-reset",
                value.parse().expect("a header value"),
            );
            headers
        };
        let remaining = parse_window_reset(&header((now + 1_800).to_string())).expect("future");
        assert!((Duration::from_secs(1_790)..=Duration::from_secs(1_800)).contains(&remaining));
        assert_eq!(parse_window_reset(&header((now - 10).to_string())), None);
        assert_eq!(parse_window_reset(&header("soon".to_string())), None);
        assert_eq!(parse_window_reset(&reqwest::header::HeaderMap::new()), None);
    }

    #[test]
    fn provider_http_error_maps_other_as_provider() {
        // Nothing the agent loop can repair: the credentials or the endpoint are wrong.
        assert!(matches!(
            provider_http_error(
                reqwest::StatusCode::UNAUTHORIZED,
                r#"{"error":{"type":"authentication_error"}}"#,
                None,
                ProviderRequest::Completion,
                None
            ),
            MekaError::Provider(_)
        ));
        assert!(matches!(
            provider_http_error(
                reqwest::StatusCode::NOT_FOUND,
                "not found",
                None,
                ProviderRequest::Completion,
                None
            ),
            MekaError::Provider(_)
        ));
    }

    #[test]
    fn provider_http_error_maps_malformed_request() {
        assert!(matches!(
            provider_http_error(
                reqwest::StatusCode::BAD_REQUEST,
                r#"{"error":{"type":"invalid_request_error", "message":"messages.34.content.0.tool_result.content.1.image.source.base64: The image was specified using the image/png media type, but the image appears to be a image/jpeg image"}}"#,
                None,
                ProviderRequest::Completion,
                None
            ),
            MekaError::InvalidRequest(_)
        ));
        assert!(matches!(
            provider_http_error(
                reqwest::StatusCode::UNPROCESSABLE_ENTITY,
                "invalid",
                None,
                ProviderRequest::Completion,
                None
            ),
            MekaError::InvalidRequest(_)
        ));
    }

    /// An overflow also arrives as a 400 `invalid_request_error`, and compacting is the right
    /// response to it rather than degrading content.
    #[test]
    fn provider_http_error_overflow_takes_priority_over_invalid_request() {
        assert!(matches!(
            provider_http_error(
                reqwest::StatusCode::BAD_REQUEST,
                r#"{"error":{"type":"invalid_request_error", "message":"prompt is too long"}}"#,
                None,
                ProviderRequest::Completion,
                None
            ),
            MekaError::ContextOverflow(_)
        ));
    }

    /// A 400 from a probe must never become the error that strips images from a turn.
    ///
    /// [`MekaError::InvalidRequest`] does not mean "malformed". It means "degrade the content this
    /// turn appended and try again", and the agent loop acts on it by deleting image blocks from
    /// the conversation. That is coherent for a completion and nonsense for a usage or identity
    /// probe, which carries no turn content at all.
    ///
    /// Without the `request` parameter every probe answered 400 with `InvalidRequest`, and only
    /// the absence of a probe inside `run_turn` kept a usage endpoint's 400 from silently deleting
    /// a user's attachments. A pre-flight quota check or context-window lookup added later would
    /// have done exactly that.
    #[test]
    fn only_a_completion_can_ask_the_agent_loop_to_degrade_its_content() {
        for status in [
            reqwest::StatusCode::BAD_REQUEST,
            reqwest::StatusCode::UNPROCESSABLE_ENTITY,
        ] {
            assert!(
                matches!(
                    provider_http_error(
                        status,
                        "malformed",
                        None,
                        ProviderRequest::Completion,
                        None
                    ),
                    MekaError::InvalidRequest(_)
                ),
                "{status} on a completion is the repair path's whole trigger"
            );
            assert!(
                matches!(
                    provider_http_error(
                        status,
                        "malformed",
                        None,
                        ProviderRequest::Auxiliary,
                        None
                    ),
                    MekaError::Provider(_)
                ),
                "{status} on a probe has nothing to degrade and must stay terminal"
            );
        }

        // The other classifications are about the response rather than the request, so the kind
        // must not disturb them. An overflow is an overflow and a 529 is retryable either way.
        for request in [ProviderRequest::Completion, ProviderRequest::Auxiliary] {
            assert!(matches!(
                provider_http_error(
                    reqwest::StatusCode::BAD_REQUEST,
                    "prompt is too long",
                    None,
                    request,
                    None
                ),
                MekaError::ContextOverflow(_)
            ));
            assert!(matches!(
                provider_http_error(
                    reqwest::StatusCode::from_u16(529).expect("valid status"),
                    "Overloaded",
                    None,
                    request,
                    None,
                ),
                MekaError::RetryableProvider { .. }
            ));
        }
    }

    /// A client whose only job is to fail fast, for the transport tests below.
    fn probe_client() -> reqwest::Client {
        reqwest::Client::builder()
            .connect_timeout(Duration::from_millis(500))
            .build()
            .expect("a client with no exotic configuration builds")
    }

    /// A TCP port with nothing behind it, so connecting to it is refused rather than hung.
    ///
    /// Bound and dropped rather than hardcoded: a fixed port is a test that passes until the day
    /// something else on the machine happens to be listening on it.
    fn dead_port() -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind an ephemeral port");
        let port = listener.local_addr().expect("the bound address").port();
        drop(listener);
        port
    }

    /// A call that got no answer is retryable, which is the whole point of the function.
    ///
    /// The case that is terminal if `.send()` failures are classified as plain `Provider`: a
    /// connection reset while sending ends the turn, while the identical reset *after* the response
    /// started gets three retries. Nothing reached the caller and the request is unchanged, so
    /// asking again costs another round trip and nothing else. (Only for a send. The function's doc
    /// explains why the same is not true of the body reads it also classifies.)
    #[tokio::test]
    async fn a_provider_call_that_never_answered_is_retryable() {
        let url = format!("http://127.0.0.1:{}/v1/messages", dead_port());
        let error = probe_client()
            .get(&url)
            .send()
            .await
            .expect_err("nothing is listening there");
        assert!(
            !error.is_builder(),
            "the request itself was fine; it is the network that refused: {error}"
        );

        match provider_transport_error("HTTP request failed (body 2.0 MiB)", &error, None) {
            MekaError::RetryableProvider {
                message,
                retry_after,
                server_error_on_completion,
            } => {
                assert_eq!(
                    retry_after, None,
                    "the hint is a response header, and the premise here is that no response came"
                );
                // The same premise decides this: nothing judged the body, so the agent loop's
                // degrade-and-retry must not treat the failure as something the content explains.
                // Otherwise a dropped connection answers itself by deleting the turn's work.
                assert!(
                    !server_error_on_completion,
                    "a call that never reached the provider cannot blame what it carried"
                );
                assert!(
                    message.starts_with("HTTP request failed (body 2.0 MiB): "),
                    "the call site's own description leads the message: {message}"
                );
                assert!(
                    message.contains(&url),
                    "and the cause chain follows it, naming what was attempted: {message}"
                );
            }
            other => panic!("expected a retryable failure, got {other:?}"),
        }
    }

    /// A request Meka could not build is not retried, because it will not build next time either.
    ///
    /// Three shapes of the same fault, all of which reqwest reports as a builder error before a
    /// socket is ever opened: no host, no scheme, and a scheme reqwest does not speak.
    #[tokio::test]
    async fn a_request_that_could_not_be_built_is_not_retried() {
        for url in ["http://", "not a url", "ftp://example.invalid/"] {
            // `let ... else` so the panic message names which of the three URLs failed. The earlier
            // `expect_err("'{url}' …")` passed a literal, so the braces printed verbatim.
            let Err(error) = probe_client().get(url).send().await else {
                panic!("'{url}' is not a request that can be made");
            };
            assert!(
                error.is_builder(),
                "'{url}' should fail before the network is involved: {error}"
            );
            assert!(
                matches!(
                    provider_transport_error("HTTP request failed", &error, None),
                    MekaError::Provider(_)
                ),
                "'{url}' is Meka's fault and retrying it changes nothing"
            );
        }
    }

    /// A timeout is retryable, and the predicate that once excluded it could not tell it apart.
    ///
    /// The exclusion was `is_timeout() && !is_connect()`, read as "delivered, so possibly already
    /// generating". A server that accepts and then says nothing does produce that pattern, but
    /// `is_timeout` matches any `io::ErrorKind::TimedOut` anywhere in the source chain, so a write
    /// that times out on a pooled connection matches it too, having delivered nothing. Whether
    /// Meka retries cannot rest on it.
    ///
    /// Loopback only: a blackholed TEST-NET-3 address needs a default route that silently drops
    /// packets, and offline CI or `--network=none` answers `ENETUNREACH` at once instead.
    #[tokio::test]
    async fn a_timeout_is_retryable_whichever_half_of_the_call_it_lands_in() {
        // Accepts the connection, then never answers.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind an ephemeral port");
        let address = listener.local_addr().expect("the bound address");
        let silent = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                held.push(socket);
            }
        });

        let error = reqwest::Client::builder()
            .read_timeout(Duration::from_millis(400))
            .build()
            .expect("client")
            .get(format!("http://{address}/"))
            .send()
            .await
            .expect_err("the server never answers");
        silent.abort();

        assert!(
            error.is_timeout() && !error.is_connect(),
            "the shape the old exclusion keyed on: {error}"
        );
        assert!(
            matches!(
                provider_transport_error("HTTP request failed", &error, None),
                MekaError::RetryableProvider { .. }
            ),
            "a timeout is a transient failure like any other; the wall-clock budget in \
             `should_retry_provider_error` is what bounds what it costs"
        );
    }

    /// A hint the caller already read is carried through, and one it never had is not invented.
    ///
    /// This is the classifier's half of the contract only: it asserts that whatever the third
    /// argument holds survives into the error, whichever `reqwest::Error` it is paired with. The
    /// read sites' half (that each of them passes the `Retry-After` it parsed rather than `None`)
    /// is asserted at a real site by
    /// `provider::anthropic::messages::tests::a_truncated_body_keeps_the_rate_limit_hint`, because
    /// nothing here can see whether a site called this function with the hint or without it.
    ///
    /// Dropping the hint at the read sites sends the agent loop back at a rate-limited endpoint on
    /// plain 1s/2s backoff after a 429 saying "wait 60".
    #[tokio::test]
    async fn a_hint_the_response_gave_survives_a_failed_body_read() {
        let port = dead_port();
        let error = probe_client()
            .get(format!("http://127.0.0.1:{port}/"))
            .send()
            .await
            .expect_err("nothing is listening there");

        match provider_transport_error(
            "failed to read response",
            &error,
            Some(Duration::from_secs(60)),
        ) {
            MekaError::RetryableProvider { retry_after, .. } => assert_eq!(
                retry_after,
                Some(Duration::from_secs(60)),
                "the hint the site parsed before reading must reach the retry loop"
            ),
            other => panic!("expected a retryable failure, got {other:?}"),
        }
        match provider_transport_error("HTTP request failed", &error, None) {
            MekaError::RetryableProvider { retry_after, .. } => assert_eq!(
                retry_after, None,
                "a send failure saw no headers, so there is no hint to pass on"
            ),
            other => panic!("expected a retryable failure, got {other:?}"),
        }
    }

    /// A rejected refresh is terminal, and says what to do about it.
    ///
    /// Two failures in one, and they are separate. Treating a dead grant as retryable sends the
    /// agent loop back at the authorization server three more times with a token it has already
    /// refused, and a terminal error with no remedy leaves the user reading `invalid_grant` with
    /// nothing to act on. The profile has to be named because two accounts of one backend can
    /// coexist, so "log in again" alone does not say where.
    #[test]
    fn a_rejected_refresh_is_terminal_and_names_the_remedy() {
        let error = oauth_refresh_error(
            "OAuth token refresh failed",
            reqwest::StatusCode::BAD_REQUEST,
            r#"{"error":"invalid_grant"}"#,
            None,
            "work",
        );
        let MekaError::AccountLoginSpent { account, message } = &error else {
            panic!("a refused grant must not be retried, got: {error:?}");
        };
        assert!(message.contains("invalid_grant"), "{message}");
        assert_eq!(account, "work");
        assert!(
            error.to_string().contains("meka account login work"),
            "{error}"
        );
    }

    /// A token endpoint that is merely unwell is retried, hint and all.
    ///
    /// The bug the split exists for: without it a 503 here ends the turn while a 503 from the
    /// completions endpoint two lines later is retried, and since the refresh runs inside
    /// `complete`/`stream` it takes the turn down with it. Neither status usually means the grant
    /// was read, which is the judgment `oauth_refresh_error` documents and hedges; this asserts
    /// the classification that follows from it, not the judgment itself.
    #[test]
    fn an_unwell_token_endpoint_is_retried() {
        for status in [
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            reqwest::StatusCode::SERVICE_UNAVAILABLE,
        ] {
            let error = oauth_refresh_error(
                "OAuth token refresh failed",
                status,
                "slow down",
                Some(Duration::from_secs(30)),
                "work",
            );
            assert!(
                matches!(
                    error,
                    MekaError::RetryableProvider {
                        retry_after: Some(delay),
                        ..
                    } if delay == Duration::from_secs(30)
                ),
                "{status} should be retried carrying its hint, got: {error:?}"
            );
        }
    }

    /// A success whose body could not be read is the case where retrying is certainly useless.
    ///
    /// The server accepted the grant, so under rotation it is spent and its replacement was in the
    /// response that did not arrive. This is the one place the transport rule's premise inverts
    /// completely: there is nothing to ask again for, only a login to redo.
    #[test]
    fn a_success_that_could_not_be_read_back_is_terminal() {
        let error = oauth_refresh_error(
            "OAuth token refresh failed to read the response",
            reqwest::StatusCode::OK,
            "error decoding response body",
            None,
            "personal",
        );
        assert!(
            matches!(&error, MekaError::AccountLoginSpent { account, .. } if account == "personal"),
            "the grant was accepted, so nothing is left to retry: {error:?}"
        );
    }

    /// A reply over the bound ends with an error rather than growing memory: by its declared length
    /// before a byte is read, and by what has arrived when the length is undeclared.
    #[tokio::test]
    async fn a_reply_over_the_bound_is_refused() {
        async fn serve_once(raw: Vec<u8>) -> std::net::SocketAddr {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind");
            let address = listener.local_addr().expect("address");
            tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.expect("accept");
                let mut head = Vec::new();
                let mut chunk = [0u8; 1024];
                while !head.ends_with(b"\r\n\r\n") {
                    let read = socket.read(&mut chunk).await.expect("the request arrives");
                    assert!(read > 0, "the client closed the connection");
                    head.extend_from_slice(&chunk[..read]);
                }
                socket.write_all(&raw).await.expect("answer");
            });
            address
        }
        async fn read_within(address: std::net::SocketAddr, max_bytes: usize) -> Result<String> {
            let response = reqwest::Client::new()
                .get(format!("http://{address}/"))
                .send()
                .await
                .expect("the head arrives");
            read_whole_reply_within(
                response,
                max_bytes,
                None,
                &tokio_util::sync::CancellationToken::new(),
            )
            .await
        }

        let declared =
            serve_once(b"HTTP/1.1 200 OK\r\nContent-Length: 4096\r\n\r\n".to_vec()).await;
        let error = read_within(declared, 1024)
            .await
            .expect_err("declared too large");
        assert!(matches!(error, MekaError::Provider(_)), "{error}");
        assert!(error.to_string().contains("1.0 KiB"), "{error}");

        let mut oversized =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n800\r\n".to_vec();
        oversized.extend(std::iter::repeat_n(b'x', 2048));
        oversized.extend_from_slice(b"\r\n0\r\n\r\n");
        let undeclared = serve_once(oversized).await;
        let error = read_within(undeclared, 1024)
            .await
            .expect_err("arrived too large");
        assert!(matches!(error, MekaError::Provider(_)), "{error}");

        let fits = serve_once(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n"
                .to_vec(),
        )
        .await;
        assert_eq!(read_within(fits, 1024).await.expect("read"), "hello");
    }

    #[test]
    fn provider_http_error_maps_retryable() {
        // 429 rate limit.
        assert!(matches!(
            provider_http_error(
                reqwest::StatusCode::TOO_MANY_REQUESTS,
                "rate limit exceeded",
                None,
                ProviderRequest::Completion,
                None
            ),
            MekaError::RetryableProvider { .. }
        ));
        // 5xx server errors, including Anthropic's non-standard 529 "overloaded".
        for status in [500u16, 502, 503, 504, 529] {
            let status = reqwest::StatusCode::from_u16(status).expect("valid status");
            assert!(
                matches!(
                    provider_http_error(
                        status,
                        "Overloaded",
                        None,
                        ProviderRequest::Completion,
                        None
                    ),
                    MekaError::RetryableProvider { .. }
                ),
                "status {status} should be retryable"
            );
        }
    }

    #[test]
    fn provider_http_error_retryable_carries_retry_after() {
        let delay = Duration::from_secs(7);
        match provider_http_error(
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            "rate limited",
            Some(delay),
            ProviderRequest::Completion,
            None,
        ) {
            MekaError::RetryableProvider { retry_after, .. } => {
                assert_eq!(retry_after, Some(delay));
            }
            other => panic!("expected RetryableProvider, got {other:?}"),
        }
    }

    /// An overflow reported inside a stream is an overflow, so the turn compacts and resends
    /// rather than failing every turn after it.
    #[test]
    fn a_stream_s_context_length_code_is_an_overflow() {
        assert!(matches!(
            provider_stream_error(
                "context_length_exceeded",
                "Your input exceeds the context window of this model.".to_string()
            ),
            MekaError::ContextOverflow(_)
        ));
    }

    /// The overflow phrases are read on a 4xx and nowhere else.
    ///
    /// Consulting the body before the status classifies a 500 mentioning the context window as an
    /// overflow. The body is not Meka's to trust that far. A server that fails while echoing the
    /// request back (which providers do) turns a transient 500 into an emergency compaction, so a
    /// turn whose text merely discussed `context_length_exceeded` has its context destroyed to
    /// answer a blip, and skips both the retry and the outage reprieve on the way.
    ///
    /// Both arms, because a rule that stopped reading the body at all would silently break the
    /// 400-shaped overflow every backend actually sends.
    ///
    /// `429` is asserted alongside the 5xx rather than left to the sibling test, because it is the
    /// same rule and was fixed one release later than the 5xx was: a rate limit says how often Meka
    /// is asking, never how large the request is. It is also the likeliest status to carry an
    /// echoed body, since a busy session meets it first. The existing `429` tests use bodies with
    /// no overflow phrase in them, so they pass whichever way this goes and cover nothing here.
    #[test]
    fn the_overflow_phrases_are_read_on_a_4xx_and_not_on_a_5xx() {
        assert!(
            matches!(
                provider_http_error(
                    reqwest::StatusCode::INTERNAL_SERVER_ERROR,
                    "context_length_exceeded",
                    None,
                    ProviderRequest::Completion,
                    None
                ),
                MekaError::RetryableProvider {
                    server_error_on_completion: true,
                    ..
                }
            ),
            "a 5xx is the server saying it failed, never that the request was too big"
        );
        assert!(
            matches!(
                provider_http_error(
                    reqwest::StatusCode::TOO_MANY_REQUESTS,
                    "context_length_exceeded",
                    None,
                    ProviderRequest::Completion,
                    None
                ),
                MekaError::RetryableProvider { .. }
            ),
            "a 429 is a rate limit whatever its body says, so it waits rather than compacting"
        );
        // Every phrase, not one: they are an `||` chain, and a chain is the shape where one
        // wrong operator still passes a single-value test while quietly requiring all of them.
        for phrase in [
            "prompt is too long",
            "context_length_exceeded",
            "context length exceeded",
            "maximum context length",
            "exceeds the maximum context",
        ] {
            assert!(
                matches!(
                    provider_http_error(
                        reqwest::StatusCode::BAD_REQUEST,
                        phrase,
                        None,
                        ProviderRequest::Completion,
                        None
                    ),
                    MekaError::ContextOverflow(_)
                ),
                "'{phrase}' is a shape a backend actually sends and has to be recognized alone"
            );
        }
        assert!(
            matches!(
                provider_http_error(
                    reqwest::StatusCode::PAYLOAD_TOO_LARGE,
                    "no useful body",
                    None,
                    ProviderRequest::Completion,
                    None
                ),
                MekaError::ContextOverflow(_)
            ),
            "413 is a status rather than a guess, so it needs no phrase"
        );
    }

    /// The body is the tail of the message, so whitespace on it is whitespace on the console line.
    #[test]
    fn a_servers_error_body_reaches_the_message_without_its_surrounding_whitespace() {
        let error = provider_http_error(
            reqwest::StatusCode::NOT_FOUND,
            "{\"error\":\"model not found\"}\n\n",
            None,
            ProviderRequest::Completion,
            None,
        );
        let rendered = error.to_string();
        assert!(
            rendered.ends_with(r#"{"error":"model not found"}"#),
            "trailing newlines survived into the message: {rendered:?}"
        );
    }

    /// A body that is only whitespace would otherwise leave the message ending in a dangling colon.
    #[test]
    fn an_absent_error_body_is_named_rather_than_left_blank() {
        let error = provider_http_error(
            reqwest::StatusCode::BAD_GATEWAY,
            "\n",
            None,
            ProviderRequest::Completion,
            None,
        );
        assert!(
            error
                .to_string()
                .ends_with("502 Bad Gateway: no response body"),
            "an empty body should be named: {:?}",
            error.to_string()
        );
    }

    #[test]
    fn parse_retry_after_present_integer_seconds() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(reqwest::header::RETRY_AFTER, "30".parse().unwrap());
        assert_eq!(parse_retry_after(&headers), Some(Duration::from_secs(30)));
    }

    #[test]
    fn parse_retry_after_absent() {
        let headers = reqwest::header::HeaderMap::new();
        assert_eq!(parse_retry_after(&headers), None);
    }

    #[test]
    fn parse_retry_after_ignores_http_date_form() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::RETRY_AFTER,
            "Wed, 21 Oct 2026 07:28:00 GMT".parse().unwrap(),
        );
        assert_eq!(parse_retry_after(&headers), None);
    }

    #[test]
    fn parse_retry_after_ignores_malformed_value() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::RETRY_AFTER,
            "not-a-number".parse().unwrap(),
        );
        assert_eq!(parse_retry_after(&headers), None);
    }
}
