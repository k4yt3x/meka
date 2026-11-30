//! What two or more hosts share: the `--skill` block a run opens on, the wait for a signal that
//! ends a server, the slash commands, and whether an upstream's own words may reach a caller; where
//! the screen and the one-shot hear Ctrl+C (`terminal`); and beside them the rendering the hosts
//! share (`render`) and where `tracing` output goes (`relay`). The hosts themselves sit above it:
//! the screen in `meka_tui`, `meka acp` in `meka_acp`, `meka serve` in `meka_http`, and the
//! one-shot run in the binary.

// A test panics on failure by design, so the workspace's `[workspace.lints.clippy]` panic lints
// are relaxed for test builds alone.
#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::unreachable,
        clippy::indexing_slicing,
        clippy::match_wildcard_for_single_variants,
        clippy::significant_drop_tightening,
        clippy::redundant_clone,
        clippy::unused_async
    )
)]

pub mod relay;
pub mod render;
pub mod terminal;

/// Render a `--skill <name>` invocation into the block that opens the first turn, `--prompt` as its
/// directive, through [`meka_base::skills::invocation`]. Returns `Ok(None)` when `--skill` is not
/// set so callers can leave the typed prompt untouched.
///
/// The lookup differs from the screen's on purpose. This runs before the agent exists, so it walks
/// the roots itself; the screen asks the runtime's [`meka_runtime::doors::Skills`], whose cache
/// is live. Both resolve the same name to the same file, but only the screen's sees a skill added
/// mid-session.
/// `store` is Meka's own skills directory, as [`meka_base::skills::load_skill_body`] takes it.
pub async fn build_skill_invocation(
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

/// Whether a host may repeat an upstream's own response text to its caller: `[serve]
/// relay_provider_errors`, on unless the operator turned it off.
///
/// One reading of the key for both hosts that answer a caller over a wire. `meka serve` resolves it
/// once into `meka_http::config::ResolvedServeConfig` and `meka acp` asks per
/// failure, so stating the default in each of them is how the two came to be able to disagree about
/// what a deployment configured to withhold actually withholds. The screen and `--oneshot` never
/// consult it: their reader is the operator.
pub fn relay_provider_errors(serve: Option<&meka_base::config::ServeConfig>) -> bool {
    serve
        .and_then(|serve| serve.relay_provider_errors)
        .unwrap_or(true)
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
/// differ about what ends a process. A listener that cannot be installed is logged and waits
/// forever, as the other watches do: resolving would end a process nothing asked to end.
pub async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        let terminate = async {
            let mut stream =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
            stream.recv().await;
            Ok(())
        };
        first_termination(tokio::signal::ctrl_c(), terminate).await;
    }
    #[cfg(windows)]
    {
        tokio::select! {
            () = heard(tokio::signal::ctrl_c(), "Ctrl+C") => {
                tracing::info!("Ctrl+C received, draining");
            }
            event = wait_for_console_end() => tracing::info!("{event} received, draining"),
        }
    }
}

/// The first of `ctrl_c` and `terminate`, each a wait for its signal, to be heard.
#[cfg(unix)]
async fn first_termination(
    ctrl_c: impl std::future::Future<Output = std::io::Result<()>>,
    terminate: impl std::future::Future<Output = std::io::Result<()>>,
) {
    tokio::select! {
        () = heard(ctrl_c, "Ctrl+C") => tracing::info!("SIGINT received, draining"),
        () = heard(terminate, "SIGTERM") => tracing::info!("SIGTERM received, draining"),
    }
}

/// Resolve once `listening`, a wait for the signal `what` names, hears it; never when it fails,
/// which the log says.
async fn heard(listening: impl std::future::Future<Output = std::io::Result<()>>, what: &str) {
    if let Err(error) = listening.await {
        tracing::warn!("failed to listen for {what}: {error}");
        std::future::pending::<()>().await;
    }
}

/// A slash command a host answers itself. The screen offers every one; an editor over ACP is told
/// about the ones with an `editor_help`, as its `available_commands`.
///
/// The words after `/task`, `/schedule`, `/compact` and `/rewind` are read by [`CommandWords`],
/// which both hosts share; the rest of the screen's grammar (aliases, argument splitting, `/mcp`
/// and `/skill` subcommands) stays in `parse_slash_command`. This table only models the names that
/// are completed and documented.
pub struct HostCommand {
    pub name: &'static str,
    pub help: &'static str,
    /// Argument syntax shown after the name in help, empty for no-argument commands. A non-empty
    /// hint is the "takes an argument" predicate that drives completion's trailing space.
    pub arg_hint: &'static str,
    /// What an ACP client is offered it as, or `None` for a command no client is offered. Only
    /// what makes sense with no terminal, the three that print a report, the two over what the
    /// session left running and the three edits of the session, said as an editor runs it: there,
    /// a command takes the words [`CommandWords`] reads for it, and any other takes none.
    pub editor_help: Option<&'static str>,
}

pub const COMMANDS: &[HostCommand] = &[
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
        name: "pin",
        help: "Pick or set whether this session is pinned",
        arg_hint: "[on|off]",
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
        name: "remove",
        help: "Remove a stored session",
        arg_hint: "<session>",
        editor_help: None,
    },
    HostCommand {
        name: "compact",
        help: "Summarize and compact the session, optionally saying what to keep",
        arg_hint: "[instructions]",
        editor_help: Some("Summarize and compact the session, optionally saying what to keep"),
    },
    HostCommand {
        name: "rewind",
        help: "Drop the last N turns from the conversation (default 1)",
        arg_hint: "[N]",
        editor_help: Some("Drop the last N turns from the conversation"),
    },
    HostCommand {
        name: "export",
        help: "Export the current session as Markdown",
        arg_hint: "",
        editor_help: Some("Export the session as Markdown to its directory"),
    },
    HostCommand {
        name: "import",
        help: "Import a session from a JSON export",
        arg_hint: "<file>",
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
        editor_help: Some("List, show or cancel this session's schedules"),
    },
    HostCommand {
        name: "task",
        help: "List background tasks, show one, or cancel one by id or all",
        arg_hint: "[show|cancel <id>]",
        editor_help: Some("List, show or cancel this session's background tasks"),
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

/// What the words after a command ask, for the commands whose words both hosts read alike.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandWords {
    /// `/task`'s.
    Task(TaskWords),
    /// `/schedule`'s.
    Schedule(ScheduleWords),
    /// `/compact`'s: every word is what the summary is to keep in mind, none when bare.
    Compact(Option<String>),
    /// `/rewind`'s.
    Rewind(RewindWords),
}

impl CommandWords {
    /// The words after `/name` as one of that command's shapes: `None` for a command whose words
    /// are not read here, and `Some(None)` for words that are no shape of it.
    pub fn read(name: &str, words: &str) -> Option<Option<Self>> {
        Some(match name {
            "task" => TaskWords::read(words).map(Self::Task),
            "schedule" => ScheduleWords::read(words).map(Self::Schedule),
            "compact" => Some(Self::Compact(
                Some(words.trim())
                    .filter(|words| !words.is_empty())
                    .map(str::to_string),
            )),
            "rewind" => RewindWords::read(words).map(Self::Rewind),
            _ => return None,
        })
    }

    /// Whether the words after `/name` are read here: what an editor is told takes words.
    pub fn is_read_for(name: &str) -> bool {
        Self::read(name, "").is_some()
    }
}

/// What the words after `/task` ask, when they are one of its shapes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskWords {
    /// None: the session's tasks.
    List,
    /// `show <id>`: one task in full.
    Show(String),
    /// `cancel <id>`, or `cancel all` and `cancel --all` as `None`: every running task.
    Cancel(Option<String>),
}

impl TaskWords {
    /// The words after `/task` as one of its shapes, or `None` for words that are none.
    pub fn read(words: &str) -> Option<Self> {
        match Shape::of(words) {
            Shape::Bare => Some(Self::List),
            Shape::Verb("show", id) => Some(Self::Show(id.to_string())),
            Shape::Verb("cancel", "all" | "--all") => Some(Self::Cancel(None)),
            Shape::Verb("cancel", id) => Some(Self::Cancel(Some(id.to_string()))),
            Shape::Word(_) | Shape::Verb(..) | Shape::Other => None,
        }
    }
}

/// What the words after `/schedule` ask, when they are one of its shapes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScheduleWords {
    /// None: the session's schedules.
    List,
    /// `show <id>`: one schedule in full.
    Show(String),
    /// `cancel <id>`.
    Cancel(String),
}

impl ScheduleWords {
    /// The words after `/schedule` as one of its shapes, or `None` for words that are none.
    pub fn read(words: &str) -> Option<Self> {
        match Shape::of(words) {
            Shape::Bare => Some(Self::List),
            Shape::Verb("show", id) => Some(Self::Show(id.to_string())),
            Shape::Verb("cancel", id) => Some(Self::Cancel(id.to_string())),
            Shape::Word(_) | Shape::Verb(..) | Shape::Other => None,
        }
    }
}

/// What the words after `/rewind` ask, when they are one of its shapes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RewindWords {
    /// None: the last turn.
    Bare,
    /// One word that is a count, 0 among them, which takes nothing back.
    Count(usize),
    /// One word that is no count.
    NotACount(String),
}

impl RewindWords {
    /// The words after `/rewind` as one of its shapes, or `None` for two words or more.
    pub fn read(words: &str) -> Option<Self> {
        match Shape::of(words) {
            Shape::Bare => Some(Self::Bare),
            Shape::Word(word) => Some(match word.parse::<usize>() {
                Ok(turns) => Self::Count(turns),
                Err(_) => Self::NotACount(word.to_string()),
            }),
            Shape::Verb(..) | Shape::Other => None,
        }
    }
}

/// What a rewind says it did.
pub fn rewound_note(turns: usize) -> String {
    format!("Rewound {turns} turn{}", if turns == 1 { "" } else { "s" })
}

/// The refusal of `/rewind` followed by one word, `word`, that is no count.
pub fn rewind_not_a_count(word: &str) -> String {
    format!("/rewind takes a turn count of 1 or more, not '{word}'")
}

/// The refusal of `/rewind 0`.
pub fn rewind_of_nothing() -> &'static str {
    "Nothing to rewind: /rewind takes a turn count of 1 or more"
}

/// The refusal of a rewind of `turns` turns that the conversation does not hold.
pub fn rewind_past_the_turns(turns: usize) -> String {
    format!("Nothing to rewind: the conversation has fewer than {turns} turn(s)")
}

/// The refusal of an export of a session with no row yet.
pub fn no_session_to_export() -> &'static str {
    "No active session to export"
}

/// What an export says it did: the file it wrote, `path`, in full.
pub fn exported_note(path: &std::path::Path) -> String {
    format!("Exported session to {}", path.display())
}

/// Words as a command's shapes are made of whole words: none, one, or a verb and exactly one more.
enum Shape<'a> {
    Bare,
    Word(&'a str),
    Verb(&'a str, &'a str),
    Other,
}

impl<'a> Shape<'a> {
    fn of(words: &'a str) -> Self {
        let mut each = words.split_whitespace();
        match (each.next(), each.next(), each.next()) {
            (None, ..) => Self::Bare,
            (Some(word), None, _) => Self::Word(word),
            (Some(verb), Some(word), None) => Self::Verb(verb, word),
            _ => Self::Other,
        }
    }
}

#[cfg(test)]
mod tests;
