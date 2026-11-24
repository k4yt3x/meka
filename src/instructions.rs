//! User-authored instructions: standing guidance appended to Meka's own system prompt.
//!
//! Content, not configuration. Like [`crate::skills`] and [`crate::memory`], it lives at a
//! conventional path under the config directory rather than behind a key in `config.toml`, because
//! prose long enough to be worth writing is miserable to maintain inside a TOML string.
//!
//! Two shapes are accepted, mirroring the familiar `conf.d` convention: a single
//! `<config>/instructions.md`, or a `<config>/instructions/` directory whose `*.md` files are
//! concatenated in lexical order so a large set can be split (`00-style.md`, `10-security.md`, …).
//! The directory wins when both exist.
//!
//! Unlike skills and memory this is read once, at startup, and lands in the system prompt rather
//! than the per-turn `<context>` block: the system prompt is the cached prefix, so a large
//! instruction set is billed once, whereas re-reading it per turn would either invalidate that
//! prefix whenever the file changed or push the text into the conversation. The cost is that edits
//! take effect on the next run, which for `meka serve` and `meka acp` means the next restart.
//!
//! `[instructions].files` names more places, a project's `AGENTS.md` among them. Those are read
//! when a session opens rather than at startup, because a relative entry means the session's
//! working directory, which the screen takes from where it was launched, a resume from what the row
//! recorded, and `serve` and ACP from the client, per session.

use std::path::{Path, PathBuf};

use crate::paths::Directories;

/// The share of a profile's context window, in percent, past which a session's instructions are
/// reported as large. Not enforced: a big preamble can be exactly what the user wants, and it is
/// cached, so this warns rather than truncates.
const LARGE_INSTRUCTIONS_PERCENT: u64 = 5;

/// Cap on how many `*.md` files one `instructions/` directory contributes, mirroring
/// [`crate::memory`]'s bound on an unpruned store. A directory past this is far more likely to be
/// pointed at the wrong place than to be intentional.
const MAX_INSTRUCTION_FILES: usize = 100;

/// `<config>/instructions.md`, the single-file form.
pub(crate) fn instructions_file(directories: &Directories) -> Option<PathBuf> {
    directories
        .config_dir()
        .map(|dir| dir.join("instructions.md"))
}

/// `<config>/instructions/`, the split form.
pub(crate) fn instructions_dir(directories: &Directories) -> Option<PathBuf> {
    directories.config_dir().map(|dir| dir.join("instructions"))
}

/// Where a resolved instruction set came from, so `meka instructions show` can answer "why is the
/// model being told this" without the user guessing at precedence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum InstructionsSource {
    /// `--instructions`.
    Flag,
    /// `MEKA_INSTRUCTIONS`.
    Env,
    /// `MEKA_INSTRUCTIONS_FILE`, or the conventional path. Carries every file that contributed, in
    /// the order they were concatenated.
    Files(Vec<PathBuf>),
}

impl std::fmt::Display for InstructionsSource {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Flag => write!(formatter, "--instructions"),
            Self::Env => write!(formatter, "MEKA_INSTRUCTIONS"),
            Self::Files(paths) => {
                let rendered: Vec<String> = paths
                    .iter()
                    .map(|path| path.display().to_string())
                    .collect();
                write!(formatter, "{}", rendered.join(", "))
            }
        }
    }
}

/// A resolved instruction set and where it came from.
#[derive(Debug, Clone)]
pub(crate) struct Instructions {
    pub(crate) text: String,
    pub(crate) source: InstructionsSource,
}

impl Instructions {
    /// How many pieces the set was read as: each file that contributed, or one for a flag or a
    /// variable, whose text arrives whole.
    pub(crate) fn count(&self) -> usize {
        match &self.source {
            InstructionsSource::Flag | InstructionsSource::Env => 1,
            InstructionsSource::Files(paths) => paths.len(),
        }
    }
}

/// The split form, when it is in charge: `<config>/instructions/` with markdown in it. An empty
/// directory stands aside for the file, so this is the one answer to whether a write to the file
/// would reach a session.
pub(crate) fn discover_directory(directories: &Directories) -> Option<Instructions> {
    let dir = instructions_dir(directories)?;
    if !dir.is_dir() {
        return None;
    }
    read_dir(&dir, FileFilter::MarkdownOnly)
}

/// Read the conventional location. `<config>/instructions/` takes precedence over
/// `<config>/instructions.md`, so splitting a grown file is a rename rather than a migration.
///
/// A missing path is simply "no instructions" and returns `None`; an unreadable one warns and is
/// skipped, so a single bad file never hides the rest of a directory. Returns `None` for a set that
/// is entirely whitespace, matching the treatment of an empty `--instructions`.
pub(crate) fn discover(directories: &Directories) -> Option<Instructions> {
    if let Some(found) = discover_directory(directories) {
        return Some(found);
    }
    let file = instructions_file(directories)?;
    read_file(&file).map(|text| Instructions {
        text,
        source: InstructionsSource::Files(vec![file]),
    })
}

/// Read one explicit path, for `MEKA_INSTRUCTIONS_FILE`. A directory is accepted and concatenated
/// the same way the conventional one is, so a ConfigMap mounted as a directory of keys works
/// without the caller having to know which shape Meka expects.
///
/// Unlike [`discover`] a missing or unreadable path is an error rather than silence: the user named
/// it explicitly, so failing quietly would leave the agent running without the guidance they
/// believe they supplied.
pub(crate) fn read_explicit(path: &Path) -> crate::error::Result<Instructions> {
    if path.is_dir() {
        // Any regular file counts here, not just `*.md`. The user named this directory and nothing
        // else lives in it, whereas the conventional `instructions/` sits among Meka's other
        // content and has to be choosier. It also happens to be what containers need: a
        // ConfigMap key is often just `instructions`, and requiring an extension would turn a
        // naming choice made elsewhere into a startup failure inside a pod.
        return read_dir(path, FileFilter::AnyRegularFile).ok_or_else(|| {
            crate::error::MekaError::Config(format!(
                "instructions directory '{}' has no readable files",
                path.display()
            ))
        });
    }
    let text = std::fs::read_to_string(path).map_err(|error| {
        crate::error::MekaError::Config(format!(
            "failed to read instructions file '{}': {}",
            path.display(),
            error
        ))
    })?;
    let text = text.trim().to_string();
    if text.is_empty() {
        return Err(crate::error::MekaError::Config(format!(
            "instructions file '{}' is empty",
            path.display()
        )));
    }
    Ok(Instructions {
        text,
        source: InstructionsSource::Files(vec![path.to_path_buf()]),
    })
}

/// Where a `[instructions].files` entry points from `directory`, the session's working directory:
/// a relative entry is under it, an absolute one is where it says.
pub(crate) fn listed_path(entry: &Path, directory: &Path) -> PathBuf {
    if entry.is_absolute() {
        entry.to_path_buf()
    } else {
        directory.join(entry)
    }
}

/// Read the files `[instructions].files` names for one session, each through [`listed_path`]. An
/// entry that is a directory is read the way an explicit one is, any regular file in it.
///
/// A missing entry is skipped without a warning, unlike a path `MEKA_INSTRUCTIONS_FILE` names: a
/// relative entry is absent from most directories by design, and the list wants one rule. A file
/// that is there but cannot be read still warns, through [`read_file`].
pub(crate) fn read_files(entries: &[PathBuf], directory: &Path) -> Option<Instructions> {
    let mut used: Vec<PathBuf> = Vec::new();
    let mut sections: Vec<String> = Vec::new();
    for entry in entries {
        let path = listed_path(entry, directory);
        if path.is_dir() {
            if let Some(found) = read_dir(&path, FileFilter::AnyRegularFile) {
                sections.push(found.text);
                if let InstructionsSource::Files(paths) = found.source {
                    used.extend(paths);
                }
            }
            continue;
        }
        match read_file(&path) {
            Some(text) => {
                sections.push(text);
                used.push(path);
            }
            None if !path.exists() => {
                let path = path.display();
                tracing::debug!("no instructions file at '{path}'");
            }
            None => {}
        }
    }
    if sections.is_empty() {
        return None;
    }
    Some(Instructions {
        text: sections.join("\n\n"),
        source: InstructionsSource::Files(used),
    })
}

/// The standing text with a session's listed files after it, separated the way the directory form
/// separates two files. `None` when neither has anything.
pub(crate) fn join(standing: Option<String>, listed: Option<Instructions>) -> Option<String> {
    match (standing, listed) {
        (Some(standing), Some(listed)) => Some(format!("{standing}\n\n{}", listed.text)),
        (Some(standing), None) => Some(standing),
        (None, Some(listed)) => Some(listed.text),
        (None, None) => None,
    }
}

/// Which files in a directory count as instructions.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FileFilter {
    /// The conventional `instructions/`, which shares the config directory with other things and so
    /// only takes `*.md`.
    MarkdownOnly,
    /// A directory the user named outright, where anything present was put there on purpose.
    AnyRegularFile,
}

/// Concatenate every readable file in `root` that `filter` accepts, lexically by file name so the
/// `NN-topic.md` idiom orders the result predictably. Returns `None` when nothing readable and
/// non-empty was found.
fn read_dir(root: &Path, filter: FileFilter) -> Option<Instructions> {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) => {
            let path = root.display();
            tracing::warn!("failed to read instructions directory '{path}': {error}");
            return None;
        }
    };

    let mut paths: Vec<PathBuf> = entries
        .filter_map(|entry| match entry {
            Ok(entry) => Some(entry.path()),
            Err(error) => {
                tracing::warn!("skipping unreadable instructions entry: {error}");
                None
            }
        })
        .filter(|path| {
            // `is_file` follows symlinks, which is what a Kubernetes ConfigMap mount is made of: a
            // `..data` symlink to a timestamped directory, plus one symlink per key. The
            // directories in that layout fail the check and drop out on their own.
            path.is_file()
                && (filter == FileFilter::AnyRegularFile
                    || path
                        .extension()
                        .and_then(|extension| extension.to_str())
                        .is_some_and(|extension| extension.eq_ignore_ascii_case("md")))
        })
        .collect();
    paths.sort();

    if paths.len() > MAX_INSTRUCTION_FILES {
        let path = root.display();
        let count = paths.len();
        tracing::warn!(
            "instructions directory '{path}' holds {count} files; reading the first \
             {MAX_INSTRUCTION_FILES}"
        );
        paths.truncate(MAX_INSTRUCTION_FILES);
    }

    let mut used: Vec<PathBuf> = Vec::new();
    let mut sections: Vec<String> = Vec::new();
    for path in paths {
        match read_file(&path) {
            Some(text) => {
                sections.push(text);
                used.push(path);
            }
            None => continue,
        }
    }

    if sections.is_empty() {
        return None;
    }
    Some(Instructions {
        // Blank line between files so two sets can't run their last and first lines together into
        // one accidental sentence.
        text: sections.join("\n\n"),
        source: InstructionsSource::Files(used),
    })
}

/// Read one file, trimmed. `None` for missing, unreadable, or blank, with a warning for the middle
/// case only: a missing file is the normal state for an install that never wrote one.
fn read_file(path: &Path) -> Option<String> {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            let text = text.trim().to_string();
            (!text.is_empty()).then_some(text)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            let path = path.display();
            tracing::warn!("failed to read instructions file '{path}': {error}");
            None
        }
    }
}

/// Report the instructions a session carries, every set of them, when together they take more
/// than [`LARGE_INSTRUCTIONS_PERCENT`] of `context_window`, the window of `profile`, which the
/// session runs on. Silent otherwise.
///
/// They ride the cached prefix so the ongoing cost is small, but every request carries them, and
/// what they cost is their share of the window: a set that is nothing on one profile crowds a
/// smaller one. A share that large is usually a directory pointed somewhere unintended rather than
/// a decision.
pub(crate) fn warn_if_large(sets: &[&Instructions], profile: &str, context_window: u64) {
    let estimate: u64 = sets
        .iter()
        .map(|set| crate::tokens::estimate_text(&set.text))
        .sum();
    if let Some(percent) = large_share(estimate, context_window) {
        let sources = sets
            .iter()
            .map(|set| set.source.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        tracing::warn!(
            "instructions from {sources} take ~{estimate} tokens, {percent}% of the context \
             window of profile '{profile}'"
        );
    }
}

/// The percent of `context_window` that `estimate` tokens take, when it is past
/// [`LARGE_INSTRUCTIONS_PERCENT`].
fn large_share(estimate: u64, context_window: u64) -> Option<u64> {
    (estimate.saturating_mul(100) > context_window.saturating_mul(LARGE_INSTRUCTIONS_PERCENT))
        .then(|| estimate.saturating_mul(100) / context_window.max(1))
}

/// [`resolve`] over the persistent tiers only, for `meka instructions show`: a per-run
/// `--instructions` is not part of what a standalone query is asking about.
pub(crate) fn resolve_for_display(
    environment: &crate::config::Environment,
    directories: &Directories,
) -> crate::error::Result<Option<Instructions>> {
    resolve(
        &crate::config::StandingInstructions::select(None, environment),
        directories,
    )
}

/// Read the standing instructions from the tier [`crate::config::StandingInstructions::select`]
/// chose.
///
/// A flag or an inline value that is blank is no instructions at all rather than a fall-through to
/// the next tier: the user said "none", and the conventional file is not what they meant.
pub(crate) fn resolve(
    selection: &crate::config::StandingInstructions,
    directories: &Directories,
) -> crate::error::Result<Option<Instructions>> {
    use crate::config::StandingInstructions;
    let inline = |text: &str, source: InstructionsSource| {
        let text = text.trim();
        (!text.is_empty()).then(|| Instructions {
            text: text.to_string(),
            source,
        })
    };
    match selection {
        StandingInstructions::Flag(text) => Ok(inline(text, InstructionsSource::Flag)),
        StandingInstructions::Inline(text) => Ok(inline(text, InstructionsSource::Env)),
        StandingInstructions::File(path) => read_explicit(path).map(Some),
        StandingInstructions::Conventional => Ok(discover(directories)),
        StandingInstructions::Conflict => Err(crate::error::MekaError::Config(
            "`MEKA_INSTRUCTIONS` and `MEKA_INSTRUCTIONS_FILE` are both set; unset one".to_string(),
        )),
    }
}
#[cfg(test)]
mod tests;
