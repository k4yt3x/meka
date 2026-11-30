//! The slash commands: parsed on the screen, answered by whichever side holds what they need.
//!
//! The commands that open a turn or act on the session as a whole are asked of the holder of the
//! session, which answers them off the screen's task, the runtime refusing what waits for the
//! session to be idle. The rest the screen answers itself, its listings and the cancels included.
//! What a command has to show goes to a panel; what it did is one row on the transcript.
//!
//! **One owner, checked by the compiler.** [`SlashCommand::answered_by`] is exhaustive, so a new
//! variant fails to compile until it has said which side owns it.

use std::{num::NonZeroUsize, path::PathBuf, sync::Arc};

use meka_base::error::MekaError;
use meka_host::{RewindWords, ScheduleWords, TaskWords};
use meka_runtime::{
    edits::{Compact, RewindTo},
    handle::{SessionHandle, SettingChange, TurnInput},
    login::{LoginEnd, LoginSubject},
    process::Runtime,
};

use super::{
    channel::{McpServerRow, UiEvent, UiSender},
    held::{Posted, refusal},
    model::Item,
};

/// What a command the holder answers is asked with: the process, the session held, where the
/// screen's own events go, and what a `/cd` resolves against.
pub(crate) struct Asking {
    pub(crate) runtime: Runtime,
    pub(crate) session: SessionHandle,
    pub(crate) sender: UiSender,
    /// Where the shell was, which a bare `/cd` returns to.
    pub(crate) launch_cwd: PathBuf,
    /// The session's working directory, which a relative `/cd` resolves against.
    pub(crate) directory: PathBuf,
}

/// A note on the transcript.
fn note(text: impl Into<String>) -> Posted {
    Posted::Item(Box::new(Item::note(text)))
}

/// What a refusal of `command` says, as the screen says it; nothing for one it says nothing of.
fn refused(error: &MekaError, command: &str) -> Vec<Posted> {
    refusal(error, command)
        .map(Posted::Reply)
        .into_iter()
        .collect()
}

/// Answer one command the holder awaits off the screen's task, with what it posts: what it did, or
/// why it did not. Exhaustive over the commands [`SlashCommand::answered_by`] gives the holder but
/// the change of session and the invocations, which the holder runs itself.
pub(crate) async fn answer(command: SlashCommand, asking: Asking) -> Vec<Posted> {
    let Asking {
        runtime,
        session,
        sender,
        launch_cwd,
        directory,
    } = asking;
    match command {
        SlashCommand::Compact(instructions) => {
            let compacted = session
                .compact(Compact {
                    instructions: instructions
                        .as_deref()
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(str::to_string),
                    ..Compact::default()
                })
                .await;
            match compacted {
                // The row is the compaction's own, drawn from the event every compaction emits.
                Ok(_) => Vec::new(),
                // An interrupt is the user's own act, marked rather than reported as an error.
                Err(MekaError::Interrupted) => vec![Posted::Item(Box::new(Item::interrupted()))],
                Err(
                    error @ (MekaError::Leaving
                    | MekaError::TurnInFlight { .. }
                    | MekaError::SessionNotStored),
                ) => refused(&error, "/compact"),
                Err(error) => vec![Posted::Item(Box::new(Item::Error(error.to_string())))],
            }
        }
        SlashCommand::RewindInvalid(argument) => {
            vec![Posted::Reply(meka_host::rewind_not_a_count(&argument))]
        }
        SlashCommand::Rewind(turns) => {
            let turns = turns.unwrap_or(1);
            let Some(count) = NonZeroUsize::new(turns) else {
                return vec![Posted::Reply(meka_host::rewind_of_nothing().to_string())];
            };
            match session.rewind(RewindTo::Turns(count), None).await {
                // The rewind's row says so, and the screen reads history again behind it.
                Ok(_) => Vec::new(),
                Err(MekaError::TooFewTurns { .. } | MekaError::SessionNotStored) => {
                    vec![Posted::Reply(meka_host::rewind_past_the_turns(turns))]
                }
                Err(error) => refused(&error, "/rewind"),
            }
        }
        SlashCommand::Export => {
            let Some(id) = session.id() else {
                return vec![Posted::Reply(meka_host::no_session_to_export().to_string())];
            };
            // Read by the session's own command, which refuses while anything is in flight: a
            // copy taken mid-turn ends on a prompt nothing answered.
            let transcript = match runtime.catalog().transcript(id).await {
                Ok(transcript) => transcript,
                Err(error) => return refused(&error, "/export"),
            };
            match meka_host::render::export::write_session_export(
                id,
                None,
                meka_host::render::export::SessionExportFormat::Markdown,
                &meka_host::render::export::transcript_markdown(id, &transcript),
            ) {
                // Shown absolute: `/cd` moves the session's directory while the export lands in
                // the process's, so a bare filename would point at the wrong one.
                Ok(Some(path)) => {
                    let shown = std::env::current_dir()
                        .map(|dir| dir.join(&path))
                        .unwrap_or(path);
                    vec![note(meka_host::exported_note(&shown))]
                }
                Ok(None) => Vec::new(),
                Err(error) => vec![Posted::Reply(error.to_string())],
            }
        }
        SlashCommand::Import(None) => vec![Posted::Reply("/import takes a file".to_string())],
        SlashCommand::Import(Some(file)) => {
            let path = match super::input::resolve_typed_path(&directory, &file) {
                Ok(path) => path,
                Err(message) => return vec![Posted::Reply(message)],
            };
            let raw = match meka_host::render::export::read_archive(&path) {
                Ok(raw) => raw,
                Err(error) => return vec![Posted::Reply(error.to_string())],
            };
            let archive = match meka_runtime::catalog::parse_session_export(raw.as_bytes()) {
                Ok(archive) => archive,
                Err(error) => return refused(&error, "/import"),
            };
            match runtime
                .catalog()
                .import(archive, meka_runtime::catalog::ImportBinding::default())
                .await
            {
                Ok(imported) => vec![note(meka_host::render::export::imported_sentence(
                    &imported, "/resume",
                ))],
                Err(error) => refused(&error, "/import"),
            }
        }
        SlashCommand::Remove(None) => {
            vec![Posted::Reply("/remove takes a session".to_string())]
        }
        SlashCommand::Remove(Some(prefix)) => {
            // Resolved and refused as `/resume <session>` is.
            let id = match runtime.resolve(&prefix).await {
                Ok(id) => id,
                Err(error) => return refused(&error, "/remove"),
            };
            // The screen's rule, not the catalog's: another host deletes a session it has open,
            // while this one would delete the conversation it shows.
            if session.id() == Some(id) {
                return vec![Posted::Reply(
                    "Cannot remove the active session".to_string(),
                )];
            }
            match runtime.catalog().delete(id).await {
                Ok(()) => vec![note(format!("Removed session {id}"))],
                Err(error) => refused(&error, "/remove"),
            }
        }
        SlashCommand::Cd(argument) => {
            let moved = match super::input::handle_cd(
                &directory,
                &launch_cwd,
                argument.as_deref().unwrap_or(""),
            ) {
                Ok(moved) => moved,
                Err(message) => return vec![Posted::Reply(message)],
            };
            match session.set(SettingChange::Directory(moved.clone())).await {
                Ok(_) => vec![note(format!(
                    "Working directory set to: {}",
                    super::input::shorten_path_with_tilde(&moved)
                ))],
                Err(error) => refused(&error, "/cd"),
            }
        }
        SlashCommand::Profile(Some(name)) => {
            match session.set(SettingChange::Profile(name.clone())).await {
                Ok(_) => vec![note(format!("Profile set to: {name}"))],
                Err(error) => refused(&error, "/profile"),
            }
        }
        SlashCommand::Project(ProjectVerb::Open(name)) => {
            match session
                .set(SettingChange::Project(Some(name.clone())))
                .await
            {
                Ok(record) => vec![note(format!(
                    "Project set to: {}",
                    record.settings.project.unwrap_or(name)
                ))],
                Err(error) => refused(&error, "/project"),
            }
        }
        SlashCommand::Project(ProjectVerb::Close) => {
            match session.set(SettingChange::Project(None)).await {
                Ok(_) => vec![note("Project set to: none")],
                Err(error) => refused(&error, "/project"),
            }
        }
        SlashCommand::Project(ProjectVerb::Unknown(_)) => {
            vec![Posted::Reply(
                "Usage: /project [open <name>|close]".to_string(),
            )]
        }
        SlashCommand::Status => status(&runtime, &session).await,
        SlashCommand::Usage => {
            let profile = session
                .live()
                .settings
                .map(|settings| settings.profile)
                .unwrap_or_default();
            let account = match runtime.installation().profile_settings(&profile) {
                Ok(settings) => settings.account,
                Err(error) => return vec![Posted::Reply(error.to_string())],
            };
            match runtime.accounts().usage(&account).await {
                Ok(Some(usage)) => vec![Posted::Show(meka_host::render::format_account_usage(
                    &usage,
                ))],
                Ok(None) => vec![Posted::Reply(
                    "Account usage is not available for this backend".to_string(),
                )],
                Err(error) => vec![Posted::Reply(error.to_string())],
            }
        }
        // A picker rather than a table: each server with its state, and the pick offers the
        // three verbs below for it.
        SlashCommand::McpList => {
            let servers = runtime.mcp().servers().await;
            if servers.is_empty() {
                return vec![Posted::Reply("No MCP servers".to_string())];
            }
            let rows = servers
                .into_iter()
                .map(|server| McpServerRow {
                    state: match server.state {
                        Some(meka_runtime::doors::ServerState::Failed {
                            needs: Some(need),
                            ..
                        }) => {
                            format!("failed: {}", screen_sentence(&need.refusal(&server.name)))
                        }
                        Some(meka_runtime::doors::ServerState::Failed { error, .. }) => format!(
                            "failed: {}",
                            meka_base::text::sanitize_to_line(&error, usize::MAX)
                        ),
                        Some(state @ meka_runtime::doors::ServerState::Connected { .. }) => {
                            match server.protocol_version {
                                Some(version) => format!("{}, MCP {version}", state.label()),
                                None => state.label().to_string(),
                            }
                        }
                        Some(state) => state.label().to_string(),
                        None => "(unknown)".to_string(),
                    },
                    name: server.name,
                })
                .collect();
            super::channel::send(&sender, UiEvent::McpServers(rows));
            Vec::new()
        }
        // The CLI says these at `info!` and prints nothing; here silence would be
        // indistinguishable from the command never having run.
        SlashCommand::McpReconnect { server } => match runtime.mcp().reconnect(&server).await {
            Ok(meka_runtime::doors::ServerState::Connected { .. }) => {
                vec![note(format!("Connected to '{server}'"))]
            }
            Ok(state) => vec![Posted::Reply(format!(
                "MCP server '{server}' {}",
                state
                    .unavailable_reason()
                    .unwrap_or_else(|| "is unavailable".to_string())
            ))],
            Err(MekaError::McpReconnectFailed { cause, .. })
                if matches!(*cause, MekaError::McpLoginRequired { .. }) =>
            {
                vec![Posted::Reply(screen_sentence(&cause))]
            }
            Err(error) => refused(&error, "/mcp"),
        },
        SlashCommand::McpLogin { server } => {
            let prompt = Arc::new(ScreenLogin::new(sender, server.clone()));
            let logins = runtime.logins();
            let login = match logins
                .begin(LoginSubject::Server(server.clone()), prompt)
                .await
            {
                Ok(login) => login,
                Err(error) => return refused(&error, "/mcp"),
            };
            match logins.ended(login).await {
                Ok(ended) => login_ended(&server, ended),
                Err(error) => refused(&error, "/mcp"),
            }
        }
        SlashCommand::McpLogout { server } => {
            // Served after, so the server restarts without the credentials it held.
            match runtime
                .apply(meka_runtime::apply::InstallationEdit::LogoutServer {
                    name: server.clone(),
                })
                .await
            {
                Ok(_) => vec![note(format!("Cleared credentials for '{server}'"))],
                Err(error) => refused(&error, "/mcp"),
            }
        }
        SlashCommand::McpMissingServer { verb } => {
            vec![Posted::Reply(format!("/mcp {verb} takes a server name"))]
        }
        SlashCommand::McpUnknownVerb { verb } => vec![Posted::Reply(format!(
            "'{verb}' is not an `/mcp` verb: `/mcp` takes {} or <server>:<prompt>",
            super::input::MCP_SUBCOMMANDS.join(", ")
        ))],
        // The holder runs these itself; the screen hands them to it rather than here.
        SlashCommand::Resume(Some(_))
        | SlashCommand::Fork
        | SlashCommand::McpPrompt { .. }
        | SlashCommand::SkillInvoke { .. } => Vec::new(),
        // The screen answers these itself, listed rather than swept into a wildcard, so adding a
        // variant fails here until someone has decided which side owns it.
        SlashCommand::Exit
        | SlashCommand::Help
        | SlashCommand::Title(_)
        | SlashCommand::Pin(_)
        | SlashCommand::Permission(_)
        | SlashCommand::Approvals(_)
        | SlashCommand::Profile(None)
        | SlashCommand::Project(ProjectVerb::Picker)
        | SlashCommand::Resume(None)
        | SlashCommand::Session
        | SlashCommand::SkillList
        | SlashCommand::Log
        | SlashCommand::MemoryList
        | SlashCommand::MemoryShow { .. }
        | SlashCommand::ScheduleList
        | SlashCommand::ScheduleShow { .. }
        | SlashCommand::ScheduleCancel { .. }
        | SlashCommand::TaskList
        | SlashCommand::TaskShow { .. }
        | SlashCommand::TaskCancel { .. } => {
            debug_assert!(
                false,
                "`answered_by` says the screen answers this, so it should not have been asked"
            );
            Vec::new()
        }
    }
}

/// `/status`: the session's spend, its profile as it is served, and its context.
async fn status(runtime: &Runtime, session: &SessionHandle) -> Vec<Posted> {
    let status = match session.status().await {
        Ok(status) => status,
        Err(error) => return refused(&error, "/status"),
    };
    let settings = &status.record.settings;
    let (messages, tokens, window, compactions) = match status.record.id() {
        Some(id) => match runtime.catalog().context(id).await {
            Ok(context) => (
                context.messages.len(),
                context.gauge.used.unwrap_or(0),
                context.gauge.window.unwrap_or(0),
                context.generation,
            ),
            Err(error) => return refused(&error, "/status"),
        },
        // A first turn has written no row yet, so nothing could have been compacted.
        None => {
            let gauge = session.live().gauge;
            (0, gauge.used.unwrap_or(0), gauge.window.unwrap_or(0), 0)
        }
    };
    let served = runtime
        .installation()
        .profile_settings(&settings.profile)
        .ok();
    vec![Posted::Show(meka_host::render::format_session_status(
        &status.spend,
        &meka_host::render::ModelStatus {
            model: served.as_ref().and_then(|served| served.model.as_deref()),
            profile: Some(settings.profile.as_str()),
            project: settings.project.as_deref(),
            account: served.as_ref().map(|served| served.account.as_str()),
            backend: served.as_ref().map(|served| served.backend),
            effort: status.effort.as_deref(),
            thinking: served
                .as_ref()
                .map(|served| served.thinking)
                .unwrap_or_default(),
        },
        messages,
        tokens,
        window,
        compactions,
    ))]
}

/// What the screen says of how a login of `server`'s ended: a newer login of the server speaks for
/// itself, and one cut by leaving goes with the screen.
pub(super) fn login_ended(server: &str, ended: LoginEnd) -> Vec<Posted> {
    let said = match ended {
        LoginEnd::Committed => return vec![note(format!("Authorized '{server}'"))],
        LoginEnd::Failed(error) => error.to_string(),
        LoginEnd::Lapsed => format!(
            "Login to '{server}' was not completed in time; run `/mcp login {server}` again"
        ),
        LoginEnd::NoAddress => {
            format!("Login to '{server}' did not start: no address to open within a minute")
        }
        LoginEnd::SubjectRemoved => {
            format!("Login to '{server}' ended: the server is no longer configured")
        }
        LoginEnd::Replaced | LoginEnd::ShutDown => return Vec::new(),
    };
    vec![Posted::Reply(said)]
}

/// The invocation `/skill <name> [extra]` opens a turn on, read for the holder's
/// [`super::held::Held::invoke`]: the skill's body, with the words typed after the name ahead of
/// it and the images attached to the line, or why there is none.
pub(crate) async fn render_skill(
    runtime: Runtime,
    name: String,
    extra: String,
    images: Vec<meka_base::image::ImageSource>,
) -> std::result::Result<TurnInput, Option<String>> {
    let skills = runtime.skills();
    let installed = skills.list().await;
    if installed.find(&name).is_none() {
        return Err(Some(match installed.skip_reason(&name) {
            // A file that is there and unreadable is not a missing skill.
            Some(_) => installed.unavailable(&name),
            None => meka_base::text::unknown_name(
                "skill",
                &name,
                installed.skills.iter().map(|skill| skill.name.as_str()),
            ),
        }));
    }
    let body = skills
        .body(&name)
        .await
        .map_err(|error| Some(format!("Failed to load skill '{name}': {error}")))?;
    // The body is the model's to read; the screen says what the person did when the message is
    // appended, as a replay does.
    let invocation = meka_base::skills::invocation(&name, extra, body);
    TurnInput::sent(vec![invocation], images).map_err(|_| Some("Nothing to send".to_string()))
}

/// The invocation `/mcp <server>:<prompt> [arguments]` opens a turn on: the server's prompt as its
/// door renders it, with the images attached to the line, or why there is none.
pub(crate) async fn render_mcp_prompt(
    runtime: Runtime,
    server: String,
    prompt: String,
    arguments: Vec<String>,
    images: Vec<meka_base::image::ImageSource>,
) -> std::result::Result<TurnInput, Option<String>> {
    let invocation = match runtime.mcp().prompt(&server, &prompt, &arguments).await {
        Ok(invocation) => invocation,
        Err(MekaError::EmptyPrompt) => {
            return Err(Some(format!(
                "'{server}:{prompt}' rendered an empty prompt"
            )));
        }
        Err(error) => return Err(refusal(&error, "/mcp")),
    };
    TurnInput::sent(vec![invocation], images).map_err(|_| Some("Nothing to send".to_string()))
}

/// The screen's side of an interactive MCP login. The terminal is the screen's, so the URL cannot
/// go to stderr and a pasted callback cannot be read from stdin: both are one question in the
/// composer's place, the URL in its message and the paste as its one field, and Esc on it ends
/// the login.
struct ScreenLogin {
    sender: UiSender,
    server: String,
    url: std::sync::Mutex<Option<String>>,
    seconds: std::sync::atomic::AtomicU64,
}

impl ScreenLogin {
    fn new(sender: UiSender, server: String) -> Self {
        Self {
            sender,
            server,
            url: std::sync::Mutex::new(None),
            seconds: std::sync::atomic::AtomicU64::new(0),
        }
    }
}

#[async_trait::async_trait]
impl meka_base::oauth::LoginPrompt for ScreenLogin {
    fn authorize_at(&self, url: &str) {
        *meka_base::sync::lock(&self.url) = Some(url.to_string());
    }

    fn awaiting(&self, completion: meka_base::oauth::Completion) {
        self.seconds.store(
            completion.listener_seconds.unwrap_or(0),
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    fn accepts_paste(&self) -> bool {
        true
    }

    async fn read_pasted_line(&self) -> std::result::Result<Option<String>, String> {
        let url = meka_base::sync::lock(&self.url).clone().unwrap_or_default();
        let seconds = self.seconds.load(std::sync::atomic::Ordering::Relaxed);
        let (responder, receiver) = tokio::sync::oneshot::channel();
        super::channel::send(&self.sender, UiEvent::LoginQuestion {
            prompt: meka_base::ports::ElicitationPrompt {
                server_name: self.server.clone(),
                kind: meka_base::ports::ElicitationKind::Form {
                    schema: serde_json::json!({
                        "properties": {
                            "callback_url": {
                                "type": "string",
                                "description": "paste the callback URL from the browser's \
                                                address bar if the browser cannot reach Meka, \
                                                or leave empty to keep waiting"
                            }
                        }
                    }),
                },
                message: format!(
                    "To authorize, open this URL in your browser: {url} (waiting up to \
                     {seconds}s for the callback)"
                ),
                deadline: tokio::time::Instant::now() + std::time::Duration::from_secs(seconds),
                subagent_id: None,
            },
            responder,
        });
        match receiver.await {
            Ok(meka_base::ports::ElicitationResponse::Accept { content }) => Ok(content
                .as_ref()
                .and_then(|content| content.get("callback_url"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)),
            Ok(
                meka_base::ports::ElicitationResponse::Decline
                | meka_base::ports::ElicitationResponse::Cancel,
            ) => Err("the login was declined".to_string()),
            // The screen is gone; the listener alone may still be answered.
            Err(_) => Ok(None),
        }
    }

    fn paste_refused(&self, reason: &str) {
        // The question is asked again by the next read; the reason reaches the screen's log.
        tracing::warn!("{reason}");
    }
}

/// What `/project` was asked to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ProjectVerb {
    /// Bare `/project`: the picker over the projects the store has.
    Picker,
    Open(String),
    Close,
    /// Anything else after `/project`, answered with the usage line.
    Unknown(String),
}

/// One line typed after `/`, parsed; which side answers it is [`Self::answered_by`]'s to say.
pub(crate) enum SlashCommand {
    Exit,
    Help,
    Session,
    /// `/title [text]`: show this session's title, or set it.
    Title(Option<String>),
    /// `/pin [on|off]`: pick whether this session is pinned, or set it.
    Pin(Option<String>),
    Permission(Option<String>),
    /// `/approvals [on|off]`: show or set whether calls above the level are submitted for
    /// approval.
    Approvals(Option<String>),
    /// `/profile [name]`: show which profile this session runs on, or move it to another.
    Profile(Option<String>),
    /// `/project`, `/project open <name>`, `/project close`: pick the project this session is on,
    /// move it onto one, or take it off its project.
    Project(ProjectVerb),
    /// `/resume [session]`: pick a session to switch this screen to, or switch to one by id or
    /// unique prefix.
    Resume(Option<String>),
    /// `/remove <session>`: remove a stored session by id or unique prefix; none when no session
    /// was named.
    Remove(Option<String>),
    /// `/compact [instructions]`: compact now, optionally saying what to keep or drop.
    Compact(Option<String>),
    Export,
    /// `/import <file>`: import a session archive; none when no file was named.
    Import(Option<String>),
    /// `/fork`: copy the current session and continue in the copy.
    Fork,
    Cd(Option<String>),
    /// `/mcp <server>:<prompt> [args...]`: render an MCP prompt and send its messages as the next
    /// user turn, with the images attached to the line.
    McpPrompt {
        server: String,
        prompt: String,
        args: Vec<String>,
        images: Vec<meka_base::image::ImageSource>,
    },
    McpList,
    McpReconnect {
        server: String,
    },
    McpLogin {
        server: String,
    },
    McpLogout {
        server: String,
    },
    /// `/mcp reconnect`, `/mcp login` or `/mcp logout` typed without the server it acts on.
    McpMissingServer {
        verb: String,
    },
    /// `/mcp <word>` where the word is neither a verb nor a `<server>:<prompt>` spec.
    McpUnknownVerb {
        verb: String,
    },
    MemoryList,
    ScheduleList,
    ScheduleShow {
        id: String,
    },
    ScheduleCancel {
        id: String,
    },
    TaskList,
    TaskShow {
        id: String,
    },
    /// `/task cancel <id>`, or `/task cancel --all`; `None` means every running task.
    TaskCancel {
        id: Option<String>,
    },
    MemoryShow {
        name: String,
    },
    SkillList,
    /// `/skill <name> [extra...]`: invoke a skill, with anything after the name prepended to its
    /// body so the model reads the user's directive first, and the images attached to the line.
    SkillInvoke {
        name: String,
        extra: String,
        images: Vec<meka_base::image::ImageSource>,
    },
    Status,
    Usage,
    /// The recent log lines the screen kept, at every level.
    Log,
    /// `/rewind [N]`: drop the last `N` turns (default 1), cutting at a clean user boundary.
    Rewind(Option<usize>),
    /// `/rewind` with an argument that is not a turn count.
    RewindInvalid(String),
}

/// Who answers a slash command: the screen, when it has everything to hand, or the host loop, when
/// the command needs the live `Agent`, the conversation, or the session id `/fork` moves. A command
/// the host answers is asked of the runtime while a turn runs, which serves it or refuses what
/// waits for the session to be idle; the screen refuses it only while it waits on something of its
/// own, and a change of session or an invocation while a turn runs as well.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Answerer {
    Screen,
    Host,
}

impl SlashCommand {
    /// Exhaustive, and both sides read it, so a new variant fails to compile until both have been
    /// considered.
    pub(crate) fn answered_by(&self) -> Answerer {
        match self {
            SlashCommand::Cd { .. } => Answerer::Host,
            SlashCommand::Exit => Answerer::Screen,
            SlashCommand::Help => Answerer::Screen,
            SlashCommand::Permission { .. } => Answerer::Screen,
            SlashCommand::Approvals { .. } => Answerer::Screen,
            SlashCommand::Profile(None) => Answerer::Screen,
            SlashCommand::Profile(Some(_)) => Answerer::Host,
            SlashCommand::Project(ProjectVerb::Picker) => Answerer::Screen,
            SlashCommand::Project(_) => Answerer::Host,
            SlashCommand::Resume(None) => Answerer::Screen,
            SlashCommand::Resume(Some(_)) => Answerer::Host,
            SlashCommand::Remove(_) => Answerer::Host,
            SlashCommand::Compact { .. } => Answerer::Host,
            SlashCommand::Export => Answerer::Host,
            SlashCommand::Import(_) => Answerer::Host,
            SlashCommand::Fork => Answerer::Host,
            SlashCommand::McpList => Answerer::Host,
            SlashCommand::McpLogin { .. } => Answerer::Host,
            SlashCommand::McpLogout { .. } => Answerer::Host,
            SlashCommand::McpMissingServer { .. } => Answerer::Host,
            SlashCommand::McpUnknownVerb { .. } => Answerer::Host,
            SlashCommand::McpPrompt { .. } => Answerer::Host,
            SlashCommand::McpReconnect { .. } => Answerer::Host,
            SlashCommand::MemoryList => Answerer::Screen,
            SlashCommand::MemoryShow { .. } => Answerer::Screen,
            SlashCommand::Rewind { .. } => Answerer::Host,
            SlashCommand::Title { .. } => Answerer::Screen,
            SlashCommand::Pin(_) => Answerer::Screen,
            SlashCommand::RewindInvalid(_) => Answerer::Host,
            SlashCommand::ScheduleCancel { .. } => Answerer::Screen,
            SlashCommand::ScheduleList => Answerer::Screen,
            SlashCommand::ScheduleShow { .. } => Answerer::Screen,
            SlashCommand::Session => Answerer::Screen,
            SlashCommand::SkillInvoke { .. } => Answerer::Host,
            SlashCommand::SkillList => Answerer::Screen,
            SlashCommand::Status => Answerer::Host,
            SlashCommand::TaskCancel { .. } => Answerer::Screen,
            SlashCommand::TaskList => Answerer::Screen,
            SlashCommand::TaskShow { .. } => Answerer::Screen,
            SlashCommand::Usage => Answerer::Host,
            SlashCommand::Log => Answerer::Screen,
        }
    }

    /// The refusal for a host-answered command typed while a turn runs: the command word alone,
    /// since that is what the rule is about.
    pub(crate) fn busy_refusal(line: &str) -> String {
        format!(
            "`{}` cannot run while a turn is running",
            command_word(line)
        )
    }

    /// The refusal for a host-answered command typed while the screen waits on `waited_on`,
    /// something of its own, and no turn runs.
    pub(crate) fn refusal_while(line: &str, waited_on: &str) -> String {
        format!(
            "`{}` cannot run while {waited_on} is under way",
            command_word(line)
        )
    }
}

/// The command word `line` opens with, which a refusal names.
pub(crate) fn command_word(line: &str) -> &str {
    line.split(char::is_whitespace).next().unwrap_or(line)
}

/// The command a typed line names; `None` for a line that is not one the screen knows.
pub(crate) fn parse_slash_command(input: &str) -> Option<SlashCommand> {
    let input = input.strip_prefix('/')?;
    let mut parts = input.splitn(2, char::is_whitespace);
    let command = parts.next()?;
    let argument = parts.next().map(|s| s.trim().to_string());

    match command {
        "exit" | "quit" => Some(SlashCommand::Exit),
        "help" | "?" => Some(SlashCommand::Help),
        "session" => Some(SlashCommand::Session),
        "title" => Some(SlashCommand::Title(
            argument.filter(|text| !text.is_empty()),
        )),
        "pin" => Some(SlashCommand::Pin(argument)),
        "memory" => Some(parse_memory_slash(argument.as_deref().unwrap_or(""))),
        "schedule" => Some(parse_schedule_slash(argument.as_deref().unwrap_or(""))),
        "task" => Some(parse_task_slash(argument.as_deref().unwrap_or(""))),
        "permission" => Some(SlashCommand::Permission(argument)),
        "approvals" => Some(SlashCommand::Approvals(argument)),
        "profile" => Some(SlashCommand::Profile(argument)),
        "project" => Some(parse_project_slash(argument.as_deref().unwrap_or(""))),
        "resume" => Some(SlashCommand::Resume(argument)),
        "remove" => Some(SlashCommand::Remove(
            argument.filter(|session| !session.is_empty()),
        )),
        "compact" => Some(SlashCommand::Compact(argument)),
        "rewind" => {
            let words = argument.as_deref().unwrap_or_default();
            Some(match RewindWords::read(words) {
                Some(RewindWords::Bare) => SlashCommand::Rewind(None),
                Some(RewindWords::Count(turns)) => SlashCommand::Rewind(Some(turns)),
                Some(RewindWords::NotACount(word)) => SlashCommand::RewindInvalid(word),
                // More than one word is no count either.
                None => SlashCommand::RewindInvalid(words.trim().to_string()),
            })
        }
        "export" => Some(SlashCommand::Export),
        "import" => Some(SlashCommand::Import(
            argument.filter(|path| !path.is_empty()),
        )),
        "fork" => Some(SlashCommand::Fork),
        "cd" => Some(SlashCommand::Cd(argument)),
        "mcp" => Some(parse_mcp_slash(argument.as_deref().unwrap_or(""))),
        "skill" => Some(parse_skill_slash(argument.as_deref().unwrap_or(""))),
        "status" => Some(SlashCommand::Status),
        "usage" => Some(SlashCommand::Usage),
        "log" => Some(SlashCommand::Log),
        _ => None,
    }
}

/// `/project`: bare opens the picker; `open <name>` moves the session onto a project; `close`
/// takes it off its project.
fn parse_project_slash(rest: &str) -> SlashCommand {
    let rest = rest.trim();
    if rest.is_empty() {
        return SlashCommand::Project(ProjectVerb::Picker);
    }
    if rest == "close" {
        return SlashCommand::Project(ProjectVerb::Close);
    }
    match rest.strip_prefix("open").map(str::trim) {
        Some(name) if !name.is_empty() && !name.contains(char::is_whitespace) => {
            SlashCommand::Project(ProjectVerb::Open(name.to_string()))
        }
        _ => SlashCommand::Project(ProjectVerb::Unknown(rest.to_string())),
    }
}

/// `/memory`: bare lists; otherwise the whole argument is a memory name to display.
fn parse_memory_slash(rest: &str) -> SlashCommand {
    let rest = rest.trim();
    if rest.is_empty() {
        return SlashCommand::MemoryList;
    }
    SlashCommand::MemoryShow {
        name: rest.to_string(),
    }
}

/// `/schedule`: its words as both hosts read them ([`ScheduleWords`]). There is no `create`: a
/// schedule's prompt is prose the agent writes for its own future self.
fn parse_schedule_slash(rest: &str) -> SlashCommand {
    match ScheduleWords::read(rest) {
        Some(ScheduleWords::Show(id)) => SlashCommand::ScheduleShow { id },
        Some(ScheduleWords::Cancel(id)) => SlashCommand::ScheduleCancel { id },
        // Words that are none of its shapes name nothing; listing is the safe reading, and the
        // user sees the ids.
        Some(ScheduleWords::List) | None => SlashCommand::ScheduleList,
    }
}

/// `/task`: its words as both hosts read them ([`TaskWords`]).
fn parse_task_slash(rest: &str) -> SlashCommand {
    match TaskWords::read(rest) {
        Some(TaskWords::Show(id)) => SlashCommand::TaskShow { id },
        Some(TaskWords::Cancel(id)) => SlashCommand::TaskCancel { id },
        // Words that are none of its shapes name nothing; listing is the safe reading, and the
        // user sees the ids.
        Some(TaskWords::List) | None => SlashCommand::TaskList,
    }
}

/// `/skill`: bare lists; otherwise the first token is the skill and the rest is free-form extra
/// context prepended to the body.
fn parse_skill_slash(rest: &str) -> SlashCommand {
    let rest = rest.trim();
    if rest.is_empty() {
        return SlashCommand::SkillList;
    }
    let (name, extra) = match rest.split_once(char::is_whitespace) {
        Some((name, extra)) => (name.to_string(), extra.trim().to_string()),
        None => (rest.to_string(), String::new()),
    };
    SlashCommand::SkillInvoke {
        name,
        extra,
        images: Vec::new(),
    }
}

/// What a command line typed with images attached does: an invocation, a skill or an MCP prompt,
/// takes them, as an editor's and the API's do; another command takes none, and a line that names
/// no command is refused as it is without them.
pub(crate) enum WithImages {
    Invocation(SlashCommand),
    TakesNone,
    Unknown,
}

/// [`WithImages`] for `line` and `images`.
pub(crate) fn with_images(line: &str, images: Vec<meka_base::image::ImageSource>) -> WithImages {
    match parse_slash_command(line) {
        Some(SlashCommand::SkillInvoke { name, extra, .. }) => {
            WithImages::Invocation(SlashCommand::SkillInvoke {
                name,
                extra,
                images,
            })
        }
        Some(SlashCommand::McpPrompt {
            server,
            prompt,
            args,
            ..
        }) => WithImages::Invocation(SlashCommand::McpPrompt {
            server,
            prompt,
            args,
            images,
        }),
        Some(_) => WithImages::TakesNone,
        None => WithImages::Unknown,
    }
}

/// `/mcp`: every shape parses to a command, so nothing falls through to "Unknown command".
fn parse_mcp_slash(rest: &str) -> SlashCommand {
    let rest = rest.trim();
    if rest.is_empty() || rest == "list" {
        return SlashCommand::McpList;
    }
    let (verb, argument) = rest
        .split_once(char::is_whitespace)
        .map_or((rest, ""), |(verb, argument)| (verb, argument.trim()));
    let with_server: Option<fn(String) -> SlashCommand> = match verb {
        "reconnect" => Some(|server| SlashCommand::McpReconnect { server }),
        "login" => Some(|server| SlashCommand::McpLogin { server }),
        "logout" => Some(|server| SlashCommand::McpLogout { server }),
        _ => None,
    };
    if let Some(build) = with_server {
        return if argument.is_empty() {
            SlashCommand::McpMissingServer {
                verb: verb.to_string(),
            }
        } else {
            build(argument.to_string())
        };
    }
    if let Some((server, prompt)) = verb.split_once(':')
        && !server.is_empty()
        && !prompt.is_empty()
    {
        return SlashCommand::McpPrompt {
            server: server.to_string(),
            prompt: prompt.to_string(),
            args: argument.split_whitespace().map(str::to_string).collect(),
            images: Vec::new(),
        };
    }
    SlashCommand::McpUnknownVerb {
        verb: verb.to_string(),
    }
}

/// Whether `line`, as typed, opens a command: a `/` first, then a word a command could be named, or
/// no word at all, which is refused as no command. A line whose `/` is followed by anything else,
/// such as a pasted path (`/home/…/crypto.cpp:417: error`) or `/v1.2`, is words for the agent, and
/// so is a line that opens with a space.
pub(crate) fn opens_command(line: &str) -> bool {
    let Some(rest) = line.strip_prefix('/') else {
        return false;
    };
    let name = rest.split(char::is_whitespace).next().unwrap_or_default();
    name.is_empty() || name == "?" || meka_base::skills::looks_like_skill_invocation(name)
}

/// The line for a slash command Meka does not know. It names the command and only the command:
/// `/frob a b` is refused as `/frob`, because the argument was never read.
pub(crate) fn unknown_command_message(line: &str) -> String {
    let command = line.split(char::is_whitespace).next().unwrap_or(line);
    format!("Unknown command: {command}; type /help for available commands")
}

/// The `/mcp` subcommands are arguments, not top-level commands, so they are absent from
/// `COMMANDS`; `/help` lists them under `/mcp` so it still documents the full grammar.
const MCP_HELP_ROWS: [(&str, &str); 5] = [
    ("/mcp list", "Pick a server to reconnect, log in or log out"),
    (
        "/mcp reconnect <server>",
        "Open a new connection to a server",
    ),
    ("/mcp login <server>", "Run the OAuth flow for a server"),
    (
        "/mcp logout <server>",
        "Clear stored credentials for a server",
    ),
    (
        "/mcp <server>:<prompt> [args]",
        "Render an MCP prompt as the next turn",
    ),
];

/// The `Commands:` block of `/help`: one row per command, every description starting in the same
/// column.
fn help_command_rows() -> String {
    let mut rows: Vec<(String, &str)> = Vec::new();
    for command in meka_host::COMMANDS {
        let left = if command.arg_hint.is_empty() {
            format!("/{}", command.name)
        } else {
            format!("/{} {}", command.name, command.arg_hint)
        };
        rows.push((left, command.help));
        if command.name == "mcp" {
            rows.extend(
                MCP_HELP_ROWS
                    .iter()
                    .map(|(left, help)| ((*left).to_string(), *help)),
            );
        }
    }
    let width = rows
        .iter()
        .map(|(left, _)| meka_base::text::display_width(left))
        .max()
        .unwrap_or(0);
    let mut out = String::from("Commands:\n");
    for (left, help) in &rows {
        out.push_str("  ");
        out.push_str(&meka_base::text::format_columns_row(&[left, help], &[
            width,
        ]));
    }
    out
}

/// What `/help` shows.
pub(crate) fn help_text() -> String {
    let mut out = help_command_rows();
    out.push_str("\nShortcuts:\n");
    out.push_str("  !<command>     Run a shell command in the session's directory\n");
    out.push_str("  Shift+Tab      Cycle the permission level\n");
    out.push_str("  Alt+Enter      Insert a newline\n");
    out.push_str("  Ctrl+T         Show or hide every thinking block\n");
    out.push_str("  Ctrl+O         Expand or collapse every tool call\n");
    out.push_str("  Alt+Up/Down    Pick a block; Enter or Space toggles it\n");
    out.push_str("  Alt+S          Cycle how Enter sends while a turn runs\n");
    out.push_str("  Ctrl+R         Search what you sent before\n");
    out.push_str("  Ctrl+V         Attach the image on the clipboard to the next prompt\n");
    out.push_str("  PgUp/PgDn      Scroll the transcript; older turns load as you reach the top\n");
    out.push_str("  Ctrl+Home/End  The top of what is loaded; back to the end\n");
    out.push_str("  Esc, Ctrl+C    Stop the turn, then the background tasks, then leave\n");
    out.push_str("  Esc, q         Back to the bottom, or close what is open, when nothing runs\n");
    out.push_str("  Ctrl+L         Redraw the screen\n");
    out.push_str("  Ctrl+D         Leave\n");
    out
}

/// What the screen says about `error`: a server with no stored OAuth credential names the
/// screen's own login, every other error as it reads anywhere, a secret stored for another
/// endpoint included, since the screen has no command that takes a secret.
fn screen_sentence(error: &meka_base::error::MekaError) -> String {
    match error {
        meka_base::error::MekaError::McpLoginRequired { server_name } => format!(
            "MCP server '{server_name}' has no OAuth credentials for its URL; log in with `/mcp login \
             {server_name}`"
        ),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests;
