//! The interactive host: the screen ([`screen`]), which owns the terminal and runs the one loop,
//! over the session it holds on the runtime ([`held`]).
//!
//! The screen draws what the session tells ([`model`]), reads the keyboard and the mouse, asks the
//! holder for what the person typed, and takes what the holder posts to its channel ([`channel`])
//! between frames.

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

pub(crate) mod channel;
pub(crate) mod commands;
pub(crate) mod held;
pub(crate) mod input;
pub(crate) mod model;
pub(crate) mod panel;
pub(crate) mod screen;
pub(crate) mod view;

use std::{path::PathBuf, sync::Arc};

use meka_base::{
    config::ResolvedConfig,
    conversation::ContentBlock,
    error::{AlreadyReported, MekaError},
    permission::Permission,
    sandbox::{SandboxState, WarnContext},
};
use meka_host::terminal::{BACKGROUND_EXIT_GRACE, Interruptions, Leaving};
use meka_runtime::{
    handle::TurnInput,
    process::{Opened, Runtime, RuntimeSettings, RuntimeSetup, Serves},
};

use self::{
    channel::UiEvent,
    held::{Asked, Held, Post, Refused, Typed},
};

/// Lines `tracing` can queue for the screen before the oldest falls through to stderr.
const LOG_QUEUE_LINES: usize = 512;

/// What the screen is launched with, read off the configuration before the runtime takes it, the
/// revision the binary was built from, and the queue that holds what is logged until the screen
/// draws it.
pub struct Launching {
    logs: meka_host::relay::ScreenLogs,
    /// The revision the binary was built from, which the banner shows beside the version:
    /// `crates/meka/build.rs`'s `MEKA_GIT_REVISION`, none when the build embedded none.
    revision: Option<&'static str>,
    asked: Asked,
    /// Where the shell was, which a bare `/cd` returns to.
    launch_directory: PathBuf,
    transcript: model::Settings,
    status_row: Vec<meka_base::config::StatusFact>,
    mcp_server_names: Vec<String>,
    /// How many of those servers the configuration enables, which the banner counts.
    mcp_servers_enabled: usize,
    profile_names: Vec<String>,
    skill_roots: Vec<PathBuf>,
    send_class: meka_base::conversation::InboxClass,
    mouse: bool,
    wheel_rows: usize,
    pick_session: bool,
    pick_project: Option<String>,
    announce_resume: bool,
    /// The profile `--profile` asks for, which a refusal naming it is about rather than the
    /// session's own.
    requested_profile: Option<String>,
    /// The configured profile a session whose own is gone is pointed at.
    move_to: Option<String>,
}

impl Launching {
    /// Hand what was logged so far back to stderr, for a run that ends before the screen opens.
    pub fn release_logs(&self) {
        self.logs.release();
    }
}

/// What the screen's process opens its runtime with, and what the screen is launched with: the
/// process opens turns on its own for the session the screen holds and no other, never lets it go
/// for idleness, caps no turns, holds an MCP client only for a server configured, and gives a run
/// it stops at the way out the screen's grace. The log queue is attached first, so that what
/// opening the runtime and the session warns of is a row on the screen. `revision` is the one the
/// binary was built from, which the banner shows.
pub fn setup(
    config: ResolvedConfig,
    revision: Option<&'static str>,
) -> anyhow::Result<(RuntimeSetup, Launching)> {
    // Where the shell was. Kept apart from a session's directory because the two part company the
    // moment a resumed session opens somewhere else, and a bare `/cd` returns here.
    let launch_directory = meka_base::workspace::launch_directory()?;
    let logs = meka_host::relay::RELAY.attach_screen(LOG_QUEUE_LINES);
    let request = &config.request;
    let launching = Launching {
        logs,
        revision,
        asked: Asked::new(&config, launch_directory.clone()),
        launch_directory,
        transcript: model::Settings {
            show_session_id_on_create: config.show_session_id_on_create,
            turn_end_summary: config.turn_end_summary.clone(),
            fold_steps: config.fold_steps,
            expand_streaming_thinking: config.expand_streaming_thinking,
            prompt_padding: config.prompt_padding,
        },
        status_row: config.status_row.clone(),
        mcp_server_names: config
            .mcp_servers
            .iter()
            .map(|server| server.name.clone())
            .collect(),
        mcp_servers_enabled: config
            .mcp_servers
            .iter()
            .filter(|server| server.disabled != Some(true))
            .count(),
        profile_names: config
            .profile_summaries
            .iter()
            .map(|profile| profile.name.clone())
            .collect(),
        skill_roots: config.skill_roots(),
        send_class: inbox_class(config.send_class),
        mouse: config.mouse,
        wheel_rows: config.wheel_rows,
        pick_session: request.session_resume == Some(meka_base::config::SessionResume::Pick),
        pick_project: request.requested_project.clone(),
        announce_resume: config.show_session_id_on_resume,
        requested_profile: request.requested_profile.clone(),
        move_to: config
            .default_profile
            .clone()
            .or_else(|| config.profiles.keys().next().cloned()),
    };
    let setup = RuntimeSetup::new(
        config,
        meka_base::clock::Clock::system(),
        Serves::Held,
        RuntimeSettings {
            idle_release: None,
            delete_when_idle: false,
            max_concurrent_turns: None,
            inbox_retry_ceiling: meka_runtime::process::DEFAULT_INBOX_RETRY_CEILING,
            // The screen is attached for as long as it holds its session.
            reattach_grace: BACKGROUND_EXIT_GRACE,
            shutdown_grace: BACKGROUND_EXIT_GRACE,
            replay_events: 0,
            default_directory: None,
        },
    );
    Ok((setup, launching))
}

/// Run the screen on `opened`'s runtime: hold the session the run asks for, open the screen on it,
/// opening the first turn on `opening`, and take the way out the screen leaves by, the runtime's
/// shutdown included, hearing Ctrl+C and a signal throughout.
pub async fn run(
    opened: Opened,
    launching: Launching,
    opening: Option<ContentBlock>,
    mut interruptions: Interruptions,
) -> anyhow::Result<()> {
    let Opened {
        runtime,
        warnings,
        sandbox,
    } = opened;
    for warning in &warnings {
        tracing::warn!("{warning}");
    }
    match go(&runtime, launching, sandbox, opening, &mut interruptions).await {
        Ok(leaving) => leaving.result,
        // Refused before the screen opened: whatever the opening left resident goes with the
        // runtime.
        Err(error) => {
            runtime.shutdown().await;
            Err(error)
        }
    }
}

/// [`run`], to the way out; refused before the screen opens, with what refused it, the runtime
/// left for the caller to shut down.
async fn go(
    runtime: &Runtime,
    launching: Launching,
    sandbox: SandboxState,
    opening: Option<ContentBlock>,
    interruptions: &mut Interruptions,
) -> anyhow::Result<Leaving> {
    let Launching {
        logs,
        revision,
        asked,
        launch_directory,
        transcript: settings,
        status_row,
        mcp_server_names,
        mcp_servers_enabled,
        profile_names,
        skill_roots,
        send_class,
        mouse,
        wheel_rows,
        pick_session,
        pick_project,
        announce_resume,
        requested_profile,
        move_to,
    } = launching;
    let (sender, receiver) = tokio::sync::mpsc::unbounded_channel::<UiEvent>();
    let post: Post = {
        let sender = sender.clone();
        Arc::new(move |posted| channel::send(&sender, UiEvent::Posted(posted)))
    };
    let (mut held, snapshot) = match Held::open(runtime.clone(), asked, post).await {
        Ok(held) => held,
        Err(Refused { error, resumed }) => {
            logs.release();
            meka_host::render::render_error(&error);
            // The hint is for a session whose own profile is gone, which only its id and a repin
            // can move: not for a profile `--profile` named.
            if let (Some(session_id), Some(move_to)) = (resumed, move_to.as_deref())
                && let Some(MekaError::ProfileNotConfigured { name, .. }) =
                    error.downcast_ref::<MekaError>()
                && requested_profile.as_deref() != Some(name.as_str())
            {
                meka_host::render::render_profile_setup_hint(
                    meka_host::render::MissingSessionProfile {
                        session_id,
                        move_to,
                    },
                );
            }
            return Err(AlreadyReported.into());
        }
    };
    let settings_held = &snapshot.session.settings;
    if settings_held.level == Permission::Read {
        meka_base::sandbox::warn_if_sandbox_issues(&sandbox, WarnContext::InitialReadLevel);
    }
    // The screen draws on the terminal and reads the keyboard; without one there is nothing to
    // draw on, and a scripted run has its own door. Asked once the session is held, so a session
    // that cannot be driven at all is refused for its own reason first.
    {
        use std::io::IsTerminal;
        if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
            logs.release();
            anyhow::bail!(
                "the interactive screen needs a terminal; use `--oneshot` for a scripted run"
            );
        }
    }
    let mut transcript = model::Transcript::new(settings);
    let session_id = snapshot.session.id();
    if screen::history_end(&snapshot).is_none() {
        // What the session carries: the servers the configuration enables (whether each connected
        // is `/mcp`'s to say), the installed skills, the memories its view holds, and the pieces of
        // standing instructions in effect.
        let memories = runtime
            .memories()
            .list(&meka_runtime::doors::MemoryFilter {
                view: meka_runtime::doors::MemoryView::for_session(
                    settings_held.project.as_deref(),
                ),
                ..Default::default()
            })
            .await?;
        let status = held.session().status().await?;
        transcript.push(model::Item::Banner {
            version: env!("CARGO_PKG_VERSION").to_string(),
            revision: revision.map(str::to_string),
            debug: cfg!(debug_assertions),
            mcp_servers: mcp_servers_enabled,
            skills: runtime.skills().list().await.skills.len(),
            memories: memories.len(),
            instructions: status.instructions_files,
        });
    }
    if let Some(id) = session_id
        && announce_resume
    {
        transcript.push(model::Item::SessionId {
            label: "Resuming session".to_string(),
            id: id.to_string(),
        });
    }
    let opening = match opening {
        None => None,
        // Typed words are drawn as typed; an invocation is said where its message is appended.
        Some(ContentBlock::Text { text, .. }) => Some(Typed::Words(text)),
        Some(invocation) => {
            let line = match &invocation {
                ContentBlock::Invocation { name, .. } => format!("/skill {name}"),
                _ => String::new(),
            };
            Some(Typed::Invocation {
                input: TurnInput::sent(vec![invocation], Vec::new())?,
                line,
            })
        }
    };
    let recall = match runtime.recall() {
        Ok(recall) => Some(recall),
        // The composer walks nothing rather than the run failing.
        Err(error) => {
            tracing::warn!("failed to open the store for recall: {error}");
            None
        }
    };
    let project_names = runtime
        .installation()
        .projects()
        .await?
        .into_iter()
        .map(|project| project.name)
        .collect();
    let launch = screen::ScreenLaunch {
        ui_receiver: receiver,
        sender,
        logs,
        transcript,
        snapshot,
        opening,
        sandbox_state: sandbox,
        launch_cwd: launch_directory,
        status_row,
        recall,
        completer: input::Completer {
            mcp_server_names,
            skill_names: Arc::new(std::sync::RwLock::new(Vec::new())),
            profile_names,
            project_names,
        },
        skill_roots,
        send_class,
        mouse,
        wheel_rows,
        pick_session,
        pick_project,
    };
    interruptions.listen();
    // Run inline, so that a screen that panics still leaves through the way out below: its hook
    // has given the terminal back, and the panic is reported once the way out is taken.
    let ran = futures::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(screen::run_screen(
        launch,
        &mut held,
        interruptions,
    )))
    .await;
    let leaving = held.leave(interruptions).await;
    Ok(ended(ran, leaving))
}

/// How the run leaves once the screen has ended `ran` and the way out has `left`: as the way out
/// says, unless the screen ended on a failure, such as a terminal it could not take, or a panic,
/// which is then the run's.
fn ended(ran: std::thread::Result<anyhow::Result<()>>, left: Leaving) -> Leaving {
    let failed = match ran {
        Ok(Ok(())) => return left,
        Ok(Err(error)) => error,
        Err(panic) => {
            let said = panic
                .downcast_ref::<&str>()
                .map(ToString::to_string)
                .or_else(|| panic.downcast_ref::<String>().cloned())
                .unwrap_or_default();
            anyhow::anyhow!("the screen stopped: {said}")
        }
    };
    Leaving {
        result: Err(failed),
        now: left.now,
    }
}

/// The inbox class a configured send class names. Two enums for one set of words, because the
/// config is read below the store; this is where they meet, and the test below holds them to the
/// same spellings.
fn inbox_class(class: meka_base::config::SendClass) -> meka_base::conversation::InboxClass {
    match class {
        meka_base::config::SendClass::Steer => meka_base::conversation::InboxClass::Steer,
        meka_base::config::SendClass::Followup => meka_base::conversation::InboxClass::Followup,
        meka_base::config::SendClass::Interrupt => meka_base::conversation::InboxClass::Interrupt,
    }
}

#[cfg(test)]
mod tests;
