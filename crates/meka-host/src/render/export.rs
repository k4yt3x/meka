//! A session's export and import as every surface writes and says them: the transcript's
//! Markdown, the file an export is written to, the archive an import reads, and the sentence an
//! import answers with.

use meka_base::conversation;
use meka_runtime::{catalog::Imported, edits::Transcript};

/// A session's transcript as the Markdown `meka session export` and a host's `/export` write.
///
/// Rendered from the history so pre-compaction turns are included. Compaction only hides older
/// turns from the model (it appends a boundary, never deletes), so the export walks the log and
/// renders every turn once plus a marker at each compaction point.
pub fn transcript_markdown(session_id: uuid::Uuid, transcript: &Transcript) -> String {
    conversation::format_session_as_markdown(
        session_id,
        transcript
            .history
            .iter()
            .map(|recorded| (&recorded.event, recorded.reply.as_ref())),
        &transcript.scratchpad_entries,
    )
}

/// Write `body`, session `session_id`'s export in `format`, to `output` (`-` for stdout, through
/// [`crate::render::text_for_stdout`]), or to `session-<id>.<ext>` in the working directory when
/// no path was given, answered with the path written.
pub fn write_session_export(
    session_id: uuid::Uuid,
    output: Option<&str>,
    format: SessionExportFormat,
    body: &str,
) -> anyhow::Result<Option<std::path::PathBuf>> {
    match output {
        Some("-") => {
            use std::io::IsTerminal as _;
            crate::render::write_stdout(crate::render::text_for_stdout(
                body,
                std::io::stdout().is_terminal(),
            ))?;
            Ok(None)
        }
        Some(path) => {
            write_export(std::path::Path::new(path), body)?;
            tracing::info!("exported session to {path}");
            Ok(Some(std::path::PathBuf::from(path)))
        }
        None => {
            let extension = match format {
                SessionExportFormat::Markdown => "md",
                SessionExportFormat::Json => "json",
            };
            let path = std::path::PathBuf::from(format!("session-{session_id}.{extension}"));
            write_export(&path, body)?;
            tracing::info!("exported session to {path}", path = path.display());
            Ok(Some(path))
        }
    }
}

/// Write an export to the destination the user named.
///
/// A regular file, or a path with nothing at it yet, is written atomically and owner-only, in a
/// directory left at its own mode: a transcript carries tool output, file contents and whatever was
/// pasted, and `std::fs::write` would leave it at the umask's mode. Anything else, a FIFO or a
/// device, is what the user chose to stream into and is written as given; replacing it with a file
/// would not be the export they asked for, and a reader that hangs up on it has to fail the
/// command.
fn write_export(path: &std::path::Path, body: &str) -> std::io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if !metadata.is_file() && !metadata.file_type().is_symlink() => {
            std::fs::write(path, body)
        }
        _ => meka_base::fs::write_chosen_file(path, body),
    }
}

/// The text of the archive file at `path`, or why it could not be read, as every surface that
/// imports a file says it.
pub fn read_archive(path: &std::path::Path) -> anyhow::Result<String> {
    std::fs::read_to_string(path)
        .map_err(|error| anyhow::anyhow!("failed to read '{}': {error}", path.display()))
}

/// What an import says it did: how many sessions it wrote, and the command that resumes its root,
/// `resume` followed by the root's id, each surface giving its own.
pub fn imported_sentence(imported: &Imported, resume: &str) -> String {
    format!(
        "Imported {count} session(s); resume the root with `{resume} {root}`",
        count = imported.written,
        root = imported.root
    )
}

/// Output format for `meka session export`. One spelling, [`Self::name`], on `--format`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionExportFormat {
    /// Rendered Markdown (single session).
    Markdown,
    /// Structured JSON (round-trippable; includes sub-agent children).
    Json,
}

impl SessionExportFormat {
    /// Every format, in the order the names sort.
    pub const ALL: [SessionExportFormat; 2] = [Self::Json, Self::Markdown];

    /// The one spelling `--format` takes.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Markdown => "markdown",
            Self::Json => "json",
        }
    }

    /// The names, joined for a refusal that lists what would have been accepted.
    pub(crate) fn supported() -> String {
        Self::ALL
            .iter()
            .map(|format| format.name())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

impl std::fmt::Display for SessionExportFormat {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.name())
    }
}

impl std::str::FromStr for SessionExportFormat {
    type Err = String;

    /// Refuses with the names that would have been accepted.
    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        Self::ALL
            .iter()
            .copied()
            .find(|format| format.name() == value)
            .ok_or_else(|| {
                format!(
                    "'{value}' is not an export format. Supported: {}",
                    Self::supported()
                )
            })
    }
}
