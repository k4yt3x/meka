//! `meka`: a general-purpose AI agent harness where you describe what you want in natural language
//! and an LLM-backed agent decides which tools to run.
//!
//! The binary parses the command line and hands it to a host or a `cli` command: the screen
//! ([`meka_tui`]), the one-shot (`oneshot`), `meka acp` ([`meka_acp`]) or `meka serve`
//! (`meka_http`, behind the `serve` feature). A host opens a [`meka_runtime`], the layer that owns
//! sessions.

// A test panics on failure by design, so the `[workspace.lints.clippy]` panic lints in `Cargo.toml`
// are relaxed for test builds alone. A build without the HTTP API leaves the items only it reads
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

mod cli;
mod oneshot;

use clap::Parser;
use meka_base::config::ResolvedConfig;
use meka_runtime::assembly::{FactsUnread, migration_context, store_path};
use meka_store::Store;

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
        let error = meka_base::sandbox::run_confined(writable, readable, scratch, command);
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
    // Route tracing through `meka_host::relay::RELAY` so the screen can later install its channel
    // and show log lines as items rather than have them painted over. Without one installed
    // (non-interactive subcommands, the startup window) the relay is a plain stderr writer; the
    // screen's layer hands it each event's level and message instead of the formatted line.
    let rust_log = std::env::var("RUST_LOG").ok();
    {
        use tracing_subscriber::{Layer as _, layer::SubscriberExt, util::SubscriberInitExt};
        tracing_subscriber::registry()
            .with(
                tracing_subscriber::fmt::layer()
                    .with_writer(meka_host::relay::RELAY.clone())
                    // Colored for a terminal alone: a redirected stderr would keep the escapes.
                    .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()))
                    .with_filter(build_log_filter(rust_log.as_deref(), log_level)),
            )
            .with(
                meka_host::relay::ScreenLayer::new(build_log_filter(
                    rust_log.as_deref(),
                    log_level,
                ))
                .with_filter(build_screen_log_filter(rust_log.as_deref(), log_level)),
            )
            .init();
    }

    // Before anything reads either directory: a relative override would otherwise be dropped for
    // the real one, its store and its credentials. Read here once, as the operational variables
    // are, and handed down as values.
    let directories =
        meka_base::paths::Directories::from_environment().map_err(anyhow::Error::msg)?;
    let environment = meka_base::config::Environment::from_process();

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
    meka_base::sandbox::release_process_grants();

    // User-initiated interrupts are already acknowledged by the rollback warn log ("interrupted;
    // rolling back …") and the shell typically echoes `^C` itself; anyhow's default "Error:
    // agent interrupted by user" on top of that is just noise. Exit with the conventional
    // SIGINT code (128 + 2) silently instead.
    if let Err(error) = &result
        && let Some(meka_base::error::MekaError::Interrupted) =
            error.downcast_ref::<meka_base::error::MekaError>()
    {
        std::process::exit(130);
    }

    // Same shape, one line further along: the host has printed this one already, so all that is
    // left of it is the status. Both arms sit below `release_process_grants` for that reason.
    if let Err(error) = &result
        && error
            .downcast_ref::<meka_base::error::AlreadyReported>()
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
    // success over data that never landed is worse than the failed exit it would otherwise have.
    if let Err(error) = &result
        && error.chain().any(|link| {
            // A `MekaError` holds its `io::Error` shared, so the link is the `Arc` around it.
            link.downcast_ref::<std::io::Error>()
                .or_else(|| {
                    link.downcast_ref::<std::sync::Arc<std::io::Error>>()
                        .map(|shared| &**shared)
                })
                .and_then(std::io::Error::get_ref)
                .is_some_and(|inner| {
                    inner
                        .downcast_ref::<meka_host::render::ReaderHungUp>()
                        .is_some()
                })
        })
    {
        return Ok(());
    }
    result
}

fn run_on_runtime(
    runtime: &tokio::runtime::Runtime,
    cli: cli::Cli,
    environment: &meka_base::config::Environment,
    directories: &meka_base::paths::Directories,
) -> anyhow::Result<()> {
    // `meka acp` and `meka serve` are heavyweight (full config + credential resolution + MCP
    // setup) so they route through `async_main` rather than the lightweight subcommand block
    // below.
    let acp_mode = matches!(cli.command, Some(cli::Command::Acp));
    let serve_mode = matches!(cli.command, Some(cli::Command::Serve { .. }));

    // Refused rather than ignored, ahead of every subcommand: the flag shapes what a one-shot run
    // prints and nothing else reads it, so a script that wrote `--format json` ahead of
    // `profile list` meant the subcommand's own `--format`.
    if cli.format != meka_base::config::OutputFormat::Plain && !cli.oneshot {
        return Err(anyhow::anyhow!("`--format` needs `--oneshot`"));
    }

    // A compaction runs a turn, so it runs on a runtime of its own, opened as the one-shot's is,
    // and not on the commands' runtime, which opens no session.
    if let Some(cli::Command::Session {
        action:
            cli::SessionAction::Compact {
                session_id,
                instructions,
            },
    }) = cli.command.as_ref()
    {
        let config = ResolvedConfig::resolve(cli.overrides(), environment, directories);
        return runtime.block_on(async move {
            let (setup, asked) = oneshot::compaction_setup(config);
            let opened = meka_runtime::process::Runtime::open(setup).await?;
            let interruptions = meka_host::terminal::Interruptions::of_the_process();
            oneshot::compact(
                opened,
                asked,
                session_id,
                instructions.clone(),
                interruptions,
            )
            .await
        });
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
            let context = match migration_context(directories) {
                Ok(context) => context,
                // A `[permissions]` that names no start level is to the ledger a file it cannot
                // read: a level stamped once is read by every later process. Not a hard error, for
                // the reason an unparsable file is none; the commands that read the settings
                // refuse it themselves.
                Err(FactsUnread::StartLevel(error)) => {
                    tracing::warn!("{error}");
                    meka_store::migrations::Context::on_unreadable_config()
                }
                Err(FactsUnread::File(error)) => {
                    tracing::warn!(
                        "failed to read config.toml, so its settings are ignored and no profile is \
                         adopted for older sessions: {error}"
                    );
                    meka_store::migrations::Context::on_unreadable_config()
                }
            };
            let store =
                Store::open(&store_path(directories)?, &context, meka_base::clock::Clock::system()).await?;
            match command {
                // What an account says of itself is read through the runtime; an edit of the
                // installation is `installation`'s, on the store this command opened.
                cli::Command::Account {
                    action:
                        action @ (cli::AccountAction::List { .. }
                        | cli::AccountAction::Usage { .. }
                        | cli::AccountAction::Whoami { .. }
                        | cli::AccountAction::Stats { .. }),
                } => {
                    with_commands_runtime(
                        &store,
                        cli_ref,
                        environment,
                        directories,
                        async |runtime| {
                            crate::cli::account::read(action, runtime, cli_ref, directories).await
                        },
                    )
                    .await
                }
                cli::Command::Account { action } => {
                    crate::cli::account::run(action, &store, directories).await
                }
                cli::Command::Profile { action } => {
                    crate::cli::profile::run(action, &store, directories).await
                }
                cli::Command::Project { action } => {
                    with_commands_runtime(
                        &store,
                        cli_ref,
                        environment,
                        directories,
                        async |runtime| cli::project::run(action, runtime).await,
                    )
                    .await
                }
                cli::Command::Session { action } => {
                    with_commands_runtime(
                        &store,
                        cli_ref,
                        environment,
                        directories,
                        async |runtime| {
                            cli::session::run_session_subcommand(
                                runtime,
                                action,
                                cli_ref.profile.as_deref(),
                            )
                            .await
                        },
                    )
                    .await
                }
                cli::Command::Recall { action } => {
                    with_commands_runtime(
                        &store,
                        cli_ref,
                        environment,
                        directories,
                        async |runtime| cli::recall::run_recall_subcommand(runtime, action),
                    )
                    .await
                }
                cli::Command::Mcp { action } => {
                    cli::mcp::run_mcp_subcommand(&store, action, cli_ref, environment, directories)
                        .await
                }
                cli::Command::Tool { action } => {
                    with_commands_runtime(
                        &store,
                        cli_ref,
                        environment,
                        directories,
                        async |runtime| cli::tool::run_tool_subcommand(runtime, action),
                    )
                    .await
                }
                cli::Command::Skill { action } => {
                    with_commands_runtime(
                        &store,
                        cli_ref,
                        environment,
                        directories,
                        async |runtime| {
                            cli::skills::run_skill_subcommand(action, runtime, directories).await
                        },
                    )
                    .await
                }
                cli::Command::Memory { action } => {
                    with_commands_runtime(
                        &store,
                        cli_ref,
                        environment,
                        directories,
                        async |runtime| cli::memory::run_memory_subcommand(runtime, action).await,
                    )
                    .await
                }
                cli::Command::Instructions { action } => {
                    cli::instructions::run_instructions_subcommand(action, environment, directories)
                }
                cli::Command::Schedule { action } => {
                    with_commands_runtime(
                        &store,
                        cli_ref,
                        environment,
                        directories,
                        async |runtime| cli::schedule::run(runtime, action).await,
                    )
                    .await
                }
                cli::Command::Task { action } => {
                    with_commands_runtime(
                        &store,
                        cli_ref,
                        environment,
                        directories,
                        async |runtime| cli::background::run(runtime, action).await,
                    )
                    .await
                }
                cli::Command::Inbox { action } => {
                    with_commands_runtime(
                        &store,
                        cli_ref,
                        environment,
                        directories,
                        async |runtime| cli::inbox::run(runtime, action).await,
                    )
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

    // Refused rather than ignored. `--resume` and `--project` name *this run's session*, and
    // `--prompt`, `--skill` and `--oneshot` its first turn, and a long-lived host has neither: it
    // creates a session per `session/new` or `POST /v1/sessions`, and a turn is a request of its
    // client's. Accepting them silently would be worse than it sounds, because `-r` sets
    // `session_resume`, which switches off the default-profile check a host with no default
    // needs most.
    //
    // `--profile` is deliberately not in this list: it selects which configured profile the host
    // defaults to, which is a property of the host rather than of one session.
    if acp_mode || serve_mode {
        let host = if acp_mode { "acp" } else { "serve" };
        let offending = [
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
                    cli.resume.is_some(),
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
    let skill_invocation = runtime.block_on(meka_host::build_skill_invocation(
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
    // the one-shot's approval refusal sits several call sites below `oneshot::run`, which
    // takes flat scalars; the functions that compose a line still take an explicit width, so tests
    // never touch it.
    runtime.block_on(async_main(config, skill_invocation, acp_mode, serve_mode))
}

/// Run `command` on a process made for it over `store`, which this shell command opened, under the
/// settings the command line, the environment and `config.toml` resolve to; the process is shut
/// down whatever `command` answered.
async fn with_commands_runtime(
    store: &Store,
    cli: &cli::Cli,
    environment: &meka_base::config::Environment,
    directories: &meka_base::paths::Directories,
    command: impl AsyncFnOnce(&meka_runtime::process::Runtime) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let config = ResolvedConfig::resolve(cli.overrides(), environment, directories);
    let runtime = meka_runtime::process::Runtime::for_commands(config, store.clone());
    let answered = command(&runtime).await;
    runtime.shutdown().await;
    answered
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
    skill_invocation: Option<meka_base::conversation::ContentBlock>,
    acp_mode: bool,
    serve_mode: bool,
) -> anyhow::Result<()> {
    // Before the store is opened or a credential resolved, so a misconfigured profile is reported
    // as such rather than as a credential error.
    config.validate()?;
    config.warn_about_inert_profile_keys();

    // What the run opens with: the invocation `--skill` named, else the words `--prompt` gave.
    let opening = skill_invocation.or_else(|| {
        config
            .request
            .prompt
            .clone()
            .map(|text| meka_base::conversation::ContentBlock::Text {
                text,
                provider_fields: None,
            })
    });
    // Every host runs on the runtime, which opens the store and the MCP client itself. The run's
    // way out is the host's to its end, the runtime's shutdown included.
    if config.request.oneshot {
        // Startup already refused `--oneshot` without a prompt or `--skill`; this is the same
        // refusal for a request that arrived by another route, in place of a panic.
        let Some(opening) = opening else {
            anyhow::bail!("`--oneshot` requires `--prompt` or `--skill`");
        };
        let (setup, asked) = oneshot::setup(config);
        let opened = meka_runtime::process::Runtime::open(setup).await?;
        let interruptions = meka_host::terminal::Interruptions::of_the_process();
        return oneshot::run(opened, asked, opening, interruptions).await;
    }
    if serve_mode {
        #[cfg(feature = "serve")]
        {
            let (setup, serving) = meka_http::setup(config)?;
            let opened = meka_runtime::process::Runtime::open(setup).await?;
            return meka_http::run(opened, serving).await;
        }
        #[cfg(not(feature = "serve"))]
        anyhow::bail!("this Meka was built without the `serve` feature, so it has no HTTP API");
    }
    if acp_mode {
        let (setup, serving) = meka_acp::setup(config);
        let opened = meka_runtime::process::Runtime::open(setup).await?;
        return meka_acp::run(opened, serving).await;
    }
    // The screen's log queue is attached by its setup, ahead of the runtime, so what opening the
    // runtime warns of is a row on the screen; a failure to open hands what was queued back to
    // stderr ahead of its own line.
    let (setup, launching) = meka_tui::setup(config, option_env!("MEKA_GIT_REVISION"))?;
    let opened = match meka_runtime::process::Runtime::open(setup).await {
        Ok(opened) => opened,
        Err(error) => {
            launching.release_logs();
            return Err(error.into());
        }
    };
    let interruptions = meka_host::terminal::Interruptions::of_the_process();
    meka_tui::run(opened, launching, opening, interruptions).await
}

#[cfg(test)]
mod tests;
