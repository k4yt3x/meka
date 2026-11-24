//! Filesystem sandboxing for read-only command execution.
//!
//! On Linux there are two backends. Bubblewrap (`bwrap --ro-bind /` plus tmpfs masks) is preferred
//! whenever it is installed and its user-namespace smoke test passes, and on a kernel with a usable
//! Landlock the command inside it also runs under Meka's Landlock ruleset, enacted by `meka
//! confine` after bwrap's mounts, so the sockets the masks do not cover and every device ioctl are
//! refused too. Landlock LSM alone is the fallback, and requires ABI v9 (kernel 7.1+), the first
//! with a right over pathname Unix sockets (see
//! `MIN_LANDLOCK_ABI`, which is Linux-only and so deliberately not an intra-doc link: the link
//! would be unresolvable on the two targets where the item does not exist, and CI gates rustdoc on
//! all three). On macOS, uses `sandbox-exec`. On Windows there are two backends: `appcontainer`,
//! a process security environment the OS enforces, preferred where the API exists; and
//! `restricted-token`, under which `read` spawns the child with a duplicated primary token dropped
//! to Low integrity via `SetTokenInformation(TokenIntegrityLevel, …)`, which blocks writes to
//! anything outside the documented Low-integrity surface, while `workspace` uses a
//! `WRITE_RESTRICTED` token plus a per-root capability ACE and deliberately leaves the integrity
//! label alone. Where no backend is usable, sandboxing is unavailable and shell execution at `read`
//! hard-errors rather than running unconfined.
//!
//! **What every backend leaves open**: the network, unless `[permissions].network` narrows it,
//! which each backend holds as far as it can ([`held_network`]): `none` by Bubblewrap unsharing the
//! namespace, Landlock refusing every TCP port from ABI v4 and every UDP port from ABI v10,
//! `sandbox-exec` withholding the outbound rule and the AppContainer granting no network
//! capability, `remote` by the AppContainer's ingress table alone, and nothing by the Windows
//! restricted token; and reads outside the boundary only where `[permissions].confine_reads` is off
//! and the session is a root one, since a sub-agent's reads are confined to its scope on every
//! backend but the restricted token. The boundary these enforce is "this command cannot change the
//! machine", not "this command cannot send anything". Landlock alone also cannot stop a command
//! changing a file's mode, owner, timestamps or extended attributes: no ABI has a right for those,
//! and Bubblewrap's read-only bind is what refuses them.

pub(crate) mod appcontainer;
#[cfg(target_os = "linux")]
mod bubblewrap;
#[cfg(target_os = "linux")]
mod landlock;
pub(crate) mod seatbelt;
#[cfg(target_os = "windows")]
pub(crate) mod windows;

#[cfg(target_os = "linux")]
use self::bubblewrap::*;
#[cfg(target_os = "linux")]
pub(crate) use self::landlock::*;
use crate::config::SandboxBackend;

/// The capability a probe result grants: what the backend can do, or nothing when it is not usable.
pub(crate) fn capability_from_probe(probe: &BackendProbe) -> SandboxCapability {
    match probe {
        BackendProbe::Ok(capability) => capability.clone(),
        _ => SandboxCapability::Unavailable,
    }
}

/// Whether a confined command's reads follow the read boundary under `capability`: every backend
/// but the Windows restricted token, which has no say over reads. What the environment block
/// tells the model, so it is not told the shell reaches what a tool refused.
pub(crate) fn shell_confines_reads(capability: &SandboxCapability) -> bool {
    match capability {
        #[cfg(windows)]
        SandboxCapability::RestrictedToken => false,
        _ => true,
    }
}

/// What a backend holds for a configured network: the value itself where it can, else the next
/// narrower one it can, so a command never reaches more than the setting says. One definition for
/// the spawn, the startup warning and the scope lines, so the three cannot disagree about what a
/// command reaches; `web_fetch` holds the configured value itself, in-process.
///
/// Bubblewrap, Landlock and Seatbelt hold `remote` as `none`: each can cut a command off whole and
/// none can keep it off this machine alone. The restricted token is the documented exception: it
/// has no say over a command's network and nothing is narrower than `none`, so a command under it
/// reaches the host at every setting. An unavailable backend spawns nothing and holds the setting
/// as stated.
pub(crate) fn held_network(
    capability: &SandboxCapability,
    configured: crate::config::Network,
) -> crate::config::Network {
    use crate::config::Network;
    if matches!(capability, SandboxCapability::Unavailable) {
        return configured;
    }
    #[cfg(windows)]
    if matches!(capability, SandboxCapability::RestrictedToken) {
        return Network::Host;
    }
    // Schema 1.1 holds all three settings. 1.0 has no ingress table and so no loopback
    // exemption: a command cannot reach this machine's own addresses, which is `remote`.
    if let SandboxCapability::AppContainer { minor, .. } = capability {
        return if *minor >= appcontainer::SCHEMA_MINOR_WITH_INGRESS || configured != Network::Host {
            configured
        } else {
            Network::Remote
        };
    }
    match configured {
        Network::Host => Network::Host,
        Network::Remote | Network::None => Network::None,
    }
}

/// What a single `shell_execute` call runs under.
///
/// Three states rather than a boolean, because `workspace` is neither of the two a boolean could
/// express: it is not unconfined, and it is not read-only. Folding it into either
/// one fails in a direction that matters. Treated as unconfined, the shell ignores the boundary the
/// file tools enforce; treated as read-only, the level promises writes it never delivers.
///
/// A boolean also hides the asymmetry that makes this dangerous: the absence of confinement is the
/// permissive state, so any code path that forgets a case fails open. An enum makes each case one
/// the compiler asks about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Confinement {
    /// No sandbox. `unrestricted`, or sandboxing turned off in config.
    Unconfined,
    /// Writes nowhere. `none` and `read`. Reads everywhere, or only beneath `readable` when the
    /// read boundary is on.
    ReadOnly {
        readable: Option<Vec<std::path::PathBuf>>,
        network: crate::config::Network,
    },
    /// Writes only beneath the canonical `writable` roots. `workspace`. Reads everywhere, or only
    /// beneath `readable`, which then holds the writable roots too, and the paths a command needs
    /// to run.
    ///
    /// An empty `writable` is meaningful and behaves as [`Self::ReadOnly`]: it means no root
    /// resolved, which happens when the working directory was deleted under a running session.
    Workspace {
        writable: Vec<std::path::PathBuf>,
        readable: Option<Vec<std::path::PathBuf>>,
        network: crate::config::Network,
    },
}

impl Confinement {
    /// What this call runs under, given the config switch, the level and the live scope.
    ///
    /// `permission` is passed in rather than read back off `scope`, even though the scope holds a
    /// handle that would answer. The caller has already read the level once at its enforcement
    /// site, and re-reading it here would make the decision depend on two handles that are only
    /// the same one by convention: a tool wired with a scope built from a different handle would
    /// sandbox against one level while denying against another, and nothing would say so.
    pub(crate) fn resolve(
        sandbox_enabled: bool,
        permission: crate::permission::Permission,
        scope: &crate::workspace::WriteScope,
        reads: &crate::workspace::ReadScope,
        cwd: &crate::workspace::SharedCwd,
        network: crate::config::Network,
    ) -> Self {
        if !sandbox_enabled {
            return Self::Unconfined;
        }
        match permission {
            // Only the level that promises no boundary runs the shell without one. An approved
            // command at any other level runs confined at that level, like an approved write.
            crate::permission::Permission::Unrestricted => Self::Unconfined,
            crate::permission::Permission::Workspace => Self::Workspace {
                writable: scope.confined_to_at(permission, cwd).unwrap_or_default(),
                readable: reads.confined_to_at(permission, cwd),
                network,
            },
            _ => Self::ReadOnly {
                readable: reads.confined_to_at(permission, cwd),
                network,
            },
        }
    }

    /// What this call may reach on the network. The host's for an unconfined call, since nothing
    /// holds a narrower setting there.
    pub(crate) fn network(&self) -> crate::config::Network {
        match self {
            Self::Unconfined => crate::config::Network::Host,
            Self::ReadOnly { network, .. } | Self::Workspace { network, .. } => *network,
        }
    }

    /// Whether a sandbox is applied at all, i.e. anything other than [`Self::Unconfined`].
    pub(crate) fn is_sandboxed(&self) -> bool {
        !matches!(self, Self::Unconfined)
    }

    /// The roots this call may write beneath. Empty for every state but [`Self::Workspace`].
    pub(crate) fn writable(&self) -> &[std::path::PathBuf] {
        match self {
            Self::Workspace { writable, .. } => writable,
            _ => &[],
        }
    }

    /// The roots this call may read beneath, or `None` when it reads everywhere.
    pub(crate) fn readable(&self) -> Option<&[std::path::PathBuf]> {
        match self {
            Self::Unconfined => None,
            Self::ReadOnly { readable, .. } | Self::Workspace { readable, .. } => {
                readable.as_deref()
            }
        }
    }
}

/// Hand back any standing OS-level grant this process placed, before an exit that will not unwind.
///
/// A no-op on every platform but Windows. Landlock, bubblewrap and seatbelt confine a child process
/// and die with it, leaving nothing behind to clean up. The Windows boundary is instead an ACE
/// written onto the user's own directories, which outlives the process unless something takes it
/// back, so it needs a counterpart the others do not.
///
/// Call this immediately before each [`std::process::exit`], which skips destructors: see the call
/// sites in `main.rs` and `server.rs`. A crash or `SIGKILL` still leaves the ACE standing, which
/// `windows::WindowsGrants` documents. Unlinked deliberately: that module is `#[cfg(windows)]`, so
/// an intra-doc link to it fails the rustdoc gate everywhere else.
pub(crate) fn release_process_grants() {
    #[cfg(windows)]
    windows::process_grants().revoke_all();
}

/// What this process learned about the sandbox at startup: the backend it will use, whether it was
/// auto-picked, and the probe of that backend. Computed once by the host's bootstrap, because a
/// probe is a runtime fact about the machine rather than a setting, and it costs a smoke test.
#[derive(Debug, Clone)]
pub(crate) struct SandboxResolution {
    pub(crate) backend: crate::config::SandboxBackend,
    /// True when the backend was auto-resolved (the user pinned nothing). Gates the fallback
    /// startup warning, which must not nag a user who chose the fallback.
    pub(crate) auto_resolved: bool,
    pub(crate) probe: BackendProbe,
    /// The stronger backend auto-resolution passed over, with its probe, so the warnings can say
    /// why; `None` for a pin and for the strongest backend.
    pub(crate) fallback_from: Option<PassedOver>,
}

/// A backend auto-resolution probed and did not pick, with the probe that decided it.
#[derive(Debug, Clone)]
pub(crate) struct PassedOver {
    pub(crate) backend: SandboxBackend,
    pub(crate) probe: BackendProbe,
}

/// Resolve the backend and probe it, when sandboxing is on; a disabled sandbox gets a placeholder
/// probe nothing consults, so subcommands that never touch the shell do not pay the smoke test.
pub(crate) fn resolve_backend(
    configured: Option<crate::config::SandboxBackend>,
    enabled: bool,
) -> SandboxResolution {
    if !enabled {
        return SandboxResolution {
            backend: configured.unwrap_or(crate::config::SandboxBackend::Landlock),
            auto_resolved: false,
            probe: BackendProbe::Missing {
                reason: "sandbox disabled in config".to_string(),
            },
            fallback_from: None,
        };
    }
    resolve_sandbox_backend(configured)
}
/// Resolve the active sandbox backend.
///
/// When the user pinned `[shell].sandbox_backend = "..."` in `config.toml`, that choice is binding,
/// no silent fallback at runtime; an unavailable explicit backend surfaces at use time via the
/// `BackendProbe::Missing` / `UserNamespaceDenied` variants, and one from another platform via
/// `UnsupportedPlatform`, which [`probe_backend`] answers before anything costs.
///
/// When the value is unset (`None`), each platform with a choice probes its strongest backend and
/// picks it if usable, falling back to the other otherwise. The `auto_resolved` flag is propagated
/// so the startup warn helper can nudge the user once toward the stronger one (without nagging
/// users who explicitly pinned the fallback).
pub(crate) fn resolve_sandbox_backend(configured: Option<SandboxBackend>) -> SandboxResolution {
    #[cfg(target_os = "linux")]
    {
        resolve_linux_backend(configured)
    }
    #[cfg(windows)]
    {
        resolve_windows_backend(configured, probe_backend)
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        match configured {
            Some(explicit) => SandboxResolution {
                backend: explicit,
                auto_resolved: false,
                probe: probe_backend(explicit),
                fallback_from: None,
            },
            // `SandboxBackend::Landlock` is a stand-in: this platform has one backend and no value
            // names it, so the field is never consulted here, and `backend_label` names the
            // mechanism in its place wherever a message would print it.
            None => {
                let probe = match detect() {
                    SandboxCapability::Unavailable => BackendProbe::Missing {
                        reason: "no platform sandbox backend available".to_string(),
                    },
                    capability => BackendProbe::Ok(capability),
                };
                SandboxResolution {
                    backend: SandboxBackend::Landlock,
                    auto_resolved: false,
                    probe,
                    fallback_from: None,
                }
            }
        }
    }
}

/// The Linux resolution: Bubblewrap when it probes usable, Landlock otherwise.
#[cfg(target_os = "linux")]
fn resolve_linux_backend(configured: Option<SandboxBackend>) -> SandboxResolution {
    // Probe Bubblewrap only when its result is load-bearing for the resolution: either the user
    // pinned it explicitly, or no value was configured (so the probe decides whether to auto-pick
    // it). When the user pinned Landlock, the Bubblewrap smoke test would be pure waste
    // (~500 ms on every Meka start).
    let (backend, auto_resolved, cached_bubblewrap_probe) = match configured {
        Some(explicit) => (explicit, false, None),
        None => {
            let probe = probe_backend(SandboxBackend::Bubblewrap);
            let picked = match &probe {
                BackendProbe::Ok(_) => SandboxBackend::Bubblewrap,
                _ => SandboxBackend::Landlock,
            };
            (picked, true, Some(probe))
        }
    };
    // The auto-resolve path lands on Landlock only when Bubblewrap probed unusable, and that probe
    // is then the fallback's cause rather than the chosen backend's status.
    let (backend_probe, fallback_from) = match (backend, cached_bubblewrap_probe) {
        (SandboxBackend::Bubblewrap, Some(probe)) => (probe, None),
        (SandboxBackend::Bubblewrap, None) => (probe_backend(SandboxBackend::Bubblewrap), None),
        (SandboxBackend::BubblewrapLandlock, _) => {
            (probe_backend(SandboxBackend::BubblewrapLandlock), None)
        }
        (other, bubblewrap) => (
            probe_backend(other),
            bubblewrap.map(|probe| PassedOver {
                backend: SandboxBackend::Bubblewrap,
                probe,
            }),
        ),
    };
    SandboxResolution {
        backend,
        auto_resolved,
        probe: backend_probe,
        fallback_from,
    }
}

/// The Windows resolution: AppContainer when it probes usable, the restricted token otherwise.
///
/// The probe is a parameter so the resolution can be tested with injected answers on every
/// platform; production passes [`probe_backend`]. A pin probes that backend alone, since the
/// AppContainer probe creates and closes an environment and a user who pinned the token did not
/// ask for that on every start.
#[cfg(any(windows, test))]
fn resolve_windows_backend(
    configured: Option<SandboxBackend>,
    mut probe: impl FnMut(SandboxBackend) -> BackendProbe,
) -> SandboxResolution {
    if let Some(explicit) = configured {
        return SandboxResolution {
            backend: explicit,
            auto_resolved: false,
            probe: probe(explicit),
            fallback_from: None,
        };
    }
    // Auto-pick asks for schema 1.1, whose ingress table is what holds `host` as such; a pin
    // accepts 1.0 and runs `host` as `remote`, which the startup warning says.
    let appcontainer = probe(SandboxBackend::AppContainer);
    if matches!(
        appcontainer,
        BackendProbe::Ok(SandboxCapability::AppContainer { minor, .. })
            if minor >= appcontainer::SCHEMA_MINOR_WITH_INGRESS
    ) {
        return SandboxResolution {
            backend: SandboxBackend::AppContainer,
            auto_resolved: true,
            probe: appcontainer,
            fallback_from: None,
        };
    }
    SandboxResolution {
        backend: SandboxBackend::RestrictedToken,
        auto_resolved: true,
        probe: probe(SandboxBackend::RestrictedToken),
        fallback_from: Some(PassedOver {
            backend: SandboxBackend::AppContainer,
            probe: appcontainer,
        }),
    }
}
/// What kind of `read`-level sandbox is available on this platform. Resolved once at config time
/// and threaded into `tools::shell::ExecuteCommandTool` so the spawn path knows which argv shape
/// and `pre_exec` hook to use.
#[derive(Debug, Clone)]
pub(crate) enum SandboxCapability {
    /// Linux: filesystem-write restriction via Landlock LSM at ABI v9 (kernel 7.1) or newer, with
    /// Meka's own directories hidden by never being covered by a rule and a private scratch
    /// directory per command. v9 is the first ABI with a right over `connect(2)` on a *pathname*
    /// Unix socket; it is handled and granted nowhere, so dbus and systemd-user are out of reach,
    /// which also costs socket-based clients like `docker` and `psql`. An older kernel is refused
    /// rather than warned about. No ABI mediates `chmod(2)`, `chown(2)`, `utime(2)` or
    /// `setxattr(2)`, so a command at `read` can still change a file's metadata; Bubblewrap's
    /// read-only bind is what refuses those, which is why it stays preferred.
    #[cfg(target_os = "linux")]
    Landlock { abi_version: i32 },
    /// Linux: read-only root bind via `bwrap --ro-bind /` plus tmpfs masks over `/tmp`, `/run`,
    /// `/var/tmp`, and `$XDG_RUNTIME_DIR`. Blocks filesystem writes, metadata changes and the
    /// socket-on-disk IPC under the masks; network is unrestricted. `landlock_abi` is the kernel's
    /// Landlock ABI when it clears the layer's own floor (v6, kernel 6.12): the command then also
    /// runs under Meka's ruleset, enacted inside the sandbox by `meka confine`, which closes the
    /// abstract namespace and signals, and from v9 the sockets outside the masks too.
    #[cfg(target_os = "linux")]
    Bubblewrap {
        bwrap_path: std::path::PathBuf,
        landlock_abi: Option<i32>,
    },
    /// macOS: `sandbox-exec` with the hardened SBPL profile defined in
    /// [`seatbelt::SANDBOX_PROFILE_READONLY`]. Blocks filesystem writes and IPC mutation (no
    /// launchd, pasteboard, LaunchServices, etc.); network is unrestricted.
    #[cfg(target_os = "macos")]
    SandboxExec,
    /// Windows: the child runs under a token derived from Meka's own, dropped to Low integrity at
    /// `read` and `WRITE_RESTRICTED` to the workspace roots at `workspace`. Blocks writes outside
    /// those surfaces; it confines neither reads nor the network and cannot hide Meka's store,
    /// which is what the startup warning says when it is the automatic choice.
    #[cfg(target_os = "windows")]
    RestrictedToken,
    /// Windows: the child runs inside a process security environment the OS enforces from a
    /// policy Meka encodes per command (`appcontainer`): reads and writes where the policy grants
    /// them, Meka's directories denied, the network as the policy's tables say, and the UI
    /// restrictions in the spec. `minor` is the negotiated schema minor under major 1. Compiled
    /// everywhere because the policy and `held_network` are judged by it on every platform in
    /// tests.
    #[cfg_attr(
        not(windows),
        allow(dead_code, reason = "constructed only by the Windows probe")
    )]
    AppContainer { minor: u16 },
    /// No sandbox available on this platform / configuration. Shell commands at `read` hard-error
    /// rather than silently bypass the sandbox.
    Unavailable,
}

/// Result of probing a specific sandbox backend at config-resolution time. The probe is run once
/// per Meka launch (twice when the resolver needs to consider both Landlock and Bubblewrap for
/// auto-pick) and cached on `ResolvedConfig.backend_probe`.
#[derive(Debug, Clone)]
pub(crate) enum BackendProbe {
    Ok(SandboxCapability),
    /// The backend's prerequisite is missing: `bwrap` isn't on `$PATH`, the Landlock kernel ABI
    /// isn't supported, etc. The `reason` is plain text and is plumbed into user-facing
    /// warnings/errors verbatim.
    Missing {
        reason: String,
    },
    /// Linux + bubblewrap only: the user-namespace smoke test failed with stderr that matched the
    /// documented denial fingerprints. Stored stderr is truncated to a few KiB. The only
    /// constructor (`smoke_test_bwrap`) is Linux-only, so the variant is dead on other platforms;
    /// the explicit allow lets non-Linux clippy stay clean without hiding regressions on Linux.
    #[cfg_attr(
        not(target_os = "linux"),
        allow(dead_code, reason = "constructed only by the Linux bwrap smoke test")
    )]
    UserNamespaceDenied {
        stderr: String,
    },
    /// The asked-for backend is another platform's: a `config.toml` shared across machines pins a
    /// value this one has no mechanism for.
    UnsupportedPlatform,
}

/// Snapshot of the sandbox-relevant config slice. Carried by components that need to emit the
/// sandbox warns (`warn_if_sandbox_issues`) without depending on the whole `ResolvedConfig`.
#[derive(Clone)]
pub(crate) struct SandboxState {
    pub(crate) enabled: bool,
    /// `[permissions].confine_reads`, warned about where the backend's shell cannot hold it.
    pub(crate) confine_reads: bool,
    /// `[permissions].network`, warned about where the backend holds it as another value.
    pub(crate) network: crate::config::Network,
    pub(crate) backend: crate::config::SandboxBackend,
    pub(crate) auto_resolved: bool,
    pub(crate) probe: BackendProbe,
    /// See [`SandboxResolution::fallback_from`].
    pub(crate) fallback_from: Option<PassedOver>,
}

impl SandboxState {
    pub(crate) fn new(
        enabled: bool,
        confine_reads: bool,
        network: crate::config::Network,
        resolution: &SandboxResolution,
    ) -> Self {
        Self {
            enabled,
            confine_reads,
            network,
            backend: resolution.backend,
            auto_resolved: resolution.auto_resolved,
            probe: resolution.probe.clone(),
            fallback_from: resolution.fallback_from.clone(),
        }
    }
}

/// Where in the Meka lifecycle the sandbox-state check is happening. The "stronger sandbox
/// available" nudge (Warn 2) only fires at startup; "backend unavailable" (Warn 1) fires at every
/// relevant boundary because the user needs to know shell at `read` is broken right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WarnContext {
    /// Once-per-launch warn during `ResolvedConfig` construction or agent setup. Both Warn 1 and
    /// Warn 2 fire here.
    Startup,
    /// Initial permission level was `Read` at `meka --permission read` launch. Only Warn 1 fires.
    InitialReadLevel,
    /// User pressed Shift+Tab and cycled into `Read`. Only Warn 1 fires.
    ReadModeEntry,
    /// `meka tool list` probed the sandbox to print `shell_execute` at the level a session here
    /// would need. Only Warn 1 fires: it is the reason the row reads `unrestricted`.
    ToolListing,
}

/// Emit any relevant sandbox warnings for the configured backend state.
///
/// * **Warn 1** (backend unavailable): probe failed and `sandbox = true`. Shell commands at `read`
///   will hard-error at use time, so the user is told up front. Re-emitted at every lifecycle
///   boundary.
/// * **Warn 2** (could be stronger): the user has not pinned a backend and the platform's weaker
///   one was auto-picked because the stronger was not usable. Names what the weaker one gives up,
///   with an explicit escape hatch (pin it to suppress). Startup only.
pub(crate) fn warn_if_sandbox_issues(state: &SandboxState, context: WarnContext) {
    if !state.enabled {
        return;
    }

    let label = backend_label(state.backend, &state.probe);
    if let Some(reason) = backend_unavailable_reason(&state.probe) {
        let named = label.map(|label| format!("{label}: ")).unwrap_or_default();
        // Under auto-resolution the stronger backend was probed too and found unusable, so its
        // reason is given beside this one and no value is named: neither would work. Under a pin
        // the other backend was not probed and may well work.
        let passed_over = state
            .fallback_from
            .as_ref()
            .filter(|_| state.auto_resolved)
            .and_then(|passed| {
                backend_unavailable_reason(&passed.probe)
                    .map(|reason| format!("; {}: {reason}", passed.backend))
            })
            .unwrap_or_default();
        let remedy = if passed_over.is_empty() {
            backend_remedy(&state.probe)
                .map(|remedy| format!("; {remedy}"))
                .unwrap_or_default()
        } else {
            String::new()
        };
        tracing::warn!(
            "no usable `read` sandbox ({named}{reason}{passed_over}); shell commands at `read` \
             fail{remedy}"
        );
        return;
    }

    if context != WarnContext::Startup {
        return;
    }

    // Every usable backend has a name: a platform with values names the value, and one without
    // names its mechanism.
    let label = label.unwrap_or("the platform sandbox");
    let capability = capability_from_probe(&state.probe);

    // A warning, once, where the backend cannot hold the configured value as such: a command runs
    // under what the backend holds, `web_fetch` under the value itself, and the value to set is
    // named where one silences the warning. The restricted token holds nothing narrower than the
    // host, so there the warning says which tool the setting still reaches.
    let configured = state.network;
    let held = held_network(&capability, configured);
    if held != configured {
        if held.narrowest(configured) == held {
            tracing::warn!(
                "`[permissions].network = \"{configured}\"` is held as `{held}` by {label}; set \
                 `[permissions].network = \"{held}\"` to silence this warning"
            );
        } else {
            tracing::warn!(
                "`[permissions].network = \"{configured}\"` holds for `web_fetch` only: the \
                 {label} backend cannot cut a command off the network"
            );
        }
    }

    // The same, once, for the read boundary: the file tools keep it, a command under this backend
    // does not, and the environment block tells the model so.
    if state.confine_reads && !shell_confines_reads(&capability) {
        tracing::warn!(
            "`[permissions].confine_reads` holds for the file tools only: the {label} backend \
             cannot confine a command's reads"
        );
    }

    // Quiet once the backend is pinned: a user who wrote the fallback into the config chose it
    // over the stronger backend, and the shell page documents what that accepts.
    if state.auto_resolved
        && let Some(warning) = fallback_warning(state.backend, state.fallback_from.as_ref())
    {
        tracing::warn!("{warning}");
    }
}

/// What the platform's automatic fallback gives up and the pin that accepts it, or `None` for a
/// backend that is the platform's strongest. `fallback_from` is the stronger backend's probe,
/// which on Windows tells a build without the API from one whose API speaks schema 1.0, where
/// AppContainer is usable under a pin. Judged by `cfg!` rather than `cfg` so the function has the
/// same shape on macOS, where no backend is a fallback.
fn fallback_warning(backend: SandboxBackend, fallback_from: Option<&PassedOver>) -> Option<String> {
    if cfg!(target_os = "linux") && backend == SandboxBackend::Landlock {
        // Metadata changes are named because no Landlock ABI mediates them and nothing else would
        // say so: `chmod 777` on a credential file succeeds at `read`, and Bubblewrap's read-only
        // bind is what refuses it.
        Some(
            "sandboxing with Landlock because Bubblewrap is unavailable; Landlock cannot stop a \
             command changing a file's mode, owner, timestamps or attributes; pin \
             `[shell].sandbox_backend` to 'landlock' to silence this warning"
                .to_string(),
        )
    } else if cfg!(windows) && backend == SandboxBackend::RestrictedToken {
        // Integrity levels stop a Low-integrity process writing up, not reading up, so the token
        // cannot hide Meka's own store from a command at `read` the way the AppContainer deny list
        // and the Bubblewrap and Seatbelt masks do, and it has no say over reads or the network.
        let gives_up = "the token cannot hide Meka's store, confine a command's reads or cut a \
                        command off the network";
        Some(match fallback_from.map(|passed| &passed.probe) {
            Some(BackendProbe::Ok(SandboxCapability::AppContainer { minor })) => format!(
                "sandboxing with the restricted token because this build's AppContainer speaks \
                 schema 1.{minor}, which holds `host` as `remote`; {gives_up}; pin \
                 `[shell].sandbox_backend` to 'appcontainer' to run under it anyway, or to \
                 'restricted-token' to silence this warning"
            ),
            _ => format!(
                "sandboxing with the restricted token because AppContainer is unavailable; \
                 {gives_up}; pin `[shell].sandbox_backend` to 'restricted-token' to silence this \
                 warning"
            ),
        })
    } else {
        None
    }
}

/// Human-readable reason a backend probe failed, or `None` when the probe is `Ok`. Used by both the
/// startup `warn!` path ([`warn_if_sandbox_issues`]) and the lazy hard-error path in
/// `src/tools/shell.rs` so the two surfaces stay in sync.
pub(crate) fn backend_unavailable_reason(probe: &BackendProbe) -> Option<String> {
    match probe {
        BackendProbe::Ok(_) => None,
        BackendProbe::Missing { reason } => Some(reason.clone()),
        BackendProbe::UserNamespaceDenied { stderr } => {
            let first_line = stderr.lines().next().unwrap_or("").trim();
            if first_line.is_empty() {
                Some("user namespaces are denied on this host".to_string())
            } else {
                Some(format!(
                    "user namespaces are denied on this host ({first_line})"
                ))
            }
        }
        BackendProbe::UnsupportedPlatform => {
            let takes = SandboxBackend::ON_THIS_PLATFORM
                .iter()
                .map(|backend| backend.name())
                .collect::<Vec<_>>();
            let takes = if takes.is_empty() {
                "none".to_string()
            } else {
                takes.join(", ")
            };
            Some(format!(
                "not a sandbox backend on {PLATFORM_NAME}, which takes {takes}"
            ))
        }
    }
}

/// This platform, as the refusal of another platform's backend names it.
const PLATFORM_NAME: &str = if cfg!(target_os = "linux") {
    "Linux"
} else if cfg!(target_os = "macos") {
    "macOS"
} else if cfg!(windows) {
    "Windows"
} else {
    "this platform"
};

/// The one mechanism a platform without backend values has, named where a message would otherwise
/// print the resolver's stand-in; `None` where the platform has none.
const PLATFORM_MECHANISM: Option<&str> = if cfg!(target_os = "macos") {
    Some("sandbox-exec")
} else {
    None
};

/// What a message calls the backend: the value's own name on a platform that takes values, and
/// for a value from another platform (a pin the user wrote) everywhere; on a platform that takes
/// none, its one mechanism, since the resolver carries a stand-in there that no user wrote. `None`
/// on a platform with neither.
pub(crate) fn backend_label(backend: SandboxBackend, probe: &BackendProbe) -> Option<&'static str> {
    if !SandboxBackend::ON_THIS_PLATFORM.is_empty()
        || matches!(probe, BackendProbe::UnsupportedPlatform)
    {
        return Some(backend.display_name());
    }
    PLATFORM_MECHANISM
}

/// What fixes an unusable backend, appended to the startup warning and the shell's hard error, or
/// `None` where no setting can: macOS has one backend and no value for it, so only a pin from
/// another platform is fixable there.
pub(crate) fn backend_remedy(probe: &BackendProbe) -> Option<&'static str> {
    match probe {
        BackendProbe::Ok(_) => None,
        BackendProbe::UnsupportedPlatform if SandboxBackend::ON_THIS_PLATFORM.is_empty() => {
            Some("unset `[shell].sandbox_backend`")
        }
        _ if SandboxBackend::ON_THIS_PLATFORM.is_empty() => None,
        _ => Some("set `[shell].sandbox_backend` to a usable one"),
    }
}

/// Probe a specific sandbox backend.
///
/// The one function every pin reaches, so this is where a value from another platform is refused,
/// ahead of anything that costs. The arms are the authority on which values this platform takes;
/// [`SandboxBackend::ON_THIS_PLATFORM`] names the same set for the messages, and a test holds the
/// two in step. macOS has no value, so a pin there is always refused and its one backend is reached
/// by leaving the field unset.
pub(crate) fn probe_backend(
    #[cfg_attr(
        not(any(target_os = "linux", windows)),
        allow(unused_variables, reason = "no value is this platform's")
    )]
    backend: SandboxBackend,
) -> BackendProbe {
    #[cfg(target_os = "linux")]
    {
        match backend {
            SandboxBackend::Landlock => probe_landlock(),
            SandboxBackend::Bubblewrap => probe_bubblewrap(),
            SandboxBackend::BubblewrapLandlock => {
                require_landlock_layer(probe_bubblewrap(), landlock_abi_or_errno())
            }
            SandboxBackend::AppContainer | SandboxBackend::RestrictedToken => {
                BackendProbe::UnsupportedPlatform
            }
        }
    }
    #[cfg(windows)]
    {
        match backend {
            // Token-integrity APIs are available on every supported Windows version. No runtime
            // probe is needed.
            SandboxBackend::RestrictedToken => BackendProbe::Ok(SandboxCapability::RestrictedToken),
            SandboxBackend::AppContainer => appcontainer::probe(),
            SandboxBackend::Landlock
            | SandboxBackend::Bubblewrap
            | SandboxBackend::BubblewrapLandlock => BackendProbe::UnsupportedPlatform,
        }
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        BackendProbe::UnsupportedPlatform
    }
}

/// The probe for `bubblewrap-landlock`: Bubblewrap's own, refused when the kernel cannot supply
/// the layer inside it. `kernel` is the Landlock probe's answer, so the reason can say whether a
/// newer kernel or a boot parameter is the remedy. A refusal of Bubblewrap itself passes through
/// unchanged, since that is the earlier problem.
///
/// Pure, so the refusals can be exercised on a host whose kernel has the layer.
#[cfg(target_os = "linux")]
pub(crate) fn require_landlock_layer(
    probe: BackendProbe,
    kernel: Result<i32, i32>,
) -> BackendProbe {
    match probe {
        BackendProbe::Ok(SandboxCapability::Bubblewrap {
            landlock_abi: None, ..
        }) => {
            let reason = match kernel {
                Ok(abi_version) => format!(
                    "Landlock ABI v{abi_version} cannot supply the layer inside Bubblewrap; \
                     v{MIN_LAYER_LANDLOCK_ABI} (Linux 6.12+) is required"
                ),
                Err(libc::EOPNOTSUPP) => "Landlock is built into this kernel but disabled at \
                                          boot, so Bubblewrap has no layer inside; add `landlock` \
                                          to the kernel's `lsm=` list"
                    .to_string(),
                Err(_) => "this kernel has no Landlock for the layer inside Bubblewrap (needs \
                           Linux 6.12+)"
                    .to_string(),
            };
            BackendProbe::Missing { reason }
        }
        other => other,
    }
}

/// The strongest sandbox available right now. The production entry on a platform with one backend
/// and no value for it; elsewhere production takes the backend `ResolvedConfig` settled from
/// `[shell].sandbox_backend`, `--sandbox-backend` and `MEKA_SANDBOX_BACKEND`, and only tests reach
/// for whatever capability the host happens to support.
#[cfg(any(test, not(any(target_os = "linux", windows))))]
pub(crate) fn detect() -> SandboxCapability {
    #[cfg(target_os = "linux")]
    {
        // Routed through the probe rather than the raw syscall so the `MIN_LANDLOCK_ABI` policy is
        // applied in exactly one place: a test asking "what sandbox does this host have?" must get
        // the same answer production would act on, or it would happily exercise an ABI Meka
        // refuses.
        if let BackendProbe::Ok(capability) = probe_landlock() {
            return capability;
        }
    }

    #[cfg(target_os = "macos")]
    {
        if std::path::Path::new("/usr/bin/sandbox-exec").exists() {
            return SandboxCapability::SandboxExec;
        }
    }

    #[cfg(target_os = "windows")]
    let detected = SandboxCapability::RestrictedToken;
    #[cfg(not(target_os = "windows"))]
    let detected = SandboxCapability::Unavailable;
    detected
}

/// PowerShell prelude that switches `$OutputEncoding` and `[Console]::OutputEncoding` to UTF-8. See
/// [`wrap_command_with_utf8_output`] for why this is necessary.
///
/// Guarded on the language mode, and belt-and-braces wrapped in `try`/`catch`, because a
/// `WRITE_RESTRICTED` token puts PowerShell into **ConstrainedLanguage** mode, where setting a
/// property on a non-core type is refused: "Property setting is supported only on core types in
/// this language mode." Unguarded, that error is printed to stderr ahead of every shell command at
/// `workspace` on Windows, which the model reads as the command having failed. `unrestricted` and
/// `read` both report `FullLanguage`, and only the restricted token constrains it, so this is a
/// cost of the workspace boundary rather than a property of the host.
///
/// Skipping it means output at `workspace` is decoded with the host's legacy code page, so
/// non-ASCII may be mangled there. A wrong character beats an error on every line, and there is no
/// other way to reach the encoding from inside ConstrainedLanguage.
#[cfg_attr(
    not(target_os = "windows"),
    allow(dead_code, reason = "called only on Windows; the tests run everywhere")
)]
const POWERSHELL_UTF8_PRELUDE: &str = "if($ExecutionContext.SessionState.LanguageMode -eq 'FullLanguage'){try{\
     [Console]::OutputEncoding=[System.Text.Encoding]::UTF8;\
     $OutputEncoding=[System.Text.Encoding]::UTF8}catch{}};";

/// Prepend the UTF-8 encoding prelude to a PowerShell command. Used by both the sandboxed and
/// non-sandboxed Windows `shell_execute` paths so pipe output is always decoded as UTF-8 on the
/// Rust side regardless of the console's legacy code page.
#[cfg_attr(
    not(target_os = "windows"),
    allow(dead_code, reason = "called only on Windows; the tests run everywhere")
)]
pub(crate) fn wrap_command_with_utf8_output(command: &str) -> String {
    let mut wrapped = String::with_capacity(POWERSHELL_UTF8_PRELUDE.len() + command.len() + 1);
    wrapped.push_str(POWERSHELL_UTF8_PRELUDE);
    wrapped.push(' ');
    wrapped.push_str(command);
    wrapped
}

/// Quote a single command-line argument per Windows `CommandLineToArgvW` rules. Mirrors the
/// algorithm used by `std::process::Command` on Windows.
///
/// This is the correct encoding for any program that parses its command line with
/// `CommandLineToArgvW`, including `powershell.exe`, which is what the Low-integrity sandbox
/// invokes. It is **not** the correct encoding for `cmd.exe /C` (cmd treats `\` literally); don't
/// apply this to cmd command bodies.
///
/// Compiled on every platform even though the rules are Windows-specific: the implementation is
/// pure string manipulation, so unit tests run on Linux/macOS without an `#[cfg(target_os =
/// "windows")]` gate (the `cfg_attr` below just silences the dead-code warning off-Windows).
#[cfg_attr(
    not(target_os = "windows"),
    allow(dead_code, reason = "called only on Windows; the tests run everywhere")
)]
pub(crate) fn quote_command_arg(arg: &str) -> String {
    if !arg.is_empty()
        && !arg
            .chars()
            .any(|c| matches!(c, ' ' | '\t' | '\n' | '\u{000B}' | '"'))
    {
        return arg.to_string();
    }

    let mut quoted = String::from("\"");
    let mut pending_backslashes: usize = 0;
    for c in arg.chars() {
        match c {
            '\\' => {
                pending_backslashes += 1;
            }
            '"' => {
                // Double the run of backslashes, then emit an escaped quote.
                for _ in 0..(pending_backslashes * 2 + 1) {
                    quoted.push('\\');
                }
                pending_backslashes = 0;
                quoted.push('"');
            }
            _ => {
                for _ in 0..pending_backslashes {
                    quoted.push('\\');
                }
                pending_backslashes = 0;
                quoted.push(c);
            }
        }
    }
    // Any trailing backslashes must be doubled so the closing quote is not escaped by them.
    for _ in 0..(pending_backslashes * 2) {
        quoted.push('\\');
    }
    quoted.push('"');
    quoted
}

/// Curated env-var set for a sandboxed shell child. Applied via `Command::env_clear()` +
/// `Command::envs(...)` before spawn so it covers Bubblewrap, Landlock, Seatbelt, and the Windows
/// Low-integrity path uniformly without per-backend flag plumbing.
///
/// Sandboxes at `read` still allow outbound network (curl, dns, etc.), so a leaked secret in env
/// (`ANTHROPIC_API_KEY`, `AWS_SECRET_ACCESS_KEY`, `GITHUB_TOKEN`, …) is a live exfiltration vector
/// under prompt injection. Stripping the env at spawn time closes that gap without touching what
/// the sandbox itself enforces.
///
/// **Unix** uses an explicit allow-list (small, curated). Unknown vars are dropped; `EDITOR`,
/// `PAGER`, `BAT_THEME`, etc. don't survive into shells at `read`. Users who need a specific var
/// should switch to `unrestricted` (trusted-operation path; no scrubbing applies).
///
/// **Windows** uses a heuristic deny-list ([`is_sensitive_env_name`]) because PowerShell pulls in a
/// long tail of system vars (`PSModulePath`, `APPDATA`, `ProgramFiles`, etc.) that do not fit a
/// tidy allow-list; an allow-list breaks core cmdlets.
pub(crate) fn sandbox_child_env() -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    std::env::vars_os()
        .filter(|(name_os, _)| match name_os.to_str() {
            Some(name) => keep_sandbox_env_var(name),
            // A name that is not UTF-8 is dropped on purpose, and only the name. Both filters below
            // decide by matching text, so a name they cannot read is one they cannot rule out, and
            // Windows' arm is a deny-list: passing an unexaminable name through would be the one
            // direction that fails open. Values are a different question and go through
            // `encode_wide` untouched, since the destination block is UTF-16 natively.
            None => false,
        })
        .collect()
}

#[cfg(unix)]
fn keep_sandbox_env_var(name: &str) -> bool {
    // Exact-match allow-list. Names that an empty-env `sh -c …` typically needs to function: `PATH`
    // so commands resolve, `HOME` for tools that read `~/.config`, locale so `grep`/`sort` don't
    // mangle non-ASCII, etc.
    const ALLOW_EXACT: &[&str] = &[
        "PATH",
        "HOME",
        "USER",
        "LOGNAME",
        "SHELL",
        "PWD",
        "TERM",
        "COLORTERM",
        "LANG",
        "TMPDIR",
        "TMP",
        "TEMP",
    ];
    // How the machine reaches the network at all, on a host that does not route directly. A child
    // that cannot see these connects to nothing and reports a TLS or DNS failure that names none of
    // the real cause, which for an MCP server means it starts, registers its tools, and then fails
    // every call. None of them grants authority: they say where to go and whom to trust, and the
    // child was going to make the request either way.
    //
    // Deliberately not extended to `SSH_AUTH_SOCK` (a live credential agent), `NODE_OPTIONS` (which
    // takes `--require`, i.e. arbitrary code), or the import-path family `PYTHONPATH` / `NODE_PATH`
    // / `VIRTUAL_ENV`, which redirect what a program loads. A server that needs one of those takes
    // it explicitly through `${VAR}` in its own `[[mcp.servers]] env` table, where the user has
    // said so.
    const ALLOW_NETWORK: &[&str] = &[
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "NO_PROXY",
        "http_proxy",
        "https_proxy",
        "no_proxy",
        "ALL_PROXY",
        "all_proxy",
        "SSL_CERT_FILE",
        "SSL_CERT_DIR",
        "REQUESTS_CA_BUNDLE",
        "CURL_CA_BUNDLE",
        "NODE_EXTRA_CA_CERTS",
    ];
    // Prefix allow-list keeps the LC_* / XDG_* families future-proof without enumerating each var.
    // Locale (`LC_ALL`, `LC_CTYPE`, `LC_MESSAGES`, …) and XDG paths (`XDG_RUNTIME_DIR`,
    // `XDG_CONFIG_HOME`, …) are both legitimately broad.
    const ALLOW_PREFIX: &[&str] = &["LC_", "XDG_"];

    if ALLOW_EXACT.contains(&name) || ALLOW_NETWORK.contains(&name) {
        return true;
    }
    if ALLOW_PREFIX.iter().any(|prefix| name.starts_with(prefix)) {
        return true;
    }
    // Apple frameworks (CFString, foundation, etc.) read this to pick a text encoding; dropping it
    // makes some CLIs misbehave with no useful error.
    #[cfg(target_os = "macos")]
    if name == "__CF_USER_TEXT_ENCODING" {
        return true;
    }
    false
}

#[cfg(windows)]
fn keep_sandbox_env_var(name: &str) -> bool {
    !is_sensitive_env_name(name)
}

#[cfg(not(any(unix, windows)))]
fn keep_sandbox_env_var(_name: &str) -> bool {
    // No sandbox is reachable on other platforms (SandboxCapability::Unavailable hard-errors at use
    // time), so this filter is never exercised. Pass through for completeness.
    true
}

/// Heuristic match for variable names that commonly carry credentials or point to
/// credential-bearing resources (SSH agent socket, kubeconfig, `.netrc`, GPG home, etc.).
/// Case-insensitive substring match on a list of credential-shaped markers plus prefix match on
/// known provider / service / database namespaces.
///
/// Tuned to be **aggressive on false positives** (a legitimate `GITHUB_ACTOR` is dropped alongside
/// `GITHUB_TOKEN`, `SLACK_CHANNEL` alongside `SLACK_WEBHOOK_URL`) because the downside of a
/// missing env var is a confusing tool error the user can recover from, while the downside of a
/// leaked secret is a live exfiltration channel.
///
/// Used by the Windows arm of [`sandbox_child_env`]; not consulted on Unix, where the curated
/// allow-list already drops every var by default. Lives at module scope (not inside `windows`)
/// so its tests exercise both platforms in CI; the function is pure string manipulation with no
/// Windows-specific dependency.
#[cfg_attr(
    unix,
    allow(dead_code, reason = "called only on Windows; the tests run everywhere")
)]
pub(crate) fn is_sensitive_env_name(name: &str) -> bool {
    const SENSITIVE_SUBSTRINGS: &[&str] = &[
        // Credential-shaped name fragments.
        "TOKEN",
        "SECRET",
        "PASSWORD",
        "PASSWD",
        "PASSPHRASE",
        "API_KEY",
        "APIKEY",
        "PRIVATE_KEY",
        "BEARER",
        "CREDENTIAL",
        "SESSION_KEY",
        "ACCESS_KEY",
        // Broader `_KEY` catches `SIGNING_KEY`, `ENCRYPTION_KEY`, `DEPLOY_KEY`, `MASTER_KEY`, etc.
        // without enumerating each.
        "_KEY",
        // Specific names that don't share a credential-shaped fragment but point to credentials,
        // sockets, or other exfil-relevant resources. Substring (not exact) match so derivatives
        // like `WSL_SSH_AUTH_SOCK` are also caught.
        "SSH_AUTH_SOCK",
        "SSH_ASKPASS",
        "GIT_ASKPASS",
        "GIT_SSH_COMMAND",
        "KUBECONFIG",
        "GNUPGHOME",
        "NETRC",
        // Code-execution vectors, which the Unix allow-list refuses by name, and the two arms
        // implement one policy. They are not credentials; they are ways to make an ordinary
        // command run something else: `NODE_OPTIONS` takes `--require`, `PYTHONPATH` /
        // `NODE_PATH` prepend an import path, and `PIP_INDEX_URL` redirects where a package is
        // fetched from. The values come from Meka's own parent environment, so this is not an
        // escalation the agent can drive, but the sandboxed child is exactly the place where "the
        // same command, quietly doing something else" is worth refusing.
        "NODE_OPTIONS",
        "NODE_PATH",
        "PYTHONPATH",
        "PYTHONSTARTUP",
        "VIRTUAL_ENV",
        "PIP_INDEX_URL",
    ];
    const SENSITIVE_PREFIXES: &[&str] = &[
        // Agent / first-party.
        "ANTHROPIC_",
        "OPENAI_",
        "CLAUDE_",
        "MEKA_",
        // Major clouds.
        "AWS_",
        "GCP_",
        "GOOGLE_",
        "AZURE_",
        // Source control / CI.
        "GITHUB_",
        "GITLAB_",
        // Model hubs / AI APIs.
        "HF_",
        "HUGGINGFACE_",
        "OPENROUTER_",
        "GROQ_",
        "MISTRAL_",
        "COHERE_",
        "REPLICATE_",
        "TOGETHER_",
        "FIREWORKS_",
        // Package registries.
        "NPM_",
        "PYPI_",
        "CARGO_REGISTRY_",
        "DOCKER_",
        // Database connection strings often embed credentials.
        "DATABASE_",
        "POSTGRES_",
        "MYSQL_",
        "MONGO_",
        "REDIS_",
        // PaaS / hosting providers with API tokens.
        "STRIPE_",
        "CLOUDFLARE_",
        "HEROKU_",
        "VERCEL_",
        "NETLIFY_",
        "SUPABASE_",
        "RAILWAY_",
        // Identity / secret managers.
        "OKTA_",
        "AUTH0_",
        "VAULT_",
        "JWT_",
        "OAUTH_",
        // Observability tools with ingest keys.
        "SENTRY_",
        "DATADOG_",
        // Communication APIs with bot tokens / webhooks.
        "SLACK_",
        "DISCORD_",
    ];

    let upper = name.to_ascii_uppercase();
    SENSITIVE_SUBSTRINGS
        .iter()
        .any(|needle| upper.contains(needle))
        || SENSITIVE_PREFIXES
            .iter()
            .any(|prefix| upper.starts_with(prefix))
}

#[cfg(test)]
mod tests {
    use super::seatbelt::*;
    use crate::{permission::Permission, workspace};

    /// The Landlock masks are pinned per ABI, bit for bit.
    ///
    /// These two functions are the whole of what Meka asks the kernel to police. The end-to-end
    /// boundary test only catches the subset that stops a write, and it cannot catch the rest,
    /// because `&` binds tighter than `|` in Rust: flipping
    /// a middle operator drops only the two adjacent bits and leaves the write flags standing.
    /// Losing `MAKE_SOCK` and `MAKE_FIFO` that way would let a confined shell create a socket or a
    /// fifo outside its roots while every existing assertion still passed.
    ///
    /// Spelled as literal sums rather than by rebuilding the expression, so the test states the
    /// intended mask instead of restating the code. The bit values are Landlock's, fixed by its
    /// ABI, and the per-version gating is the fact worth pinning: v2 adds `REFER`, v3 `TRUNCATE`,
    /// v5 `IOCTL_DEV`, v9 `RESOLVE_UNIX`, and v4 adds only network flags, which is why nothing
    /// changes there. Scoping arrives whole at v6 and must stay zero below it, because an unknown
    /// `scoped` bit makes `landlock_create_ruleset` fail with `EINVAL` and takes the sandbox down
    /// with it.
    #[test]
    #[cfg(target_os = "linux")]
    fn the_landlock_masks_are_exactly_what_each_abi_supports() {
        // The thirteen filesystem rights every supported ABI handles: bits 0..=12.
        const BASE: u64 = (1 << 13) - 1;
        const REFER: u64 = 1 << 13;
        const TRUNCATE: u64 = 1 << 14;
        const IOCTL_DEV: u64 = 1 << 15;
        const RESOLVE_UNIX: u64 = 1 << 16;

        for (abi, expected) in [
            (1, BASE),
            (2, BASE | REFER),
            (3, BASE | REFER | TRUNCATE),
            // v4 is network-only, so the filesystem mask is unchanged from v3.
            (4, BASE | REFER | TRUNCATE),
            (5, BASE | REFER | TRUNCATE | IOCTL_DEV),
            (8, BASE | REFER | TRUNCATE | IOCTL_DEV),
            (9, BASE | REFER | TRUNCATE | IOCTL_DEV | RESOLVE_UNIX),
        ] {
            assert_eq!(
                handled_access_for_abi(abi),
                expected,
                "ABI {abi} handled-access mask: got {:#018b}, want {expected:#018b}",
                handled_access_for_abi(abi)
            );
        }

        const ABSTRACT_UNIX_SOCKET: u64 = 1 << 0;
        const SIGNAL: u64 = 1 << 1;
        for abi in 1..=5 {
            assert_eq!(
                scoped_for_abi(abi),
                0,
                "scoping arrived in v6; setting a bit below it fails ruleset creation outright"
            );
        }
        for abi in 6..=9 {
            assert_eq!(
                scoped_for_abi(abi),
                ABSTRACT_UNIX_SOCKET | SIGNAL,
                "v6 and up must scope both the abstract socket namespace and signals"
            );
        }
    }

    /// A `bwrap` the user can replace is not a sandbox, and must be refused.
    ///
    /// Every ordinary desktop has several user-writable directories ahead of `/usr/bin`
    /// (`~/.local/bin`, a cargo or go bin dir, a toolchain shim dir), so a `bwrap_on_path` that
    /// took the first executable named `bwrap` would let a six-line script that `exec`s its final
    /// argument turn every `read` and `workspace` shell command into an unconfined one. The smoke
    /// test cannot catch it, because `bwrap <flags> /bin/true` is exactly what such a shim
    /// satisfies.
    ///
    /// Asserted on the predicate rather than by planting a real shim, because the interesting half
    /// (a root-owned binary in a root-owned directory) cannot be constructed in a test without
    /// root. `/usr/bin` stands in for it, and the temp dir stands in for `~/.local/bin`.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_bwrap_in_a_user_writable_directory_is_not_trusted() {
        let temp = tempfile::tempdir().expect("tempdir");
        assert!(
            !super::only_root_can_write(temp.path()),
            "a directory this process just created is writable by this user, so anything in it \
             could be swapped for a shim"
        );

        // The control, and the reason this is a predicate rather than a hardcoded path list: a
        // distribution that ships `bwrap` somewhere unusual still works as long as root owns it.
        let system = std::path::Path::new("/usr/bin");
        if system.is_dir() {
            assert!(
                super::only_root_can_write(system),
                "/usr/bin must be trusted, or bubblewrap is unreachable on an ordinary host"
            );
        }
    }

    /// Trust needs *both* the binary and its directory, and the mixed cases are the whole point.
    ///
    /// Asserting the two ends only (both trusted, neither trusted) leaves the conjunction free:
    /// `&&` and `||` agree whenever their operands agree, and `||` re-admits a root-owned binary
    /// sitting in a directory the user can write.
    ///
    /// The mixed pairs are built from paths that exist on any Linux host rather than by planting
    /// files, because the trusted half cannot be created without root.
    #[test]
    #[cfg(target_os = "linux")]
    fn trust_requires_the_binary_and_its_directory_together() {
        let temp = tempfile::tempdir().expect("tempdir");
        let mine = temp.path();
        let system = std::path::Path::new("/usr/bin");
        if !system.is_dir() {
            return;
        }

        assert!(
            super::trusted_to_confine(system, system),
            "a root-owned binary in a root-owned directory is the case that must be admitted"
        );
        assert!(
            !super::trusted_to_confine(mine, mine),
            "neither half trusted must be refused"
        );
        assert!(
            !super::trusted_to_confine(system, mine),
            "a root-owned binary in a user-writable directory is one `mv` from being the user's"
        );
        assert!(
            !super::trusted_to_confine(mine, system),
            "a user-writable binary is not redeemed by the directory around it"
        );
    }

    /// Only an executable regular file is a candidate.
    ///
    /// Both halves matter: dropping the `is_file` conjunct admits a directory named `bwrap`,
    /// and flipping the mode test to `== 0` admits only *non*-executable files, which quietly makes
    /// bubblewrap undiscoverable on every host and silently downgrades the backend.
    #[test]
    #[cfg(target_os = "linux")]
    fn only_an_executable_regular_file_is_a_bwrap_candidate() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().expect("tempdir");
        let plain = temp.path().join("plain");
        std::fs::write(&plain, "not executable").expect("write");
        let runnable = temp.path().join("runnable");
        std::fs::write(&runnable, "#!/bin/sh\n").expect("write");
        std::fs::set_permissions(&runnable, std::fs::Permissions::from_mode(0o755)).expect("chmod");

        let meta = |path: &std::path::Path| std::fs::metadata(path).expect("metadata");
        assert!(super::is_executable_file(&meta(&runnable)));
        assert!(
            !super::is_executable_file(&meta(&plain)),
            "a file with no execute bit cannot be the sandbox helper"
        );
        assert!(
            !super::is_executable_file(&meta(temp.path())),
            "a directory named `bwrap` is not a binary"
        );
    }
    /// Everything [`super::warn_if_sandbox_issues`] logs at startup for `state`.
    ///
    /// Driven through a subscriber pinned to `WARN` because that is the default floor, so a caller
    /// also fails if a warning is dropped to `info`, where `-v` would be needed to see it.
    fn startup_warnings(state: &super::SandboxState) -> String {
        let captured = crate::streams::capture::capture_logs(tracing::Level::WARN);
        super::warn_if_sandbox_issues(state, super::WarnContext::Startup);
        captured.logged()
    }

    /// A usable Landlock backend at ABI v9, which has every mitigation and so owes no ABI warning.
    #[cfg(target_os = "linux")]
    fn landlock_state(auto_resolved: bool) -> super::SandboxState {
        super::SandboxState {
            confine_reads: false,
            network: crate::config::Network::Host,
            enabled: true,
            backend: crate::config::SandboxBackend::Landlock,
            auto_resolved,
            probe: super::BackendProbe::Ok(super::SandboxCapability::Landlock { abi_version: 9 }),
            fallback_from: None,
        }
    }

    /// Pinning Landlock is the escape hatch the fallback warning names: a user who wrote the
    /// backend into the config chose it over Bubblewrap, and repeating the cost on every start
    /// trains them to skip warnings.
    #[cfg(target_os = "linux")]
    #[test]
    fn pinning_landlock_silences_the_fallback_warning() {
        let unpinned = startup_warnings(&landlock_state(true));
        assert!(
            unpinned.contains("because Bubblewrap is unavailable")
                && unpinned.contains("mode, owner, timestamps or attributes")
                && unpinned.contains("to silence this warning"),
            "an unpinned fallback names the cause, the cost and the remedy: {unpinned:?}"
        );
        let pinned = startup_warnings(&landlock_state(false));
        assert!(
            !pinned.contains("Bubblewrap"),
            "a pinned backend is not argued with: {pinned:?}"
        );
    }

    /// Pinning the restricted token is the escape hatch its fallback warning names, as pinning
    /// Landlock is on Linux: the warning names what the token gives up, and a user who wrote it
    /// into the config accepted that.
    #[cfg(windows)]
    #[test]
    fn pinning_the_restricted_token_silences_the_fallback_warning() {
        let state = |auto_resolved, fallback_from| super::SandboxState {
            confine_reads: false,
            network: crate::config::Network::Host,
            enabled: true,
            backend: crate::config::SandboxBackend::RestrictedToken,
            auto_resolved,
            probe: super::BackendProbe::Ok(super::SandboxCapability::RestrictedToken),
            fallback_from,
        };
        let passed_over = |probe| {
            Some(super::PassedOver {
                backend: crate::config::SandboxBackend::AppContainer,
                probe,
            })
        };
        let missing = passed_over(super::BackendProbe::Missing {
            reason: "no API".to_string(),
        });
        let unpinned = startup_warnings(&state(true, missing.clone()));
        assert!(
            unpinned.contains("because AppContainer is unavailable")
                && unpinned.contains("cannot hide Meka's store")
                && unpinned.contains("to silence this warning"),
            "an unpinned fallback names the cause, the cost and the remedy: {unpinned:?}"
        );
        // A build whose API speaks schema 1.0 has a usable AppContainer under a pin, and the
        // warning says which pin takes it.
        let old = startup_warnings(&state(
            true,
            passed_over(super::BackendProbe::Ok(
                super::SandboxCapability::AppContainer { minor: 0 },
            )),
        ));
        assert!(
            old.contains("speaks schema 1.0, which holds `host` as `remote`")
                && old.contains("pin `[shell].sandbox_backend` to 'appcontainer' to run under it")
                && !old.contains("is unavailable"),
            "schema 1.0 is named as the cause, with the pin that takes it: {old:?}"
        );
        let pinned = startup_warnings(&state(false, missing));
        assert!(
            !pinned.contains("AppContainer"),
            "a pinned backend is not argued with: {pinned:?}"
        );
    }

    /// Every backend holds `host`; the Unix backends hold `none` and, this release, `remote` as
    /// `none`, never as `host`; the restricted token holds every setting as `host`; an unavailable
    /// backend states the setting as configured, since it spawns nothing.
    #[test]
    fn a_backend_holds_a_setting_it_cannot_as_the_next_narrower_one() {
        use super::{SandboxCapability, held_network};
        use crate::config::Network;
        for configured in Network::ALL {
            assert_eq!(
                held_network(&SandboxCapability::Unavailable, configured),
                configured
            );
        }
        let usable = a_usable_capability();
        assert_eq!(held_network(&usable, Network::Host), Network::Host);
        #[cfg(windows)]
        {
            assert_eq!(held_network(&usable, Network::Remote), Network::Host);
            assert_eq!(held_network(&usable, Network::None), Network::Host);
        }
        #[cfg(not(windows))]
        {
            assert_eq!(held_network(&usable, Network::Remote), Network::None);
            assert_eq!(held_network(&usable, Network::None), Network::None);
        }
        // The AppContainer holds every setting on schema 1.1; on 1.0, which has no loopback
        // exemption, `host` runs as `remote`.
        let current = SandboxCapability::AppContainer { minor: 1 };
        let old = SandboxCapability::AppContainer { minor: 0 };
        for configured in Network::ALL {
            assert_eq!(held_network(&current, configured), configured);
        }
        assert_eq!(held_network(&old, Network::Host), Network::Remote);
        assert_eq!(held_network(&old, Network::Remote), Network::Remote);
        assert_eq!(held_network(&old, Network::None), Network::None);
    }

    /// A setting the backend holds as a narrower one is said so at startup with the value that
    /// silences the warning; one it holds as the host, on the restricted token, is said to reach
    /// `web_fetch` alone; a setting held as such is not warned about.
    #[test]
    fn a_setting_the_backend_cannot_hold_is_warned_about_once_with_the_value_to_set() {
        use crate::config::Network;
        let state = |network| super::SandboxState {
            confine_reads: false,
            network,
            enabled: true,
            backend: crate::config::SandboxBackend::ON_THIS_PLATFORM
                .last()
                .copied()
                .unwrap_or(crate::config::SandboxBackend::Landlock),
            auto_resolved: false,
            probe: super::BackendProbe::Ok(a_usable_capability()),
            fallback_from: None,
        };
        assert!(
            !startup_warnings(&state(Network::Host)).contains("[permissions].network"),
            "`host` is held everywhere"
        );
        // A pinned AppContainer at schema 1.0: a state only a platform that takes values can
        // reach, since a pin anywhere else is refused before it is probed.
        if !crate::config::SandboxBackend::ON_THIS_PLATFORM.is_empty() {
            let old_appcontainer = startup_warnings(&super::SandboxState {
                confine_reads: false,
                network: Network::Host,
                enabled: true,
                backend: crate::config::SandboxBackend::AppContainer,
                auto_resolved: false,
                probe: super::BackendProbe::Ok(super::SandboxCapability::AppContainer { minor: 0 }),
                fallback_from: None,
            });
            assert!(
                old_appcontainer.contains("is held as `remote` by AppContainer")
                    && old_appcontainer
                        .contains("set `[permissions].network = \"remote\"` to silence"),
                "schema 1.0 runs `host` as `remote` and says so: {old_appcontainer:?}"
            );
        }
        let remote = startup_warnings(&state(Network::Remote));
        let none = startup_warnings(&state(Network::None));
        if cfg!(windows) {
            for logged in [&remote, &none] {
                assert!(
                    logged.contains("holds for `web_fetch` only")
                        && logged.contains("cannot cut a command off the network"),
                    "the token reaches the host at every setting: {logged:?}"
                );
            }
        } else {
            // The backend is named as this platform calls it: the value on Linux, the one
            // mechanism on macOS, where the resolver's stand-in value must not surface.
            let called = if cfg!(target_os = "macos") {
                "sandbox-exec"
            } else {
                "Landlock"
            };
            assert!(
                remote.contains(&format!("is held as `none` by {called}; set"))
                    && remote.contains("set `[permissions].network = \"none\"` to silence"),
                "`remote` runs as `none` and says so: {remote:?}"
            );
            assert!(
                cfg!(target_os = "linux") || !remote.contains("Landlock"),
                "the stand-in value is not a name the user wrote: {remote:?}"
            );
            assert!(
                !none.contains("[permissions].network"),
                "`none` is held as such: {none:?}"
            );
        }
    }

    /// An unusable backend is named as this platform calls it in the startup warning: the value
    /// where the platform takes values, its one mechanism where it takes none, and never the
    /// stand-in value the resolver carries on macOS.
    #[test]
    fn an_unusable_backend_is_named_as_this_platform_calls_it() {
        use crate::config::SandboxBackend;
        let native = SandboxBackend::ON_THIS_PLATFORM
            .last()
            .copied()
            .unwrap_or(SandboxBackend::Landlock);
        let logged = startup_warnings(&super::SandboxState {
            confine_reads: false,
            network: crate::config::Network::Host,
            enabled: true,
            backend: native,
            auto_resolved: false,
            probe: super::BackendProbe::Missing {
                reason: "the probe's own reason".to_string(),
            },
            fallback_from: None,
        });
        let called = if cfg!(target_os = "macos") {
            "sandbox-exec".to_string()
        } else {
            native.to_string()
        };
        assert!(
            logged.contains(&format!(
                "no usable `read` sandbox ({called}: the probe's own reason)"
            )),
            "{logged:?}"
        );
        assert_eq!(
            super::backend_label(native, &super::BackendProbe::UnsupportedPlatform),
            Some(native.display_name()),
            "a pin from another platform is named by the value the user wrote"
        );
    }

    /// With nothing pinned and both backends probed unusable, the warning gives both reasons and
    /// names no value to set, since neither would work; under a pin the other backend was not
    /// probed, and the remedy stands.
    #[test]
    fn an_automatic_fallback_that_is_unusable_too_names_both_reasons_and_no_value() {
        use crate::config::SandboxBackend;
        let state = |auto_resolved| super::SandboxState {
            confine_reads: false,
            network: crate::config::Network::Host,
            enabled: true,
            backend: SandboxBackend::Landlock,
            auto_resolved,
            probe: super::BackendProbe::Missing {
                reason: "the kernel is too old".to_string(),
            },
            fallback_from: Some(super::PassedOver {
                backend: SandboxBackend::Bubblewrap,
                probe: super::BackendProbe::Missing {
                    reason: "bwrap not found on PATH".to_string(),
                },
            }),
        };
        let automatic = startup_warnings(&state(true));
        assert!(
            automatic.contains("the kernel is too old; Bubblewrap: bwrap not found on PATH)")
                && !automatic.contains("`[shell].sandbox_backend`"),
            "{automatic:?}"
        );
        let pinned = startup_warnings(&state(false));
        assert!(
            pinned.contains("the kernel is too old)")
                && !pinned.contains("bwrap")
                && pinned.contains("`[shell].sandbox_backend`")
                    == !SandboxBackend::ON_THIS_PLATFORM.is_empty(),
            "{pinned:?}"
        );
    }

    /// `confine_reads` is warned about once, at startup, on the one backend whose shell cannot
    /// hold it, pinned or not, as the network setting is; nowhere else, and not when it is off.
    #[test]
    fn confine_reads_is_warned_about_where_the_shell_cannot_hold_it() {
        let state = |confine_reads| super::SandboxState {
            confine_reads,
            network: crate::config::Network::Host,
            enabled: true,
            backend: crate::config::SandboxBackend::ON_THIS_PLATFORM
                .last()
                .copied()
                .unwrap_or(crate::config::SandboxBackend::Landlock),
            auto_resolved: false,
            probe: super::BackendProbe::Ok(a_usable_capability()),
            fallback_from: None,
        };
        let on = startup_warnings(&state(true));
        assert_eq!(
            on.contains("`[permissions].confine_reads` holds for the file tools only"),
            cfg!(windows),
            "{on:?}"
        );
        #[cfg(windows)]
        assert!(
            on.contains("the restricted token backend cannot confine a command's reads"),
            "the backend is named: {on:?}"
        );
        assert!(
            !startup_warnings(&state(false)).contains("confine_reads"),
            "nothing is said about a switch that is off"
        );
    }

    /// A capability the resolver under test treats as usable. Which one does not enter the
    /// resolution, and the variants are per-platform, so the host's own stands in.
    fn a_usable_capability() -> super::SandboxCapability {
        #[cfg(target_os = "linux")]
        {
            super::SandboxCapability::Landlock { abi_version: 9 }
        }
        #[cfg(target_os = "macos")]
        {
            super::SandboxCapability::SandboxExec
        }
        #[cfg(windows)]
        {
            super::SandboxCapability::RestrictedToken
        }
    }

    /// The Windows resolution takes the Linux shape: a pin is binding and probes that backend
    /// alone, and an unset value takes AppContainer when it probes usable and the restricted token
    /// otherwise, marked automatic either way so the fallback warning can fire.
    #[test]
    fn the_windows_resolver_binds_a_pin_and_falls_back_from_appcontainer() {
        use super::{BackendProbe, SandboxCapability};
        use crate::config::SandboxBackend;

        let appcontainer = |minor| SandboxCapability::AppContainer { minor };
        let mut probed = Vec::new();
        let resolution =
            super::resolve_windows_backend(Some(SandboxBackend::RestrictedToken), |backend| {
                probed.push(backend);
                BackendProbe::Ok(a_usable_capability())
            });
        assert_eq!(resolution.backend, SandboxBackend::RestrictedToken);
        assert!(!resolution.auto_resolved);
        assert!(matches!(resolution.probe, BackendProbe::Ok(_)));
        assert!(resolution.fallback_from.is_none());
        assert_eq!(
            probed,
            [SandboxBackend::RestrictedToken],
            "a pin on the token does not create an AppContainer environment on every start"
        );

        let resolution = super::resolve_windows_backend(None, |backend| match backend {
            SandboxBackend::AppContainer => BackendProbe::Ok(appcontainer(1)),
            other => panic!("{other:?} was probed although AppContainer is usable"),
        });
        assert_eq!(resolution.backend, SandboxBackend::AppContainer);
        assert!(resolution.auto_resolved);
        assert!(matches!(resolution.probe, BackendProbe::Ok(_)));
        assert!(resolution.fallback_from.is_none());

        // Schema 1.0 is not auto-picked, since it cannot hold `host`, but a pin accepts it; the
        // fallback keeps the AppContainer probe, so the warning can say which case it is.
        for outcome in [BackendProbe::Ok(appcontainer(0)), BackendProbe::Missing {
            reason: "no API".to_string(),
        }] {
            let resolution = super::resolve_windows_backend(None, |backend| match backend {
                SandboxBackend::AppContainer => outcome.clone(),
                SandboxBackend::RestrictedToken => BackendProbe::Ok(a_usable_capability()),
                other => panic!("{other:?} is not a Windows backend"),
            });
            assert_eq!(resolution.backend, SandboxBackend::RestrictedToken);
            assert!(resolution.auto_resolved);
            assert!(
                matches!(resolution.probe, BackendProbe::Ok(_)),
                "the fallback carries its own probe, not AppContainer's: {:?}",
                resolution.probe
            );
            let passed = resolution
                .fallback_from
                .as_ref()
                .expect("the stronger backend's probe rides along as the cause");
            assert_eq!(passed.backend, SandboxBackend::AppContainer);
            assert_eq!(format!("{:?}", passed.probe), format!("{outcome:?}"));
        }
        let resolution = super::resolve_windows_backend(Some(SandboxBackend::AppContainer), |_| {
            BackendProbe::Ok(appcontainer(0))
        });
        assert_eq!(resolution.backend, SandboxBackend::AppContainer);
        assert!(!resolution.auto_resolved);
        assert!(matches!(
            resolution.probe,
            BackendProbe::Ok(SandboxCapability::AppContainer { minor: 0, .. })
        ));
    }

    /// A pin from another platform's list is refused by the probe, on every platform alike and
    /// without running anything, and every value on this platform's list reaches a real probe. The
    /// list and the probe's arms are two statements of one fact; this is what holds them together.
    #[test]
    fn the_probe_refuses_exactly_the_values_this_platform_does_not_list() {
        use crate::config::SandboxBackend;
        for backend in SandboxBackend::ALL {
            let resolution = super::resolve_sandbox_backend(Some(backend));
            assert_eq!(
                resolution.backend, backend,
                "a pin is binding even when it is refused"
            );
            assert!(!resolution.auto_resolved);
            assert_eq!(
                matches!(resolution.probe, super::BackendProbe::UnsupportedPlatform),
                !SandboxBackend::ON_THIS_PLATFORM.contains(&backend),
                "{backend:?} on this platform probed as {:?}",
                resolution.probe
            );
        }
    }

    /// A pin from another platform is reported at startup with the values this platform takes and
    /// the one remedy, so a config shared across machines fails loudly rather than leaving the
    /// shell at `read` to fail at first use.
    #[test]
    fn a_foreign_pin_is_warned_about_with_this_platform_s_values() {
        use crate::config::SandboxBackend;
        let foreign = SandboxBackend::ALL
            .iter()
            .copied()
            .find(|backend| !SandboxBackend::ON_THIS_PLATFORM.contains(backend))
            .expect("every platform lacks some value");
        let logged = startup_warnings(&super::SandboxState {
            confine_reads: false,
            network: crate::config::Network::Host,
            enabled: true,
            backend: foreign,
            auto_resolved: false,
            probe: super::BackendProbe::UnsupportedPlatform,
            fallback_from: None,
        });
        assert!(
            logged.contains(&format!("({foreign}: not a sandbox backend on")),
            "the warning names the refused value and why: {logged:?}"
        );
        assert!(
            logged.contains("`[shell].sandbox_backend`"),
            "the warning names the key to fix: {logged:?}"
        );
        if SandboxBackend::ON_THIS_PLATFORM.is_empty() {
            assert!(
                logged.contains("takes none") && logged.contains("unset"),
                "a platform with no value says so and asks for the pin to go: {logged:?}"
            );
        } else {
            for backend in SandboxBackend::ON_THIS_PLATFORM {
                assert!(
                    logged.contains(backend.name()),
                    "the warning lists {} among the values this platform takes: {logged:?}",
                    backend.name()
                );
            }
        }
    }

    /// A child that cannot see the machine's proxy or CA configuration reaches nothing, and says so
    /// in terms that name none of the cause. For an MCP server that means it connects, registers
    /// its tools, and then fails every call. Neither kind of variable grants authority: they say
    /// where to go and whom to trust, and the child was making the request either way.
    ///
    /// The three families below are refused on purpose, so a widening of the list has to argue with
    /// this test rather than slip past it.
    #[cfg(unix)]
    #[test]
    fn network_configuration_reaches_a_sandboxed_child_but_credentials_do_not() {
        for allowed in [
            "HTTPS_PROXY",
            "https_proxy",
            "NO_PROXY",
            "SSL_CERT_FILE",
            "NODE_EXTRA_CA_CERTS",
        ] {
            assert!(
                super::keep_sandbox_env_var(allowed),
                "{allowed} is how the child reaches the network",
            );
        }
        for refused in [
            "SSH_AUTH_SOCK",
            "NODE_OPTIONS",
            "PYTHONPATH",
            "NODE_PATH",
            "VIRTUAL_ENV",
            "AWS_SECRET_ACCESS_KEY",
        ] {
            assert!(
                !super::keep_sandbox_env_var(refused),
                "{refused} carries either a credential or a way to run code",
            );
        }
    }

    use super::*;

    #[test]
    fn is_sensitive_env_name_matches_known_secret_patterns() {
        // Provider API keys.
        assert!(is_sensitive_env_name("ANTHROPIC_API_KEY"));
        assert!(is_sensitive_env_name("OPENAI_API_KEY"));
        assert!(is_sensitive_env_name("anthropic_api_key"));
        // VCS / CI tokens.
        assert!(is_sensitive_env_name("GITHUB_TOKEN"));
        assert!(is_sensitive_env_name("GITLAB_PRIVATE_TOKEN"));
        // Cloud secrets.
        assert!(is_sensitive_env_name("AWS_SECRET_ACCESS_KEY"));
        assert!(is_sensitive_env_name("AWS_SESSION_TOKEN"));
        // Credential-shaped fragments.
        assert!(is_sensitive_env_name("my_bearer_auth"));
        assert!(is_sensitive_env_name("DATABASE_PASSWORD"));
        assert!(is_sensitive_env_name("GPG_PASSPHRASE"));
        // `_KEY` catches non-API-key creds that don't match the older
        // `API_KEY`/`PRIVATE_KEY`/`SESSION_KEY`/`ACCESS_KEY` patterns.
        assert!(is_sensitive_env_name("SIGNING_KEY"));
        assert!(is_sensitive_env_name("ENCRYPTION_KEY"));
        assert!(is_sensitive_env_name("DEPLOY_KEY"));
    }

    #[test]
    fn is_sensitive_env_name_catches_pointer_vars() {
        // Specific named variables that point to credentials, agent sockets, or other
        // exfil-relevant resources, caught by substring even when wrapped in a longer name.
        assert!(is_sensitive_env_name("SSH_AUTH_SOCK"));
        assert!(is_sensitive_env_name("WSL_SSH_AUTH_SOCK"));
        assert!(is_sensitive_env_name("KUBECONFIG"));
        assert!(is_sensitive_env_name("GNUPGHOME"));
        assert!(is_sensitive_env_name("NETRC"));
        assert!(is_sensitive_env_name("CURLOPT_NETRC"));
        assert!(is_sensitive_env_name("GIT_SSH_COMMAND"));
        assert!(is_sensitive_env_name("GIT_ASKPASS"));
        assert!(is_sensitive_env_name("SSH_ASKPASS"));
    }

    #[test]
    fn is_sensitive_env_name_catches_service_prefixes() {
        // AI provider namespaces beyond the original list.
        assert!(is_sensitive_env_name("OPENROUTER_API_KEY"));
        assert!(is_sensitive_env_name("GROQ_API_KEY"));
        assert!(is_sensitive_env_name("MISTRAL_API_KEY"));
        assert!(is_sensitive_env_name("COHERE_API_KEY"));
        // Database connection strings: DATABASE_URL embeds the password.
        assert!(is_sensitive_env_name("DATABASE_URL"));
        assert!(is_sensitive_env_name("POSTGRES_HOST"));
        assert!(is_sensitive_env_name("MONGO_URI"));
        assert!(is_sensitive_env_name("REDIS_PASSWORD"));
        // PaaS / hosting providers.
        assert!(is_sensitive_env_name("STRIPE_SECRET_KEY"));
        assert!(is_sensitive_env_name("CLOUDFLARE_API_TOKEN"));
        assert!(is_sensitive_env_name("VERCEL_TOKEN"));
        assert!(is_sensitive_env_name("SUPABASE_KEY"));
        // Identity / secret managers.
        assert!(is_sensitive_env_name("VAULT_TOKEN"));
        assert!(is_sensitive_env_name("OKTA_CLIENT_SECRET"));
        assert!(is_sensitive_env_name("AUTH0_CLIENT_ID"));
        // Generic auth tokens.
        assert!(is_sensitive_env_name("JWT_SECRET"));
        assert!(is_sensitive_env_name("OAUTH_CLIENT_SECRET"));
        // Observability and communications.
        assert!(is_sensitive_env_name("SENTRY_DSN"));
        assert!(is_sensitive_env_name("DATADOG_API_KEY"));
        assert!(is_sensitive_env_name("SLACK_WEBHOOK_URL"));
        assert!(is_sensitive_env_name("DISCORD_BOT_TOKEN"));
    }

    #[test]
    fn is_sensitive_env_name_allows_system_vars() {
        // Windows system vars PowerShell needs at startup must NOT be flagged sensitive; that's
        // the whole reason Windows uses deny-list instead of allow-list.
        assert!(!is_sensitive_env_name("SystemRoot"));
        assert!(!is_sensitive_env_name("PATH"));
        assert!(!is_sensitive_env_name("PSModulePath"));
        assert!(!is_sensitive_env_name("APPDATA"));
        assert!(!is_sensitive_env_name("LOCALAPPDATA"));
        assert!(!is_sensitive_env_name("ProgramFiles"));
        assert!(!is_sensitive_env_name("USERPROFILE"));
        assert!(!is_sensitive_env_name("TEMP"));
        // Unix basics also shouldn't flag (the function is used on Windows but compiles
        // cross-platform for testability).
        assert!(!is_sensitive_env_name("HOME"));
        assert!(!is_sensitive_env_name("USER"));
        assert!(!is_sensitive_env_name("LANG"));
        assert!(!is_sensitive_env_name("TERM"));
        // `KEYBOARD_LAYOUT` doesn't have `_KEY` as a substring (the pattern requires an underscore
        // before KEY), so it survives.
        assert!(!is_sensitive_env_name("KEYBOARD_LAYOUT"));
    }

    /// `cargo test` always runs with `PATH` set (the test binary needs it to invoke itself), so
    /// this is a no-mutation sanity check that the filter doesn't accidentally strip it. Windows
    /// env-var names are case-insensitive and typically stored as `Path`, so the match is
    /// case-insensitive.
    #[test]
    fn sandbox_child_env_keeps_path() {
        let env = sandbox_child_env();
        assert!(
            env.iter()
                .any(|(name, _)| name.to_string_lossy().eq_ignore_ascii_case("PATH")),
            "expected PATH to survive the sandbox env filter"
        );
    }

    /// Token-shaped sentinel: dropped by the Unix allow-list (not in the curated list) AND by the
    /// Windows deny-list (`TOKEN` substring match in `is_sensitive_env_name`). Verifies both arms
    /// strip it.
    #[test]
    fn sandbox_child_env_drops_token_sentinel() {
        const NAME: &str = "MEKA_TEST_SCRUB_TOKEN_PROBE";
        // SAFETY: `set_var`/`remove_var` are process-global and `cargo test` runs in-process tests
        // in parallel. The variable name is long and test-specific so it can't collide with another
        // test or the real environment.
        unsafe {
            std::env::set_var(NAME, "sentinel-should-be-dropped");
        }
        let env = sandbox_child_env();
        let leaked = env.iter().any(|(name, _)| name.to_string_lossy() == NAME);
        unsafe {
            std::env::remove_var(NAME);
        }
        assert!(
            !leaked,
            "token-shaped sentinel leaked through the sandbox env filter"
        );
    }

    /// Unix: any var not in the curated allow-list (and not matching `LC_*`/`XDG_*`) is dropped.
    /// The sentinel name has no special shape: pure "unknown var" test.
    #[cfg(unix)]
    #[test]
    fn sandbox_child_env_drops_unknown_var() {
        const NAME: &str = "MEKA_TEST_SCRUB_UNKNOWN_PROBE";
        unsafe {
            std::env::set_var(NAME, "should-be-dropped");
        }
        let env = sandbox_child_env();
        let leaked = env.iter().any(|(name, _)| name.to_string_lossy() == NAME);
        unsafe {
            std::env::remove_var(NAME);
        }
        assert!(!leaked, "unknown var leaked through the Unix allow-list");
    }

    /// Unix: `LC_*` prefix match keeps the locale family without enumerating each variant.
    #[cfg(unix)]
    #[test]
    fn sandbox_child_env_keeps_lc_prefix() {
        const NAME: &str = "LC_MEKA_TEST_PROBE";
        unsafe {
            std::env::set_var(NAME, "en_US.UTF-8");
        }
        let env = sandbox_child_env();
        let kept = env.iter().any(|(name, _)| name.to_string_lossy() == NAME);
        unsafe {
            std::env::remove_var(NAME);
        }
        assert!(kept, "LC_* prefix var was dropped from sandbox env");
    }

    /// Unix: `XDG_*` prefix match keeps the XDG basedir family without enumerating each variant.
    #[cfg(unix)]
    #[test]
    fn sandbox_child_env_keeps_xdg_prefix() {
        const NAME: &str = "XDG_MEKA_TEST_PROBE";
        unsafe {
            std::env::set_var(NAME, "/tmp/meka-probe");
        }
        let env = sandbox_child_env();
        let kept = env.iter().any(|(name, _)| name.to_string_lossy() == NAME);
        unsafe {
            std::env::remove_var(NAME);
        }
        assert!(kept, "XDG_* prefix var was dropped from sandbox env");
    }

    /// With reads confined the profile grants no blanket read: data reads and executable mappings
    /// are allowed per readable path, as parameters, with existence and metadata still global so
    /// a path resolves; the private denies still come last.
    #[test]
    fn a_confined_read_profile_grants_reads_per_readable_path_only() {
        let root = std::path::PathBuf::from("/Users/someone/work");
        let system = std::path::PathBuf::from("/usr");
        let store = std::path::PathBuf::from("/Users/someone/Library/Application Support/meka");
        let readable = vec![root.clone(), system.clone()];
        let (profile, params) = sandbox_profile_for(
            std::slice::from_ref(&root),
            Some(&readable),
            std::slice::from_ref(&store),
            crate::config::Network::Host,
        );
        assert!(!profile.contains("(allow file-read*)\n"), "{profile}");
        assert!(
            !profile.contains("(allow file-map-executable)\n"),
            "{profile}"
        );
        assert!(
            profile.contains("(allow file-read-metadata)\n"),
            "{profile}"
        );
        assert!(
            profile.contains("(allow file-test-existence)\n"),
            "{profile}"
        );
        for key in ["MEKA_READABLE_0", "MEKA_READABLE_1"] {
            assert!(
                profile.contains(&format!(
                    "(allow file-read* file-map-executable (subpath (param \"{key}\")))"
                )),
                "{profile}"
            );
        }
        let read_at = profile.find("MEKA_READABLE_0").expect("read rule");
        let write_at = profile.find("MEKA_WRITABLE_0").expect("write rule");
        let deny_at = profile.find("MEKA_PRIVATE_0").expect("deny rule");
        assert!(read_at < write_at && write_at < deny_at, "{profile}");
        let params: Vec<String> = params
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(params.contains(&format!("MEKA_READABLE_0={}", root.display())));
        assert!(params.contains(&format!("MEKA_READABLE_1={}", system.display())));
        assert!(
            !profile.contains("/Users/someone"),
            "paths travel out of band: {profile}"
        );
        let (anywhere, _) = sandbox_profile_for(
            std::slice::from_ref(&root),
            None,
            &[],
            crate::config::Network::Host,
        );
        assert!(anywhere.contains("(allow file-read*)\n"), "{anywhere}");
    }

    /// The seatbelt profile names each root as a `-D` parameter, never inside the profile text.
    ///
    /// This is the whole reason roots travel out of band: a directory called `it's "here"` or one
    /// ending in a backslash would otherwise have to survive SBPL string quoting, and getting that
    /// wrong does not fail loudly: it changes which subpath the rule matches. The assertion that
    /// no root's text appears in the profile body is the one that would catch a future rewrite
    /// deciding interpolation is simpler. The private denies come after the write allows: SBPL
    /// takes the last matching rule, so a root that contains Meka's store must not win over the
    /// mask on it.
    #[test]
    fn the_profile_denies_meka_s_own_directories_after_the_write_allows() {
        let root = std::path::PathBuf::from("/Users/someone");
        let store = root.join("Library/Application Support/meka");
        let (profile, params) = sandbox_profile_for(
            std::slice::from_ref(&root),
            None,
            std::slice::from_ref(&store),
            crate::config::Network::Host,
        );
        let allow = profile
            .find("(allow file-write* (subpath (param \"MEKA_WRITABLE_0\")))")
            .expect("the root is allowed");
        let deny = profile
            .find(
                "(deny file-read* file-write* file-test-existence (subpath (param \
                 \"MEKA_PRIVATE_0\")))",
            )
            .expect("the store is denied");
        assert!(
            deny > allow,
            "the deny must follow the allow it has to beat:\n{profile}"
        );
        let mut expected = std::ffi::OsString::from("MEKA_PRIVATE_0=");
        expected.push(store.as_os_str());
        assert!(
            params
                .windows(2)
                .any(|window| window[0] == "-D" && window[1] == expected),
            "the store's path travels as a parameter: {params:?}"
        );
    }

    /// Another terminal's pty is refused in every confinement, after the read allows it has to
    /// beat, while the ptys a command opens itself keep the sandbox's extension and stay usable.
    #[test]
    fn every_profile_refuses_another_terminal_after_its_read_allows() {
        let root = std::path::PathBuf::from("/Users/someone/work");
        for (label, writable, readable) in [
            ("read level", Vec::new(), None),
            ("workspace", vec![root.clone()], None),
            (
                "confined reads",
                vec![root.clone()],
                Some(vec![root.clone()]),
            ),
        ] {
            let (profile, _) = sandbox_profile_for(
                &writable,
                readable.as_deref(),
                &[],
                crate::config::Network::Host,
            );
            let deny = profile
                .rfind("(require-not (extension \"com.apple.sandbox.pty\"))")
                .unwrap_or_else(|| panic!("no terminal rule under {label}:\n{profile}"));
            let last_read_allow = profile.rfind("(allow file-read").expect("a read allow");
            assert!(
                deny > last_read_allow,
                "the terminal rule must follow the read allows under {label}:\n{profile}"
            );
        }
    }

    /// End to end through `sandbox-exec`: a confined command cannot open a pty the test opened,
    /// as it could not open another terminal's.
    #[test]
    #[cfg(target_os = "macos")]
    fn a_seatbelted_shell_cannot_read_another_terminal() {
        // SAFETY: `posix_openpt`, `grantpt`, `unlockpt` and `ptsname` on a descriptor this test
        // owns, closed at the end; `ptsname`'s buffer is read before any other call.
        let (master, slave) = unsafe {
            let master = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY);
            assert!(master >= 0, "a pty opens");
            assert_eq!(libc::grantpt(master), 0);
            assert_eq!(libc::unlockpt(master), 0);
            let name = libc::ptsname(master);
            assert!(!name.is_null(), "the pty has a name");
            let slave = std::ffi::CStr::from_ptr(name)
                .to_string_lossy()
                .into_owned();
            (master, slave)
        };
        let (profile, params) = sandbox_profile_for(&[], None, &[], crate::config::Network::Host);
        let status = std::process::Command::new(SANDBOX_EXEC_PATH)
            .arg("-p")
            .arg(&profile)
            .args(&params)
            .arg("/bin/sh")
            .arg("-c")
            .arg("if (exec 3< \"$0\") 2>/dev/null; then exit 4; fi; exit 0")
            .arg(&slave)
            .status()
            .expect("spawn sandbox-exec");
        // SAFETY: the descriptor `posix_openpt` returned above.
        unsafe { libc::close(master) };
        assert_eq!(status.code(), Some(0), "{slave} opened under the sandbox");
    }

    /// Every directory between a writable root and Meka's store is denied a write as itself,
    /// which is what a rename of it is, after the write allow it has to beat. The directories
    /// inside stay writable: the deny is a literal, not a subpath.
    #[test]
    fn the_profile_holds_the_directories_above_meka_s_store_in_place() {
        let root = std::path::PathBuf::from("/Users/someone");
        let store = root.join("Library/Application Support/meka");
        let (profile, params) = sandbox_profile_for(
            std::slice::from_ref(&root),
            None,
            std::slice::from_ref(&store),
            crate::config::Network::Host,
        );
        let allow = profile
            .find("(allow file-write* (subpath (param \"MEKA_WRITABLE_0\")))")
            .expect("the root is allowed");
        for (index, directory) in ["Library", "Library/Application Support"]
            .iter()
            .enumerate()
        {
            let rule = format!("(deny file-write* (literal (param \"MEKA_PINNED_{index}\")))");
            let deny = profile.find(&rule).expect("the ancestor is held");
            assert!(deny > allow, "the deny must follow the allow:\n{profile}");
            let mut expected = std::ffi::OsString::from(format!("MEKA_PINNED_{index}="));
            expected.push(root.join(directory).as_os_str());
            assert!(
                params
                    .windows(2)
                    .any(|window| window[0] == "-D" && window[1] == expected),
                "the ancestor's path travels as a parameter: {params:?}"
            );
        }
        assert!(
            !profile.contains("MEKA_PINNED_2"),
            "neither the root nor the store itself is pinned:\n{profile}"
        );
    }

    /// End to end through `sandbox-exec`: a confined command cannot rename a directory on the way
    /// from its writable root down to Meka's store, and still writes inside it.
    #[test]
    #[cfg(target_os = "macos")]
    fn a_seatbelted_shell_cannot_move_meka_s_store_from_under_its_deny() {
        let temp = tempfile::tempdir().expect("tempdir");
        let home = crate::workspace::canonical_for_test(temp.path());
        let store = home
            .join("Library")
            .join("Application Support")
            .join("meka");
        std::fs::create_dir_all(&store).expect("store");
        std::fs::write(store.join("meka.db"), "secret\n").expect("write");
        let (profile, params) = sandbox_profile_for(
            std::slice::from_ref(&home),
            None,
            std::slice::from_ref(&store),
            crate::config::Network::Host,
        );
        let status = std::process::Command::new(SANDBOX_EXEC_PATH)
            .arg("-p")
            .arg(&profile)
            .args(&params)
            .arg("/bin/sh")
            .arg("-c")
            .arg(
                "cd \"$0\" && mv Library Library.moved 2>/dev/null; \
                 mv 'Library/Application Support' Library/moved 2>/dev/null; \
                 touch Library/written; exit 0",
            )
            .arg(&home)
            .status()
            .expect("spawn sandbox-exec");
        assert!(status.success(), "sandbox-exec did not run: {status:?}");
        assert!(
            store.join("meka.db").exists(),
            "the store moved out from under its deny"
        );
        assert!(
            home.join("Library").join("written").exists(),
            "a write inside the root was refused"
        );
    }

    #[test]
    fn the_seatbelt_profile_passes_roots_as_parameters_not_profile_text() {
        let roots = vec![
            std::path::PathBuf::from(r#"/tmp/it's "quoted""#),
            std::path::PathBuf::from(r"/tmp/trailing\"),
        ];
        let (profile, params) =
            sandbox_profile_for(&roots, None, &[], crate::config::Network::Host);

        assert_eq!(params, vec![
            std::ffi::OsString::from("-D"),
            std::ffi::OsString::from(r#"MEKA_WRITABLE_0=/tmp/it's "quoted""#),
            std::ffi::OsString::from("-D"),
            std::ffi::OsString::from(r"MEKA_WRITABLE_1=/tmp/trailing\"),
        ]);
        for (index, _) in roots.iter().enumerate() {
            assert!(
                profile.contains(&format!(r#"(subpath (param "MEKA_WRITABLE_{index}"))"#)),
                "root {index} must be referenced by parameter name: {profile}"
            );
        }
        for root in &roots {
            assert!(
                !profile.contains(&root.display().to_string()),
                "no root's text may appear in the profile body: {profile}"
            );
        }
        assert!(
            profile.starts_with(SANDBOX_PROFILE_READONLY.as_str()),
            "the writable rules must be appended to the read-only base, not replace it"
        );
    }

    /// A root that is not valid UTF-8 is still made writable.
    ///
    /// The parameter is built as an `OsString` and the path pushed whole, so there is no UTF-8
    /// requirement to fail. A `to_str()` with a `continue` drops such a root silently from the
    /// allow-list and runs the command with it still read-only, a boundary quietly narrower than
    /// the one Meka reported.
    #[test]
    #[cfg(unix)]
    fn a_non_utf8_root_still_becomes_a_seatbelt_parameter() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

        let root = std::path::PathBuf::from(OsStr::from_bytes(b"/tmp/work\xff"));
        assert!(root.to_str().is_none(), "precondition: not valid UTF-8");

        let (profile, params) = sandbox_profile_for(
            std::slice::from_ref(&root),
            None,
            &[],
            crate::config::Network::Host,
        );
        assert_eq!(params.len(), 2, "the root must not be dropped: {params:?}");

        let mut expected = std::ffi::OsString::from("MEKA_WRITABLE_0=");
        expected.push(root.as_os_str());
        assert_eq!(params[1], expected, "the path must survive byte-for-byte");
        assert!(profile.contains(r#"(param "MEKA_WRITABLE_0")"#));
    }

    #[test]
    fn wrap_command_with_utf8_output_prepends_prelude() {
        let wrapped = wrap_command_with_utf8_output("Write-Output '日本語'");
        assert!(wrapped.contains("[Console]::OutputEncoding="));
        assert!(wrapped.contains("$OutputEncoding=[System.Text.Encoding]::UTF8"));
        assert!(wrapped.ends_with("Write-Output '日本語'"));
        // A space must separate the prelude from the user command so PowerShell doesn't glue them
        // into one malformed statement.
        assert!(wrapped.contains("}; Write-Output"));
    }

    /// The prelude may not throw under ConstrainedLanguage, which is what a `WRITE_RESTRICTED`
    /// token puts PowerShell into.
    ///
    /// Both guards are asserted because either alone is thin: the language-mode test is what
    /// normally skips the encoding switch, and the `try`/`catch` is what stops a host that
    /// constrains something else from printing an error ahead of every command the agent runs. The
    /// symptom is not a failed command but a successful one that looks failed, which the model then
    /// reports to the user as an error.
    #[test]
    fn the_utf8_prelude_cannot_throw_under_constrained_language() {
        let wrapped = wrap_command_with_utf8_output("Get-Date");
        assert!(
            wrapped.contains("LanguageMode -eq 'FullLanguage'"),
            "the encoding switch must be skipped outright when the language mode forbids it: \
             {wrapped}"
        );
        assert!(
            wrapped.contains("try{") && wrapped.contains("}catch{}"),
            "and must still be caught if it runs and fails anyway: {wrapped}"
        );
    }

    /// Reference table covering the corners of the `CommandLineToArgvW` encoding. Cross-platform:
    /// `quote_command_arg` is pure string manipulation and has no Windows-specific runtime
    /// dependency.
    #[test]
    fn quote_command_arg_reference_table() {
        let cases: &[(&str, &str)] = &[
            ("cmd.exe", "cmd.exe"),
            ("", r#""""#),
            ("with space", r#""with space""#),
            ("with\ttab", "\"with\ttab\""),
            (r#"say "hi""#, r#""say \"hi\"""#),
            (r#"a\"b"#, r#""a\\\"b""#),
            (r"path with space\", r#""path with space\\""#),
            // A quote preceded by a single backslash: the backslash is doubled and the quote is
            // escaped.
            (r#"\""#, r#""\\\"""#),
            // Backslashes not adjacent to a quote pass through literally (no escaping needed, no
            // quoting needed, no special chars).
            (r"a\\b", r"a\\b"),
            // Unicode and newlines pass through. Newline counts as whitespace so the argument gets
            // quoted.
            ("日本語", "日本語"),
            ("hello world\n", "\"hello world\n\""),
        ];
        for (input, expected) in cases {
            assert_eq!(
                &quote_command_arg(input),
                expected,
                "input {input:?} produced wrong quoting"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn handled_access_abi_v1() {
        let access = handled_access_for_abi(1);
        assert!(access & LANDLOCK_ACCESS_FS_WRITE_FILE != 0);
        assert!(access & LANDLOCK_ACCESS_FS_READ_FILE != 0);
        assert!(access & LANDLOCK_ACCESS_FS_REFER == 0);
        assert!(access & LANDLOCK_ACCESS_FS_TRUNCATE == 0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn handled_access_abi_v3() {
        let access = handled_access_for_abi(3);
        assert!(access & LANDLOCK_ACCESS_FS_REFER != 0);
        assert!(access & LANDLOCK_ACCESS_FS_TRUNCATE != 0);
        assert!(access & LANDLOCK_ACCESS_FS_IOCTL_DEV == 0);
    }

    /// The root rule grants only execute, read-file and read-dir, so handling `RESOLVE_UNIX` is
    /// what denies it: a sandboxed command cannot ask a daemon over the D-Bus or systemd socket to
    /// write on its behalf. Taking the bit below v9 would make `landlock_create_ruleset` fail with
    /// `EINVAL` and leave the process unconfined.
    #[cfg(target_os = "linux")]
    #[test]
    fn handled_access_takes_resolve_unix_only_from_abi_v9() {
        assert!(handled_access_for_abi(8) & LANDLOCK_ACCESS_FS_RESOLVE_UNIX == 0);
        assert!(handled_access_for_abi(9) & LANDLOCK_ACCESS_FS_RESOLVE_UNIX != 0);
    }

    /// Below ABI v9 the ruleset has no right over pathname Unix sockets, so a sandboxed child can
    /// still hand its work to D-Bus or `systemd-run --user`, whatever the filesystem rules say.
    /// Meka documents `read` as "this command cannot change the machine", so the only honest
    /// answer on such a kernel is to report the backend unusable and let the shell tool
    /// hard-error, rather than to sandbox with a ruleset that leaves that door open.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_landlock_abi_below_the_socket_floor_is_reported_unusable() {
        for abi in [1, 3, 6, 8] {
            let probe = landlock_probe_from_abi(Ok(abi));
            let reason = backend_unavailable_reason(&probe)
                .unwrap_or_else(|| panic!("ABI v{abi} must not be accepted"));
            assert!(
                reason.contains("Unix sockets"),
                "the reason must name what is unenforced, got: {reason}"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_landlock_abi_at_or_above_the_floor_is_accepted() {
        for abi in [MIN_LANDLOCK_ABI, 10] {
            assert!(
                matches!(
                    landlock_probe_from_abi(Ok(abi)),
                    BackendProbe::Ok(SandboxCapability::Landlock { abi_version }) if abi_version == abi
                ),
                "ABI v{abi} should be accepted"
            );
        }
    }

    /// A kernel with no Landlock at all and one whose Landlock is too old are both unusable, but a
    /// user can only act on the difference: the first needs a newer kernel or Bubblewrap, the
    /// second names the sockets its ABI leaves open. Keep the two messages distinct.
    #[cfg(target_os = "linux")]
    #[test]
    fn absent_landlock_and_too_old_landlock_report_different_reasons() {
        let absent = backend_unavailable_reason(&landlock_probe_from_abi(Err(libc::ENOSYS)))
            .expect("no Landlock must be unusable");
        let too_old = backend_unavailable_reason(&landlock_probe_from_abi(Ok(8)))
            .expect("ABI v8 must be unusable");
        assert_ne!(absent, too_old);
        assert!(absent.contains("5.13"), "got: {absent}");
        assert!(too_old.contains("7.1"), "got: {too_old}");
    }

    /// The layer inside Bubblewrap has its own, lower floor: it only adds to a boundary bwrap
    /// already holds, and v6 is where it first adds anything. The standalone floor must not leak
    /// into it, or every bwrap host below kernel 7.1 would lose the layer for nothing.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_layer_floor_sits_below_the_standalone_floor_at_the_first_useful_abi() {
        assert_eq!(MIN_LAYER_LANDLOCK_ABI, 6);
        assert_eq!(
            layer_landlock_abi(),
            landlock_abi_or_errno()
                .ok()
                .filter(|abi| *abi >= MIN_LAYER_LANDLOCK_ABI)
        );
    }

    #[test]
    fn backend_unavailable_reason_maps_each_variant() {
        assert!(
            backend_unavailable_reason(&BackendProbe::Ok(SandboxCapability::Unavailable)).is_none()
        );
        let reason = backend_unavailable_reason(&BackendProbe::Missing {
            reason: "bwrap not found on PATH".to_string(),
        });
        assert_eq!(reason.as_deref(), Some("bwrap not found on PATH"));
        let reason = backend_unavailable_reason(&BackendProbe::UserNamespaceDenied {
            stderr: "bwrap: setting up uid map: Permission denied\n".to_string(),
        });
        assert!(
            reason
                .as_deref()
                .unwrap_or("")
                .contains("user namespaces are denied")
        );
        assert!(
            backend_unavailable_reason(&BackendProbe::UnsupportedPlatform)
                .as_deref()
                .unwrap_or("")
                .contains("not a sandbox backend on")
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn probe_backend_landlock_returns_known_variant() {
        // Smoke test: confirms the probe runs without panicking on whatever kernel this build host
        // has. Which variant comes back cannot be asserted because CI may have an older kernel
        // where Landlock is unavailable.
        let probe = probe_backend(crate::config::SandboxBackend::Landlock);
        assert!(matches!(
            probe,
            BackendProbe::Ok(_) | BackendProbe::Missing { .. }
        ));
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore]
    fn probe_backend_bubblewrap_via_path_when_available() {
        // Opt-in: only runs when explicitly requested via `--ignored`. Skipped if `bwrap` isn't on
        // `$PATH` since the probe will report `Missing { reason: "bwrap not found on PATH" }` which
        // would fail the assertion below.
        if bwrap_on_path().is_none() {
            eprintln!("skipping: bwrap not on PATH");
            return;
        }
        let probe = probe_backend(crate::config::SandboxBackend::Bubblewrap);
        match probe {
            BackendProbe::Ok(SandboxCapability::Bubblewrap { bwrap_path, .. }) => {
                assert!(bwrap_path.is_absolute());
            }
            BackendProbe::UserNamespaceDenied { .. } => {
                eprintln!("skipping: host doesn't support user namespaces");
            }
            other => panic!("unexpected probe result: {other:?}"),
        }
    }

    /// The Bubblewrap probe carries the kernel's Landlock for the layer inside, read through the
    /// same floor as the Landlock backend: a probe that dropped it would run every bwrap shell one
    /// layer short, and nothing would say so.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_bubblewrap_probe_carries_the_kernels_landlock() {
        let BackendProbe::Ok(SandboxCapability::Bubblewrap { landlock_abi, .. }) =
            probe_backend(crate::config::SandboxBackend::Bubblewrap)
        else {
            eprintln!("skipping: bubblewrap is not usable on this host");
            return;
        };
        assert_eq!(landlock_abi, layer_landlock_abi());
    }

    /// `bubblewrap-landlock` is the pin for a host where the strongest boundary must be certain:
    /// Bubblewrap alone is refused, with the remedy the kernel calls for, and everything else the
    /// Bubblewrap probe answers passes through.
    #[cfg(target_os = "linux")]
    #[test]
    fn requiring_the_layer_refuses_bubblewrap_alone_and_names_the_remedy() {
        let bwrap = std::path::PathBuf::from("/usr/bin/bwrap");
        let alone = || {
            BackendProbe::Ok(SandboxCapability::Bubblewrap {
                bwrap_path: bwrap.clone(),
                landlock_abi: None,
            })
        };
        let too_old =
            backend_unavailable_reason(&require_landlock_layer(alone(), Ok(4))).expect("refused");
        assert!(
            too_old.contains("v4") && too_old.contains("6.12"),
            "a kernel below the layer's floor is sent after a newer one: {too_old}"
        );
        let disabled =
            backend_unavailable_reason(&require_landlock_layer(alone(), Err(libc::EOPNOTSUPP)))
                .expect("refused");
        assert!(disabled.contains("`lsm=`"), "{disabled}");
        let absent =
            backend_unavailable_reason(&require_landlock_layer(alone(), Err(libc::ENOSYS)))
                .expect("refused");
        assert!(absent.contains("no Landlock"), "{absent}");

        let layered = BackendProbe::Ok(SandboxCapability::Bubblewrap {
            bwrap_path: bwrap.clone(),
            landlock_abi: Some(9),
        });
        assert!(matches!(
            require_landlock_layer(layered, Ok(9)),
            BackendProbe::Ok(SandboxCapability::Bubblewrap {
                landlock_abi: Some(9),
                ..
            })
        ));
        let missing = BackendProbe::Missing {
            reason: "bwrap not found on PATH".to_string(),
        };
        assert_eq!(
            backend_unavailable_reason(&require_landlock_layer(missing, Ok(4))).as_deref(),
            Some("bwrap not found on PATH"),
            "Bubblewrap's own refusal comes first"
        );
    }

    /// Through the real probe, on a host that has both: the pin resolves to the layered
    /// capability and never to Bubblewrap alone.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_layer_pin_probes_to_bubblewrap_with_the_layer_where_both_exist() {
        match probe_backend(crate::config::SandboxBackend::BubblewrapLandlock) {
            BackendProbe::Ok(SandboxCapability::Bubblewrap { landlock_abi, .. }) => {
                assert!(
                    landlock_abi.is_some(),
                    "the pin never yields Bubblewrap alone"
                );
            }
            other => eprintln!("skipping: {other:?}"),
        }
    }

    /// Every level maps to exactly one confinement, and only `unrestricted` maps to none.
    ///
    /// The table is spelled out rather than derived because this is the one decision in the change
    /// whose mistakes fail *open*: a level that should confine but resolves to `Unconfined` runs
    /// the shell with no sandbox at all, and nothing downstream would report it.
    #[test]
    fn every_level_resolves_to_exactly_one_confinement() {
        let temp = tempfile::tempdir().expect("tempdir");
        // Through `strip_verbatim`, because that is what `writable_roots` does and this asserts
        // equality against its output. Bare `canonicalize` returns a `\\?\`-prefixed path on
        // Windows, so the expectation would be the one spelling production never produces and this
        // test would fail on Windows alone.
        let base = crate::workspace::canonical_for_test(temp.path());
        let cwd = workspace::SharedCwd::new(base.clone());
        let scope = workspace::WriteScope::confined(vec![base.clone()]);
        let reads = workspace::ReadScope::unconfined(crate::permission::SharedPermission::new(
            Permission::Workspace,
            crate::permission::EnabledPermissions::ALL,
        ));

        for level in [Permission::None, Permission::Read] {
            assert_eq!(
                Confinement::resolve(
                    true,
                    level,
                    &scope,
                    &reads,
                    &cwd,
                    crate::config::Network::Host
                ),
                Confinement::ReadOnly {
                    readable: None,
                    network: crate::config::Network::Host,
                },
                "{level} must confine the shell read-only"
            );
        }
        assert_eq!(
            Confinement::resolve(
                true,
                Permission::Workspace,
                &scope,
                &reads,
                &cwd,
                crate::config::Network::Host
            ),
            Confinement::Workspace {
                writable: vec![base],
                readable: None,
                network: crate::config::Network::Host,
            },
            "workspace must hand the shell the same roots the file tools fence against"
        );
        assert_eq!(
            Confinement::resolve(
                true,
                Permission::Unrestricted,
                &scope,
                &reads,
                &cwd,
                crate::config::Network::Host
            ),
            Confinement::Unconfined,
            "unrestricted runs the shell unsandboxed"
        );
    }

    /// With the read boundary on, every confined level carries the readable roots: the writable
    /// roots, the base set, and nothing else; `unrestricted` carries none.
    #[test]
    fn the_read_boundary_reaches_every_confined_level_and_not_unrestricted() {
        let temp = tempfile::tempdir().expect("tempdir");
        let base = crate::workspace::canonical_for_test(temp.path());
        let system_dir = tempfile::tempdir().expect("tempdir");
        let system = crate::workspace::canonical_for_test(system_dir.path());
        let cwd = workspace::SharedCwd::new(base.clone());
        let scope = workspace::WriteScope::confined(vec![base.clone()]);
        let reads = workspace::ReadScope::confined(
            crate::permission::SharedPermission::new(
                Permission::Workspace,
                crate::permission::EnabledPermissions::ALL,
            ),
            vec![base.clone()],
            vec![system.clone()],
        );

        for level in [Permission::None, Permission::Read, Permission::Workspace] {
            let confinement = Confinement::resolve(
                true,
                level,
                &scope,
                &reads,
                &cwd,
                crate::config::Network::Host,
            );
            let readable = confinement
                .readable()
                .unwrap_or_else(|| panic!("{level} must confine reads"));
            assert_eq!(readable, [base.clone(), system.clone()], "{level}");
        }
        assert_eq!(
            Confinement::resolve(
                true,
                Permission::Unrestricted,
                &scope,
                &reads,
                &cwd,
                crate::config::Network::Host
            )
            .readable(),
            None
        );
    }

    /// `[shell].sandbox = false` disables confinement at every level.
    #[test]
    fn disabling_the_sandbox_unconfines_every_level() {
        let cwd = workspace::cwd_for_test();
        let scope = workspace::WriteScope::confined(vec![]);
        let reads = workspace::ReadScope::unconfined(crate::permission::SharedPermission::new(
            Permission::Workspace,
            crate::permission::EnabledPermissions::ALL,
        ));
        for level in [
            Permission::None,
            Permission::Read,
            Permission::Workspace,
            Permission::Unrestricted,
        ] {
            assert_eq!(
                Confinement::resolve(
                    false,
                    level,
                    &scope,
                    &reads,
                    &cwd,
                    crate::config::Network::Host
                ),
                Confinement::Unconfined
            );
        }
    }

    /// A `workspace` whose roots all failed to resolve grants nothing, rather than everything.
    #[test]
    fn a_workspace_with_no_resolvable_root_writes_nowhere() {
        let temp = tempfile::tempdir().expect("tempdir");
        let missing = temp.path().join("deleted-under-us");
        let cwd = workspace::SharedCwd::new(missing);
        let scope = workspace::WriteScope::confined(vec![]);
        let reads = workspace::ReadScope::unconfined(crate::permission::SharedPermission::new(
            Permission::Workspace,
            crate::permission::EnabledPermissions::ALL,
        ));

        let confinement = Confinement::resolve(
            true,
            Permission::Workspace,
            &scope,
            &reads,
            &cwd,
            crate::config::Network::Host,
        );
        assert!(confinement.is_sandboxed(), "it must still be sandboxed");
        assert!(
            // Not `is_sandboxed()`, which holds by construction for any `Workspace(_)` and so
            // said nothing. What matters is that the root list came back empty, because that is
            // what every dialect turns into "no write may land anywhere".
            confinement.writable().is_empty(),
            "and must grant no writable root, which is read-only in effect"
        );
    }

    /// The confinement carries the session's network setting at every confined level, and an
    /// unconfined call reports the host's, since nothing holds a narrower setting there.
    #[test]
    fn the_confinement_carries_the_network_below_unrestricted() {
        use crate::permission::{EnabledPermissions, Permission, SharedPermission};
        let temp = tempfile::tempdir().expect("tempdir");
        let cwd =
            crate::workspace::SharedCwd::new(crate::workspace::canonical_for_test(temp.path()));
        let permission = SharedPermission::new(Permission::Read, EnabledPermissions::ALL);
        let scope = crate::workspace::WriteScope::new(
            permission.clone(),
            crate::workspace::SharedRoots::default(),
            crate::workspace::WriteLocks::default(),
            &crate::paths::Directories::new(None, None),
        );
        let reads = crate::workspace::ReadScope::unconfined(permission);
        for level in [Permission::Read, Permission::Workspace] {
            let confined = Confinement::resolve(
                true,
                level,
                &scope,
                &reads,
                &cwd,
                crate::config::Network::None,
            );
            assert_eq!(confined.network(), crate::config::Network::None, "{level}");
        }
        assert_eq!(
            Confinement::resolve(
                true,
                Permission::Unrestricted,
                &scope,
                &reads,
                &cwd,
                crate::config::Network::None
            )
            .network(),
            crate::config::Network::Host
        );
    }

    /// The seatbelt profile opens the network with one rule, appended on `host` and withheld on
    /// `none`, under which `(deny default)` refuses every outbound socket.
    #[test]
    fn the_seatbelt_profile_opens_the_network_only_on_host() {
        let root = std::path::PathBuf::from("/Users/someone/work");
        let (open, _) = sandbox_profile_for(
            std::slice::from_ref(&root),
            None,
            &[],
            crate::config::Network::Host,
        );
        assert!(open.contains("(allow network-outbound)"), "{open}");
        let (closed, _) = sandbox_profile_for(
            std::slice::from_ref(&root),
            None,
            &[],
            crate::config::Network::None,
        );
        assert!(!closed.contains("network-outbound"), "{closed}");
        let (remote, _) = sandbox_profile_for(
            std::slice::from_ref(&root),
            None,
            &[],
            crate::config::Network::Remote,
        );
        assert!(
            !remote.contains("network-outbound"),
            "`remote` is held as `none`, never as `host`: {remote}"
        );
        assert!(
            closed.contains("(deny default)"),
            "the deny is what refuses the sockets the rule no longer allows: {closed}"
        );
    }
}
