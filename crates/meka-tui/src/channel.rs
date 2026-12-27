//! What reaches the screen: what the session it holds tells and what the holder answers, the pages
//! of history it reads, and what its own work off the screen's task comes back with, all as one
//! stream the screen's loop drains.

use meka_runtime::event::{ApprovalAnswer, PromptId};

use super::held::Posted;

/// What the user decided at an approval prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ApprovalDecision {
    Allow,
    /// Allow this call and every later call to the tool this session.
    AllowAlways,
    Deny,
    /// Deny this call and every later call to the tool this session.
    DenyAlways,
}

impl ApprovalDecision {
    pub(crate) fn allows(self) -> bool {
        matches!(self, Self::Allow | Self::AllowAlways)
    }

    /// The answer the session is given for it.
    pub(crate) fn answer(self) -> ApprovalAnswer {
        match self {
            Self::Allow => ApprovalAnswer::Allow,
            Self::AllowAlways => ApprovalAnswer::AllowForTheSession,
            Self::Deny => ApprovalAnswer::Deny,
            Self::DenyAlways => ApprovalAnswer::DenyForTheSession,
        }
    }
}

/// A tool call waiting on the user's answer.
pub(crate) struct ApprovalRequest {
    pub(crate) tool_name: String,
    /// Every argument the call was made with, shown in full: a prompt that hides the write is not
    /// doing its job.
    pub(crate) input: serde_json::Value,
    /// The sub-agent whose call this is, which the heading names; `None` for the session's own.
    pub(crate) subagent_id: Option<uuid::Uuid>,
    /// The session's prompt the answer goes to.
    pub(crate) prompt: PromptId,
    /// The turn whose work asks; `None` for a background run's.
    pub(crate) turn: Option<uuid::Uuid>,
}

/// One configured MCP server as the picker lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct McpServerRow {
    pub(crate) name: String,
    /// `connected`, `pending`, `disabled`, or `failed: <why>`.
    pub(crate) state: String,
}

/// Which pane a read of history is for: the one of the session the screen holds, or a sub-agent
/// view's, by the number of the view, so a read for a view since closed is dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PaneKey {
    Session,
    Subagent(u64),
}

/// What the screen's loop receives.
pub(crate) enum UiEvent {
    /// What the holder of the session posts: what its reader read, and what the commands the
    /// screen asked of it answered; the screen's own setting changes post their answers this way
    /// too.
    Posted(Posted),
    /// The screen's MCP login asks for a pasted callback, as a form in the composer's place.
    LoginQuestion {
        prompt: meka_base::ports::ElicitationPrompt,
        responder: tokio::sync::oneshot::Sender<meka_base::ports::ElicitationResponse>,
    },
    /// The session refused a change to this level: the level Shift+Tab asked for is asked no
    /// longer, so the next press steps from the level the session holds.
    LevelRefused(meka_base::permission::Permission),
    /// Each MCP server with its state, for the picker a bare `/mcp` opens.
    McpServers(Vec<McpServerRow>),
    /// History read whole for a pane: the session's, as the screen opens it, moves to another or
    /// reads it again, or a sub-agent's, for its view.
    Reloaded {
        pane: PaneKey,
        landed: Box<super::pane::Landed>,
    },
    /// A page of history a pane asked for, above the window or below it.
    HistoryPage {
        pane: PaneKey,
        above: bool,
        page: meka_runtime::history::HistoryPage,
        /// The session's task rows as of the read, for the direction a replayed report says.
        tasks: Vec<meka_base::task::BackgroundTask>,
        /// The pictures of the images the page holds, by the hash they rest under.
        pictures: std::collections::HashMap<String, meka_host::render::tui::Picture>,
        /// The window it was read for; a pane drops a page read for a window it has let go of.
        generation: u64,
    },
    /// An image read for the composer off the screen's thread, under the id its chip holds, or
    /// why it would not read.
    Attached {
        id: u64,
        attached: Result<super::input::Attachment, String>,
    },
    /// A `!command` the screen ran has ended: what it printed and how it ended, or why it could
    /// not be started.
    ShellFinished {
        run: u64,
        output: Result<ShellOutput, String>,
    },
    /// What the watch of the sub-agent a view shows tells, under the number of the view it watches
    /// for; the screen drops what a view since closed is told.
    Subagent {
        view: u64,
        told: super::subagent::Told,
    },
    /// A page of the listing the sessions screen reads, past its first.
    SessionsPage {
        /// The sessions screen it was read for; the screen drops a page for one since closed.
        generation: u64,
        page: meka_base::error::Result<meka_runtime::catalog::SessionPage>,
    },
    /// A session the sessions screen renamed or pinned, as it is after.
    SessionChanged(Box<meka_runtime::event::SessionRecord>),
    /// What removing `ids` from the sessions screen came to.
    SessionsRemoved {
        ids: Vec<uuid::Uuid>,
        removed: meka_base::error::Result<meka_runtime::catalog::Deletions>,
    },
}

/// What a `!command` printed, each stream cut to its tail, and how it ended.
#[derive(Debug)]
pub(crate) struct ShellOutput {
    pub(crate) ended: meka_base::process::Ended,
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: Vec<u8>,
    /// Bytes let go ahead of what was kept, both streams together.
    pub(crate) dropped_bytes: u64,
}

pub(crate) type UiSender = tokio::sync::mpsc::UnboundedSender<UiEvent>;

/// Hand the screen `event`; a screen that has gone is not an error for what sends it, which is
/// about to end with it.
pub(crate) fn send(sender: &UiSender, event: UiEvent) {
    if sender.send(event).is_err() {
        tracing::trace!("the screen has gone");
    }
}
