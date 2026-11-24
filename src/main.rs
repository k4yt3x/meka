//! `meka`: a general-purpose AI agent harness where you describe what you want in natural language
//! and an LLM-backed agent decides which tools to run.
//!
//! The binary wires together: a [`provider`] (Claude or OpenAI), a [`session`] store backed by
//! SQLite, a [`tools`] registry, an MCP client manager, and a [`host::tui`] screen. The
//! [`agent`] module owns the per-turn loop that streams provider output and dispatches tool calls.

// A test panics on failure by design, so the `[lints.clippy]` panic lints in `Cargo.toml` are
// relaxed for test builds alone. A build without the HTTP API leaves the items only it reads
// unused; that configuration is secondary, and the items are not.
#![cfg_attr(not(feature = "serve"), allow(dead_code))]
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

mod agent;
mod background;
mod checklist;
mod cli;
mod clock;
mod config;
mod conversation;
mod entry;
mod error;
mod frontend;
mod fs;
mod host;
mod image;
mod inbox;
mod installation;
mod instructions;
mod mcp;
mod memory;
mod oauth;
mod paths;
mod permission;
mod process;
mod prompt;
mod provider;
mod relay;
mod render;
mod runtime;
mod sandbox;
mod schedule;
mod scheduler;
mod session;
mod skills;
mod stats;
mod store;
mod streams;
mod sync;
mod task;
mod text;
mod tokens;
mod tools;
mod turn;
mod view;
mod workspace;

use std::sync::Arc;

use clap::Parser;

use crate::{config::ResolvedConfig, store::Store};

fn main() -> anyhow::Result<()> {
    let mut cli = cli::Cli::parse();
    // `meka confine` is the inside of the Bubblewrap sandbox: bwrap execs Meka so the Landlock
    // ruleset can be enacted after its mounts, and Meka then becomes the command. Ahead of tracing
    // and the runtime, because `landlock_restrict_self` binds the calling thread and `execve`
    // replaces the process, so nothing started here would outlive it either way.
    #[cfg(target_os = "linux")]
    if let Some(cli::Command::Confine {
        writable,
        readable,
        scratch,
        command,
    }) = &cli.command
    {
        // A list is the boundary; none is reading everywhere. A confined set is never empty, since
        // it always holds the system directories.
        let readable = (!readable.is_empty()).then_some(readable.as_slice());
        let error = crate::sandbox::run_confined(writable, readable, scratch, command);
        eprintln!("meka confine: failed to run the command inside the sandbox: {error}");
        std::process::exit(126);
    }
    // Before anything else reads the prompt: `-p -` is stdin's, and every later consumer
    // (`overrides()`, the skill prompt, the oneshot check) wants the words rather than the dash.
    cli.read_prompt_from_stdin_if_asked()?;

    let log_level = match cli.verbosity {
        0 => "warn",
        1 => "info",
        2 => "debug",
        _ => "trace",
    };
    // Route tracing through `relay::RELAY` so the screen can later install its channel and show
    // log lines as items rather than have them painted over. Without one installed
    // (non-interactive subcommands, the startup window) the relay is a plain stderr writer; the
    // screen's layer hands it each event's level and message instead of the formatted line.
    let rust_log = std::env::var("RUST_LOG").ok();
    {
        use tracing_subscriber::{Layer as _, layer::SubscriberExt, util::SubscriberInitExt};
        tracing_subscriber::registry()
            .with(
                tracing_subscriber::fmt::layer()
                    .with_writer(relay::RELAY.clone())
                    // Colored for a terminal alone: a redirected stderr would keep the escapes.
                    .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()))
                    .with_filter(build_log_filter(rust_log.as_deref(), log_level)),
            )
            .with(
                relay::ScreenLayer::new(build_log_filter(rust_log.as_deref(), log_level))
                    .with_filter(build_screen_log_filter(rust_log.as_deref(), log_level)),
            )
            .init();
    }

    // Before anything reads either directory: a relative override would otherwise be dropped for
    // the real one, its store and its credentials. Read here once, as the operational variables
    // are, and handed down as values.
    let directories = crate::paths::Directories::from_environment().map_err(anyhow::Error::msg)?;
    let environment = config::Environment::from_process();

    // Multi-threaded, and one caller depends on that rather than merely preferring it:
    // `GateToolset::resolve` answers a scheduled gate's authority question synchronously and blocks
    // its worker on an MCP snapshot read. On a current-thread runtime that would park the only
    // thread the release has to run on. Anything that narrows this needs to make that resolver
    // async first.
    let runtime = tokio::runtime::Runtime::new()?;
    let result = run_on_runtime(&runtime, cli, &environment, &directories);
    // Detach any lingering blocking threads instead of joining them on drop. `tokio::io::stdin()`
    // (used by the OAuth paste fallback) spawns a blocking worker that sits on a `read()` syscall
    // until stdin has bytes or EOF; when the user Ctrl-Cs during the wait, the future is dropped
    // but that worker can't be canceled from the outside. Without this the default `Runtime::drop`
    // joins that thread and hangs the process after a clean rollback.
    runtime.shutdown_background();

    // Ahead of the interrupt arm below, which exits without unwinding. Placed here rather than
    // duplicated into that arm because this is the funnel: every ordinary end of the process, clean
    // or interrupted, passes this line.
    crate::sandbox::release_process_grants();

    // User-initiated interrupts are already acknowledged by the rollback warn log ("interrupted;
    // rolling back …") and the shell typically echoes `^C` itself; anyhow's default "Error:
    // agent interrupted by user" on top of that is just noise. Exit with the conventional
    // SIGINT code (128 + 2) silently instead.
    if let Err(error) = &result
        && let Some(crate::error::MekaError::Interrupted) =
            error.downcast_ref::<crate::error::MekaError>()
    {
        std::process::exit(130);
    }

    // Same shape, one line further along: the host has printed this one already, so all that is
    // left of it is the status. Both arms sit below `release_process_grants` for that reason.
    if let Err(error) = &result
        && error
            .downcast_ref::<crate::error::AlreadyReported>()
            .is_some()
    {
        std::process::exit(1);
    }

    // A reader that stopped reading is not a failure of the command. `meka session export … | head`
    // ends the moment `head` has its line, and every tool in a pipeline is entitled to do that, so
    // the exit code says the command did what it was asked. Only for a *broken pipe*: every other
    // way a write can fail lost data nobody chose to discard, and those keep their status. One arm
    // here rather than a check per command, because there is a `print` in nearly every one of them.
    //
    // The whole chain, not the outermost error: a command returning `MekaError` hands back
    // `Io(BrokenPipe)` wrapped in it, so asking only the type anyhow is holding never matches.
    //
    // And the payload, not the kind. `BrokenPipe` says a pipe broke, not *which*, and the one that
    // earns a zero is the reader of the answer walking away. A `session export --output <fifo>`
    // whose reader leaves raises the same kind from a destination the user named, and reporting
    // success over data that never landed is worse than the crash this replaced.
    if let Err(error) = &result
        && error.chain().any(|link| {
            link.downcast_ref::<std::io::Error>()
                .and_then(std::io::Error::get_ref)
                .is_some_and(|inner| inner.downcast_ref::<render::ReaderHungUp>().is_some())
        })
    {
        return Ok(());
    }
    result
}

fn run_on_runtime(
    runtime: &tokio::runtime::Runtime,
    cli: cli::Cli,
    environment: &config::Environment,
    directories: &paths::Directories,
) -> anyhow::Result<()> {
    // `meka acp` and `meka serve` are heavyweight (full config + credential resolution + MCP
    // setup) so they route through `async_main` rather than the lightweight subcommand block
    // below.
    let acp_mode = matches!(cli.command, Some(cli::Command::Acp));
    let serve_mode = matches!(cli.command, Some(cli::Command::Serve { .. }));

    // Refused rather than ignored, ahead of every subcommand: the flag shapes what a one-shot run
    // prints and nothing else reads it, so a script that wrote `--format json` ahead of
    // `profile list` meant the subcommand's own `--format`.
    if cli.format != config::OutputFormat::Plain && !cli.oneshot {
        return Err(anyhow::anyhow!("`--format` needs `--oneshot`"));
    }

    // Handle subcommands that don't need full config resolution.
    if let Some(command) = cli.command.as_ref()
        && !acp_mode
        && !serve_mode
    {
        let cli_ref = &cli;
        return runtime.block_on(async move {
            // Read off disk rather than from a `ResolvedConfig` this path deliberately does not
            // build. Opening the store is what migrates it, and a store carried forward by `meka
            // account list` must record the same profile one carried forward by `meka` would.
            //
            // Two readers, and the difference matters. The ledger takes the one `default_profile`
            // picks, ignoring `--profile`: it stamps a profile onto every session that predates
            // Meka recording one, once and irreversibly, and that must not turn on a flag the first
            // invocation after an upgrade happened to carry. `meka session import` resolves the
            // run's own flags instead, and settles per run in `plan_import`, where choosing per
            // run is exactly what `--profile` and `--permission` are for. An unreadable
            // `config.toml` is carried to the ledger as itself rather than collapsing
            // into "nothing resolved", because the two must not produce the same write: the adopt
            // step runs once and irreversibly, so a parse error read as "nothing resolved" strands
            // every existing session against no profile with nothing said. It is not turned into a
            // hard error here, though, because `meka mcp remove` and `meka account remove` edit
            // the raw document through `toml_edit` and are how a user *repairs* such a file;
            // refusing every subcommand would close the only door out. The migration refuses
            // instead, and only when it actually has rows to stamp.
            let (context, memory_inline_max_bytes) =
                match config::default_profile_on_disk(directories, None) {
                    Ok(adopted) => {
                        // The file is read again for its profile table and its memory table,
                        // which the default reader does not hand back.
                        let file = config::load_config_file_or_err(directories)?;
                        let memory_inline_max_bytes =
                            config::MemoryConfig::inline_max_bytes(file.memory.as_ref());
                        let context = match config::default_permission_on_disk(directories) {
                            Ok(permission) => {
                                store::migrations::Context::adopting(adopted.as_deref())
                                    .starting_at(&permission.to_string())
                                    .binding_mcp_credentials_to(installation::mcp::endpoints_of(
                                        &file.mcp_servers(),
                                    ))
                                    .sealing_chatgpt_reasoning_at(
                                        provider::chatgpt_reasoning_origins(
                                            &file.accounts,
                                            &file.profiles,
                                        ),
                                    )
                            }
                            // A `[permissions]` that names no start level is to the ledger a file
                            // it cannot read: a level stamped once is read by every later process.
                            // Not a hard error, for the reason an unparsable file is none; the
                            // commands that read the settings refuse it themselves.
                            Err(error) => {
                                tracing::warn!("{error}");
                                store::migrations::Context::on_unreadable_config()
                            }
                        };
                        (context, memory_inline_max_bytes)
                    }
                    Err(error) => {
                        tracing::warn!(
                            "failed to read config.toml, so its settings are ignored and no \
                             profile is adopted for older sessions: {error}"
                        );
                        (
                            store::migrations::Context::on_unreadable_config(),
                            config::MEMORY_INLINE_MAX_BYTES_DEFAULT,
                        )
                    }
                };
            let store =
                Store::open(&store_path(directories)?, &context, clock::Clock::system()).await?;
            match command {
                cli::Command::Account { action } => {
                    crate::cli::account::run(action, &store, cli_ref, environment, directories)
                        .await
                }
                cli::Command::Profile { action } => {
                    crate::cli::profile::run(action, &store, directories).await
                }
                cli::Command::Project { action } => {
                    crate::cli::project::run(action, &store).await
                }
                cli::Command::Session { action } => {
                    crate::cli::session::run_session_subcommand(
                        &store,
                        action,
                        cli_ref.overrides(),
                        environment,
                        directories,
                    )
                    .await
                }
                cli::Command::Recall { action } => {
                    cli::recall::run_recall_subcommand(&store, action)
                }
                cli::Command::Mcp { action } => {
                    cli::mcp::run_mcp_subcommand(&store, action, cli_ref, environment, directories)
                        .await
                }
                cli::Command::Tool { action } => {
                    cli::tool::run_tool_subcommand(&store, action, cli_ref, environment, directories)
                }
                cli::Command::Skill { action } => {
                    cli::skills::run_skill_subcommand(action, cli_ref, environment, directories)
                        .await
                }
                cli::Command::Memory { action } => {
                    cli::memory::run_memory_subcommand(&store, action, memory_inline_max_bytes)
                        .await
                }
                cli::Command::Instructions { action } => {
                    cli::instructions::run_instructions_subcommand(action, environment, directories)
                }
                cli::Command::Schedule { action } => {
                    crate::cli::schedule::run(&store, action, cli_ref, environment, directories)
                        .await
                }
                #[cfg(target_os = "linux")]
                cli::Command::Confine { .. } => {
                    anyhow::bail!("`confine` is handled before startup")
                }
                #[allow(
                    clippy::unreachable,
                    reason = "this block is entered only when neither `acp_mode` nor `serve_mode` is set"
                )]
                cli::Command::Acp | cli::Command::Serve { .. } => {
                    unreachable!("Acp / Serve route through async_main above");
                }
            }
        });
    }

    // Refused before any setup, so a run with nothing to do never opens the store.
    if cli.oneshot && cli.prompt.is_none() && cli.skill.is_none() {
        return Err(anyhow::anyhow!(
            "`--oneshot` requires `--prompt` or `--skill`"
        ));
    }

    // Refused rather than ignored. All three name *this run's session*, and a long-lived host has
    // no such thing: it creates a session per `session/new` or `POST /v1/sessions`. Accepting them
    // silently was worse than it sounds, because `-c` / `-r` set `session_resume`, which switches
    // off the default-profile check a host with no default needs most.
    //
    // `--profile` is deliberately not in this list: it selects which configured profile the host
    // defaults to, which is a property of the host rather than of one session.
    if acp_mode || serve_mode {
        let host = if acp_mode { "acp" } else { "serve" };
        let offending = [
            (cli.continue_last, "--continue"),
            (cli.resume.is_some(), "--resume"),
            (cli.project.is_some(), "--project"),
            (cli.prompt.is_some(), "--prompt"),
            (cli.skill.is_some(), "--skill"),
            (cli.oneshot, "--oneshot"),
            // ACP applies the directory flags to every session it opens; an HTTP session is
            // confined to its own `working_directory` and would never read them.
            (
                serve_mode && !cli.additional_workspace_directory.is_empty(),
                "--additional-workspace-directory",
            ),
            (
                serve_mode && !cli.additional_readable_directory.is_empty(),
                "--additional-readable-directory",
            ),
        ]
        .into_iter()
        .filter_map(|(given, flag)| given.then_some(flag))
        .collect::<Vec<_>>();
        if !offending.is_empty() {
            // One remedy per flag given, and each differs by host: ACP resumes through
            // `session/load` and picks a project through a config option, where an HTTP client
            // names the session in the path and the project on the create.
            let remedies = [
                (
                    cli.prompt.is_some() || cli.skill.is_some() || cli.oneshot,
                    if acp_mode {
                        "a turn is the editor's `session/prompt`"
                    } else {
                        "a turn is `POST /v1/sessions/{id}/turns`"
                    },
                ),
                (
                    serve_mode
                        && (!cli.additional_workspace_directory.is_empty()
                            || !cli.additional_readable_directory.is_empty()),
                    "a session's directory is `working_directory` on `POST /v1/sessions`",
                ),
                (
                    cli.continue_last || cli.resume.is_some(),
                    if acp_mode {
                        "resume one with `session/load`"
                    } else {
                        "address one by id under `/v1/sessions/{id}`"
                    },
                ),
                (
                    cli.project.is_some(),
                    if acp_mode {
                        "pick its project with the `project` config option"
                    } else {
                        "give `project` on `POST /v1/sessions`"
                    },
                ),
            ]
            .into_iter()
            .filter_map(|(given, remedy)| given.then_some(remedy))
            .collect::<Vec<_>>();
            anyhow::bail!(
                "`meka {host}` does not take {}; {}",
                offending.join(", "),
                remedies.join(", and "),
            );
        }
    }

    let mut config = ResolvedConfig::resolve(cli.overrides(), environment, directories);

    // If --skill is set, validate and render the body upfront so an invalid name fails fast
    // before any session/MCP setup. The invocation, `--prompt` as its directive, then takes the
    // place of the prompt as the first turn's input. Resolved config comes first because
    // `[skills] additional_directories` decides which roots the lookup sees.
    let skill_invocation = runtime.block_on(host::build_skill_invocation(
        cli.skill.as_deref(),
        cli.prompt.as_deref(),
        &config.skill_roots(),
        config.directories.skills_dir().as_deref(),
    ))?;
    // `meka serve`'s own flags. `--bind` overrides the config-file `[serve].bind`, applied here so
    // `async_main` sees a single resolved binding without re-parsing the CLI.
    if let Some(cli::Command::Serve {
        bind,
        exit_on_stdin_close,
    }) = cli.command.as_ref()
    {
        config.request.serve_bind_override.clone_from(bind);
        config.request.serve_exit_on_stdin_close = *exit_on_stdin_close;
    }
    // Before anything renders. The renderers read this rather than taking it as a parameter because
    // the one-shot's approval refusal sits several call sites below `run_oneshot`, which takes flat
    // scalars; the functions that compose a line still take an explicit width, so tests never
    // touch it.
    runtime.block_on(async_main(config, skill_invocation, acp_mode, serve_mode))
}

/// Where the store lives: `meka.db` in the installation's data directory, or the refusal when the
/// platform names none and `MEKA_DATA_DIR` is unset. Beside the two opens that use it rather than
/// on [`paths::Directories`], because the refusal is a [`error::MekaError::Config`], which the leaf
/// `paths` cannot name.
fn store_path(directories: &paths::Directories) -> error::Result<std::path::PathBuf> {
    // Joined from the same directories the sandbox masks are computed from: two answers to "where
    // is the store" would leave one of them unmasked.
    let directory = directories.data_dir().ok_or_else(|| {
        error::MekaError::Config(
            "failed to determine a data directory for the store; set `MEKA_DATA_DIR` to an \
             absolute path"
                .into(),
        )
    })?;
    Ok(directory.join("meka.db"))
}

/// Build the `tracing` filter for Meka.
///
/// `RUST_LOG` is honored verbatim. Otherwise the `-v` level is the floor, with three library log
/// sites that fire in ordinary use quieted:
///
/// 1. An MCP server behind a CDN closes idle HTTP streams after about 100 s, which trips
///    `rmcp::transport::common::client_side_sse`'s `warn!` before rmcp reconnects on its own via
///    `Last-Event-ID`. The real failure ("max retry times reached") is an `error!` from the same
///    module, so an `=error` floor keeps it and drops the noise.
/// 2. `rmcp::transport::worker` logs an `error!` each time a transport fails to come up, and an
///    unreachable server is retried for the life of the process, so that lands on the prompt every
///    few minutes saying nothing `record_connect_failure` has not already said once. Silenced
///    outright, because the noise is at the error level itself.
/// 3. `arboard` warns when no clipboard manager has taken the text 100 ms after its handle is
///    dropped: every copy on an X11 display that runs without one, or answers late the way a
///    display forwarded over SSH does, while the OSC 52 sequence written beside it carries the text
///    wherever the terminal allows. An `=error` floor keeps the clipboard thread's own failures.
///
/// Verified against rmcp 3.9 and arboard 3.7.
fn build_log_filter(rust_log: Option<&str>, log_level: &str) -> tracing_subscriber::EnvFilter {
    use tracing_subscriber::EnvFilter;
    if let Some(value) = rust_log
        && let Ok(filter) = EnvFilter::try_new(value)
    {
        return filter;
    }
    #[allow(
        clippy::expect_used,
        reason = "a compile-time literal in a known-good shape"
    )]
    let sse = "rmcp::transport::common::client_side_sse=error"
        .parse()
        .expect("valid tracing directive");
    #[allow(
        clippy::expect_used,
        reason = "a compile-time literal in a known-good shape"
    )]
    let worker = "rmcp::transport::worker=off"
        .parse()
        .expect("valid tracing directive");
    #[allow(
        clippy::expect_used,
        reason = "a compile-time literal in a known-good shape"
    )]
    let clipboard = "arboard=error".parse().expect("valid tracing directive");
    EnvFilter::new(log_level)
        .add_directive(sse)
        .add_directive(worker)
        .add_directive(clipboard)
}

/// What the screen keeps for `/log`: everything the user asked to see, and at least `info` from
/// everywhere and `debug` from Meka's own modules, so the pane has the lines a `-v` would have
/// shown without a restart. Added after the user's directives, so a more specific one of theirs
/// still wins for its target.
fn build_screen_log_filter(
    rust_log: Option<&str>,
    log_level: &str,
) -> tracing_subscriber::EnvFilter {
    let mut filter = build_log_filter(rust_log, log_level);
    for directive in ["info", "meka=debug"] {
        #[allow(
            clippy::expect_used,
            reason = "a compile-time literal in a known-good shape"
        )]
        let directive = directive.parse().expect("valid tracing directive");
        filter = filter.add_directive(directive);
    }
    filter
}

async fn async_main(
    config: ResolvedConfig,
    skill_invocation: Option<conversation::ContentBlock>,
    acp_mode: bool,
    serve_mode: bool,
) -> anyhow::Result<()> {
    // Before the store is opened or a credential resolved, so a misconfigured profile is reported
    // as such rather than as a credential error.
    config.validate()?;
    config.warn_about_inert_profile_keys();

    // The file's default rather than this run's level: a row the migration stamps is read by every
    // later process, and a `--permission` given once must not become what old sessions run at.
    let context =
        store::migrations::Context::adopting(config.configured_default_profile.as_deref())
            .starting_at(&config::default_permission_on_disk(&config.directories)?.to_string())
            .binding_mcp_credentials_to(installation::mcp::endpoints_of(&config.mcp_servers))
            .sealing_chatgpt_reasoning_at(provider::chatgpt_reasoning_origins(
                &config.accounts,
                &config.profiles,
            ));
    let store = Store::open(
        &store_path(&config.directories)?,
        &context,
        clock::Clock::system(),
    )
    .await?;
    let token_store = store.token_store();

    // The long-lived hosts sweep here: neither resumes one particular session at startup, so there
    // is no target to protect. The screen and `--oneshot` sweep only once `resolve_session_resume`
    // holds the lock on the session they were asked for; see `sweep_expired_sessions`.
    if serve_mode || acp_mode {
        host::sweep_expired(host::RetentionWindows::from_config(&config), &store).await?;
    }

    let mcp_context = mcp::McpClientContext::new();
    // `meka serve` holds a manager with no servers too: a server added over its API joins the
    // running manager, which has to exist for that.
    let mcp_manager = if serve_mode || !config.mcp_servers.is_empty() {
        let manager = mcp::McpClientManager::prepare_with_overlay(
            &config.mcp_servers,
            config.mcp_overlay.clone(),
            config.mcp_default_permission,
            Some(token_store.clone()),
            Arc::clone(&mcp_context),
            config.mcp_tool_timeout,
            &config.directories,
        )
        .await?;
        mcp_context.set_manager(Arc::downgrade(&manager));
        Some(manager)
    } else {
        None
    };

    // `meka acp` and `meka serve` reuse every step above (credential resolution, MCP setup,
    // session-manager housekeeping) and then enter their respective transport loops instead of
    // the screen.
    if serve_mode {
        #[cfg(feature = "serve")]
        return host::http::run_serve(config, store, mcp_manager).await;
        #[cfg(not(feature = "serve"))]
        {
            let _ = (config, store, mcp_manager);
            anyhow::bail!("this Meka was built without the `serve` feature, so it has no HTTP API");
        }
    }
    if acp_mode {
        return host::acp::run_acp(config, store, mcp_manager).await;
    }

    // What the run opens with: the invocation `--skill` named, else the words `--prompt` gave.
    let opening = skill_invocation.or_else(|| {
        config
            .request
            .prompt
            .clone()
            .map(|text| conversation::ContentBlock::Text {
                text,
                provider_fields: None,
            })
    });
    if config.request.oneshot {
        // Startup already refused `--oneshot` without a prompt or `--skill`; this is the same
        // refusal for a request that arrived by another route, in place of a panic.
        let Some(opening) = opening else {
            anyhow::bail!("`--oneshot` requires `--prompt` or `--skill`");
        };
        return host::oneshot::run_oneshot(config, store, opening, mcp_manager).await;
    }

    host::tui::run_interactive(config, store, token_store, opening, mcp_manager).await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `meka.db` holds every provider credential, so with no data directory there is no store at
    /// all, neither one under the working directory nor a guess at the platform's; a data
    /// directory is used verbatim. A relative `MEKA_DATA_DIR` never reaches here:
    /// [`paths::Directories::from_environment`] refuses it.
    #[test]
    fn a_store_needs_a_data_directory_and_takes_it_verbatim() {
        let absolute_dir = std::env::temp_dir().join("meka-data-dir-test");
        let none = store_path(&paths::Directories::new(None, None));
        let absolute = store_path(&paths::Directories::new(None, Some(absolute_dir.clone())));

        assert!(
            none.is_err(),
            "no data directory resolves no store, neither one under the cwd nor the platform's \
             real one: {none:?}",
        );
        assert_eq!(
            absolute.expect("a data directory is honored"),
            absolute_dir.join("meka.db"),
            "and it is used verbatim",
        );
    }

    /// Both directives exist to stop a retried MCP connect from repeating itself on the user's
    /// prompt. `RUST_LOG` must still win outright, or there is no way to see them when debugging.
    #[test]
    fn log_filter_quiets_rmcp_retry_noise() {
        let filter = build_log_filter(None, "warn").to_string();
        assert!(
            filter.contains("rmcp::transport::worker=off"),
            "the per-attempt transport error must be silenced: {filter}"
        );
        assert!(
            filter.contains("rmcp::transport::common::client_side_sse=error"),
            "the per-reconnect sse warning must be floored: {filter}"
        );

        let overridden = build_log_filter(Some("rmcp=debug"), "warn").to_string();
        assert!(
            !overridden.contains("rmcp::transport::worker=off"),
            "RUST_LOG must replace the defaults wholesale: {overridden}"
        );
    }

    /// The clipboard hand-off warning fires on every copy where no clipboard manager answers and
    /// says nothing about the copy the terminal's own clipboard took; `RUST_LOG` still reaches it.
    #[test]
    fn log_filter_quiets_the_clipboard_hand_off() {
        let filter = build_log_filter(None, "warn").to_string();
        assert!(
            filter.contains("arboard=error"),
            "the hand-off warning must be floored: {filter}"
        );
        let overridden = build_log_filter(Some("arboard=debug"), "warn").to_string();
        assert!(
            !overridden.contains("arboard=error"),
            "RUST_LOG must replace the defaults wholesale: {overridden}"
        );
    }

    // -- log filter --

    /// The default filter (no `RUST_LOG`) floors rmcp's SSE-reconnect module at `error`.
    #[test]
    fn default_log_filter_downgrades_rmcp_sse_warns() {
        let rendered = format!("{}", build_log_filter(None, "warn"));
        assert!(
            rendered.contains("rmcp::transport::common::client_side_sse=error"),
            "expected SSE-reconnect target to be floored at `error` in the default \
             filter, got: {rendered}"
        );
    }

    /// `RUST_LOG` is honored verbatim, or there is no way to see rmcp's internals when debugging.
    #[test]
    fn explicit_rust_log_is_not_overridden() {
        let rendered = format!("{}", build_log_filter(Some("rmcp=debug"), "warn"));
        assert!(
            !rendered.contains("rmcp::transport::common::client_side_sse=error"),
            "explicit RUST_LOG must not be augmented; got: {rendered}"
        );
        assert!(
            rendered.contains("rmcp=debug"),
            "user's RUST_LOG should pass through unchanged; got: {rendered}"
        );
    }
}
