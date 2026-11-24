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
mod tests {

    /// A set is large by its share of the window it rides in: what is nothing on a 1M-token
    /// profile is a twentieth of a 128k one.
    #[test]
    fn a_set_is_large_by_its_share_of_the_window() {
        assert_eq!(large_share(8_449, 1_000_000), None);
        assert_eq!(large_share(8_449, 128_000), Some(6));
        assert_eq!(
            large_share(50_000, 1_000_000),
            None,
            "exactly the share is not past it"
        );
        assert_eq!(large_share(50_001, 1_000_000), Some(5));
        assert_eq!(large_share(1, 0), Some(100), "a window of nothing");
    }

    use super::*;

    fn write(dir: &Path, name: &str, body: &str) {
        std::fs::write(dir.join(name), body).expect("write fixture");
    }

    #[test]
    fn read_dir_concatenates_in_lexical_order() {
        let temp = tempfile::tempdir().expect("tempdir");
        write(temp.path(), "20-second.md", "second");
        write(temp.path(), "10-first.md", "first");
        write(temp.path(), "notes.txt", "ignored, not markdown");

        let found = read_dir(temp.path(), FileFilter::MarkdownOnly).expect("some");
        assert_eq!(found.text, "first\n\nsecond");
        match found.source {
            InstructionsSource::Files(paths) => {
                assert_eq!(paths.len(), 2, "only the *.md files contribute");
                assert!(paths[0].ends_with("10-first.md"));
            }
            other => panic!("expected Files, got {other:?}"),
        }
    }

    #[test]
    fn read_dir_skips_blank_files() {
        let temp = tempfile::tempdir().expect("tempdir");
        write(temp.path(), "10-real.md", "real content");
        write(temp.path(), "20-blank.md", "   \n\t\n");

        let found = read_dir(temp.path(), FileFilter::MarkdownOnly).expect("some");
        assert_eq!(found.text, "real content");
    }

    #[test]
    fn read_dir_on_empty_directory_is_none() {
        let temp = tempfile::tempdir().expect("tempdir");
        assert!(read_dir(temp.path(), FileFilter::MarkdownOnly).is_none());
    }

    /// An explicitly named path failing quietly would leave the agent running without the guidance
    /// the user believes they supplied, so it errors where discovery would shrug.
    #[test]
    fn read_explicit_errors_on_a_missing_path() {
        let temp = tempfile::tempdir().expect("tempdir");
        let missing = temp.path().join("nope.md");
        let error = read_explicit(&missing).expect_err("must not be silent");
        assert!(error.to_string().contains("nope.md"), "{error}");
    }

    #[test]
    fn read_explicit_errors_on_an_empty_file() {
        let temp = tempfile::tempdir().expect("tempdir");
        write(temp.path(), "empty.md", "  \n ");
        let error = read_explicit(&temp.path().join("empty.md")).expect_err("must not be silent");
        assert!(error.to_string().contains("empty"), "{error}");
    }

    /// A ConfigMap mounts as a directory of keys, so an explicit path has to accept one.
    #[test]
    fn read_explicit_accepts_a_directory() {
        let temp = tempfile::tempdir().expect("tempdir");
        write(temp.path(), "10-a.md", "alpha");
        write(temp.path(), "20-b.md", "beta");

        let found = read_explicit(temp.path()).expect("ok");
        assert_eq!(found.text, "alpha\n\nbeta");
    }

    /// A ConfigMap key is frequently just `instructions`, with no extension. Requiring one would
    /// turn a naming choice made in someone else's YAML into a startup failure inside a pod.
    #[test]
    fn read_explicit_directory_takes_files_without_a_markdown_extension() {
        let temp = tempfile::tempdir().expect("tempdir");
        write(temp.path(), "instructions", "no extension here");

        assert_eq!(
            read_explicit(temp.path()).expect("ok").text,
            "no extension here"
        );
        // The conventional directory stays choosier: it shares the config directory with other
        // content, so a stray file there must not become instructions.
        assert!(read_dir(temp.path(), FileFilter::MarkdownOnly).is_none());
    }

    /// The shape Kubernetes actually produces: `..data` symlinked at a timestamped directory, and
    /// one symlink per key beside it. The directories have to drop out without being listed.
    #[test]
    #[cfg(unix)]
    fn read_explicit_handles_a_configmap_symlink_farm() {
        let temp = tempfile::tempdir().expect("tempdir");
        let versioned = temp.path().join("..2026_08_11_00_00_00.123456789");
        std::fs::create_dir(&versioned).expect("mkdir");
        std::fs::write(versioned.join("instructions.md"), "from the configmap").expect("write");
        std::os::unix::fs::symlink(&versioned, temp.path().join("..data")).expect("symlink data");
        std::os::unix::fs::symlink(
            versioned.join("instructions.md"),
            temp.path().join("instructions.md"),
        )
        .expect("symlink key");

        let found = read_explicit(temp.path()).expect("ok");
        assert_eq!(
            found.text, "from the configmap",
            "the key must be read exactly once, with the ..data directory skipped"
        );
    }

    #[test]
    fn read_file_trims_and_reports_blank_as_none() {
        let temp = tempfile::tempdir().expect("tempdir");
        write(temp.path(), "padded.md", "\n\n  body  \n\n");
        assert_eq!(
            read_file(&temp.path().join("padded.md")).as_deref(),
            Some("body")
        );
        write(temp.path(), "blank.md", "\n\t ");
        assert!(read_file(&temp.path().join("blank.md")).is_none());
        assert!(read_file(&temp.path().join("absent.md")).is_none());
    }

    /// A relative entry is what the list is for: `AGENTS.md` names whichever project the session
    /// is in. The directory is the session's, handed in, never the process's.
    #[test]
    fn listed_files_resolve_a_relative_entry_against_the_directory_and_keep_an_absolute_one() {
        let project = tempfile::tempdir().expect("tempdir");
        let elsewhere = tempfile::tempdir().expect("tempdir");
        write(project.path(), "AGENTS.md", "project rules\n");
        write(elsewhere.path(), "site.md", "site rules");

        let entries = [PathBuf::from("AGENTS.md"), elsewhere.path().join("site.md")];
        let found = read_files(&entries, project.path()).expect("some");
        assert_eq!(found.text, "project rules\n\nsite rules");
        assert_eq!(
            found.source,
            InstructionsSource::Files(vec![
                project.path().join("AGENTS.md"),
                elsewhere.path().join("site.md"),
            ])
        );
    }

    /// Most directories have no `AGENTS.md`, so an absent entry is the ordinary case and reads as
    /// nothing rather than as the refusal an explicitly named path gets.
    #[test]
    fn a_missing_listed_file_is_skipped() {
        let project = tempfile::tempdir().expect("tempdir");
        write(project.path(), "AGENTS.md", "project rules");
        let entries = [PathBuf::from("absent.md"), PathBuf::from("AGENTS.md")];
        assert_eq!(
            read_files(&entries, project.path()).expect("some").text,
            "project rules"
        );
        assert!(read_files(&[PathBuf::from("absent.md")], project.path()).is_none());
    }

    /// A listed directory is one the user named outright, so it takes any regular file, as the
    /// path `MEKA_INSTRUCTIONS_FILE` names does.
    #[test]
    fn a_listed_directory_is_read_like_an_explicitly_named_one() {
        let project = tempfile::tempdir().expect("tempdir");
        let rules = project.path().join("rules");
        std::fs::create_dir(&rules).expect("mkdir");
        write(&rules, "20-style", "style");
        write(&rules, "10-scope.md", "scope");
        let found = read_files(&[PathBuf::from("rules")], project.path()).expect("some");
        assert_eq!(found.text, "scope\n\nstyle");
    }

    /// A file that is there but is not text warns and drops out, rather than putting bytes the
    /// model cannot read into every request.
    #[test]
    fn a_listed_file_that_is_not_text_is_skipped() {
        let project = tempfile::tempdir().expect("tempdir");
        std::fs::write(project.path().join("AGENTS.md"), [0xff, 0xfe, 0xfd]).expect("write bytes");
        assert!(read_files(&[PathBuf::from("AGENTS.md")], project.path()).is_none());
    }

    /// A set is counted by the pieces it was read as: every file a directory contributed, one
    /// for a flag or a variable, whose text arrives whole.
    #[test]
    fn a_set_counts_its_files_and_a_flag_as_one() {
        let temp = tempfile::tempdir().expect("tempdir");
        for name in ["00-style.md", "10-tools.md"] {
            std::fs::write(temp.path().join(name), "rule\n").expect("write");
        }
        let directory = read_explicit(temp.path()).expect("a directory of two");
        assert_eq!(directory.count(), 2);
        let one = read_explicit(&temp.path().join("00-style.md")).expect("one file");
        assert_eq!(one.count(), 1);
        let flag = resolve(
            &crate::config::StandingInstructions::Flag("be brief".to_string()),
            &Directories::new(None, None),
        )
        .expect("resolves")
        .expect("a flag is a set");
        assert_eq!(flag.count(), 1);
    }

    #[test]
    fn join_puts_the_listed_files_after_the_standing_text() {
        let listed = || {
            Some(Instructions {
                text: "listed".to_string(),
                source: InstructionsSource::Files(Vec::new()),
            })
        };
        assert_eq!(
            join(Some("standing".to_string()), listed()).as_deref(),
            Some("standing\n\nlisted")
        );
        assert_eq!(
            join(Some("standing".to_string()), None).as_deref(),
            Some("standing")
        );
        assert_eq!(join(None, listed()).as_deref(), Some("listed"));
        assert_eq!(join(None, None), None);
    }
}
