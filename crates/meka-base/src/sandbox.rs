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
//! and Bubblewrap's read-only bind is what refuses them. The Windows restricted token at
//! `workspace` cannot stop a command deleting what the user can delete, wherever it is: a
//! `WRITE_RESTRICTED` token's restricting SIDs are not asked about the right to delete.

pub mod appcontainer;
#[cfg(target_os = "linux")]
mod bubblewrap;
#[cfg(target_os = "linux")]
mod landlock;
pub mod seatbelt;
#[cfg(target_os = "windows")]
pub mod windows;

#[cfg(target_os = "linux")]
use self::bubblewrap::*;
#[cfg(target_os = "linux")]
pub use self::landlock::*;
use crate::config::SandboxBackend;

/// The capability a probe result grants: what the backend can do, or nothing when it is not usable.
pub fn capability_from_probe(probe: &BackendProbe) -> SandboxCapability {
    match probe {
        BackendProbe::Ok(capability) => capability.clone(),
        _ => SandboxCapability::Unavailable,
    }
}

/// Whether a confined command's reads follow the read boundary under `capability`: every backend
/// but the Windows restricted token, which has no say over reads. What the environment block
/// tells the model, so it is not told the shell reaches what a tool refused.
pub fn shell_confines_reads(capability: &SandboxCapability) -> bool {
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
pub fn held_network(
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
pub enum Confinement {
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
    pub fn resolve(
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
    pub fn network(&self) -> crate::config::Network {
        match self {
            Self::Unconfined => crate::config::Network::Host,
            Self::ReadOnly { network, .. } | Self::Workspace { network, .. } => *network,
        }
    }

    /// Whether a sandbox is applied at all, i.e. anything other than [`Self::Unconfined`].
    pub fn is_sandboxed(&self) -> bool {
        !matches!(self, Self::Unconfined)
    }

    /// The roots this call may write beneath. Empty for every state but [`Self::Workspace`].
    pub fn writable(&self) -> &[std::path::PathBuf] {
        match self {
            Self::Workspace { writable, .. } => writable,
            _ => &[],
        }
    }

    /// The roots this call may read beneath, or `None` when it reads everywhere.
    pub fn readable(&self) -> Option<&[std::path::PathBuf]> {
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
pub fn release_process_grants() {
    #[cfg(windows)]
    windows::process_grants().revoke_all();
}

/// What this process learned about the sandbox at startup: the backend it will use, whether it was
/// auto-picked, and the probe of that backend. Computed once by the host's bootstrap, because a
/// probe is a runtime fact about the machine rather than a setting, and it costs a smoke test.
#[derive(Debug, Clone)]
pub struct SandboxResolution {
    pub backend: crate::config::SandboxBackend,
    /// True when the backend was auto-resolved (the user pinned nothing). Gates the fallback
    /// startup warning, which must not nag a user who chose the fallback.
    pub(crate) auto_resolved: bool,
    pub probe: BackendProbe,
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
pub fn resolve_backend(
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
pub enum SandboxCapability {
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
    /// those surfaces, though at `workspace` not a deletion; it confines neither reads nor the
    /// network and cannot hide Meka's store, which is what the startup warning says when it is
    /// the automatic choice.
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
pub enum BackendProbe {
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
pub struct SandboxState {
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
    pub fn new(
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
pub enum WarnContext {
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
pub fn warn_if_sandbox_issues(state: &SandboxState, context: WarnContext) {
    for warning in sandbox_warnings(state, context) {
        tracing::warn!("{warning}");
    }
}

/// The warnings [`warn_if_sandbox_issues`] logs for `state` in `context`, as the lines a person
/// reads, in the order it logs them.
pub fn sandbox_warnings(state: &SandboxState, context: WarnContext) -> Vec<String> {
    let mut warnings = Vec::new();
    if !state.enabled {
        return warnings;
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
        warnings.push(format!(
            "no usable `read` sandbox ({named}{reason}{passed_over}); shell commands at `read` \
             fail{remedy}"
        ));
        return warnings;
    }

    if context != WarnContext::Startup {
        return warnings;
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
            warnings.push(format!(
                "`[permissions].network = \"{configured}\"` is held as `{held}` by {label}; set \
                 `[permissions].network = \"{held}\"` to silence this warning"
            ));
        } else {
            warnings.push(format!(
                "`[permissions].network = \"{configured}\"` holds for `web_fetch` only: the \
                 {label} backend cannot cut a command off the network"
            ));
        }
    }

    // The same, once, for the read boundary: the file tools keep it, a command under this backend
    // does not, and the environment block tells the model so.
    if state.confine_reads && !shell_confines_reads(&capability) {
        warnings.push(format!(
            "`[permissions].confine_reads` holds for the file tools only: the {label} backend \
             cannot confine a command's reads"
        ));
    }

    // Quiet once the backend is pinned: a user who wrote the fallback into the config chose it
    // over the stronger backend, and the shell page documents what that accepts.
    if state.auto_resolved
        && let Some(warning) = fallback_warning(state.backend, state.fallback_from.as_ref())
    {
        warnings.push(warning);
    }
    warnings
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
        // At `workspace` its write restriction does not reach the right to delete.
        let gives_up = "the token cannot hide Meka's store, confine a command's reads, cut a \
                        command off the network, or at `workspace` keep a command from deleting \
                        files outside the workspace";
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
/// `crates/meka-tools/src/shell.rs` so the two surfaces stay in sync.
pub fn backend_unavailable_reason(probe: &BackendProbe) -> Option<String> {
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
pub fn backend_label(backend: SandboxBackend, probe: &BackendProbe) -> Option<&'static str> {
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
pub fn backend_remedy(probe: &BackendProbe) -> Option<&'static str> {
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
#[cfg(any(test, feature = "testing", not(any(target_os = "linux", windows))))]
pub fn detect() -> SandboxCapability {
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
pub fn wrap_command_with_utf8_output(command: &str) -> String {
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
pub fn sandbox_child_env() -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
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
mod tests;
