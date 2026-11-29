//! What a turn is: its record, who opened it and how it ended. The store's `turns` table keeps one
//! row per turn that began.

use uuid::Uuid;

use crate::error::MekaError;

/// One turn as its row records it: when it began and, once it has, how it ended. A surface shows
/// it as a `meka_runtime::view::TurnView`, which words its failure.
///
/// `ended_at` and `status` are absent together on a turn that began and has not ended: the one
/// in flight, or one the process died under. Whether it is the former is `turn_in_flight` on
/// the session, a live fact no row stores.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnRecord {
    pub id: Uuid,
    /// Who opened it: `client`, `inbox`, `schedule`, `background`, `compaction` for a compaction
    /// run between turns, or `parent` for a sub-agent's.
    pub source: TurnSource,
    /// RFC 3339, when the turn began.
    pub started_at: String,
    /// The permission level the turn ran under, as its opening told the model.
    pub permission: crate::permission::Permission,
    /// RFC 3339, when the turn ended.
    pub ended_at: Option<String>,
    pub status: Option<TurnStatus>,
    /// The class of the stop the turn's last reply ended on, on a turn that succeeded.
    pub stop_reason: Option<crate::conversation::StopReason>,
    /// What a turn that failed failed on, in the words a Problem Detail uses.
    pub error: Option<TurnError>,
    /// Who or what stopped a turn that was canceled, in the word its `turn.canceled` carries.
    pub reason: Option<CancelReason>,
    /// The profile that served the turn when it was not the session's own: one of its
    /// `fallbacks`, after the session's profile could not. Absent on a turn the session's profile
    /// served.
    pub profile: Option<String>,
    /// What the turn spent, every round of it.
    pub usage: TurnUsage,
}

/// The failure a turn ended on: its `type`, as every Problem Detail names it, and what Meka says
/// about it. Never the provider's text, which `[serve] relay_provider_errors` decides about per
/// deployment and a stored copy would hand to every reader.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnError {
    pub kind: crate::error::ErrorKind,
    pub failure: crate::error::RecordedFailure,
}

/// The tokens a turn spent, as the provider reported them round by round.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "serve", derive(utoipa::ToSchema))]
pub struct TurnUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_creation_input_tokens: u64,
    pub cache_read_input_tokens: u64,
}

impl From<&crate::stats::TokenUsage> for TurnUsage {
    fn from(usage: &crate::stats::TokenUsage) -> Self {
        Self {
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            cache_creation_input_tokens: usage.cache_creation_input_tokens,
            cache_read_input_tokens: usage.cache_read_input_tokens,
        }
    }
}

/// Who opened a turn: the one vocabulary the row, an archive, `turn.started` and every host share.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum TurnSource {
    /// A person, or a client acting for one, whichever host it arrived through.
    Client,
    /// The inbox driver, on items another session, agent or client left.
    Inbox,
    /// A schedule firing.
    Schedule,
    /// Finished background work delivered as a turn of its own.
    Background,
    /// A compaction run between turns, `/compact` or `POST /compact`, under its compaction's id:
    /// its row is what the compaction spent, and its boundary names it. One run inside a turn is
    /// that turn's.
    Compaction,
    /// A sub-agent's turn, opened by its parent's spawn or follow-up.
    Parent,
}

impl TurnSource {
    const ALL: [Self; 6] = [
        Self::Client,
        Self::Inbox,
        Self::Schedule,
        Self::Background,
        Self::Compaction,
        Self::Parent,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Client => "client",
            Self::Inbox => "inbox",
            Self::Schedule => "schedule",
            Self::Background => "background",
            Self::Compaction => "compaction",
            Self::Parent => "parent",
        }
    }
}

impl std::fmt::Display for TurnSource {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.name())
    }
}

impl std::str::FromStr for TurnSource {
    type Err = String;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|source| source.name() == value)
            .ok_or_else(|| {
                crate::text::unknown_name("turn source", value, Self::ALL.map(Self::name))
            })
    }
}

impl TryFrom<String> for TurnSource {
    type Error = String;

    fn try_from(value: String) -> std::result::Result<Self, Self::Error> {
        value.parse()
    }
}

impl From<TurnSource> for String {
    fn from(source: TurnSource) -> Self {
        source.name().to_string()
    }
}

/// How a turn ended, in the three words the terminal events use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(into = "String")]
pub enum TurnStatus {
    Succeeded,
    Failed,
    Canceled,
}

impl TurnStatus {
    const ALL: [Self; 3] = [Self::Succeeded, Self::Failed, Self::Canceled];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Canceled => "canceled",
        }
    }
}

impl std::fmt::Display for TurnStatus {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.name())
    }
}

impl std::str::FromStr for TurnStatus {
    type Err = String;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        Self::ALL
            .iter()
            .copied()
            .find(|status| status.name() == value)
            .ok_or_else(|| {
                crate::text::unknown_name("turn status", value, Self::ALL.map(Self::name))
            })
    }
}

impl From<TurnStatus> for String {
    fn from(status: TurnStatus) -> Self {
        status.name().to_string()
    }
}

/// Why a turn that was canceled stopped: the one vocabulary the row, the `turn.canceled` event
/// and every host share.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum CancelReason {
    /// Somebody asked: `POST /cancel`, a stop on the screen, an ACP `session/cancel`, a Ctrl+C.
    Client,
    /// The host was shutting down.
    ServerShutdown,
    /// The only reader of the turn's own stream fell behind and the turn was stopped for it.
    SseLag,
    /// A sub-agent's turn, stopped with its parent's.
    Parent,
    /// The session's holder let it go while the host was not shutting down, or the request holding
    /// the turn had been gone for the grace, with nobody else listening.
    Abandoned,
}

impl CancelReason {
    const ALL: [Self; 5] = [
        Self::Client,
        Self::ServerShutdown,
        Self::SseLag,
        Self::Parent,
        Self::Abandoned,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Client => "client",
            Self::ServerShutdown => "server_shutdown",
            Self::SseLag => "sse_lag",
            Self::Parent => "parent",
            Self::Abandoned => "abandoned",
        }
    }

    /// Whether the stop is whoever held the session going away rather than anybody asking for the
    /// work to stop: what the turn was opened on then waits for whoever serves the session next,
    /// and the session opens nothing after it.
    pub const fn is_holder_gone(self) -> bool {
        matches!(self, Self::ServerShutdown | Self::Abandoned)
    }
}

impl std::fmt::Display for CancelReason {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.name())
    }
}

impl std::str::FromStr for CancelReason {
    type Err = String;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|reason| reason.name() == value)
            .ok_or_else(|| {
                crate::text::unknown_name("cancel reason", value, Self::ALL.map(Self::name))
            })
    }
}

impl TryFrom<String> for CancelReason {
    type Error = String;

    fn try_from(value: String) -> std::result::Result<Self, Self::Error> {
        value.parse()
    }
}

impl From<CancelReason> for String {
    fn from(reason: CancelReason) -> Self {
        reason.name().to_string()
    }
}

/// How a turn ended, for the row that opened it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnEnding {
    pub status: TurnStatus,
    pub stop_reason: Option<crate::conversation::StopReason>,
    pub error: Option<TurnError>,
    pub reason: Option<CancelReason>,
    /// See [`TurnRecord::profile`].
    pub profile: Option<String>,
    pub usage: TurnUsage,
}

impl TurnRecord {
    /// This record of a turn's opening with `ending`, as its row reads once closed at `ended_at`:
    /// for a door that answers a turn whose row could not be read back, the row being
    /// best-effort.
    pub fn ended(self, ending: &TurnEnding, ended_at: String) -> Self {
        Self {
            ended_at: Some(ended_at),
            status: Some(ending.status),
            stop_reason: ending.stop_reason,
            error: ending.error.clone(),
            reason: ending.reason,
            profile: ending.profile.clone(),
            usage: ending.usage,
            ..self
        }
    }
}

impl TurnEnding {
    /// A turn that ran to its stop reason.
    pub fn succeeded(stop_reason: crate::conversation::StopReason, usage: TurnUsage) -> Self {
        Self {
            status: TurnStatus::Succeeded,
            stop_reason: Some(stop_reason),
            error: None,
            reason: None,
            profile: None,
            usage,
        }
    }

    /// The same ending, served by `profile` when that is not the session's own.
    pub fn served_by(mut self, profile: Option<String>) -> Self {
        self.profile = profile;
        self
    }

    /// A turn that ended on an error, recorded under the one classification the HTTP surface
    /// reports it by, so the row and the terminal event name the failure the same way.
    pub fn failed(error: &MekaError, usage: TurnUsage) -> Self {
        Self {
            status: TurnStatus::Failed,
            stop_reason: None,
            error: Some(TurnError {
                kind: error.kind(),
                failure: crate::error::RecordedFailure::of(error),
            }),
            reason: None,
            profile: None,
            usage,
        }
    }

    /// A turn stopped before it ended, and by what.
    pub fn canceled(usage: TurnUsage, reason: CancelReason) -> Self {
        Self {
            status: TurnStatus::Canceled,
            stop_reason: None,
            error: None,
            reason: Some(reason),
            profile: None,
            usage,
        }
    }
}
