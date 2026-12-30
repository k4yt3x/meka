//! `meka account` subcommand suite: the prompts and the login at a terminal over the doors in
//! [`meka_runtime::installation::account`], and the listing and the read-only account views over
//! the runtime's.

use std::io::{self, Write};

use meka_base::{config, error::AccountSecretKind};
use meka_runtime::{
    doors::{AccountIdentity, AccountUsage, AuthStatus, UsageStats},
    installation::account::{
        CredentialKind, EndpointSettings, GivenCredential, LoginTerms, NewAccount, OAuthSettings,
        add_account, browser_login, commit_login, credential_kind,
        refuse_a_secret_of_the_wrong_kind, remove_account, rename_account, validate_backend,
    },
    process::Runtime,
};
use meka_store::TokenStore;

use crate::cli::AccountAction;

/// How long `meka account add` and `meka account login` wait at the terminal for the browser to
/// come back, by the listener or by a paste.
const BROWSER_LOGIN_WAIT: std::time::Duration = std::time::Duration::from_secs(600);

/// Dispatch a `meka account` subcommand that edits the installation: `add`, `login`, `remove` and
/// `rename`. The reads are [`read`]'s.
pub(crate) async fn run(
    action: &AccountAction,
    store: &meka_store::Store,
    directories: &meka_base::paths::Directories,
) -> anyhow::Result<()> {
    let token_store = &store.token_store();
    match action {
        AccountAction::Add {
            name,
            backend,
            base_url,
            oauth_token_url,
            client_id,
            interleaved_thinking,
            prompt_cache_key,
            stream_usage,
            max_tool_name_bytes,
            api_key_stdin,
            token_stdin,
        } => {
            run_add(
                AddArgs {
                    name,
                    backend: backend.as_deref(),
                    base_url: base_url.clone(),
                    settings: OAuthSettings {
                        oauth_token_url: oauth_token_url.clone(),
                        client_id: client_id.clone(),
                    },
                    endpoint: EndpointSettings {
                        interleaved_thinking: *interleaved_thinking,
                        prompt_cache_key: *prompt_cache_key,
                        stream_usage: *stream_usage,
                        max_tool_name_bytes: *max_tool_name_bytes,
                    },
                    on_stdin: secret_on_stdin(*api_key_stdin, *token_stdin),
                },
                token_store,
                directories,
            )
            .await
        }
        AccountAction::Remove { name } => Ok(remove_account(name, token_store, directories).await?),
        AccountAction::Rename { name, new_name } => {
            Ok(rename_account(name, new_name, token_store, directories).await?)
        }
        AccountAction::Login {
            name,
            api_key_stdin,
            token_stdin,
        } => {
            run_login(
                name,
                secret_on_stdin(*api_key_stdin, *token_stdin),
                token_store,
                directories,
            )
            .await
        }
        AccountAction::List { .. }
        | AccountAction::Usage { .. }
        | AccountAction::Whoami { .. }
        | AccountAction::Stats { .. } => anyhow::bail!("not an edit of an account"),
    }
}

/// Dispatch a `meka account` subcommand that reads what an account says of itself, through
/// `runtime`'s doors: `list`, `usage`, `whoami` and `stats`.
pub(crate) async fn read(
    action: &AccountAction,
    runtime: &Runtime,
    cli_args: &crate::cli::Cli,
    directories: &meka_base::paths::Directories,
) -> anyhow::Result<()> {
    match action {
        AccountAction::List { format } => run_list(runtime, *format, directories).await,
        AccountAction::Usage { .. }
        | AccountAction::Whoami { .. }
        | AccountAction::Stats { .. } => run_introspection(runtime, action, cli_args).await,
        AccountAction::Add { .. }
        | AccountAction::Login { .. }
        | AccountAction::Remove { .. }
        | AccountAction::Rename { .. } => anyhow::bail!("not a read of an account"),
    }
}

/// The secret a `--…-stdin` flag says is on stdin, if one does. Clap refuses both at once.
fn secret_on_stdin(api_key_stdin: bool, token_stdin: bool) -> Option<AccountSecretKind> {
    if api_key_stdin {
        Some(AccountSecretKind::ApiKey)
    } else if token_stdin {
        Some(AccountSecretKind::Token)
    } else {
        None
    }
}

/// Argument bag for [`run_add`]: what `meka account add` was given on its command line.
struct AddArgs<'a> {
    name: &'a str,
    backend: Option<&'a str>,
    base_url: Option<String>,
    settings: OAuthSettings,
    endpoint: EndpointSettings,
    /// The secret a flag says is on stdin.
    on_stdin: Option<AccountSecretKind>,
}

async fn run_add(
    args: AddArgs<'_>,
    token_store: &TokenStore,
    directories: &meka_base::paths::Directories,
) -> anyhow::Result<()> {
    let AddArgs {
        name,
        backend: backend_flag,
        base_url: base_url_flag,
        settings: settings_flags,
        endpoint,
        on_stdin,
    } = args;
    meka_runtime::installation::refuse_an_unusable_name("account", name)?;
    // Every prompt below reads the stdin the secret is piped on, so under a `--…-stdin` flag a
    // prompt would eat the secret, or write a second piped line to `config.toml` as `base_url`.
    // The backend is required up front and the base URL takes the backend default.
    if let Some(kind) = on_stdin {
        let Some(backend) = backend_flag else {
            anyhow::bail!("`{}` needs `--backend`", kind.flag());
        };
        // The same refusal `meka account login` makes, ahead of the read: a secret the backend
        // takes none of is not asked of a person, nor taken off a pipe, only to be refused.
        refuse_a_secret_of_the_wrong_kind(name, validate_backend(backend)?, kind)?;
    }
    // Hard-fails on an unparseable config rather than warning: this guard is the only thing
    // standing between `account add <existing>` and `upsert_account_document` replacing the
    // account's table, and an empty parsed map defeats it.
    let existing = config::load_config_file_or_err(directories)?;
    if existing.accounts.contains_key(name) {
        anyhow::bail!(
            "an account named '{name}' already exists; re-authenticate it with `meka account login \
             {name}`"
        );
    }
    // Ahead of the prompts and the login, which the door's own refusal would come after.
    meka_runtime::installation::account::refuse_a_leftover_credential(token_store, name).await?;

    let backend = match backend_flag {
        Some(value) => validate_backend(value)?,
        None => prompt_backend()?,
    };
    // The door's own rule, asked ahead of the prompts and the login it would otherwise follow.
    meka_runtime::installation::account::refuse_inert_account_keys(&NewAccount {
        name,
        backend,
        base_url: None,
        settings: &settings_flags,
        endpoint,
    })?;

    let base_url = match base_url_flag {
        Some(url) => Some(url),
        // Not prompted into the pipe the secret is on.
        None if on_stdin.is_some() => None,
        None => {
            // Shows the endpoint an empty answer accepts. An empty answer writes nothing: pinning
            // the default into the account would freeze it, and this is the one setting where
            // Meka's own value is the right one for almost everybody.
            let prompt = format!(
                "API base URL [{}]: ",
                meka_provider::default_base_url(backend)
            );
            let input = prompt_line(&prompt)?;
            (!input.is_empty()).then_some(input)
        }
    };

    let settings = settings_flags;

    // Last, after every prompt: the Codex login races a pasted-callback reader against the loopback
    // callback, and a callback win can leave a stdin read parked, so nothing may read stdin after.
    //
    // Minted on the terms the account is about to record: under its `client_id` and at its
    // `oauth_token_url`, because those are what every later refresh presents and posts to, and a
    // grant issued to the default client and then claimed by a custom one dies at its first
    // refresh; and asked of its `base_url`, where a login ends on a request to the account's own
    // endpoint.
    let account = NewAccount {
        name,
        backend,
        base_url: base_url.as_deref(),
        settings: &settings,
        endpoint,
    };
    let credential = acquire_credential(on_stdin, &LoginTerms::of_new(&account)).await?;

    add_account(&account, Some(&credential), token_store, directories).await?;

    tracing::info!("added account '{name}'");
    Ok(())
}

async fn run_login(
    name: &str,
    on_stdin: Option<AccountSecretKind>,
    token_store: &TokenStore,
    directories: &meka_base::paths::Directories,
) -> anyhow::Result<()> {
    let config_file = config::load_config_file_or_err(directories)?;
    let account = meka_runtime::installation::account::require_account(&config_file, name)?;
    // The terms refuse a `backend` that names none, ahead of the guard below, which has no answer
    // for one: a typo'd `backend` diagnosed as a browser login would send the user to run the
    // command again without the flag, only to meet the real error then. `run_add` validates first
    // too.
    let began = LoginTerms::of(account)?;
    // Ahead of the read, which the account naming its backend allows: a secret the backend takes
    // none of is not asked of a person, nor taken off a pipe, only to be refused.
    if let Some(kind) = on_stdin {
        refuse_a_secret_of_the_wrong_kind(name, began.backend(), kind)?;
    }
    let credential = acquire_credential(on_stdin, &began).await?;
    // Against the file as it stands once the person is done, which the browser step may have
    // given minutes to change.
    commit_login(
        &config::load_config_file_or_err(directories)?,
        name,
        &began,
        &credential,
        token_store,
    )
    .await?;
    tracing::info!("re-authenticated account '{name}'");
    Ok(())
}

async fn run_list(
    runtime: &Runtime,
    format: crate::cli::OutputFormat,
    directories: &meka_base::paths::Directories,
) -> anyhow::Result<()> {
    // Refused here, ahead of the door, which reads a file that does not load as naming no account
    // and would then report every stored credential as one no account claims.
    let config_file = config::load_config_file_or_err(directories)?;
    // Both before the early return below: "every account is gone but the secrets are still here"
    // is precisely the state worth reporting, and it is the one an early return would hide.
    let listed = runtime.installation().accounts().await?;
    let (views, orphans) = (listed.accounts, listed.orphaned_credentials);
    if format == crate::cli::OutputFormat::Json {
        crate::cli::write_json_listing("accounts", &views)?;
        report_account_problems(&orphans, &config_file)?;
        return Ok(());
    }
    if views.is_empty() {
        meka_base::streams::write_stderr_line("No accounts.");
        report_account_problems(&orphans, &config_file)?;
        return Ok(());
    }
    let rows: Vec<Vec<String>> = views
        .iter()
        .map(|view| {
            vec![
                view.name.clone(),
                view.backend.clone(),
                view.base_url.clone().unwrap_or_else(|| "-".to_string()),
                view.authenticated.to_string(),
            ]
        })
        .collect();
    meka_host::render::write_stdout(meka_base::text::format_table(&ACCOUNT_COLUMNS, &rows))?;
    report_account_problems(&orphans, &config_file)?;
    Ok(())
}

/// The listing's columns: the name every `meka account` command takes, the backend, the endpoint
/// for information, and whether a credential is stored.
const ACCOUNT_COLUMNS: [meka_base::text::Column; 4] = [
    meka_base::text::Column::content("Name"),
    meka_base::text::Column::content("Backend"),
    meka_base::text::Column::remainder("Base URL"),
    meka_base::text::Column::content("Authenticated"),
];

/// What this listing reveals about the store and the file beyond the table, said on stderr under
/// either format.
fn report_account_problems(
    orphans: &[String],
    config_file: &config::ConfigFile,
) -> anyhow::Result<()> {
    report_orphaned_accounts(orphans)?;
    report_unknown_backends(config_file);
    Ok(())
}

/// Accounts whose `backend` is not one Meka knows, each with the parser's refusal.
///
/// `[accounts.<name>]` keeps `backend` as written, so a hand-edited typo loads and lists, and fails
/// only when a session on the account is built. A listing is where the user comes to check, so it
/// is where the discrepancy belongs; `meka profile list` reports it too, because every profile on
/// the account refuses to run.
fn unknown_backends(config_file: &config::ConfigFile) -> Vec<(String, String)> {
    config_file
        .accounts
        .iter()
        .filter_map(|(name, account)| {
            account
                .backend
                .parse::<config::Backend>()
                .err()
                .map(|error| (name.clone(), error))
        })
        .collect()
}

/// Say each of [`unknown_backends`] on stderr with its remedy, in the shape of the orphan report.
pub(super) fn report_unknown_backends(config_file: &config::ConfigFile) {
    for (name, error) in unknown_backends(config_file) {
        // Both halves are text from the file: the name is a key the user chose, and the refusal
        // quotes the value as written.
        let name = meka_base::text::sanitize_for_display(&name);
        let error = meka_base::text::sanitize_for_display(&error);
        meka_base::streams::write_stderr_line("");
        meka_base::streams::write_stderr_line(format!("Account '{name}': {error}"));
        meka_host::render::render_hint(&format!(
            "Set `backend` under `[accounts.{name}]` to one of those."
        ));
    }
}

/// Print the orphan block, if there is one. The names go to stderr with a hint, because the listing
/// is the requested data and this is a diagnostic about the store, so `meka account list
/// 2>/dev/null | awk` must not see it as rows.
fn report_orphaned_accounts(orphans: &[String]) -> anyhow::Result<()> {
    if orphans.is_empty() {
        return Ok(());
    }
    meka_base::streams::write_stderr_line("");
    meka_base::streams::write_stderr_line(format!(
        "Stored credentials with no account: {}",
        orphans.join(", ")
    ));
    // The action only. Deleting the block by hand is the usual cause, but an `add` that stored the
    // secret and then failed to write the account leaves the same trace, so a hint that named one
    // cause would send that user looking for an edit they never made.
    meka_host::render::render_hint("Delete one with `meka account remove <name>`.");
    Ok(())
}

/// Acquire a credential for the backend `terms` names. A secret a flag said is on stdin is read
/// from it, the door having agreed the backend takes that kind. With no flag, a key backend's
/// key is asked for, and a subscription backend's browser login is run; where the backend also
/// takes a long-lived token and a person is at the terminal, they are asked which.
async fn acquire_credential(
    on_stdin: Option<AccountSecretKind>,
    // What a browser login is made on: a value of the account's that overrides a constant has to
    // override it everywhere the constant appears, the mint included.
    terms: &LoginTerms,
) -> anyhow::Result<GivenCredential> {
    let secret = |kind: AccountSecretKind, secret: String| match kind {
        AccountSecretKind::ApiKey => GivenCredential::ApiKey(secret),
        AccountSecretKind::Token => GivenCredential::Token(secret),
    };
    if let Some(kind) = on_stdin {
        return Ok(secret(kind, crate::cli::read_secret(kind.label())?));
    }
    let backend = terms.backend();
    let asked = match credential_kind(backend) {
        CredentialKind::ApiKey => Some(AccountSecretKind::ApiKey),
        CredentialKind::ClaudeLogin
        | CredentialKind::ChatGptLogin
        | CredentialKind::GoogleAiLogin => (backend.takes_token()
            && crate::cli::stdin_is_terminal()
            && prompt_sign_in()? == SignIn::Token)
            .then_some(AccountSecretKind::Token),
    };
    match asked {
        Some(kind) => Ok(secret(kind, prompt_secret(kind.label())?)),
        None => Ok(GivenCredential::Login(
            browser_login(terms, BROWSER_LOGIN_WAIT, &crate::cli::TerminalLogin).await?,
        )),
    }
}

/// A `[y/N]` prompt: anything but `y` / `yes` (case-insensitively) is a no, **including end of
/// input**. An optional prompt must not be able to fail a run that would otherwise succeed: with
/// stdin closed or redirected, `profile add` takes the defaults and carries on.
pub(super) fn prompt_yes_no(prompt: &str) -> io::Result<bool> {
    match prompt_line(prompt) {
        Ok(answer) => Ok(matches!(answer.to_ascii_lowercase().as_str(), "y" | "yes")),
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Ok(false),
        Err(error) => Err(error),
    }
}

/// Ask for the secret `label` names and take the line that answers, refused when it is empty.
pub(super) fn prompt_secret(label: &str) -> anyhow::Result<String> {
    let secret = read_unechoed_line(label)?;
    if secret.is_empty() {
        anyhow::bail!("{label} cannot be empty");
    }
    Ok(secret)
}

/// Ask for the secret `label` names and read a line without echoing it, so a pasted secret is
/// not left on screen, in a scrollback buffer, or in a screen recording.
///
/// The prompt is visible where echo cannot be suppressed: on a platform without termios, and on
/// a stdin that is not a tty, which is said, because silently echoing a secret the caller asked
/// to hide is worse than the visible prompt they can decide about.
fn read_unechoed_line(label: &str) -> io::Result<String> {
    let prompt = &format!("Enter your {label}: ");
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;

        let fd = io::stdin().as_raw_fd();
        // SAFETY: `fd` is stdin's descriptor and `termios` is a valid out-parameter for the
        // duration of the call. `tcgetattr` only writes through it.
        let mut original: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(fd, &mut original) } == 0 {
            let mut quiet = original;
            quiet.c_lflag &= !libc::ECHO;
            // SAFETY: `quiet` is a termios obtained from this same descriptor with one flag
            // cleared.
            if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &quiet) } == 0 {
                // Restored on every exit, including the one the ordinary code path cannot see:
                // Ctrl-C at this prompt is normal, and SIGINT's default disposition kills the
                // process where it stands, leaving a shell that shows nothing typed until
                // `stty sane`.
                let _echo = EchoGuard::install(fd, original);
                let result = prompt_line(prompt);
                // The Enter the user pressed was not echoed either, so the cursor is still on the
                // prompt line.
                drop(_echo);
                meka_base::streams::write_stderr_line("");
                return result;
            }
        }
        // `warn!`, not `debug!`: this is a secret about to appear on screen, and the doc above
        // promises Meka says so rather than quietly echoing it.
        tracing::warn!("failed to disable terminal echo; the {label} will be visible as typed");
    }
    prompt_line(prompt)
}

/// Restores terminal echo when dropped *and* when the process is interrupted.
///
/// The handler is what makes this more than a `Drop` impl. `Drop` covers a return and a panic;
/// SIGINT bypasses both. It runs only `tcsetattr` and `_exit`, which are async-signal-safe, and
/// reads the saved settings through an `AtomicPtr` because a lock is not.
#[cfg(unix)]
struct EchoGuard {
    fd: std::os::unix::io::RawFd,
    original: libc::termios,
    previous_handler: libc::sighandler_t,
}

#[cfg(unix)]
static SAVED_TERMIOS: std::sync::atomic::AtomicPtr<libc::termios> =
    std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());
#[cfg(unix)]
static SAVED_FD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

#[cfg(unix)]
extern "C" fn restore_echo_on_interrupt(_signal: libc::c_int) {
    let saved = SAVED_TERMIOS.load(std::sync::atomic::Ordering::Acquire);
    let fd = SAVED_FD.load(std::sync::atomic::Ordering::Acquire);
    if !saved.is_null() && fd >= 0 {
        // SAFETY: `saved` was published by `EchoGuard::install` from a live `Box` that outlives the
        // guard, and `fd` is the descriptor those settings came from. `tcsetattr` is
        // async-signal-safe.
        unsafe { libc::tcsetattr(fd, libc::TCSANOW, saved) };
    }
    // 128 + SIGINT, the conventional status, and `_exit` rather than `exit` because only the
    // former is async-signal-safe.
    unsafe { libc::_exit(130) };
}

#[cfg(unix)]
impl EchoGuard {
    fn install(fd: std::os::unix::io::RawFd, original: libc::termios) -> Self {
        // Leaked deliberately: the handler may read it at any point until the guard is dropped, and
        // freeing it on the drop path would race a signal arriving in the same instant. One
        // termios per prompt is a rounding error against a process that is about to hold a
        // conversation in memory.
        let saved = Box::into_raw(Box::new(original));
        SAVED_TERMIOS.store(saved, std::sync::atomic::Ordering::Release);
        SAVED_FD.store(fd, std::sync::atomic::Ordering::Release);
        // SAFETY: installing a handler for SIGINT; the function pointer is a valid `extern "C"`
        // handler and the returned value is the previous disposition, restored on drop.
        let previous_handler = unsafe {
            libc::signal(
                libc::SIGINT,
                restore_echo_on_interrupt as *const () as libc::sighandler_t,
            )
        };
        Self {
            fd,
            original,
            previous_handler,
        }
    }
}

#[cfg(unix)]
impl Drop for EchoGuard {
    fn drop(&mut self) {
        // SAFETY: `self.original` came from this descriptor, and the handler is being put back to
        // whatever it was before `install`.
        unsafe {
            libc::tcsetattr(self.fd, libc::TCSANOW, &self.original);
            libc::signal(libc::SIGINT, self.previous_handler);
        }
        SAVED_TERMIOS.store(std::ptr::null_mut(), std::sync::atomic::Ordering::Release);
        SAVED_FD.store(-1, std::sync::atomic::Ordering::Release);
    }
}

pub(super) fn prompt_line(prompt: &str) -> io::Result<String> {
    meka_base::streams::write_stderr(prompt);
    // The prompt went to stderr, so that is what has to be flushed; flushing stdout would leave
    // the prompt sitting in stderr's buffer and the user staring at a blank line.
    io::stderr().flush()?;
    let mut input = String::new();
    // `read_line` reports end of input as `Ok(0)` with an empty buffer, which is indistinguishable
    // from a bare Enter unless the count is checked. A caller that re-prompts on a bad answer would
    // otherwise spin forever against a closed stdin, as `prompt_backend` would.
    if io::stdin().read_line(&mut input)? == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "no more input to read",
        ));
    }
    Ok(input.trim().to_string())
}

/// The `account add` menu.
///
/// Ordered subscription-then-key within each vendor, and `openai-responses` directly under
/// `openai-chat-completions` because the two are a protocol choice against the same key: Responses
/// is what new work should use, Chat Completions is what a server that doesn't serve Responses
/// still speaks. The menu entries, in the order they are offered. Separate from [`prompt_backend`]
/// so a test can check it against [`config::Backend::ALL`]: this is the last hand-written backend
/// list, and a backend missing from it is simply never offered interactively, with nothing failing.
fn backend_menu() -> [(config::Backend, &'static str); 7] {
    [
        (
            config::Backend::ClaudeSubscription,
            "Claude subscription login",
        ),
        (
            config::Backend::AnthropicMessages,
            "Anthropic Messages API key",
        ),
        (
            config::Backend::ChatGptSubscription,
            "ChatGPT subscription login",
        ),
        (
            config::Backend::OpenAiChatCompletions,
            "OpenAI-compatible Chat Completions API key",
        ),
        (
            config::Backend::OpenAiResponses,
            "OpenAI-compatible Responses API key",
        ),
        (
            config::Backend::GoogleAiSubscription,
            "Google AI subscription login",
        ),
        (
            config::Backend::GeminiInteractions,
            "Gemini Interactions API key",
        ),
    ]
}

fn prompt_backend() -> anyhow::Result<config::Backend> {
    let options: Vec<(config::Backend, String)> = backend_menu()
        .into_iter()
        .map(|(id, label)| (id, format!("{id} ({label})")))
        .collect();
    prompt_choice("Select a backend:", &options)
}

/// The ways a person signs in to a backend that takes a long-lived token.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SignIn {
    Browser,
    Token,
}

/// Which way to sign in, asked where a backend has both.
fn prompt_sign_in() -> anyhow::Result<SignIn> {
    prompt_choice("Sign in with:", &[
        (SignIn::Browser, "Browser login".to_string()),
        (SignIn::Token, "Long-lived token".to_string()),
    ])
}

/// A numbered menu under `title`, asked until a line names one of `options` by its number.
pub(super) fn prompt_choice<T: Copy>(title: &str, options: &[(T, String)]) -> anyhow::Result<T> {
    meka_base::streams::write_stderr_line(title);
    for (index, (_, label)) in options.iter().enumerate() {
        meka_base::streams::write_stderr_line(format!("  {}. {label}", index + 1));
    }
    loop {
        let input = prompt_line("> ")?;
        if let Ok(choice) = input.parse::<usize>()
            && let Some((chosen, _)) = choice.checked_sub(1).and_then(|index| options.get(index))
        {
            return Ok(*chosen);
        }
        meka_base::streams::write_stderr_line(format!(
            "Enter a number between 1 and {}.",
            options.len()
        ));
    }
}

#[derive(serde::Serialize)]
struct UsageOutput<'a> {
    account: &'a str,
    #[serde(flatten)]
    usage: &'a AccountUsage,
}

#[derive(serde::Serialize)]
struct WhoamiOutput<'a> {
    account: &'a str,
    backend: &'a str,
    auth: AuthStatus,
    identity: Option<AccountIdentity>,
}

// ----- `meka account usage` / `whoami` / `stats` ------------------------------------------------

/// Which read-only view `run_introspection` renders.
enum View {
    Usage,
    Whoami,
    Stats,
}

/// The read-only account views, each over the account's own provider: they ask the account and
/// never a model, so no profile is needed.
async fn run_introspection(
    runtime: &Runtime,
    action: &crate::cli::AccountAction,
    cli_args: &crate::cli::Cli,
) -> anyhow::Result<()> {
    let (view, named, format) = match action {
        crate::cli::AccountAction::Usage { name, format } => (View::Usage, name.clone(), *format),
        crate::cli::AccountAction::Whoami { name, format } => (View::Whoami, name.clone(), *format),
        crate::cli::AccountAction::Stats { name, format } => (View::Stats, name.clone(), *format),
        crate::cli::AccountAction::Add { .. }
        | crate::cli::AccountAction::List { .. }
        | crate::cli::AccountAction::Login { .. }
        | crate::cli::AccountAction::Remove { .. }
        | crate::cli::AccountAction::Rename { .. } => {
            anyhow::bail!("not an introspection command")
        }
    };

    let installation = runtime.installation();
    // A parse error leaves `accounts` empty, and the refusal below would then blame a missing
    // account for a typo in the file; every sibling subcommand fails on the parse error instead.
    installation.require_readable_config()?;
    let catalog = installation.profiles();
    // An explicit `--profile` that selects nothing is refused as a run refuses it, rather than
    // falling silently to the one account.
    if cli_args.overrides().profile.is_some()
        && let Err(refusal) = &catalog.default_profile
    {
        anyhow::bail!(refusal.to_string());
    }
    let account = account_to_ask(
        named,
        catalog.default_profile.as_deref().ok(),
        &catalog.accounts,
        &catalog.profiles,
    )?;
    let accounts = runtime.accounts();

    match view {
        View::Usage => match accounts.usage(&account).await? {
            Some(usage) => match format {
                crate::cli::OutputFormat::Plain => {
                    meka_host::render::write_stdout(meka_host::render::format_account_usage(
                        &usage,
                    ))?;
                }
                crate::cli::OutputFormat::Json => {
                    crate::cli::write_json(&UsageOutput {
                        account: &account,
                        usage: &usage,
                    })?;
                }
            },
            None => {
                meka_base::streams::write_stderr_line(format!(
                    "Account usage is not available for account '{account}'."
                ));
                return Err(meka_base::error::AlreadyReported.into());
            }
        },
        View::Whoami => {
            // The door reads the credential after the identity call, which may refresh and rotate
            // the token, so the auth block reflects the current expiry; a failed identity fetch
            // (e.g. re-login needed) still answers the local auth status so scripts can detect it.
            let whoami = accounts.identity(&account).await?;
            let out = WhoamiOutput {
                account: &account,
                backend: whoami.backend.name(),
                auth: whoami.auth,
                identity: whoami.identity,
            };
            let written = match format {
                crate::cli::OutputFormat::Plain => {
                    meka_host::render::write_stdout(format_whoami_plain(&out))
                }
                crate::cli::OutputFormat::Json => crate::cli::write_json(&out),
            };
            // Checked before the write is, because on this one command the status *is* the answer:
            // a script reads it to decide whether to re-authenticate. Propagating a failed write
            // first would hand back the code for "stdout went away", and a reader that hung up
            // turns that into success, which says the credential is fine when it is not.
            if !out.auth.valid {
                return Err(meka_base::error::AlreadyReported.into());
            }
            written?;
        }
        View::Stats => match accounts.stats(&account).await? {
            Some(stats) => {
                let out = StatsOutput {
                    account: &account,
                    stats: &stats,
                };
                match format {
                    crate::cli::OutputFormat::Plain => {
                        meka_host::render::write_stdout(format_stats_plain(&out))?
                    }
                    crate::cli::OutputFormat::Json => crate::cli::write_json(&out)?,
                }
            }
            None => {
                meka_base::streams::write_stderr_line(format!(
                    "Account stats are not available for account '{account}'."
                ));
                return Err(meka_base::error::AlreadyReported.into());
            }
        },
    }
    Ok(())
}

/// The account a view asks: the one named, else the account the default profile bills, which is
/// what a run reaches, else the one account when there is exactly one. Refused otherwise, naming
/// the accounts, since choosing among several would report on an account nobody chose.
fn account_to_ask(
    named: Option<String>,
    default_profile: Option<&str>,
    accounts: &std::collections::BTreeMap<String, meka_base::config::AccountConfig>,
    profiles: &std::collections::BTreeMap<String, meka_base::config::ProfileConfig>,
) -> anyhow::Result<String> {
    if let Some(name) = named {
        if !accounts.contains_key(&name) {
            anyhow::bail!(meka_base::text::unknown_name(
                "account",
                &name,
                accounts.keys()
            ));
        }
        return Ok(name);
    }
    if let Some(profile) = default_profile.and_then(|profile| profiles.get(profile)) {
        return Ok(profile.account.clone());
    }
    let mut names = accounts.keys();
    match (names.next(), names.next()) {
        (Some(only), None) => Ok(only.clone()),
        (None, _) => {
            anyhow::bail!("no accounts configured; create one with `meka account add <name>`")
        }
        (Some(_), Some(_)) => anyhow::bail!(
            "name the account to ask (configured: {})",
            accounts.keys().cloned().collect::<Vec<_>>().join(", ")
        ),
    }
}

#[derive(serde::Serialize)]
struct StatsOutput<'a> {
    account: &'a str,
    #[serde(flatten)]
    stats: &'a UsageStats,
}

/// `meka account stats` as `label: value` lines, the recent days indented under a bare `recent:`
/// heading the way `schedule show` prints a prompt.
fn format_stats_plain(out: &StatsOutput<'_>) -> String {
    let stats = out.stats;
    let tokens = |value: Option<i64>| {
        value.map(|value| meka_base::text::format_token_count(value.max(0) as u64))
    };
    let days = |value: Option<i64>| value.map(|value| format!("{value} days"));
    let mut fields = vec![("account", out.account.to_string())];
    if let Some(first) = &stats.first_used {
        // An RFC 3339 timestamp trimmed to its date: the time of day says nothing here.
        fields.push((
            "first used",
            first.split('T').next().unwrap_or(first).to_string(),
        ));
    }
    for (label, value) in [
        ("lifetime tokens", tokens(stats.lifetime_tokens)),
        ("peak daily", tokens(stats.peak_daily_tokens)),
        ("current streak", days(stats.current_streak_days)),
        ("longest streak", days(stats.longest_streak_days)),
    ] {
        if let Some(value) = value {
            fields.push((label, value));
        }
    }
    if !stats.daily.is_empty() {
        fields.push(("recent", String::new()));
    }
    let mut text = meka_base::text::format_fields(&fields);
    // Indented, because a date on its own would read as one more field.
    for day in stats.daily.iter().rev().take(7) {
        text.push_str(&format!(
            "  {}  {}\n",
            day.date,
            meka_base::text::format_token_count(day.tokens.max(0) as u64)
        ));
    }
    text
}

/// `meka account whoami` as `label: value` lines; an identity field the backend did not report
/// is left out rather than printed empty.
fn format_whoami_plain(out: &WhoamiOutput<'_>) -> String {
    let auth = match (out.auth.valid, out.auth.expires_in_seconds) {
        (true, Some(secs)) => format!(
            "valid ({})",
            meka_base::text::format_duration_short(secs.max(0))
        ),
        (true, None) => "valid".to_string(),
        (false, _) => "expired; run `meka account login`".to_string(),
    };
    let mut fields = vec![
        ("account", out.account.to_string()),
        ("backend", out.backend.to_string()),
        ("auth", auth),
    ];
    if let Some(identity) = &out.identity {
        for (label, value) in [
            ("name", &identity.display_name),
            ("email", &identity.email),
            ("plan", &identity.plan),
            ("tier", &identity.tier),
            ("subscription", &identity.subscription_status),
            ("organization", &identity.organization),
            ("role", &identity.role),
        ] {
            if let Some(value) = value {
                fields.push((label, value.clone()));
            }
        }
    }
    meka_base::text::format_fields(&fields)
}

#[cfg(test)]
mod tests;
