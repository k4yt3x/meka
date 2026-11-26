//! What a background task is: its record and how it ended. The store's `background_tasks` table
//! keeps them; `background` holds the handles of the ones running.

use chrono::{DateTime, Utc};
use uuid::Uuid;

/// How a task ended, or that it hasn't.
///
/// The four terminal states deliver identically and differ only in their rendered header. Keeping
/// them distinct is what lets the agent tell "your build failed" from "your build never ran".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskStatus {
    Running,
    Completed,
    /// The tool returned an error, or panicked.
    Failed,
    /// Stopped on request, via `task_cancel` or a second Ctrl+C.
    Canceled,
    /// The process holding it went away. Reconstructed by the session-load sweep, never written by
    /// the task itself, which by definition is not around to write it.
    Interrupted,
}
impl TaskStatus {
    /// Every status, in lifecycle order.
    pub const ALL: [TaskStatus; 5] = [
        Self::Running,
        Self::Completed,
        Self::Failed,
        Self::Canceled,
        Self::Interrupted,
    ];

    /// Whether a finished task should wake a host, or wait for the next turn to carry it.
    ///
    /// Every terminal outcome is delivered; this decides only whether delivering it is worth a turn
    /// nobody asked for. A cancellation is always somebody's deliberate act (`/task cancel`, the
    /// `task_cancel` tool, a second Ctrl+C, `POST .../cancel`), so the one party who would learn
    /// something from the turn already knows, and a command whose whole purpose is to stop work
    /// would be starting some. The outcome still reaches the model, on the next turn there is.
    ///
    /// The others are nobody's decision: a build finished, a tool failed, or a host died holding
    /// the task. The agent asked to be told about the first two and cannot infer the third, and
    /// there may be no human about to type.
    pub fn wakes_a_host(self) -> bool {
        !matches!(self, Self::Canceled)
    }

    /// The one spelling of this status: the `status` column, the HTTP view and `task_list`.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Canceled => "canceled",
            Self::Interrupted => "interrupted",
        }
    }

    /// The names, joined for a refusal that lists what would have been accepted.
    pub(crate) fn supported() -> String {
        Self::ALL
            .iter()
            .map(|status| status.name())
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Whether the task has ended, whichever way.
    pub fn is_terminal(self) -> bool {
        !matches!(self, Self::Running)
    }

    /// The header word the delivered turn leads with.
    pub fn headline(self) -> &'static str {
        match self {
            Self::Running => "is still running",
            Self::Completed => "finished",
            Self::Failed => "failed",
            Self::Canceled => "was canceled",
            Self::Interrupted => "was interrupted",
        }
    }
}
impl std::fmt::Display for TaskStatus {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.name())
    }
}
impl std::str::FromStr for TaskStatus {
    type Err = String;

    /// Refuses with the names that would have been accepted; the store's row decoder turns the
    /// refusal into a skipped row rather than a hard error, matching how the session store treats a
    /// forward-compatible event it can't read.
    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        Self::ALL
            .iter()
            .copied()
            .find(|status| status.name() == value)
            .ok_or_else(|| {
                format!(
                    "'{value}' is not a task status. Supported: {}",
                    Self::supported()
                )
            })
    }
}
/// A persisted background task.
#[derive(Debug, Clone)]
pub struct BackgroundTask {
    pub id: String,
    pub session_id: Uuid,
    /// The tool that was backgrounded, e.g. `shell_execute`.
    pub tool: String,
    /// Human-readable summary of what was started, from
    /// `meka_tools::resolve_primary_param`. Carried so `task_list` and the delivered turn can
    /// name the work without re-deriving it from arguments that are no longer around.
    pub label: String,
    pub status: TaskStatus,
    /// The tool's own output, for a terminal task. Truncated to
    /// `meka_tools::background::OUTCOME_INLINE_BYTES` when it is also spilled to the scratchpad.
    pub outcome: Option<String>,
    /// Scratchpad entry holding the full output, when it was too large to carry inline.
    pub scratchpad_entry: Option<String>,
    pub started_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
    /// When subscribers were told, which is the poller's job and happens whether or not a session
    /// is ever live again. Separate from `delivered_at` because the two stopped coinciding once an
    /// outcome could wait for a turn instead of causing one.
    pub announced_at: Option<DateTime<Utc>>,
    pub delivered_at: Option<DateTime<Utc>>,
    /// The sub-agent a backgrounded `agent_spawn` or `agent_followup` drives, linked once its
    /// start step has made or found it.
    pub subagent_id: Option<Uuid>,
}

/// A cancel of a task, answered.
#[derive(Debug, Clone)]
pub enum Canceled {
    /// Recorded canceled, and its run, which runs here, told to stop: it reports once it has.
    Stopping(BackgroundTask),
    /// Recorded canceled, with nothing here to tell: its session is not resident here, or runs
    /// nothing by that id.
    Recorded(BackgroundTask),
    /// It had finished, as its record says.
    Finished(BackgroundTask),
}

impl BackgroundTask {
    /// Short id for display, matching the width `task_cancel` accepts. Same convention as
    /// [`crate::schedule::Schedule::short_id`].
    pub fn short_id(&self) -> &str {
        self.id.get(..crate::text::ID_PREFIX).unwrap_or(&self.id)
    }

    /// How long the task ran, or has been running at `now`.
    pub fn elapsed(&self, now: DateTime<Utc>) -> chrono::Duration {
        self.finished_at.unwrap_or(now) - self.started_at
    }
}
