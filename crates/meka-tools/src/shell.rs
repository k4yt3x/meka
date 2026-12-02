//! `shell_execute` tool. Spawns a shell process, optionally constrained by the platform sandbox
//! when permissions are read-only, and streams stdout/stderr back to the agent as it arrives.
//!
//! The sandbox is Landlock or Bubblewrap on Linux (see [`meka_base::sandbox`] for which is
//! preferred), `sandbox-exec` on macOS, and a low-integrity token on Windows, which is spawned
//! through `CreateProcessAsUserW` rather than `tokio::process` because the standard library offers
//! no hook for injecting one.

use std::sync::Arc;

use async_trait::async_trait;
use meka_base::{
    error::{MekaError, Result},
    permission::Permission,
};
use meka_provider::ToolDefinition;

use super::{Tool, ToolOutput, util::require_str};

/// `timeout_ms` when the caller passes none. Single source of truth for both the parameter unwrap
/// and the description shown to the agent.
const DEFAULT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// The directories Bubblewrap masks with a private tmpfs: where socket-on-disk IPC lives, replaced
/// by empty, writable, throwaway space.
#[cfg(target_os = "linux")]
fn bwrap_masks() -> Vec<std::path::PathBuf> {
    let mut masks: Vec<std::path::PathBuf> = ["/tmp", "/run", "/var/tmp"]
        .iter()
        .map(std::path::PathBuf::from)
        .collect();
    if let Ok(xdg) = std::env::var("XDG_RUNTIME_DIR")
        && std::path::Path::new(&xdg).is_absolute()
    {
        masks.push(xdg.into());
    }
    existing_directories(masks)
}

/// The `candidates` that are directories. Under the read-only root Bubblewrap cannot make the mount
/// point for a mask over a path that does not exist, and fails the command; where there is no
/// directory there is nothing to hide.
#[cfg(target_os = "linux")]
fn existing_directories(candidates: Vec<std::path::PathBuf>) -> Vec<std::path::PathBuf> {
    candidates
        .into_iter()
        .filter(|path| path.is_dir())
        .collect()
}

/// Every bwrap argument up to the `--` separator, for `writable` roots, reading everywhere or only
/// beneath `readable`.
///
/// Factored out of the spawn so the ordering rule below is testable without a live child. Order is
/// the whole correctness argument here and it is invisible in the resulting mount namespace: bwrap
/// applies operations onto the new root in sequence and the last one to touch a path wins, so a
/// bind placed before the tmpfs masks is silently undone by them. A workspace under `/tmp` (where
/// every test fixture and a fair number of real scratch directories live) would come out read-only
/// with no error from bwrap, no error from Meka, and a level that quietly confines the shell to
/// nothing.
#[cfg(target_os = "linux")]
fn bwrap_args(
    writable: &[std::path::PathBuf],
    readable: Option<&[std::path::PathBuf]>,
    cwd: &std::path::Path,
    private: &[std::path::PathBuf],
    network: meka_base::config::Network,
) -> Vec<std::ffi::OsString> {
    // Reading everywhere, `--ro-bind /` enforces "no writes". Reading within a boundary, the root
    // is an empty tmpfs instead and only the readable paths are bound into it, read-only: what is
    // not bound is absent rather than refused, so a confined command sees no name outside its
    // roots and a symlink out of them points at nothing. `--unshare-*` cuts off PID / user / UTS /
    // IPC views, and the tmpfs masks over `/run`, `/tmp`, `/var/tmp` and `$XDG_RUNTIME_DIR` make
    // the dbus and systemd-user sockets unreachable so the agent cannot `dbus-send` state-changing
    // methods. `--unshare-net` only on `none`: by default the network stays open for `curl |
    // pdftotext` and similar pipelines.
    let root: &[&str] = match readable {
        Some(_) => &["--tmpfs", "/"],
        None => &["--ro-bind", "/", "/"],
    };
    let mut args: Vec<std::ffi::OsString> = ["--new-session", "--die-with-parent"]
        .iter()
        .chain(root)
        .chain(&[
            "--dev",
            "/dev",
            "--proc",
            "/proc",
            "--unshare-user",
            "--unshare-pid",
            "--unshare-uts",
            "--unshare-ipc",
            "--unshare-cgroup-try",
        ])
        .map(std::ffi::OsString::from)
        .collect();
    // Against `host` rather than `none`: a setting the namespace cannot express, `remote`, is cut
    // off whole here whatever the caller passed, never let through.
    if network != meka_base::config::Network::Host {
        args.push("--unshare-net".into());
    }

    for mask in bwrap_masks() {
        args.push("--tmpfs".into());
        args.push(mask.into());
    }

    // The readable paths, after the masks so a root under one is bound back in, and before the
    // writable binds, whose later mount makes a root read-write. `/dev` and `/proc` are the two
    // mounts above, and binding the host's over them would hand back every device and every
    // process.
    for path in readable.unwrap_or_default() {
        if path == std::path::Path::new("/dev") || path == std::path::Path::new("/proc") {
            continue;
        }
        args.push("--ro-bind-try".into());
        args.push(path.into());
        args.push(path.into());
    }

    // The working directory, read-only, after the masks and before the writable binds, and only
    // where reads reach it.
    //
    // Without it a session whose cwd is under a masked directory loses the directory entirely, and
    // bwrap's fallback is silent: `Command::current_dir` chdirs before `execve`, bwrap cannot
    // re-enter that path inside the new root, and it lands the child in `$HOME` instead, while
    // `file_read` and `file_search` run in-process and see the real files.
    //
    // Where reads are confined, only a working directory that lies within the readable paths and
    // still resolves to itself, as a root does. The loop above binds most such directories itself.
    // One under `/dev` it does not, since `/dev` is left to the sandbox's own mount, and without
    // this bind a command there cannot start while the file tools read the directory.
    //
    // One the boundary does not reach (a sub-agent's parent has moved away from it) gets no bind,
    // which would be a second reading of the boundary: the read fence refuses a file there, so a
    // command reads none either. Nor does one a link stands at: the bind follows its source, so
    // where nothing else is mounted at the path, as under `/dev`, the link's target would stand
    // at the working directory whatever the boundary says of it, and where the link itself is
    // mounted bwrap refuses to mount on it and no command starts.
    //
    // `--chdir` below refuses to start a command in a directory the sandbox does not hold. One
    // that a readable path lies beneath it does hold: bwrap makes the directories on the way to a
    // bind, so the command starts there, in a directory that holds nothing but that way down.
    //
    // Read-only because a writable root that happens to be the cwd is bound read-write by the loop
    // below, and a later mount wins.
    //
    // Skipped when the cwd is a masked directory, or an ancestor of one, because the same
    // last-mount-wins rule would otherwise undo every mask above it: a session at `/tmp` would see
    // the host's tmux socket, one at `$XDG_RUNTIME_DIR` the session bus, and one at `/` the host's
    // PIDs. That is the escape `is_system_root` exists to prevent, arriving through the one door it
    // does not guard: it filters the writable roots, and the cwd is bound whether or not it is one.
    //
    // Nothing is lost by skipping it. `--chdir` below is unconditional, and a masked directory
    // still exists inside the sandbox as the empty tmpfs, so the child lands there and sees what
    // the mask intends rather than being relocated to `$HOME`. A path merely under a mask
    // (`/tmp/work`) is not a masked root, so it still gets its bind and still works.
    let reads_reach_cwd = readable.is_none_or(|readable| {
        meka_base::workspace::is_within_roots(cwd, readable)
            && meka_base::workspace::still_resolves_to_itself(cwd)
    });
    if reads_reach_cwd && !meka_base::workspace::is_masked_root(cwd, private) {
        args.push("--ro-bind-try".into());
        args.push(cwd.into());
        args.push(cwd.into());
    }

    for root in writable {
        // `--bind-try`, not `--bind`. A root is canonicalized when the confinement is resolved and
        // mounted a moment later; a concurrent `shell_execute` running `rm -rf` on it in between
        // makes plain `--bind` abort the whole spawn with a bwrap error the model cannot act on.
        // Landlock already degrades the same way (it skips a root it cannot open rather than
        // failing the command), and this is the same rule spelled in bwrap's own vocabulary.
        args.push("--bind-try".into());
        args.push(root.into());
        args.push(root.into());
    }

    // Every directory between a writable root and a private directory under it, bound onto itself
    // so it is a mount point, which cannot be renamed or removed. The masks below are anchored to
    // paths: a command that renamed `~/.local` would carry the credential store out from under the
    // path the next command's mask names, and that command would read it at the new one.
    for directory in meka_base::workspace::pinned_ancestors(writable, private) {
        args.push("--bind-try".into());
        args.push(directory.clone().into());
        args.push(directory.into());
    }

    // Meka's own directories, masked after every bind so they stay hidden under a writable root
    // that contains them: later mounts win, which is what would otherwise let a root at `$HOME`
    // hand `~/.config/meka` and the credential store beside it to a confined shell. See
    // `workspace::private_directories` for what is in the list and why.
    for directory in private {
        args.push("--tmpfs".into());
        args.push(directory.into());
    }

    // Asked for explicitly rather than inherited through the pre-`execve` chdir, so that a cwd
    // bwrap cannot enter is a loud failure the model can read instead of a silent relocation to
    // `$HOME`. Last, so it applies to the mounts above it.
    args.push("--chdir".into());
    args.push(cwd.into());
    args
}

/// The command Bubblewrap execs when the kernel has a usable Landlock: Meka itself, reached as
/// `program`, which enacts the ruleset after bwrap's mounts and then becomes the shell.
///
/// The workspace roots are writable; every mask and `/dev` are scratch. The masks because bwrap
/// already made them writable throwaway space and the layer must not take that back, though a
/// socket from outside that a bind put under one stays out of reach; `/dev` because bwrap's is the
/// private minimal set rather than the host's devices, and refusing an ioctl there would only break
/// pty allocation (`script`, `expect`). Private directories are not passed: the masks hide them,
/// and a walk inside the sandbox would find only empty tmpfs.
#[cfg(target_os = "linux")]
fn inner_confinement_argv(
    program: &std::path::Path,
    writable: &[std::path::PathBuf],
    readable: Option<&[std::path::PathBuf]>,
) -> Vec<std::ffi::OsString> {
    let mut argv: Vec<std::ffi::OsString> = vec![program.into(), "confine".into()];
    for root in writable {
        argv.push("--writable".into());
        argv.push(root.into());
    }
    for path in readable.unwrap_or_default() {
        argv.push("--readable".into());
        argv.push(path.into());
    }
    let mut scratch = bwrap_masks();
    scratch.push("/dev".into());
    for directory in scratch {
        argv.push("--scratch".into());
        argv.push(directory.into());
    }
    argv.push("--".into());
    argv
}

/// The executable that enacts the Landlock layer inside the sandbox: this process's own, opened
/// through `/proc/self/exe`, which names the running image even after the file behind it was
/// replaced or deleted. Bubblewrap execs it through the descriptor rather than a path, so a
/// package upgrade under a running server does not break the shell until a restart.
///
/// An error rather than a fallback to bwrap alone: a command run one layer short would report
/// nothing, and `/proc/self/exe` is unreadable only on a host where `/proc` itself is missing.
#[cfg(target_os = "linux")]
fn inner_layer_executable() -> Result<std::fs::File> {
    #[cfg(test)]
    let opened = INNER_LAYER_EXECUTABLE
        .with(|slot| slot.borrow().as_ref().map(std::fs::File::try_clone))
        .unwrap_or_else(|| std::fs::File::open("/proc/self/exe"));
    #[cfg(not(test))]
    let opened = std::fs::File::open("/proc/self/exe");
    opened.map_err(|error| MekaError::ToolExecution {
        tool_name: "shell_execute".to_string(),
        message: format!(
            "failed to open Meka's own executable for the sandbox's Landlock layer: {error}"
        ),
    })
}

#[cfg(all(test, target_os = "linux"))]
thread_local! {
    /// The executable [`inner_layer_executable`] hands to bwrap under test, when a test has set
    /// one: the built `meka`, since the test binary has no `confine` verb.
    static INNER_LAYER_EXECUTABLE: std::cell::RefCell<Option<std::fs::File>> =
        const { std::cell::RefCell::new(None) };
}

/// `shell_execute` with `[shell].sandbox = false` and no confinement to fall back on, judged by
/// `site`, for a test above that runs a command at a level only a sandbox could hold.
#[cfg(any(test, feature = "testing"))]
pub fn unsandboxed_for_test(site: crate::session::ToolSite) -> Arc<dyn Tool> {
    Arc::new(ExecuteCommandTool {
        #[cfg(windows)]
        windows_grants: Arc::new(meka_base::sandbox::windows::WindowsGrants::default()),
        scope: meka_base::workspace::WriteScope::unconfined(),
        sandbox_capability: meka_base::sandbox::SandboxCapability::Unavailable,
        sandbox_backend: meka_base::config::SandboxBackend::Landlock,
        backend_probe: meka_base::sandbox::BackendProbe::Missing {
            reason: "test fixture".to_string(),
        },
        sandbox_enabled: false,
        site,
    })
}

#[derive(Clone)]
pub(crate) struct ExecuteCommandTool {
    /// The process's workspace-ACE ledger on Windows.
    ///
    /// A handle on the one `process_grants()` singleton, not a per-tool ledger. It reads as a
    /// field because that is how the tool reaches it, and the distinction matters: an ACE is
    /// machine state, so a per-registry ledger would have a sub-agent's teardown revoke the ACEs
    /// its parent is still writing through. Released by `release_process_grants` at process exit
    /// rather than by `Drop`; see [`meka_base::sandbox::windows::WindowsGrants`] for what
    /// that does and does not cover.
    #[cfg(windows)]
    pub(crate) windows_grants: std::sync::Arc<meka_base::sandbox::windows::WindowsGrants>,
    /// The write boundary, shared with `file_write`. The shell derives its sandbox allow-list from
    /// the same [`meka_base::workspace::WriteScope`] the file tools fence against, so the two
    /// cannot disagree about where a write may land.
    pub(crate) scope: meka_base::workspace::WriteScope,
    pub(crate) sandbox_capability: meka_base::sandbox::SandboxCapability,
    /// Backend chosen in config (or auto-resolved), named by the hard-error message in
    /// [`Tool::execute`].
    pub(crate) sandbox_backend: meka_base::config::SandboxBackend,
    /// Probe outcome for [`Self::sandbox_backend`]. Drives the hard-error path at `read` when
    /// the backend isn't usable (bwrap missing, user namespaces denied, etc.). When `Ok(_)`,
    /// [`Self::sandbox_capability`] mirrors the inner capability and the spawn path runs normally.
    pub(crate) backend_probe: meka_base::sandbox::BackendProbe,
    pub(crate) sandbox_enabled: bool,
    pub(crate) site: crate::session::ToolSite,
}

impl ExecuteCommandTool {
    /// Whether a command may be spawned at `permission` given that its confinement `sandboxed` it
    /// or did not. Asked by `execute` ahead of the spawn and by `refusal_at_level` ahead of the
    /// approval prompt, so the two cannot disagree about a refusal approval could never lift.
    ///
    /// `[shell].sandbox = false` unconfines every level. That is right for the levels that never
    /// promised a boundary and wrong for every level that did: left alone it would run the shell
    /// with no confinement while the file tools stayed fenced, so one config key would make the
    /// level mean two different things and the weaker meaning would be the silent one.
    ///
    /// Refused rather than hidden. `required_permission` cannot hide it: `Workspace.allows` is true
    /// for everything by design, because scope is meant to be enforced at the door rather than by
    /// withholding tools. Refusing at that door is the same shape as the write fence, and it can
    /// say what to do about it where a missing tool could not.
    ///
    /// `unrestricted` is the only level whose intent is `Unconfined`; every other level reaching an
    /// unconfined spawn is a configuration that cannot deliver what the level says. Keyed on
    /// `workspace` alone, the sibling case stays open: `[tools.tool_permissions]` overrides a
    /// tool's required level with no floor, so `shell_execute = "read"` plus `[shell].sandbox =
    /// false` would run a plain `sh -c` at `read`, with the full parent environment, since the
    /// scrub is gated on `sandboxed` too.
    fn admit_confinement(&self, permission: Permission, sandboxed: bool) -> Result<()> {
        if permission != Permission::Unrestricted && !sandboxed {
            return Err(MekaError::ToolExecution {
                tool_name: "shell_execute".to_string(),
                message: "`[shell].sandbox = false` leaves nothing to confine this command \
                          below `unrestricted`; set `[shell].sandbox = true`"
                    .to_string(),
            });
        }
        if !sandboxed {
            return Ok(());
        }
        // Configured backend isn't usable on this host: refused with the specific reason and its
        // remedy, which the model reads as the call's error result.
        let Some(reason) = meka_base::sandbox::backend_unavailable_reason(&self.backend_probe)
        else {
            return Ok(());
        };
        let named = meka_base::sandbox::backend_label(self.sandbox_backend, &self.backend_probe)
            .map(|label| format!(" ({label})"))
            .unwrap_or_default();
        let remedy = meka_base::sandbox::backend_remedy(&self.backend_probe)
            .map(|remedy| format!("; {remedy}"))
            .unwrap_or_default();
        Err(MekaError::ToolExecution {
            tool_name: "shell_execute".to_string(),
            message: format!("sandbox backend{named} is unavailable: {reason}{remedy}"),
        })
    }
}

#[async_trait]
impl Tool for ExecuteCommandTool {
    /// A command's exit code and output are its result however it ended, so a failed command's
    /// output goes where the call sent it.
    fn reports_failure_as_output(&self) -> bool {
        true
    }

    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "shell_execute".to_string(),
            description: format!(
                "{} Each call starts in the session's working directory; shell state does not \
                 persist between calls. At restricted levels a suitable sandbox is required. \
                 Background execution keeps `timeout_ms` unchanged. A command that prints more \
                 than {} is stopped.",
                if cfg!(windows) {
                    "Run PowerShell syntax via `powershell.exe -Command`. Do not nest another `powershell -Command`."
                } else {
                    "Run a POSIX shell command via `sh -c`. Use POSIX quoting."
                },
                meka_base::text::format_size(MAX_OUTPUT_BYTES),
            ),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "command": {
                        "type": "string",
                        "description": "The shell command to execute."
                    },
                    "timeout_ms": {
                        "type": "integer",
                        "default": DEFAULT_TIMEOUT.as_millis(),
                        "description": format!(
                            "Timeout in milliseconds. Default: {} ({} seconds).",
                            DEFAULT_TIMEOUT.as_millis(),
                            DEFAULT_TIMEOUT.as_secs(),
                        )
                    },
                    "scratchpad": {
                        "type": "string",
                        "description": "If provided, save the output to the scratchpad under this name instead of returning it inline."
                    }
                },
                "required": ["command"]
            }),
            ..Default::default()
        }
    }

    fn required_permission(&self) -> Permission {
        if self.sandbox_enabled
            && !matches!(
                self.sandbox_capability,
                meka_base::sandbox::SandboxCapability::Unavailable
            )
        {
            Permission::Read
        } else {
            Permission::Unrestricted
        }
    }

    /// The level and the configuration decide whether anything can confine a command; the command
    /// itself and the user's answer do not.
    async fn refusal_at_level(
        &self,
        level: Permission,
        _input: &serde_json::Value,
    ) -> Option<ToolOutput> {
        let confinement = meka_base::sandbox::Confinement::resolve(
            self.sandbox_enabled,
            level,
            &self.scope,
            &self.site.read_scope(),
            &self.site.cwd,
            self.site.network,
        );
        self.admit_confinement(level, confinement.is_sandboxed())
            .err()
            .map(|error| ToolOutput::from_error(&error))
    }

    fn as_detachable(&self) -> Option<&dyn crate::Detachable> {
        Some(self)
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        context: crate::ToolContext,
    ) -> Result<ToolOutput> {
        crate::start_and_run(self, input, context).await
    }
}

#[async_trait]
impl crate::Detachable for ExecuteCommandTool {
    /// The arguments and the confinement the level admits; the run spawns the command, so no
    /// process exists before the call is recorded.
    async fn start(
        &self,
        input: serde_json::Value,
        _context: &crate::ToolContext,
    ) -> Result<crate::Started> {
        let command = require_str(&input, "command", "shell_execute")?;
        let timeout = super::util::optional_u64(&input, "timeout_ms", "shell_execute")?
            .map(std::time::Duration::from_millis)
            .unwrap_or(DEFAULT_TIMEOUT);
        let permission = self.site.permission.get();
        // Three states, resolved once: the run asks the `Confinement` rather than re-deriving "is
        // it sandboxed" from the level, which is how the read-only and workspace-writable cases
        // would drift apart.
        let confinement = meka_base::sandbox::Confinement::resolve(
            self.sandbox_enabled,
            permission,
            &self.scope,
            &self.site.read_scope(),
            &self.site.cwd,
            self.site.network,
        );
        self.admit_confinement(permission, confinement.is_sandboxed())?;
        let tool = self.clone();
        Ok(crate::Started::running(None, move |context| async move {
            tool.run(command, timeout, confinement, context).await
        }))
    }
}

impl ExecuteCommandTool {
    /// Spawn `command` under `confinement`, as admitted, and collect what it printed.
    async fn run(
        &self,
        command: String,
        timeout: std::time::Duration,
        confinement: meka_base::sandbox::Confinement,
        context: crate::ToolContext,
    ) -> Result<ToolOutput> {
        let cancellation = context.cancellation.clone();
        let sandboxed = confinement.is_sandboxed();

        // Windows + AppContainer: the policy is Meka's own model of this call, encoded per
        // command, and the OS enforces it; no ACE is written and no token derived.
        #[cfg(windows)]
        if sandboxed
            && let meka_base::sandbox::SandboxCapability::AppContainer { minor, .. } =
                self.sandbox_capability
        {
            use meka_base::sandbox::appcontainer;
            let drive_roots = appcontainer::drive_roots();
            let private = meka_base::workspace::private_directories(self.scope.directories());
            let policy = appcontainer::policy_for(&appcontainer::PolicyInputs {
                version: (appcontainer::SCHEMA_MAJOR, minor),
                network: meka_base::sandbox::held_network(
                    &self.sandbox_capability,
                    confinement.network(),
                ),
                writable: confinement.writable(),
                readable: confinement.readable(),
                drive_roots: &drive_roots,
                private: &private,
                ui_restrictions: appcontainer::ui_restrictions_here(),
            });
            let relay = OutputRelay::for_call(&context);
            return run_windows_sandboxed(
                &command,
                &meka_base::sandbox::windows::WindowsConfinement::AppContainer(policy),
                self.site.cwd.get(),
                timeout,
                cancellation,
                relay,
            )
            .await;
        }

        // Windows + restricted token: spawn directly via CreateProcessAsUserW with a derived
        // token. This path can't go through tokio::process because the stdlib gives no hook for
        // injecting a custom token.
        #[cfg(windows)]
        if sandboxed
            && matches!(
                self.sandbox_capability,
                meka_base::sandbox::SandboxCapability::RestrictedToken
            )
        {
            // Two different mechanisms, picked by what the level promises. A workspace confinement
            // needs the ACEs in place *before* the token names them, so the grant happens here
            // rather than inside the spawn.
            let windows_confinement = match confinement.writable() {
                [] => meka_base::sandbox::windows::WindowsConfinement::LowIntegrity,
                roots => {
                    // Off the async executor. `ensure` calls `SetNamedSecurityInfoW`, which
                    // propagates the inheritable ACE over the *entire* existing tree -- seconds to
                    // minutes for a large workspace -- synchronously, while holding the ledger
                    // mutex. On a tokio worker that stalls streaming, every other `meka serve`
                    // session, and cancellation. `clippy::await_holding_lock` does not catch this
                    // shape: there is no `.await` inside the lock, just a long blocking syscall.
                    let grants = Arc::clone(&self.windows_grants);
                    let owned: Vec<std::path::PathBuf> = roots.to_vec();
                    let granted = tokio::task::spawn_blocking(move || {
                        for root in &owned {
                            if let Err(error) = grants.ensure(root) {
                                return Err((root.clone(), error));
                            }
                        }
                        Ok(())
                    })
                    .await
                    .map_err(|error| MekaError::ToolExecution {
                        tool_name: "shell_execute".to_string(),
                        message: format!("granting workspace write access panicked: {error}"),
                    })?;

                    if let Err((root, error)) = &granted {
                        return Err(MekaError::ToolExecution {
                            tool_name: "shell_execute".to_string(),
                            message: format!(
                                "failed to make '{}' writable for the sandboxed shell: {}; a \
                                 workspace root on Windows must be a directory Meka owns",
                                root.display(),
                                error
                            ),
                        });
                    }
                    meka_base::sandbox::windows::WindowsConfinement::WriteRestricted(roots.to_vec())
                }
            };
            let relay = OutputRelay::for_call(&context);
            return run_windows_sandboxed(
                &command,
                &windows_confinement,
                self.site.cwd.get(),
                timeout,
                cancellation,
                relay,
            )
            .await;
        }

        // Admitted as sandboxed on the probe, spawned on the capability: the two agree today, and
        // this is what keeps a disagreement from running the command unconfined.
        #[cfg(windows)]
        if sandboxed {
            return Err(unconfinable_command());
        }

        #[cfg(windows)]
        let mut command_builder = {
            // Wrap with the UTF-8 output prelude so pipe output matches what the sandboxed path
            // produces; both on Rust's side this is decoded as UTF-8. Without the wrap, PowerShell
            // 5.1 defaults to the legacy console code page and mangles non-ASCII characters into
            // `?`.
            let wrapped = meka_base::sandbox::wrap_command_with_utf8_output(&command);
            let mut cmd = tokio::process::Command::new("powershell.exe");
            cmd.arg("-NoProfile")
                .arg("-NonInteractive")
                .arg("-Command")
                .arg(&wrapped);
            cmd
        };

        #[cfg(target_os = "macos")]
        let mut command_builder = if sandboxed
            && matches!(
                self.sandbox_capability,
                meka_base::sandbox::SandboxCapability::SandboxExec
            ) {
            let (profile, params) = meka_base::sandbox::seatbelt::sandbox_profile_for(
                confinement.writable(),
                confinement.readable(),
                &meka_base::workspace::private_directories(self.scope.directories()),
                meka_base::sandbox::held_network(&self.sandbox_capability, confinement.network()),
            );
            let mut cmd =
                tokio::process::Command::new(meka_base::sandbox::seatbelt::SANDBOX_EXEC_PATH);
            cmd.arg("-p").arg(&profile);
            // `-D KEY=value` pairs, so a path never has to survive SBPL string quoting.
            cmd.args(&params);
            cmd.arg("sh").arg("-c").arg(&command);
            cmd
        } else if sandboxed {
            // Admitted as sandboxed on the probe, spawned on the capability: the two agree today,
            // and this is what keeps a disagreement from running the command unconfined.
            return Err(unconfinable_command());
        } else {
            let mut cmd = tokio::process::Command::new("sh");
            cmd.arg("-c").arg(&command);
            cmd
        };

        // The executable that enacts the Landlock layer inside Bubblewrap, held open from here to
        // the spawn: the sandbox execs it through the descriptor, which the `pre_exec` below lets
        // through, and the verb closes it again before becoming the command.
        #[cfg(target_os = "linux")]
        let inner_executable: Option<std::fs::File> = match (sandboxed, &self.sandbox_capability) {
            (
                true,
                meka_base::sandbox::SandboxCapability::Bubblewrap {
                    landlock_abi: Some(_),
                    ..
                },
            ) => Some(inner_layer_executable()?),
            _ => None,
        };

        #[cfg(target_os = "linux")]
        let mut command_builder = if sandboxed
            && let meka_base::sandbox::SandboxCapability::Bubblewrap { bwrap_path, .. } =
                &self.sandbox_capability
        {
            // Bubblewrap path: `--ro-bind /` enforces "no writes", `--unshare-*` cuts off PID /
            // user / UTS / IPC views, tmpfs masks over `/run`, `/tmp`, `/var/tmp`, and
            // `$XDG_RUNTIME_DIR` make the dbus and systemd-user sockets unreachable so the agent
            // can't `dbus-send` state-changing methods. The network stays open unless the
            // session's setting is `none`, which unshares it. The Landlock layer inside closes
            // what the masks do not reach: a socket under `$HOME`, the abstract namespace, device
            // ioctls.
            let mut cmd = tokio::process::Command::new(bwrap_path);
            cmd.args(bwrap_args(
                confinement.writable(),
                confinement.readable(),
                &self.site.cwd.get(),
                &meka_base::workspace::private_directories(self.scope.directories()),
                meka_base::sandbox::held_network(&self.sandbox_capability, confinement.network()),
            ));
            cmd.arg("--");
            if let Some(executable) = &inner_executable {
                let program = format!(
                    "/proc/self/fd/{}",
                    std::os::fd::AsRawFd::as_raw_fd(executable)
                );
                cmd.args(inner_confinement_argv(
                    std::path::Path::new(&program),
                    confinement.writable(),
                    confinement.readable(),
                ));
            }
            cmd.arg("sh").arg("-c").arg(&command);
            cmd
        } else if sandboxed
            && !matches!(
                self.sandbox_capability,
                meka_base::sandbox::SandboxCapability::Landlock { .. }
            )
        {
            // Admitted as sandboxed on the probe, spawned on the capability: the two agree today,
            // and this is what keeps a disagreement from running the command unconfined.
            return Err(unconfinable_command());
        } else {
            let mut cmd = tokio::process::Command::new("sh");
            cmd.arg("-c").arg(&command);
            cmd
        };

        // The Landlock dialect's ABI, when this command runs under it.
        #[cfg(target_os = "linux")]
        let landlock_abi: Option<i32> = match (sandboxed, &self.sandbox_capability) {
            (true, meka_base::sandbox::SandboxCapability::Landlock { abi_version }) => {
                Some(*abi_version)
            }
            _ => None,
        };

        // Unix: the child-side steps, run by the door after its own placement and the `setsid`
        // that gives the command a tree of its own. On Linux the Landlock setup runs here, and
        // only for the Landlock dialect: under Bubblewrap the ruleset is enacted inside the
        // sandbox by `meka confine`, after bwrap's mounts, because a domain that handles any
        // filesystem right refuses `mount(2)`.
        #[cfg(unix)]
        let in_child = {
            // Planned here, in the parent, because `pre_exec` runs after `fork` in a
            // single-threaded child where reading the filesystem and allocating are not
            // async-signal-safe.
            // No scratch paths: Landlock alone offers a command no temporary directory, because
            // the only one it could offer is a real directory under the real `/tmp`, and below
            // `unrestricted` Meka writes to nothing but its store. Bubblewrap's tmpfs is the
            // answer for a tool that needs one.
            #[cfg(target_os = "linux")]
            let grants: Vec<meka_base::sandbox::LandlockGrant> = match landlock_abi {
                Some(abi) => meka_base::sandbox::landlock_grants(
                    abi,
                    confinement.writable(),
                    confinement.readable(),
                    &[],
                    &meka_base::workspace::private_directories(self.scope.directories()),
                ),
                None => Vec::new(),
            };
            #[cfg(target_os = "linux")]
            let network =
                meka_base::sandbox::held_network(&self.sandbox_capability, confinement.network());

            move || {
                // The layer's executable rides into Bubblewrap on its descriptor, which stays
                // close-on-exec until here so no other child of Meka inherits it. `fcntl(2)`
                // is async-signal-safe.
                #[cfg(target_os = "linux")]
                if let Some(executable) = &inner_executable
                    && unsafe {
                        libc::fcntl(
                            std::os::fd::AsRawFd::as_raw_fd(executable),
                            libc::F_SETFD,
                            0,
                        )
                    } == -1
                {
                    return Err(std::io::Error::last_os_error());
                }
                #[cfg(target_os = "linux")]
                if let Some(abi) = landlock_abi {
                    // SAFETY: called between `fork` and `exec` with the grants planned above, which
                    // is the contract `apply_landlock` states.
                    unsafe { meka_base::sandbox::apply_landlock(abi, &grants, network) }
                        .map_err(std::io::Error::from_raw_os_error)?;
                }
                Ok(())
            }
        };

        // Scrub env before spawn so secrets in the parent process (`ANTHROPIC_API_KEY`, `AWS_*`,
        // `GITHUB_TOKEN`, …) cannot ride along into a confined child. Sandboxes block writes/IPC
        // but leave the network open, so leaked env is a live exfiltration vector under prompt
        // injection. Only `unrestricted` keeps the full parent environment, and an approved command
        // still runs in its level's sandbox with the scrubbed environment, as
        // `docs/book/src/tools/shell.md` states. The Windows sandboxed branch applies the same
        // scrub inside its own spawn.
        #[cfg(unix)]
        if sandboxed {
            command_builder.env_clear();
            command_builder.envs(meka_base::sandbox::sandbox_child_env());
        }

        // Resolve commands against the agent's per-session cwd, not the process cwd. `/cd` mutates
        // the agent's cwd; this is how it actually reaches the child.
        command_builder.current_dir(self.site.cwd.get());
        command_builder
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());

        // SAFETY: `in_child` makes only async-signal-safe calls over values planned in the parent
        // and allocates nothing.
        #[cfg(unix)]
        let spawned =
            unsafe { meka_base::process::spawn_tree_with_pre_exec(&mut command_builder, in_child) };
        #[cfg(windows)]
        let spawned = meka_base::process::spawn_tree(&mut command_builder);
        let child = spawned.map_err(|error| MekaError::ToolExecution {
            tool_name: "shell_execute".to_string(),
            message: format!("failed to spawn command: {error}"),
        })?;

        let budget = Arc::new(meka_base::process::OutputBudget::new(MAX_OUTPUT_BYTES));
        let finished = meka_base::process::run(
            child,
            command_capture(&budget, OutputRelay::for_call(&context)),
            Some(timeout),
            Some(meka_base::process::Stop::Graceful(&cancellation)),
            DRAIN_TIMEOUT,
        )
        .await
        .map_err(wait_failed)?;
        let drained = DrainedOutput::from(finished.drained);
        match finished.ended {
            meka_base::process::Ended::Stopped => Err(MekaError::Interrupted),
            meka_base::process::Ended::OutputBound => {
                Ok(killed_command_output(&drained, &output_bound_reason()))
            }
            meka_base::process::Ended::TimedOut => Ok(killed_command_output(
                &drained,
                &timed_out_reason(timeout, &budget),
            )),
            meka_base::process::Ended::Exited(status) => {
                Ok(finish_command(&status, &drained, &budget))
            }
        }
    }
}

/// The result of a command that ran to its end: its exit status with what the drains collected.
///
/// The drains may still cross the bound after the exit: a child exits once its last write fits in
/// the pipe, so it can finish within a pipe's worth of the bound and leave the crossing to the
/// drains' collection. That output is cut like a killed command's, and the result says so first,
/// because a clean exit code over an incomplete transcript is the one shape the record must never
/// take.
fn finish_command(
    status: &std::process::ExitStatus,
    drained: &DrainedOutput,
    budget: &meka_base::process::OutputBudget,
) -> ToolOutput {
    if drained.stopped_early {
        tracing::warn!(
            "command output drain stopped after {DRAIN_TIMEOUT:?}; a background process may be \
             holding the pipe open"
        );
    }

    if budget.is_exhausted() {
        let cut = output_cut_note();
        return led_by_reason(drained, &cut).with_metadata(command_exit_metadata(
            status,
            Some(&cut),
            closing_words("", drained.stopped_early),
        ));
    }

    // No output-length truncation here: the agent layer's `persist_oversized_results`
    // auto-persists any oversized result to the scratchpad losslessly. Truncating here would
    // corrupt binary-in-base64 pipelines.
    let exit_code = status.code().unwrap_or(-1);
    let mut output = assemble_command_output(&drained.stdout, &drained.stderr, exit_code);
    if drained.stopped_early {
        append_drain_stopped_note(&mut output);
    }
    output.with_metadata(command_exit_metadata(
        status,
        None,
        closing_words(&exit_words(exit_code), drained.stopped_early),
    ))
}

/// What a command's drains keep: every byte of both streams, within `budget`, relayed to the
/// call's live view when one is open.
fn command_capture(
    budget: &Arc<meka_base::process::OutputBudget>,
    relay: Option<OutputRelay>,
) -> meka_base::process::Capture {
    meka_base::process::Capture {
        stdout: meka_base::process::Keep::Budgeted(Arc::clone(budget)),
        stderr: meka_base::process::Keep::Budgeted(Arc::clone(budget)),
        sink: relay.map(|relay| Arc::new(relay) as Arc<dyn meka_base::process::Sink>),
    }
}

/// The failure of waiting on a command that was started.
fn wait_failed(error: std::io::Error) -> MekaError {
    MekaError::ToolExecution {
        tool_name: "shell_execute".to_string(),
        message: format!("failed to wait for command: {error}"),
    }
}

/// The result of a command Meka killed, at its timeout or at the output bound: the reason, then
/// everything it printed up to the kill. A host rendering a terminal shows "terminated" rather than
/// an exit code.
fn killed_command_output(drained: &DrainedOutput, reason: &str) -> ToolOutput {
    led_by_reason(drained, reason).with_metadata(killed_exit_metadata(
        reason,
        closing_words("", drained.stopped_early),
    ))
}

/// A failed result that states `reason` first and carries what the command printed after it.
///
/// The reason leads because the output can be 64 MiB and every surface shows a result's head (the
/// scratchpad preview, a background outcome, the screen banner), so a reason at the end would be
/// the one line nobody reads; the record holds all of it either way.
fn led_by_reason(drained: &DrainedOutput, reason: &str) -> ToolOutput {
    // A kill or a cut transcript is Meka's verdict on the call, where an exit status is the
    // command's own, so this result reads under the failure label and a failing exit does not.
    let mut text = crate::failure_text(reason);
    let printed = join_streams(&drained.stdout, &drained.stderr);
    if !printed.is_empty() {
        text.push('\n');
        text.push_str(&printed);
    }
    let mut output = ToolOutput::text(text, true);
    if drained.stopped_early {
        append_drain_stopped_note(&mut output);
    }
    output
}

/// Why a command was killed at its timeout, in the words the model and every test read. When the
/// drains also reached the bound while the command died, the result says that too, since the
/// transcript is then cut as well as ended.
fn timed_out_reason(
    timeout: std::time::Duration,
    budget: &meka_base::process::OutputBudget,
) -> String {
    let mut reason = format!("Command timed out after {}ms", timeout.as_millis());
    if budget.is_exhausted() {
        reason.push('\n');
        reason.push_str(&output_cut_note());
    }
    reason
}

/// Why a command was killed at the output bound. Names the bound, so the model reruns with a
/// narrower command rather than a longer timeout.
fn output_bound_reason() -> String {
    format!(
        "Command stopped: its output exceeded {}",
        meka_base::text::format_size(MAX_OUTPUT_BYTES)
    )
}

/// What a result says when the output reached the bound while the command was ending for another
/// reason, or on its own: the transcript stops there, whatever the exit status says.
fn output_cut_note() -> String {
    format!(
        "Output exceeded {}; what the command printed past that point is not included",
        meka_base::text::format_size(MAX_OUTPUT_BYTES)
    )
}

/// The refusal for a command admitted at a level that confines it when no backend can: it fails
/// toward not running, never toward a plain `sh -c`.
fn unconfinable_command() -> MekaError {
    MekaError::ToolExecution {
        tool_name: "shell_execute".to_string(),
        message: "cannot confine the command: no sandbox backend is available at this level"
            .to_string(),
    }
}

/// Upper bound on draining a child's stdout/stderr after it has exited or been killed. A
/// backgrounded grandchild that inherited the pipe write handle can keep the pipe open past the
/// direct child's exit; rather than block the tool call, the drains are told to stop and return
/// what they have, and the result says so.
const DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Forwards a running command's output to the caller's `Events` as it is produced. The sink of both
/// drains, so stdout and stderr land in one stream in arrival order, which is what a terminal
/// shows.
///
/// A read can end inside a multi-byte character, so what each stream has read and not yet relayed
/// waits here for the read that completes it rather than being relayed as replacement characters.
/// What is relayed still covers the whole stream, so the live view is unaffected by how the reads
/// happened to split, and bytes that are no character at all are relayed as the result spells them.
///
/// `None` when no live view is open on the call, in which case the output is only collected.
struct OutputRelay {
    events: Arc<dyn meka_base::ports::Events>,
    tool_call_id: String,
    stdout_pending: std::sync::Mutex<Vec<u8>>,
    stderr_pending: std::sync::Mutex<Vec<u8>>,
}

impl OutputRelay {
    /// The relay for the call `context` runs, or `None` when no live view is open on it; see
    /// [`crate::ToolContext::live_call_id`].
    fn for_call(context: &crate::ToolContext) -> Option<Self> {
        context.live_call_id().map(|tool_call_id| Self {
            events: Arc::clone(&context.events),
            tool_call_id: tool_call_id.to_string(),
            stdout_pending: std::sync::Mutex::default(),
            stderr_pending: std::sync::Mutex::default(),
        })
    }

    async fn send(&self, chunk: String) {
        self.events
            .emit(meka_base::ports::EngineEvent::ToolCallOutputDelta {
                id: self.tool_call_id.clone(),
                chunk,
            })
            .await;
    }
}

#[async_trait]
impl meka_base::process::Sink for OutputRelay {
    async fn receive(&self, stream: meka_base::process::Stream, chunk: &[u8]) {
        let pending = match stream {
            meka_base::process::Stream::Stdout => &self.stdout_pending,
            meka_base::process::Stream::Stderr => &self.stderr_pending,
        };
        let text = {
            let mut pending = meka_base::sync::lock(pending);
            pending.extend_from_slice(chunk);
            let (text, taken) = relayable(&pending);
            pending.drain(..taken);
            text
        };
        if !text.is_empty() {
            self.send(text).await;
        }
    }
}

/// How much a command may print, stdout and stderr together, before Meka stops it.
///
/// Every byte under the bound is kept: in memory while the command runs, then in the scratchpad
/// when the result is too large for the conversation. So a bound is the only thing standing between
/// a command that writes faster than the turn ends (`cat /dev/zero`, a runaway build log) and the
/// process going down with it. Reaching it kills the command and says so, the way the timeout does,
/// rather than dropping part of what was printed: an elided middle is a hole in the record for the
/// operator and the agent alike, and a stopped command is something the agent can rerun narrower.
///
/// Above the largest legitimate outputs measured (a whole `git log -p`, an `ls -lR /usr`, both in
/// the tens of MiB) and well below the runaway cases.
const MAX_OUTPUT_BYTES: usize = 64 * meka_base::text::MIB;

/// The text of `pending` that can be relayed now and the bytes it covers: every complete
/// character, and U+FFFD for each sequence that can never become one, as a lossy decode of the
/// whole stream spells it. A sequence the next read may still complete is left behind; one that
/// is invalid is stepped over, since waiting on it would hold back everything after it.
fn relayable(pending: &[u8]) -> (String, usize) {
    let mut text = String::new();
    let mut taken = 0;
    loop {
        let rest = pending.get(taken..).unwrap_or_default();
        let error = match std::str::from_utf8(rest) {
            Ok(valid) => {
                text.push_str(valid);
                return (text, taken + valid.len());
            }
            Err(error) => error,
        };
        let valid = error.valid_up_to();
        // A verified-UTF-8 prefix, so the lossy decode substitutes nothing; it is the
        // panic-free spelling.
        text.push_str(&String::from_utf8_lossy(
            rest.get(..valid).unwrap_or_default(),
        ));
        taken += valid;
        match error.error_len() {
            Some(invalid) => {
                text.push(char::REPLACEMENT_CHARACTER);
                taken += invalid;
            }
            None => return (text, taken),
        }
    }
}

/// What the two drains returned, and whether they were stopped before the pipes closed.
struct DrainedOutput {
    stdout: String,
    stderr: String,
    /// A grandchild kept a pipe open past [`DRAIN_TIMEOUT`], so the drains were told to stop and
    /// anything printed after that is not in `stdout` or `stderr`.
    stopped_early: bool,
}

impl From<meka_base::process::Drained> for DrainedOutput {
    /// Lossy rather than a hard error: a command that emits a stray non-UTF-8 byte (a progress bar
    /// in a foreign encoding, a binary blob on stderr) should still hand the model everything else
    /// it printed.
    fn from(drained: meka_base::process::Drained) -> Self {
        Self {
            stdout: String::from_utf8_lossy(&drained.stdout.bytes).into_owned(),
            stderr: String::from_utf8_lossy(&drained.stderr.bytes).into_owned(),
            stopped_early: drained.stopped_early,
        }
    }
}

/// Structured exit status for hosts that render a terminal. `ExitStatus::code()` is `None` exactly
/// when a signal ended the process, so the two are read as alternatives rather than both being
/// guessed from the same number. `reason` is what the result's text opens with when Meka cut the
/// output of a command that then exited on its own, and `closing` what it adds after the output.
fn command_exit_metadata(
    status: &std::process::ExitStatus,
    reason: Option<&str>,
    closing: Option<String>,
) -> meka_base::ports::ToolOutputMetadata {
    #[cfg(unix)]
    let signal = {
        use std::os::unix::process::ExitStatusExt;
        status.signal().map(signal_name)
    };
    #[cfg(not(unix))]
    let signal = None;
    meka_base::ports::ToolOutputMetadata::CommandExit {
        exit_code: status.code(),
        signal,
        reason: reason.map(str::to_string),
        closing,
    }
}

/// Symbolic name for the signals a command realistically dies from. The number alone would render
/// as `SIG9` in a client's terminal UI next to a `SIGKILL` we report elsewhere for the same kill,
/// so the two paths have to agree. Numbers outside this set are stable enough nowhere to name.
#[cfg(unix)]
fn signal_name(number: i32) -> String {
    match number {
        libc::SIGHUP => "SIGHUP".to_string(),
        libc::SIGINT => "SIGINT".to_string(),
        libc::SIGQUIT => "SIGQUIT".to_string(),
        libc::SIGABRT => "SIGABRT".to_string(),
        libc::SIGKILL => "SIGKILL".to_string(),
        libc::SIGSEGV => "SIGSEGV".to_string(),
        libc::SIGPIPE => "SIGPIPE".to_string(),
        libc::SIGTERM => "SIGTERM".to_string(),
        other => format!("SIG{other}"),
    }
}

/// Exit status for a command Meka killed, at its timeout or at the output bound. The child is torn
/// down without its status being reaped, so there is nothing to read it from. On Unix the kill
/// really is a signal (to the tree, by [`meka_base::process::run`]); Windows has no signals, and
/// claiming one there would put a name in the client's terminal that never existed on that
/// platform. `reason` is why Meka killed it, as the result's text opens, and `closing` what the
/// text adds after the output.
fn killed_exit_metadata(
    reason: &str,
    closing: Option<String>,
) -> meka_base::ports::ToolOutputMetadata {
    meka_base::ports::ToolOutputMetadata::CommandExit {
        exit_code: None,
        #[cfg(unix)]
        signal: Some("SIGKILL".to_string()),
        #[cfg(not(unix))]
        signal: None,
        reason: Some(reason.to_string()),
        closing,
    }
}

/// Both streams as one text, stderr under its own divider when both have something to show.
fn join_streams(stdout: &str, stderr: &str) -> String {
    let mut text = String::new();
    if !stdout.is_empty() {
        text.push_str(stdout);
    }
    if !stderr.is_empty() {
        if !text.is_empty() {
            text.push_str("\n--- stderr ---\n");
        }
        text.push_str(stderr);
    }
    text
}

/// The line a command's output ends with when it exited with a code other than 0, which a screen
/// stating the code beside the call leaves out of the output.
pub fn exit_line(exit_code: i32) -> String {
    format!("Exit code: {exit_code}")
}

/// What a result's text says of the exit after the command's output: the exit line on a line of
/// its own for a code other than 0, nothing for 0.
fn exit_words(exit_code: i32) -> String {
    if exit_code == 0 {
        String::new()
    } else {
        format!("\n{}", exit_line(exit_code))
    }
}

/// What a result's text adds after the command's own output, as the text carries it: `exit`
/// (see [`exit_words`]), then the note that the output's pipe was left open. `None` when it adds
/// nothing.
fn closing_words(exit: &str, drain_stopped_early: bool) -> Option<String> {
    let mut closing = exit.to_string();
    if drain_stopped_early {
        closing.push_str(&drain_stopped_note());
    }
    (!closing.is_empty()).then_some(closing)
}

fn assemble_command_output(stdout: &str, stderr: &str, exit_code: i32) -> ToolOutput {
    let mut result_text = join_streams(stdout, stderr);
    result_text.push_str(&exit_words(exit_code));

    ToolOutput::text(
        if result_text.is_empty() {
            "(no output)".to_string()
        } else {
            result_text
        },
        exit_code != 0,
    )
}

/// Windows-only: spawn via `CreateProcessAsUserW` with a Low-integrity token, read stdout/stderr
/// from the pipe `File`s, and wait/kill through blocking tasks. Mirrors the timeout/cancellation
/// semantics of the standard path.
///
/// Stdout/stderr are drained on dedicated tasks that start *before* the child wait begins. Without
/// that, a child that writes more than the pipe buffer (1 MiB hinted; smaller if the kernel rounds
/// down) before anyone reads will block in `WriteFile`, the wait never returns, and the whole call
/// times out with truncated output. After the child exits or is killed, the pipe write ends close
/// and the drain tasks terminate at EOF.
///
/// # Drain timeouts
///
/// The job the child runs in ends every process it started, but only when the child is killed or
/// this call returns. A grandchild that inherited the pipe write handles can therefore keep the
/// pipe alive past the direct child's own exit, and the drain tasks would block on `ReadFile`
/// until the job took it. To bound the tool-call wall time the drains are collected under
/// [`DRAIN_TIMEOUT`] and told to stop at it, keeping what they read.
#[cfg(windows)]
async fn run_windows_sandboxed(
    command: &str,
    confinement: &meka_base::sandbox::windows::WindowsConfinement,
    cwd: std::path::PathBuf,
    timeout: std::time::Duration,
    cancellation: tokio_util::sync::CancellationToken,
    relay: Option<OutputRelay>,
) -> Result<ToolOutput> {
    use std::{sync::Arc, time::Duration};

    // Bound the post-kill cleanup wait so a stuck `TerminateProcess` can't hang the tool
    // indefinitely. Two seconds is generous for kernel-side teardown.
    const POST_KILL_TIMEOUT: Duration = Duration::from_secs(2);

    let mut sandboxed =
        meka_base::sandbox::windows::spawn_sandboxed_command(command, confinement, &cwd).map_err(
            |error| MekaError::ToolExecution {
                tool_name: "shell_execute".to_string(),
                message: format!("failed to spawn sandboxed command: {error}"),
            },
        )?;

    let stdout = sandboxed.take_stdout().map(tokio::fs::File::from_std);
    let stderr = sandboxed.take_stderr().map(tokio::fs::File::from_std);

    let child = Arc::new(sandboxed);
    let budget = Arc::new(meka_base::process::OutputBudget::new(MAX_OUTPUT_BYTES));
    let drains = meka_base::process::Drains::start(stdout, stderr, command_capture(&budget, relay));

    let wait_child = Arc::clone(&child);
    // `tokio::select!` requires the future passed to the happy-path branch (`join = ...`) to be
    // polled without consuming ownership of the handle, because the other branches need to move
    // the same handle into `abort_after_timeout` if their future resolves first. Polling `&mut
    // wait_handle` satisfies `JoinHandle`'s `Future` impl (it has a `&mut self`-based `poll`)
    // without committing the move until we know which branch wins.
    let mut wait_handle = tokio::task::spawn_blocking(move || wait_child.wait_blocking());

    // `biased` for the reason `process::run` gives: a bound reached as the child exits is the
    // bound, not a clean exit.
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => {
            if let Err(error) = child.kill() {
                tracing::debug!("failed to kill sandboxed child: {error}");
            }
            abort_after_timeout(wait_handle, POST_KILL_TIMEOUT).await;
            Err(MekaError::Interrupted)
        }
        _ = drains.bound_reached() => {
            if let Err(error) = child.kill() {
                tracing::debug!("failed to kill sandboxed child: {error}");
            }
            abort_after_timeout(wait_handle, POST_KILL_TIMEOUT).await;
            let drained = DrainedOutput::from(drains.collect(DRAIN_TIMEOUT).await);
            Ok(killed_command_output(&drained, &output_bound_reason()))
        }
        _ = tokio::time::sleep(timeout) => {
            if let Err(error) = child.kill() {
                tracing::debug!("failed to kill sandboxed child: {error}");
            }
            abort_after_timeout(wait_handle, POST_KILL_TIMEOUT).await;
            let drained = DrainedOutput::from(drains.collect(DRAIN_TIMEOUT).await);
            Ok(killed_command_output(&drained, &timed_out_reason(timeout, &budget)))
        }
        join = &mut wait_handle => {
            let status = join.map_err(|error| MekaError::ToolExecution {
                tool_name: "shell_execute".to_string(),
                message: format!("wait task panicked: {error}"),
            })?;
            let status = status.map_err(wait_failed)?;
            let drained = DrainedOutput::from(drains.collect(DRAIN_TIMEOUT).await);
            Ok(finish_command(&status, &drained, &budget))
        }
    }
}

/// Abort any pending `JoinHandle` after `timeout`. Used on cancel/timeout cleanup paths where we
/// don't need the task's output, just its termination.
#[cfg(windows)]
async fn abort_after_timeout<T: 'static>(
    mut handle: tokio::task::JoinHandle<T>,
    timeout: std::time::Duration,
) {
    tokio::select! {
        _ = &mut handle => {}
        _ = tokio::time::sleep(timeout) => {
            handle.abort();
        }
    }
}

/// Tell the model that the drains were stopped with a pipe still open, so output printed after
/// that point by whatever held it is not in the result.
fn append_drain_stopped_note(output: &mut ToolOutput) {
    if let Some(meka_base::conversation::ToolResultContent::Text { text }) =
        output.content.last_mut()
    {
        text.push_str(&drain_stopped_note());
    }
}

/// The note [`append_drain_stopped_note`] ends a result's text with, on a line of its own.
fn drain_stopped_note() -> String {
    format!(
        "\n(a background process kept the output pipe open for {} seconds past the command's \
         exit; anything it printed after that is not included)",
        DRAIN_TIMEOUT.as_secs()
    )
}

#[cfg(test)]
mod tests;
