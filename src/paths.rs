//! Where Meka keeps things: the configuration and data directories, the file each holds, and the
//! `~` expansion every path setting goes through. A leaf, so any layer may ask without reaching
//! into `config`.

use std::path::{Path, PathBuf};

/// Expand a leading `~` or `~/` in a user-supplied path to the home directory.
///
/// Returns `None` only when a tilde needs the home directory but it cannot be determined, which the
/// caller reports rather than silently treating `~` as a relative directory of that name.
///
/// Shared by the screen's `/cd` (and its path completer) and by `[skills] additional_directories`,
/// so a tilde means the same thing wherever a user types a path. Deliberately does *not* expand
/// `~user`: that needs a password-database lookup, and no config surface here has ever accepted the
/// form.
pub(crate) fn expand_user_path(target: &str) -> Option<PathBuf> {
    if target.is_empty() || target == "~" {
        dirs::home_dir()
    } else if let Some(rest) = target
        .strip_prefix('~')
        .and_then(|rest| rest.strip_prefix(std::path::is_separator))
    {
        // `is_separator`, not a literal `"~/"`. On Windows both `/` and `\` separate, and `~\` is
        // the spelling a user reaches for there because that is what PowerShell's own tilde
        // expansion produces. Matched on `~/` only, `~\projects` stays a literal relative
        // directory of that name.
        dirs::home_dir().map(|home| home.join(rest))
    } else {
        Some(PathBuf::from(target))
    }
}

/// Where an installation keeps things: its config directory (`config.toml`, `skills/`, the
/// instructions) and its data directory (`meka.db`). Either is absent when the platform names none
/// and no override was given.
///
/// The two paths as given and nothing derived from them: what is computed from a directory (a
/// canonical form, whether it exists) is computed where it is asked, since the data directory may
/// not exist when the process starts and exist a moment later.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Directories {
    config: Option<PathBuf>,
    data: Option<PathBuf>,
}

impl Directories {
    /// The directories as given.
    pub(crate) fn new(config: Option<PathBuf>, data: Option<PathBuf>) -> Self {
        Self { config, data }
    }

    /// `MEKA_CONFIG_DIR` and `MEKA_DATA_DIR`, else the platform's own: `dirs::config_dir()` and
    /// `dirs::data_dir()`, each joined with `meka`. Refuses a relative override, naming it.
    ///
    /// The overrides are used by tests for per-run isolation and by power users who want a
    /// non-standard location. They are the only reliable way to isolate state on macOS and Windows,
    /// where `dirs::config_dir()` doesn't honor `XDG_CONFIG_HOME`. `dirs::data_dir()` honors
    /// `XDG_DATA_HOME` on Linux, returns `~/Library/Application Support` on macOS, and `%APPDATA%`
    /// on Windows.
    ///
    /// A relative override fails closed, before anything reads either directory. Falling back to
    /// the platform directory would act on the real configuration and the real store, credentials
    /// and all, when the user asked for another place; resolving it against the working directory
    /// would give each launch directory its own store. Neither is what was meant, and for
    /// `MEKA_DATA_DIR` the reason is sharper: `meka.db` holds every provider credential.
    ///
    /// A platform with no directory gets no silent fallback either: writing the session store to a
    /// wrong-for-the-platform path is worse than asking the user to set `MEKA_DATA_DIR`, so the
    /// directory is absent and what needs it says so.
    pub(crate) fn from_environment() -> Result<Self, String> {
        Ok(Self::new(
            directory_of(
                "MEKA_CONFIG_DIR",
                std::env::var_os("MEKA_CONFIG_DIR"),
                dirs::config_dir,
            )?,
            directory_of(
                "MEKA_DATA_DIR",
                std::env::var_os("MEKA_DATA_DIR"),
                dirs::data_dir,
            )?,
        ))
    }

    /// The directory that contains `config.toml`, `skills/` and the instructions.
    pub(crate) fn config_dir(&self) -> Option<&Path> {
        self.config.as_deref()
    }

    /// The directory `meka.db` lives in.
    pub(crate) fn data_dir(&self) -> Option<&Path> {
        self.data.as_deref()
    }

    /// `config.toml`'s path, under [`Self::config_dir`].
    pub(crate) fn config_file(&self) -> Option<PathBuf> {
        self.config_dir().map(|dir| dir.join("config.toml"))
    }

    /// The skills directory Meka itself manages, under [`Self::config_dir`].
    pub(crate) fn skills_dir(&self) -> Option<PathBuf> {
        self.config_dir().map(|dir| dir.join("skills"))
    }

    /// The roots to scan, in precedence order: Meka's own first, then `additional_directories` as
    /// given.
    ///
    /// Meka's own root leads because it is the store the user curates *through Meka*, and because
    /// it is the only one anything writes to; a skill there should not be shadowed by a copy
    /// another client installed.
    pub(crate) fn skill_roots(&self, extra: &[PathBuf]) -> Vec<PathBuf> {
        self.skills_dir()
            .into_iter()
            .chain(extra.iter().cloned())
            .collect()
    }
}

/// What a directory override holds. An empty value reads as unset, as an empty `XDG_*` does: a
/// shell profile's `MEKA_CONFIG_DIR=` or a systemd unit that exports one blank asks for nothing.
enum Override {
    Unset,
    Absolute(PathBuf),
    Relative(PathBuf),
}

fn override_of(value: Option<std::ffi::OsString>) -> Override {
    match value {
        None => Override::Unset,
        Some(value) if value.is_empty() => Override::Unset,
        Some(value) => {
            let path = PathBuf::from(value);
            if path.is_absolute() {
                Override::Absolute(path)
            } else {
                Override::Relative(path)
            }
        }
    }
}

/// One directory of [`Directories::from_environment`]: `variable`'s absolute `value`, else
/// `platform`'s directory joined with `meka`; a relative value is refused.
fn directory_of(
    variable: &str,
    value: Option<std::ffi::OsString>,
    platform: fn() -> Option<PathBuf>,
) -> Result<Option<PathBuf>, String> {
    match override_of(value) {
        Override::Absolute(path) => Ok(Some(path)),
        Override::Relative(path) => Err(format!(
            "`{variable}` must be an absolute path, not '{}'",
            path.display()
        )),
        Override::Unset => Ok(platform().map(|base| base.join("meka"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A relative override is refused, and no directory is resolved from it meanwhile, neither the
    /// platform's nor one under the working directory; an empty one is unset, and an absolute one
    /// is taken as given.
    #[test]
    fn a_relative_directory_override_is_refused_and_resolves_to_nothing() {
        let absolute = std::env::temp_dir().join("meka-data-dir-test");
        let resolved =
            |value: std::ffi::OsString| directory_of("MEKA_DATA_DIR", Some(value), dirs::data_dir);

        let refused = resolved("relative/data".into()).expect_err("a relative override is refused");
        assert!(refused.contains("`MEKA_DATA_DIR`"), "{refused}");
        assert_eq!(
            resolved("".into()).expect("an empty override is no override"),
            dirs::data_dir().map(|base| base.join("meka")),
            "an empty one is unset"
        );
        assert_eq!(
            resolved(absolute.clone().into_os_string()).expect("an absolute override is honored"),
            Some(absolute),
            "and an absolute one is used verbatim"
        );
    }
}
