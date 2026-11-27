//! The layer between a host and the agent.
//!
//! What every host shares: the process-wide [`SharedDeps`], agent assembly, the doors that decide
//! whether a session may be driven at all, session resume and repin, and the sweeps a host runs
//! on the way in and out. The hosts themselves are the children: the interactive screen, the
//! one-shot run, and the ACP and HTTP servers.
pub(crate) mod acp;
mod assembly;
#[cfg(feature = "serve")]
pub(crate) mod http;
pub(crate) mod oneshot;
pub(crate) mod scheduler;
mod session;
pub(crate) mod terminal;
pub(crate) mod tui;

use std::sync::Arc;

pub(crate) use assembly::*;
use meka_agent::Agent;
#[allow(
    unused_imports,
    reason = "no host names `AlreadyReported` or `SharedPermission` through this module; step 5.1 \
              removes them with the old path"
)]
use meka_base::{config::ResolvedConfig, error::AlreadyReported, permission::SharedPermission};
#[allow(
    unused_imports,
    reason = "no host names `TokenStore` through this module; step 5.1 removes it with the old path"
)]
use meka_store::{Store, TokenStore};
use meka_tools::{ToolRegistry, session::SessionCells};
pub(crate) use session::*;

/// Render a `--skill <name>` invocation into the block that opens the first turn, `--prompt` as its
/// directive, through [`meka_base::skills::invocation`]. Returns `Ok(None)` when `--skill` is not
/// set so callers can leave the typed prompt untouched.
///
/// The lookup differs from the screen's on purpose. This runs before the agent exists, so it walks
/// the roots itself; the screen reads `agent.skills().current()`, which is the live cache. Both
/// resolve the same name to the same file, but only the screen's sees a skill added mid-session.
/// `store` is Meka's own skills directory, as [`meka_base::skills::load_skill_body`] takes it.
pub(crate) async fn build_skill_invocation(
    skill: Option<&str>,
    prompt: Option<&str>,
    roots: &[std::path::PathBuf],
    store: Option<&std::path::Path>,
) -> anyhow::Result<Option<meka_base::conversation::ContentBlock>> {
    let Some(name) = skill else {
        return Ok(None);
    };
    let skill = meka_base::skills::require_skill(name, roots)
        .map_err(meka_base::error::MekaError::Config)?;
    let body = meka_base::skills::load_skill_body(&skill, store)
        .await
        .map_err(|error| anyhow::anyhow!("failed to load skill '{name}': {error}"))?;
    Ok(Some(meka_base::skills::invocation(
        name,
        prompt.unwrap_or_default().to_string(),
        body,
    )))
}

/// Wait for Windows to end the process through its console, and name what did: Ctrl+Break, the
/// console closing, or the system shutting down, which reaches a process that runs as a service.
/// Windows ends the process itself when its `HandlerRoutine` timeout passes, by default five
/// seconds after a close and twenty after a service's shutdown, so what follows this has that long.
///
/// A logoff is left to the default handler: Windows sends one to every service when any user logs
/// off, and a service does not end with a user's session.
///
/// Never resolves where the listeners cannot be installed, which the log says: resolving would end
/// a process nothing asked to end.
#[cfg(windows)]
pub(crate) async fn wait_for_console_end() -> &'static str {
    use tokio::signal::windows::{ctrl_break, ctrl_close, ctrl_shutdown};
    let (Ok(mut on_break), Ok(mut on_close), Ok(mut on_shutdown)) =
        (ctrl_break(), ctrl_close(), ctrl_shutdown())
    else {
        tracing::warn!("failed to listen for Ctrl+Break, a closing console and a system shutdown");
        return std::future::pending().await;
    };
    tokio::select! {
        _ = on_break.recv() => "Ctrl+Break",
        _ = on_close.recv() => "console close",
        _ = on_shutdown.recv() => "system shutdown",
    }
}

/// Wait for a termination signal: SIGTERM or Ctrl+C on Unix; on Windows Ctrl+C, or what
/// `wait_for_console_end` waits for. The one watch both servers drain on, so the two cannot
/// differ about what ends a process.
pub(crate) async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        let mut term =
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                Ok(stream) => stream,
                Err(error) => {
                    tracing::warn!(
                        "failed to install SIGTERM handler: {error}; relying on Ctrl+C only"
                    );
                    if let Err(error) = tokio::signal::ctrl_c().await {
                        tracing::warn!("failed to listen for Ctrl+C: {error}");
                    }
                    return;
                }
            };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => tracing::info!("SIGINT received, draining"),
            _ = term.recv() => tracing::info!("SIGTERM received, draining"),
        }
    }
    #[cfg(windows)]
    {
        tokio::select! {
            listened = tokio::signal::ctrl_c() => {
                if let Err(error) = listened {
                    tracing::warn!("failed to listen for Ctrl+C: {error}");
                }
                tracing::info!("Ctrl+C received, draining");
            }
            event = wait_for_console_end() => tracing::info!("{event} received, draining"),
        }
    }
}

/// A slash command a host answers itself. The screen offers every one; an editor over ACP is told
/// about the ones with an `editor_help`, as its `available_commands`.
///
/// The execution-side grammar (aliases, argument splitting, `/mcp` and `/skill` subcommands) stays
/// in `parse_slash_command`; this table only models the names that are completed and documented.
pub(crate) struct HostCommand {
    pub(crate) name: &'static str,
    pub(crate) help: &'static str,
    /// Argument syntax shown after the name in help, empty for no-argument commands. A non-empty
    /// hint is the "takes an argument" predicate that drives completion's trailing space.
    pub(crate) arg_hint: &'static str,
    /// What an ACP client is offered it as, or `None` for a command no client is offered. Only
    /// what makes sense with no terminal, the three that print a report, and said as an editor
    /// runs it: there, each takes no argument.
    pub(crate) editor_help: Option<&'static str>,
}

pub(crate) const COMMANDS: &[HostCommand] = &[
    HostCommand {
        name: "help",
        help: "Show this help message",
        arg_hint: "",
        editor_help: None,
    },
    HostCommand {
        name: "exit",
        help: "Leave",
        arg_hint: "",
        editor_help: None,
    },
    HostCommand {
        name: "session",
        help: "Show the current session id",
        arg_hint: "",
        editor_help: None,
    },
    HostCommand {
        name: "title",
        help: "Show or set this session's title",
        arg_hint: "[text]",
        editor_help: None,
    },
    HostCommand {
        name: "permission",
        help: "Pick or set the permission level",
        arg_hint: "[level]",
        editor_help: None,
    },
    HostCommand {
        name: "approvals",
        help: "Pick or set whether calls above the level are submitted for approval",
        arg_hint: "[on|off]",
        editor_help: None,
    },
    HostCommand {
        name: "profile",
        help: "Pick or set the profile this session runs on",
        arg_hint: "[name]",
        editor_help: None,
    },
    HostCommand {
        name: "project",
        help: "Pick, open or close the project this session is on",
        arg_hint: "[open <name>|close]",
        editor_help: None,
    },
    HostCommand {
        name: "resume",
        help: "Pick a session to switch to, or switch to one by id or unique prefix",
        arg_hint: "[session]",
        editor_help: None,
    },
    HostCommand {
        name: "compact",
        help: "Summarize and compact the session, optionally saying what to keep",
        arg_hint: "[instructions]",
        editor_help: None,
    },
    HostCommand {
        name: "rewind",
        help: "Drop the last N turns from the conversation (default 1)",
        arg_hint: "[N]",
        editor_help: None,
    },
    HostCommand {
        name: "export",
        help: "Export the current session as Markdown",
        arg_hint: "",
        editor_help: None,
    },
    HostCommand {
        name: "fork",
        help: "Fork this session and continue in the copy",
        arg_hint: "",
        editor_help: None,
    },
    HostCommand {
        name: "cd",
        help: "Change working directory (bare: back to where Meka started)",
        arg_hint: "[path]",
        editor_help: None,
    },
    HostCommand {
        name: "skill",
        help: "Pick a skill to run, or run one by name with extra context",
        arg_hint: "[name] [extra]",
        editor_help: None,
    },
    HostCommand {
        name: "memory",
        help: "List saved memories, or show one by name",
        arg_hint: "[name]",
        editor_help: None,
    },
    HostCommand {
        name: "schedule",
        help: "List this session's schedules, show one, or cancel one by id",
        arg_hint: "[show|cancel <id>]",
        editor_help: None,
    },
    HostCommand {
        name: "task",
        help: "List background tasks, show one, or cancel one by id or all",
        arg_hint: "[show|cancel <id>]",
        editor_help: None,
    },
    HostCommand {
        name: "mcp",
        help: "Manage MCP servers and prompts",
        arg_hint: "<subcommand>",
        editor_help: Some("List the MCP servers and their connection state"),
    },
    HostCommand {
        name: "status",
        help: "Show the profile, model, context use and cumulative session stats",
        arg_hint: "",
        editor_help: Some("Show the profile, model, context use and cumulative session stats"),
    },
    HostCommand {
        name: "usage",
        help: "Show account rate-limit usage (subscription backends)",
        arg_hint: "",
        editor_help: Some("Show account rate-limit usage (subscription backends)"),
    },
    HostCommand {
        name: "log",
        help: "Show the recent log lines, at every level",
        arg_hint: "",
        editor_help: None,
    },
];

/// The session status every host shows, from the agent's own profile rather than the process
/// default: reading config here reported the default profile's model and backend beside a window
/// and an effort that came from the session's, so `/status` and `/profile` contradicted each
/// other on any resume onto a non-default profile.
#[allow(
    dead_code,
    reason = "no host on the old path calls it; step 5.1 removes it with the old path"
)]
pub(crate) async fn format_status(
    agent: &Agent,
    providers: &meka_provider::ProviderRegistry,
    message_count: usize,
) -> String {
    let snap = agent.session_stats_snapshot();
    let (context_tokens, context_window, compactions) = match agent.session_id() {
        Some(session_id) => {
            let budget = agent.context_budget(session_id).await;
            (budget.used, budget.window, budget.generation)
        }
        // The screen's first turn has no row yet, so nothing could have been compacted.
        None => {
            let (context_tokens, context_window) = agent.context_usage();
            (context_tokens, context_window, 0)
        }
    };
    let effort = agent.resolved_effort();
    let profile = agent.profile();
    let project = agent.project();
    let settings = providers.settings(&profile);
    crate::render::format_session_status(
        &snap,
        &crate::render::ModelStatus {
            model: settings
                .as_ref()
                .ok()
                .and_then(|settings| settings.model.as_deref()),
            profile: Some(profile.as_str()),
            project: project.as_deref(),
            account: settings
                .as_ref()
                .ok()
                .map(|settings| settings.account.as_str()),
            backend: settings.as_ref().ok().map(|settings| settings.backend),
            effort: effort.as_deref(),
            thinking: settings
                .as_ref()
                .map(|settings| settings.thinking)
                .unwrap_or_default(),
        },
        message_count,
        context_tokens,
        context_window,
        compactions,
    )
}

/// How a reader shows a running command's output, which decides what one update carries.
///
/// The two modes are not cosmetic variants of each other. In [`Self::Terminal`] the reader owns a
/// scrollback that Meka appends to, so an update carries only the bytes not yet sent and the whole
/// output is available at the far end: an ACP client rendering agent-owned terminals, or the HTTP
/// feed's `tool_call.output_delta`. In [`Self::Text`] the reader can only replace a block of text,
/// so Meka keeps the running output itself and re-sends a window of it: an ACP client without
/// terminal rendering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LiveOutputMode {
    /// The reader appends what it is sent.
    Terminal,
    /// The reader replaces what it shows with what it is sent.
    Text,
}
/// Whether a tool's output is relayed while it runs. Only `shell_execute` emits
/// [`meka_base::frontend::FrontendEvent::ToolCallOutputDelta`], and it is the one tool whose result
/// can be minutes away; a live view opened for anything else would show nothing. One answer for
/// both hosts, so a second tool that starts streaming is wired up in one place.
pub(crate) fn streams_output(tool_name: &str) -> bool {
    tool_name == "shell_execute"
}
/// Per-tool-call state for relaying a running command's output.
pub(crate) struct LiveOutput {
    pub(crate) mode: LiveOutputMode,
    /// Text still to show. In [`LiveOutputMode::Text`] this is the whole (tail-capped) output,
    /// re-sent every tick. In [`LiveOutputMode::Terminal`] it is only the bytes not yet appended,
    /// and it is drained on each send, because the client keeps the scrollback.
    pub(crate) text: String,
    /// `None` until the first update goes out, so the first chunk is never delayed.
    pub(crate) last_sent: Option<std::time::Instant>,
}
/// Shortest gap between two `tool_call_update`s for the same tool call. A chatty build writes
/// thousands of small chunks a second, and one notification per read syscall would spend more time
/// on the wire than on the build. Coalescing is why both modes need a buffer at all.
pub(crate) const LIVE_OUTPUT_INTERVAL: std::time::Duration = std::time::Duration::from_millis(150);
/// How much of the tail to keep visible while a command runs, in [`LiveOutputMode::Text`] only.
/// That mode re-sends its whole buffer on every tick, so an uncapped buffer would make a chatty
/// command cost quadratic in its own output. The terminal mode appends and needs no cap.
pub(crate) const LIVE_OUTPUT_TAIL_BYTES: usize = 8 * meka_base::text::KIB;
impl LiveOutput {
    pub(crate) fn new(mode: LiveOutputMode) -> Self {
        Self {
            mode,
            text: String::new(),
            last_sent: None,
        }
    }

    /// Append a delta and return what to send now, or `None` while throttled.
    #[allow(
        dead_code,
        reason = "no host on the old path calls it; step 5.1 removes it with the old path"
    )]
    pub(crate) fn push(&mut self, chunk: &str, now: std::time::Instant) -> Option<String> {
        if let Some(last) = self.last_sent
            && now.duration_since(last) < LIVE_OUTPUT_INTERVAL
        {
            self.keep(chunk);
            return None;
        }
        self.last_sent = Some(now);
        self.append(chunk)
    }

    /// Append a delta and return what to send now, unthrottled: for a reader whose deltas arrive
    /// already paced, as the runtime coalesces a command's output per call.
    pub(crate) fn append(&mut self, chunk: &str) -> Option<String> {
        self.keep(chunk);
        match self.mode {
            // Appending: hand over what has accumulated and start empty again, so the same bytes
            // are never sent twice.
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

    /// Whatever is still buffered, for the final flush before a call completes. The throttle can
    /// swallow the last chunk of a command that exits right after printing, and in terminal mode
    /// those bytes exist nowhere else.
    pub(crate) fn take_pending(&mut self) -> Option<String> {
        match self.mode {
            LiveOutputMode::Terminal if !self.text.is_empty() => {
                Some(std::mem::take(&mut self.text))
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests;
