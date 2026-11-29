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
                && old_appcontainer.contains("set `[permissions].network = \"remote\"` to silence"),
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

/// End to end through `sandbox-exec`: a confined command cannot read Meka's store through the
/// data volume's own path to it either. The store is listed with that path, which the filesystem
/// says is the same directory, so the profile denies both.
#[test]
#[cfg(target_os = "macos")]
fn a_seatbelted_shell_cannot_read_meka_s_store_through_the_data_volume_s_path() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = crate::workspace::canonical_for_test(temp.path()).join("meka");
    std::fs::create_dir(&store).expect("store");
    std::fs::write(store.join("meka.db"), "secret\n").expect("write");
    let through_the_volume = std::path::Path::new("/System/Volumes/Data")
        .join(store.strip_prefix("/").expect("absolute"));
    assert!(
        through_the_volume.join("meka.db").is_file(),
        "the premise: the data volume's own path reaches the store: {}",
        through_the_volume.display()
    );
    let listed = crate::workspace::private_directories(&crate::paths::Directories::new(
        Some(store.clone()),
        Some(store.clone()),
    ));
    assert_eq!(
        listed,
        vec![store.clone(), through_the_volume.clone()],
        "the store is listed with its path on the data volume"
    );
    let (profile, params) = sandbox_profile_for(&[], None, &listed, crate::config::Network::Host);
    let status = std::process::Command::new(SANDBOX_EXEC_PATH)
        .arg("-p")
        .arg(&profile)
        .args(&params)
        .arg("/bin/sh")
        .arg("-c")
        .arg(
            "if cat \"$0/meka.db\" >/dev/null 2>&1; then exit 5; fi; \
             if cat \"$1/meka.db\" >/dev/null 2>&1; then exit 4; fi; exit 0",
        )
        .arg(&store)
        .arg(&through_the_volume)
        .status()
        .expect("spawn sandbox-exec");
    match status.code() {
        Some(0) => {}
        Some(5) => panic!("the store was readable at its own path"),
        Some(4) => panic!("the store was readable through the data volume's path"),
        other => panic!("sandbox-exec did not run the command: exit {other:?}"),
    }
}

#[test]
fn the_seatbelt_profile_passes_roots_as_parameters_not_profile_text() {
    let roots = vec![
        std::path::PathBuf::from(r#"/tmp/it's "quoted""#),
        std::path::PathBuf::from(r"/tmp/trailing\"),
    ];
    let (profile, params) = sandbox_profile_for(&roots, None, &[], crate::config::Network::Host);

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
    let absent = backend_unavailable_reason(&require_landlock_layer(alone(), Err(libc::ENOSYS)))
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
    let cwd = crate::workspace::SharedCwd::new(crate::workspace::canonical_for_test(temp.path()));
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
