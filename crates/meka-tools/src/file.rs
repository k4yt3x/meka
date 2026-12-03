//! Filesystem tools: `file_read`, `file_write`, and `file_edit`. Image files are returned as
//! multimodal Image content blocks (transcoding to PNG when needed). Writes are gated by the active
//! permission level.
//!
//! All I/O goes through the canonicalized path and, on Unix, uses `O_NOFOLLOW` on the final
//! `open(2)` so a symlink swap between the permission check and the I/O cannot redirect the
//! operation onto an unintended target.

use std::{path::Path, sync::Arc};

use async_trait::async_trait;
use base64::Engine;
use meka_base::{
    conversation::ToolResultContent,
    error::{MekaError, Result},
    image::{ImageHandling, ImageSource, classify_extension, prepare_image_payload},
    permission::Permission,
    ports::Delegation,
};
use meka_provider::ToolDefinition;
use tokio::io::AsyncReadExt;

use super::{
    ReadStamp, ReadTracker, Tool, ToolOutput,
    util::{
        LineRange, MAX_SEARCH_MATCHES, canonicalize_for_tool, line_range, lines_shown_notice,
        no_lines_notice, optional_str, optional_str_allowing_empty, require_str, search_lines,
        truncate_string,
    },
};

/// Record `canonical` as read, stamped with what the file looks like right now.
///
/// A path that cannot be stated is simply not recorded, so the next `file_edit` asks for a re-read.
/// That is the right instruction: whatever stopped the stat will surface as a real error on the
/// second read, where it is legible, rather than as a silent edit against a file that moved.
async fn record_read(tracker: &ReadTracker, canonical: std::path::PathBuf) {
    if let Some(stamp) = ReadStamp::of_path(&canonical).await {
        tracker.write().await.insert(canonical, stamp);
    }
}

/// Record a read the client served, fingerprinting the text it gave us.
///
/// Not a disk stamp, because the two describe different documents. An editor serves its own copy of
/// every file it owns, saved or not, so a disk comparison is wrong in both directions: it fires
/// when the user saves a file nobody edited, and stays quiet when the user rewrites the buffer the
/// agent is about to edit. What *is* comparable is the next thing the editor serves, which
/// `file_edit` fetches anyway before editing.
async fn record_delegated_read(tracker: &ReadTracker, canonical: std::path::PathBuf, text: &str) {
    tracker
        .write()
        .await
        .insert(canonical, ReadStamp::of_delegated(text));
}

/// Record a file this tool has just written, stamped in whatever terms the route can answer for.
///
/// `content` is what was written, which on the delegated route is exactly what the editor now
/// holds, so the next edit compares against it and consecutive edits do not trip. Stamping a
/// delegated write from disk instead would leave the file looking unchanged until the user saved
/// and changed on the first save after that.
pub(super) async fn record_write(
    tracker: &ReadTracker,
    canonical: std::path::PathBuf,
    route: FileRoute,
    content: &str,
) {
    if route.is_delegated() {
        record_delegated_read(tracker, canonical, content).await;
    } else {
        record_read(tracker, canonical).await;
    }
}

/// The complaint to return when the file moved under the agent since it read it, or `None` when the
/// read still stands.
///
/// Every comparison is like against like. A [`ReadStamp::Disk`] record is checked against the disk;
/// a [`ReadStamp::Delegated`] one against the text the client has just served. Crossing them is
/// what makes the check useless on an editor-hosted file: the editor serves its own copy of
/// everything it owns, saved or not, so disk state answers a different question than the one asked.
///
/// A record whose source no longer matches the route is passed rather than guessed at. That happens
/// when the editor adopts or disowns a file between the read and the edit, and neither source can
/// speak for the other; the next write re-stamps it in the current terms, so it self-corrects after
/// one call. `content_is_local` says where `content` came from, which is not always where the
/// *write* goes. `file_write`'s degraded-probe arm writes through the delegate while reasoning from
/// disk bytes, and comparing those against a buffer fingerprint would refuse the write with a
/// complaint that no re-read could clear.
async fn stale_read_complaint(
    recorded: Option<ReadStamp>,
    route: FileRoute,
    content_is_local: bool,
    content: &str,
    canonical: &Path,
    path: &str,
) -> Option<String> {
    let delegated_content = route.is_delegated() && !content_is_local;
    match recorded? {
        // If the file cannot be stated now, say nothing: the edit's own write will produce the real
        // error, which is more legible than a staleness complaint about an unreachable file.
        disk @ ReadStamp::Disk { .. } if !delegated_content => {
            (ReadStamp::of_path(canonical).await? != disk).then(|| {
                format!(
                    "file '{path}' changed on disk after you read it. Something else wrote to \
                     it (a shell command, another agent, or the user). Read it again before \
                     editing so you are not overwriting that change, or set force=true to edit \
                     anyway."
                )
            })
        }
        served @ ReadStamp::Delegated { .. } if delegated_content => {
            (ReadStamp::of_delegated(content) != served).then(|| {
                format!(
                    "file '{path}' changed in the editor after you read it. Someone edited the \
                     buffer, or the editor reloaded the file. Read it again before editing so you \
                     are not overwriting that change, or set force=true to edit anyway."
                )
            })
        }
        // Said out loud at debug level rather than merely returning: a check that quietly declines
        // to run looks exactly like a check that ran and passed.
        mismatched => {
            let path = canonical.display();
            tracing::debug!(
                "file_edit: '{path}' was read from a different source than this edit \
                 ({mismatched:?} vs route {route:?}); skipping the freshness check"
            );
            None
        }
    }
}

/// A local file open for reading.
type Reading = Box<dyn tokio::io::AsyncRead + Send + Unpin>;

/// Open a file for reading, refusing to follow a symlink on Unix. Callers pass a canonicalized
/// `PathBuf` so the check closes the canonicalize→open TOCTOU window: if the target was replaced by
/// a symlink after we canonicalized, the open errors out instead of silently redirecting.
///
/// On Linux a pipe is opened without waiting and read through the runtime's reactor, not on the
/// blocking pool. Opening a pipe nobody writes waits for a writer inside `open(2)`, and a read of
/// one whose writer says nothing waits inside `read(2)`: on a thread no stop reaches, which stays
/// there after the call is gone, one per call, out of the pool every file operation of the
/// process shares. Read through the reactor a pipe still reads from its first writer to that
/// writer's close, and dropping the read closes it. Anything else is opened and read as a file
/// is, and so is a path that becomes a pipe between the question and the open, which then waits
/// there for a writer: that takes someone replacing the file at that instant.
///
/// On other Unix systems a pipe is opened and read as a file is too, and a stop that ends its call
/// ([`unless_stopped`]) leaves that thread behind: kqueue on macOS reports nothing to a pipe's
/// reader when its last writer closes, so a read through the reactor there would never end.
async fn open_read_nofollow(path: &Path) -> std::io::Result<Reading> {
    #[cfg(unix)]
    let reading: Reading = {
        use std::os::unix::fs::FileTypeExt;

        let mut options = tokio::fs::OpenOptions::new();
        options.read(true);
        // Asked without following a link, as the open is made.
        let is_pipe = cfg!(target_os = "linux")
            && tokio::fs::symlink_metadata(path)
                .await
                .is_ok_and(|entry| entry.file_type().is_fifo());
        if is_pipe {
            let pipe = options
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(path)
                .await?;
            Box::new(tokio::net::unix::pipe::Receiver::from_file(
                pipe.into_std().await,
            )?)
        } else {
            Box::new(options.custom_flags(libc::O_NOFOLLOW).open(path).await?)
        }
    };
    #[cfg(not(unix))]
    let reading: Reading = Box::new(tokio::fs::File::open(path).await?);
    #[cfg(test)]
    OPENED_FOR_READING.with(|opened| opened.set(opened.get() + 1));
    Ok(reading)
}

#[cfg(test)]
thread_local! {
    /// How many files the reads on this thread have opened: what tells a test that a read it
    /// started has its file open and waits on nothing but the file's bytes.
    static OPENED_FOR_READING: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// `read` to its end, or `Interrupted` once `stop` fires, whichever comes first. The one place a
/// read of a local file is raced against its call's stop, and every read below goes through it,
/// so no door waits past one: a path can be a pipe that is never written, a device that never
/// ends at `unrestricted`, or a file on a mount that has stopped answering, and a call that
/// ignored the token there would hold its turn for the life of the process.
async fn unless_stopped<T>(
    stop: &tokio_util::sync::CancellationToken,
    read: impl Future<Output = std::io::Result<T>>,
) -> Result<std::io::Result<T>> {
    tokio::select! {
        () = stop.cancelled() => Err(MekaError::Interrupted),
        read = read => Ok(read),
    }
}

/// The spelling of `path` the write fence judges: resolved against `cwd`, with every component
/// that exists canonicalized.
///
/// Judging the lexical form alone is not enough: `admit` normalizes `.` and `..` as text while
/// `create_dir_all` hands the path to the kernel, which follows symlinks, so with `<root>/L -> /`
/// (`MAKE_SYM` is granted beneath every workspace root) a write to `<root>/L/home/you/.config/x`
/// would pass and create that entire directory chain at the real `/home/you/...` before the
/// canonical `admit` refused the file. After this, the existing prefix contains no unresolved
/// symlink, and the components that do not exist yet cannot contain one either.
fn resolve_for_fence(cwd: &meka_base::workspace::SharedCwd, path: &str) -> std::path::PathBuf {
    meka_base::workspace::resolve_existing_prefix(&meka_base::workspace::resolve_against_cwd(
        cwd, path,
    ))
}

/// The refusal the write fence would give a create-or-overwrite of `input["path"]` at `level`,
/// worded as [`resolve_write_target`] words it, or `None` when the write may land or the input
/// names no path for `execute` to report.
///
/// Answers [`Tool::refusal_at_level`] for `file_write` and `scratchpad_save_file`, the two tools
/// that resolve through `resolve_write_target`, so the approval door never asks about a write the
/// fence refuses however the user answers: an approved call runs at the level, and below
/// `unrestricted` the fence confines it to the workspace roots.
pub(super) fn write_fence_refusal(
    tool_name: &str,
    cwd: &meka_base::workspace::SharedCwd,
    scope: &meka_base::workspace::WriteScope,
    level: Permission,
    input: &serde_json::Value,
) -> Option<ToolOutput> {
    let Ok(Some(path)) = optional_str(input, "path", tool_name) else {
        return None;
    };
    let file_path = resolve_for_fence(cwd, path);
    let spelled = meka_base::workspace::resolve_against_cwd(cwd, path);
    let refusal = scope
        .admit_shown_at(level, cwd, &spelled, &file_path)
        .err()?;
    Some(ToolOutput::from_error(&MekaError::ToolExecution {
        tool_name: tool_name.to_string(),
        message: refusal,
    }))
}

/// Resolve `path` to the file a write will land on, and take that file's write lock.
///
/// Shared by `file_write` and `scratchpad_save_file` because they must agree on both answers: both
/// are dispatched concurrently from one assistant message and both compute a temp path from the
/// same target, so two copies of the resolution taking no lock in common could interleave their
/// write-then-rename and publish a spliced result.
///
/// The parent is created and canonicalized first, so the final open is pinned to a directory whose
/// symlinks are already resolved and a swap of some ancestor cannot redirect it. The full path is
/// then canonicalized when it resolves, which is what makes the lock key, the read-tracker key and
/// the bytes on disk name the same file as `file_read` and `file_edit` do; see the comment in
/// `WriteFileTool::execute` for what disagreeing about it costs. A path that does not resolve yet
/// is a create and keeps the joined form: there is no link to follow, and a dangling link is
/// replaced rather than followed, since writing through it would mean creating the file it names.
pub(super) async fn resolve_write_target(
    tool_name: &str,
    cwd: &meka_base::workspace::SharedCwd,
    scope: &meka_base::workspace::WriteScope,
    path: &str,
    stop: &tokio_util::sync::CancellationToken,
) -> Result<(std::path::PathBuf, tokio::sync::OwnedMutexGuard<()>)> {
    let file_path = resolve_for_fence(cwd, path);
    // Every refusal is worded with the path as the model spelled it: one that named where a link
    // leads would give away a name the boundary keeps.
    let spelled = meka_base::workspace::resolve_against_cwd(cwd, path);

    // Judged before `create_dir_all` below. Left until after canonicalization, a refused write to
    // `/etc/foo/bar/baz.txt` would already have created `/etc/foo/bar` on its way to being refused.
    if let Err(refusal) = scope.admit_shown(cwd, &spelled, &file_path) {
        return Err(MekaError::ToolExecution {
            tool_name: tool_name.to_string(),
            message: refusal,
        });
    }
    let file_name = file_path
        .file_name()
        .ok_or_else(|| MekaError::ToolExecution {
            tool_name: tool_name.to_string(),
            message: format!("invalid path (no file name): '{path}'"),
        })?;
    let parent = file_path.parent().ok_or_else(|| MekaError::ToolExecution {
        tool_name: tool_name.to_string(),
        message: format!("invalid path (no parent): '{path}'"),
    })?;

    // An empty parent (a bare relative filename like "out.txt") is the current directory.
    let parent_for_create: &Path = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    tokio::fs::create_dir_all(parent_for_create)
        .await
        .map_err(|error| MekaError::ToolExecution {
            tool_name: tool_name.to_string(),
            message: format!("failed to create directories for '{path}': {error}"),
        })?;

    let canonical_parent = canonicalize_for_tool(tool_name, parent_for_create).await?;
    let joined = canonical_parent.join(file_name);
    let target = match tokio::fs::canonicalize(&joined).await {
        // Stripped, because the two arms must produce one spelling and the second cannot be
        // verbatim: `joined` is built from an already-stripped `canonical_parent`. Otherwise the
        // path a write is keyed on would depend on whether the file already existed, and on Windows
        // an overwrite would take a different per-path lock and freshness stamp than a create.
        Ok(resolved) => meka_base::workspace::strip_verbatim(resolved),
        Err(_not_yet_a_file) => joined,
    };

    // Judged again on the resolved target, as defense in depth against the interval between the
    // two resolutions: `resolve_existing_prefix` above runs before the first `admit`, so what is
    // left for this one is the target's parent replaced with a symlink after the first pass
    // resolved it and before the write, which no deterministic test can stage. The same `target`
    // is what the caller writes to and what the lock is keyed on, so there is no window between
    // what this judged and what is used.
    if let Err(refusal) = scope.admit_shown(cwd, &spelled, &target) {
        return Err(MekaError::ToolExecution {
            tool_name: tool_name.to_string(),
            message: refusal,
        });
    }

    // A directory target is refused here, before any writer sees it: `is_within_roots` admits a
    // path equal to a root, deliberately, but `write_file_bytes` puts its temp file at
    // `path.with_file_name(..)`, which for a root is a sibling of the root, outside the boundary,
    // and `file_write({path: ".", force: true})` would write the model's content there before the
    // `rename` failed with `EISDIR`.
    if tokio::fs::metadata(&target)
        .await
        .is_ok_and(|metadata| metadata.is_dir())
    {
        return Err(MekaError::ToolExecution {
            tool_name: tool_name.to_string(),
            message: format!("'{}' is a directory, not a file", target.display()),
        });
    }

    let guard = scope.lock_path(&target, stop).await?;
    Ok((target, guard))
}

/// Ceiling on what one `file_read` will pull into memory.
///
/// Far below the shell's output bound on purpose: a command's output is the record of what it did
/// and is kept whole, while a file is read in one call and the text ends up in the conversation,
/// where the window is the real limit long before this is. Any file this large is one the model
/// wants a slice of rather than the whole of, and the file stays on disk to be sliced.
pub(super) const MAX_READ_FILE_BYTES: usize = 16 * meka_base::text::MIB;

/// Lines a `file_read` returns from `start` when the caller names no `end`. Single source of truth
/// for the description and the runtime default.
const DEFAULT_WINDOW_LINES: usize = 2000;

/// Read a file's bytes, bounded by [`MAX_READ_FILE_BYTES`] exactly as the text path is, or answer
/// `Interrupted` once `stop` fires ([`unless_stopped`]).
///
/// The image branch of `file_read` selects on the extension alone, so a 3 GB `.tga` of non-image
/// data would otherwise go fully resident here before failing `classify_bytes` and falling through
/// to the text read that applies the ceiling.
pub(super) async fn read_file_bytes(
    path: &Path,
    stop: &tokio_util::sync::CancellationToken,
) -> Result<std::io::Result<Vec<u8>>> {
    unless_stopped(stop, async {
        let file = open_read_nofollow(path).await?;
        let mut buffer = Vec::new();
        // One past the cap, so hitting it exactly is distinguishable from exceeding it.
        file.take(MAX_READ_FILE_BYTES as u64 + 1)
            .read_to_end(&mut buffer)
            .await?;
        if buffer.len() > MAX_READ_FILE_BYTES {
            return Err(std::io::Error::other(format!(
                "file is larger than the {} read ceiling",
                meka_base::text::format_size(MAX_READ_FILE_BYTES)
            )));
        }
        Ok(buffer)
    })
    .await
}

/// Read at most [`MAX_READ_FILE_BYTES`], erroring rather than filling memory, or answer
/// `Interrupted` once `stop` fires ([`unless_stopped`]).
///
/// The race against `stop` makes a `/dev/zero` read *interruptible*; it does not make it
/// *bounded*, and an unattended `serve` or ACP session has nobody to press stop. A cap is what
/// turns "the process died" into "the tool said no", and the model can act on the second.
///
/// Reads one byte past the cap so hitting it exactly is distinguishable from exceeding it.
async fn read_file_to_string(
    path: &Path,
    stop: &tokio_util::sync::CancellationToken,
) -> Result<std::io::Result<String>> {
    unless_stopped(stop, async {
        let file = open_read_nofollow(path).await?;
        let mut buffer = String::new();
        let read = file
            .take(MAX_READ_FILE_BYTES as u64 + 1)
            .read_to_string(&mut buffer)
            .await?;
        if read > MAX_READ_FILE_BYTES {
            return Err(std::io::Error::other(format!(
                "file is larger than the {} file_read ceiling; pass start and end to read it a \
                 window at a time, or use shell_execute with a tool that streams (head, tail, \
                 grep, sed)",
                meka_base::text::format_size(MAX_READ_FILE_BYTES),
            )));
        }
        Ok(buffer)
    })
    .await
}

/// Describe a window read out of a file too large to hold, in the same terms the in-memory path
/// uses, so the model cannot tell which route answered it apart from the extra ceiling note.
fn render_windowed_read(
    path: &str,
    window: String,
    shown_lines: usize,
    first_index: usize,
    total_lines: usize,
    cut_by_ceiling: bool,
) -> String {
    let start = first_index.saturating_add(1);
    if shown_lines == 0 {
        // Two different facts, and reporting the ceiling as the other misdescribes the file. A
        // minified JSON blob or a base64 capture is one enormous line, so the window is empty
        // because that single line does not fit, not because the start ran off the end, and
        // answering "start 1 is past the end of a file which has 1 line" is both
        // self-contradictory and reads as "unreadable" when the truth is "ask for it differently".
        if cut_by_ceiling {
            return format!(
                "(no lines: line {} of '{}' is itself larger than the {} file_read ceiling, so \
                 no whole line fits; use shell_execute with a tool that slices by bytes, such as \
                 head -c or cut)",
                start,
                path,
                meka_base::text::format_size(MAX_READ_FILE_BYTES),
            );
        }
        return no_lines_notice(start, &format!("'{path}'"), total_lines);
    }

    let last_shown = first_index.saturating_add(shown_lines);
    let mut rendered = window;
    if cut_by_ceiling {
        let ceiling = format!(
            "the window stopped at the {} file_read ceiling",
            meka_base::text::format_size(MAX_READ_FILE_BYTES)
        );
        rendered.push_str("\n\n... ");
        rendered.push_str(&lines_shown_notice(
            start,
            last_shown,
            total_lines,
            Some(&ceiling),
        ));
    } else {
        rendered.push_str("\n\n... ");
        rendered.push_str(&lines_shown_notice(start, last_shown, total_lines, None));
    }
    rendered
}

/// Read one line window out of a file, streaming past everything outside it.
///
/// Returns the window, the number of lines it holds, the file's total line count, and whether the
/// window was cut short by `ceiling`.
///
/// The ceiling bounds what this keeps, not how large a file or a line it will look at: the bytes
/// are scanned a buffer at a time and only the window's lines are retained, so a line larger than
/// the ceiling costs nothing to pass when it is outside the window and is refused without ever
/// being held whole when it is inside. `shell_execute`'s spill notice tells the model a capture
/// larger than the ceiling is still reachable with `file_read`, and a window is a bounded amount
/// of memory whatever the file holds.
///
/// A line ends at `\n`, with a `\r` before it dropped, and a final unterminated line counts when
/// it is non-empty, which is what `tokio::io::Lines` yields; the window is UTF-8 or the read fails
/// as a whole-file read would. Answers `Interrupted` once `stop` fires ([`unless_stopped`]).
async fn read_file_window(
    path: &Path,
    offset: usize,
    limit: usize,
    ceiling: usize,
    stop: &tokio_util::sync::CancellationToken,
) -> Result<std::io::Result<(String, usize, usize, bool)>> {
    use tokio::io::AsyncBufReadExt;

    unless_stopped(stop, async {
        let file = open_read_nofollow(path).await?;
        let mut reader = tokio::io::BufReader::new(file);
        let mut scan = WindowScan {
            offset,
            limit,
            ceiling,
            window: Vec::new(),
            shown_lines: 0,
            total_lines: 0,
            cut_by_ceiling: false,
            current: Vec::new(),
            current_len: 0,
        };
        loop {
            let consumed = {
                let buffer = reader.fill_buf().await?;
                if buffer.is_empty() {
                    break;
                }
                let mut consumed = 0;
                while let Some(rest) = buffer.get(consumed..)
                    && !rest.is_empty()
                {
                    match rest.iter().position(|&byte| byte == b'\n') {
                        Some(at) => {
                            scan.push(rest.get(..at).unwrap_or_default());
                            scan.end_line(true);
                            consumed += at + 1;
                        }
                        None => {
                            scan.push(rest);
                            consumed += rest.len();
                        }
                    }
                }
                consumed
            };
            reader.consume(consumed);
        }
        if scan.current_len > 0 {
            scan.end_line(false);
        }
        let window = String::from_utf8(scan.window)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
        Ok((
            window,
            scan.shown_lines,
            scan.total_lines,
            scan.cut_by_ceiling,
        ))
    })
    .await
}

/// The state of one pass over a file for [`read_file_window`]: the window so far, the counts, and
/// the line under the cursor, kept only while it is a window line that can still fit.
struct WindowScan {
    offset: usize,
    limit: usize,
    ceiling: usize,
    window: Vec<u8>,
    shown_lines: usize,
    total_lines: usize,
    cut_by_ceiling: bool,
    current: Vec<u8>,
    current_len: usize,
}

impl WindowScan {
    fn inside_window(&self) -> bool {
        self.total_lines >= self.offset && self.total_lines - self.offset < self.limit
    }

    /// More of the line under the cursor, short of its end.
    fn push(&mut self, bytes: &[u8]) {
        self.current_len += bytes.len();
        if !self.inside_window() || self.cut_by_ceiling {
            return;
        }
        // The raw bytes may end in a `\r` that the `\n` will remove, so a line may run to one byte
        // more than the window has room for and is judged on its normalized length when it ends;
        // what is held stays within `ceiling` either way. The first line to overflow ends
        // retention for good: a window cut once must not resume after a gap.
        let room = self.ceiling.saturating_sub(self.window.len());
        if self.current.len() + bytes.len() > room {
            self.cut_by_ceiling = true;
            self.current.clear();
        } else {
            self.current.extend_from_slice(bytes);
        }
    }

    /// The line under the cursor ended: at a `\n` when `terminated`, else at the end of the file.
    fn end_line(&mut self, terminated: bool) {
        if self.inside_window() && !self.cut_by_ceiling {
            // A `\r` goes only with the `\n` that ended the line. One at the end of the file is the
            // file's own last byte, kept as a whole read keeps it.
            if terminated && self.current.last() == Some(&b'\r') {
                self.current.pop();
            }
            // `+ 1` for the separator this line would carry, judged on the line as it is kept.
            if self.window.len() + self.current.len() + 1 > self.ceiling {
                self.cut_by_ceiling = true;
                self.current.clear();
            } else {
                // On the count, not on the window being non-empty, or a blank line at the front
                // of the window leaves no separator behind and vanishes.
                if self.shown_lines > 0 {
                    self.window.push(b'\n');
                }
                self.window.append(&mut self.current);
                self.shown_lines += 1;
            }
        }
        self.current.clear();
        self.current_len = 0;
        self.total_lines += 1;
    }
}

/// Replace `path`'s contents atomically: write a sibling temp file, fsync it, then rename over the
/// target.
///
/// Opening the target with `truncate(true)` and streaming the new bytes in would leave a window
/// with the file at zero length and the original content existing nowhere, so a full disk, a kill,
/// or a power loss there would destroy the user's file.
///
/// Rename preserves the `O_NOFOLLOW` guarantee rather than weakening it: `rename(2)` acts on the
/// directory entry, so a symlink swapped in at the final component is *replaced*, not written
/// through. The temp file is created in the target's own directory so the rename stays within one
/// filesystem (a cross-device rename fails with `EXDEV`).
///
/// On failure the temp file is removed; leaving `foo.txt.meka-tmp-…` beside a file the write did
/// not touch would be its own small confusion.
pub(super) async fn write_file_bytes(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt;

    let file_name = path
        .file_name()
        .unwrap_or_else(|| std::ffi::OsStr::new("file"));

    // Carry the target's mode across the rename: `rename(2)` replaces the inode, so the new file
    // would otherwise keep the temp file's permissions, `0o666 & ~umask`, and `file_edit` on a 0600
    // secret would return it world-readable. `meka_base::fs::write_file_atomic` sets its temp mode
    // explicitly for the same reason.
    //
    // Read before the write so a concurrent chmod loses the race rather than being half-applied.
    // A target that does not exist yet has no mode to carry; the umask default is correct there.
    // The Windows half is `ReplaceFileW` in `publish_temp_file`, which keeps the replaced file's
    // ACL.
    #[cfg(unix)]
    let existing_mode = {
        use std::os::unix::fs::PermissionsExt;
        tokio::fs::metadata(path)
            .await
            .ok()
            .map(|metadata| metadata.permissions().mode())
    };

    // Unique per writer, and created exclusively. The name keeps the target's bytes rather than
    // going through `to_string_lossy`, or two files whose names differ only outside UTF-8 would
    // share one temp path while the per-path lock, keyed on the canonical target, kept them apart.
    //
    // The pid separates processes and the counter separates threads within one. `create_new`
    // refuses an existing file, which includes a symlink planted at the name, so it subsumes
    // `O_NOFOLLOW` here.
    //
    // Bounded, because the retry is for a collision that cannot recur: the counter advances on
    // every attempt, so a second collision needs a second stale file sitting at the next name too,
    // whereas an unbounded loop would spin forever against a filesystem that answers
    // `AlreadyExists` unconditionally, holding the per-path write lock while it did.
    static TEMP_SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    const TEMP_NAME_ATTEMPTS: u32 = 16;
    let mut collision = None;
    let (temp_path, mut file) = 'named: {
        for _ in 0..TEMP_NAME_ATTEMPTS {
            let mut temp_name = std::ffi::OsString::from(".");
            temp_name.push(file_name);
            temp_name.push(format!(
                ".meka-tmp-{}.{}",
                std::process::id(),
                TEMP_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            let candidate = path.with_file_name(&temp_name);
            match tokio::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&candidate)
                .await
            {
                Ok(file) => break 'named (candidate, file),
                // Only a name collision is worth retrying; anything else is the real error.
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    collision = Some(error);
                }
                Err(error) => return Err(error),
            }
        }
        return Err(collision.unwrap_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "failed to find a free temp-file name",
            )
        }));
    };

    let write_result = async {
        // Born at the target's mode, not merely renamed into it: the temp file sits in the
        // target's own directory holding the full plaintext, so applying the mode only after
        // `sync_all` would leave a 0600 secret world-readable for the whole write plus an fsync.
        #[cfg(unix)]
        if let Some(mode) = existing_mode {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(mode))
                .await?;
        }
        file.write_all(bytes).await?;
        file.flush().await?;
        // Durability before visibility: without this the rename can be recorded while the data is
        // still only in the page cache, so a crash leaves an intact directory entry pointing at an
        // empty or partial file, the exact loss this function exists to prevent.
        file.sync_all().await
    }
    .await;

    // Closed before the target is touched, not merely dropped at the end of the function:
    // `ReplaceFileW` opens the replacement itself, and a handle still held here comes back as
    // `ERROR_SHARING_VIOLATION`. The data is already `sync_all`ed, so there is nothing left to
    // lose by closing.
    drop(file);

    if let Err(error) = write_result {
        if let Err(cleanup) = tokio::fs::remove_file(&temp_path).await {
            let temp_path = temp_path.display();
            tracing::warn!("failed to remove temp file '{temp_path}': {cleanup}");
        }
        return Err(error);
    }

    // Applied to the temp file, before the rename, so the target is never briefly visible at the
    // wrong mode.
    #[cfg(unix)]
    if let Some(mode) = existing_mode {
        use std::os::unix::fs::PermissionsExt;
        if let Err(error) =
            tokio::fs::set_permissions(&temp_path, std::fs::Permissions::from_mode(mode)).await
        {
            // Refuse rather than publish the file at a looser mode than it had. The caller sees a
            // failed write on a target that still holds its original content, which is recoverable;
            // a silently world-readable secret is not.
            if let Err(cleanup) = tokio::fs::remove_file(&temp_path).await {
                let temp_path = temp_path.display();
                tracing::warn!("failed to remove temp file '{temp_path}': {cleanup}");
            }
            return Err(error);
        }
    }

    if let Err(error) = publish_temp_over(&temp_path, path).await {
        if let Err(cleanup) = tokio::fs::remove_file(&temp_path).await {
            let temp_path = temp_path.display();
            tracing::warn!("failed to remove temp file '{temp_path}': {cleanup}");
        }
        return Err(error);
    }

    // The same step `meka_base::fs::write_file_atomic` takes, for the same reason: the data was
    // synced before the rename, the directory entry naming it was not, and a power loss between the
    // two is the window this function exists to close.
    let synced = tokio::task::spawn_blocking({
        let path = path.to_path_buf();
        move || meka_base::fs::sync_parent_directory(&path)
    })
    .await;
    if let Err(error) = synced {
        let path = path.display();
        tracing::warn!("failed to sync the directory of '{path}': {error}");
    }

    Ok(())
}

/// Put the finished temp file in the target's place.
///
/// A plain rename everywhere except Windows-with-an-existing-target, where it is `ReplaceFileW`:
/// rename installs a new file, so the published path would carry whatever the directory hands out
/// by inheritance, while `ReplaceFileW` is documented to keep the replaced file's ACL, attributes
/// and alternate streams. This is the Windows half of the mode carry above.
#[cfg(windows)]
async fn publish_temp_over(temp_path: &Path, path: &Path) -> std::io::Result<()> {
    // `ReplaceFileW` requires the target to exist; a create has no ACL to preserve, so a rename is
    // both correct and the only option there.
    //
    // Racy by construction, and harmlessly so: a target created between this check and the rename
    // is replaced by the rename and loses an ACL it held for microseconds. The content is
    // published either way, which is the part that must not depend on timing.
    if !tokio::fs::try_exists(path).await.unwrap_or(false) {
        return tokio::fs::rename(temp_path, path).await;
    }

    let temp_wide = to_wide(temp_path);
    let target_wide = to_wide(path);
    // Off the runtime: this is a synchronous Win32 call that copies security descriptors and can
    // touch the disk more than once.
    let replaced = tokio::task::spawn_blocking(move || {
        // SAFETY: both buffers are NUL-terminated and outlive the call; every optional parameter is
        // passed as null, which the documented signature allows.
        let replaced = unsafe {
            windows_sys::Win32::Storage::FileSystem::ReplaceFileW(
                target_wide.as_ptr(),
                temp_wide.as_ptr(),
                std::ptr::null(),
                // The merge is best-effort by design: a target whose ACL cannot be carried should
                // still be replaced with the caller's content rather than failing the write and
                // leaving the model to guess why.
                windows_sys::Win32::Storage::FileSystem::REPLACEFILE_IGNORE_MERGE_ERRORS,
                std::ptr::null(),
                std::ptr::null(),
            )
        };
        if replaced == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    })
    .await
    .unwrap_or_else(|join| Err(std::io::Error::other(join)));

    // A failed `ReplaceFileW` can already have deleted the target.
    //
    // This is the one way the call is worse than a plain `rename`, and it has to be handled
    // rather than propagated: `ReplaceFile` documents partial-failure states in which the replaced
    // file is gone and the replacement was not moved into place, and `lpBackupFileName` is null
    // here, so nothing else holds a copy. The caller's error path then removes the temp -- and the
    // user's file has been destroyed by a write that reported failure. An anti-virus scanner or
    // search indexer holding the target for a moment during `file_edit` is enough to reach it.
    //
    // So: if the target is gone, the temp file *is* the document, and renaming it into place is a
    // rescue rather than a retry. Only when that also fails does this return an error, and the
    // message names the temp path so the content is still recoverable by hand.
    if let Err(error) = replaced {
        if tokio::fs::try_exists(path).await.unwrap_or(true) {
            return Err(error);
        }
        return tokio::fs::rename(temp_path, path).await.map_err(|rescue| {
            std::io::Error::other(format!(
                "failed to replace '{}' ({error}), and the file is no longer there; the new \
                 content is in '{}' and also failed to move into place ({rescue})",
                path.display(),
                temp_path.display()
            ))
        });
    }
    Ok(())
}

/// A NUL-terminated UTF-16 copy of `path`, in the form a Win32 call accepts at any length.
///
/// The `\\?\` prefix is what lifts the 260-character `MAX_PATH` limit, and it has to be put back
/// here because `canonicalize_for_tool` deliberately strips it: every other consumer of that path
/// is `std`, which re-adds the prefix itself when it converts a long absolute path for the same
/// Win32 layer, and without it `ReplaceFileW` fails with `ERROR_PATH_NOT_FOUND` on any target
/// deeper than `MAX_PATH`.
///
/// Prefixing is safe because every path reaching here is already canonical: `\\?\` disables the
/// normalization Win32 would otherwise apply, so a `.` or `..` component would survive into the
/// call, and `resolve_write_target` has resolved both away.
#[cfg(windows)]
fn to_wide(path: &Path) -> Vec<u16> {
    use std::{
        os::windows::ffi::OsStrExt,
        path::{Component, Prefix},
    };

    let mut wide: Vec<u16> = Vec::new();
    let mut units = path.as_os_str().encode_wide();
    let prefix = match path.components().next() {
        Some(Component::Prefix(prefix)) => Some(prefix.kind()),
        _ => None,
    };
    match prefix {
        // Already verbatim, or a device path that must not be rewritten.
        Some(Prefix::Verbatim(_) | Prefix::VerbatimDisk(_) | Prefix::VerbatimUNC(..)) => {}
        Some(Prefix::Disk(_)) => wide.extend(r"\\?\".encode_utf16()),
        // `\\server\share` becomes `\\?\UNC\server\share`, so one of the two leading
        // separators is consumed by the prefix rather than repeated after it.
        Some(Prefix::UNC(..)) => {
            wide.extend(r"\\?\UNC".encode_utf16());
            units.next();
        }
        // A drive-relative or rooted path has no absolute form to build here; hand it over as
        // spelled and let Win32 apply its own rules.
        _ => {}
    }
    wide.extend(units);
    wide.push(0);
    wide
}

#[cfg(not(windows))]
async fn publish_temp_over(temp_path: &Path, path: &Path) -> std::io::Result<()> {
    tokio::fs::rename(temp_path, path).await
}

/// Which filesystem one file tool call is operating through.
///
/// Decided **once per tool call**, not per RPC. `file_edit` reads a file and writes it back, and
/// the two halves have to agree: diffing against the editor's buffer and then writing to disk (or
/// the reverse) is how unsaved work gets silently overwritten.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FileRoute {
    /// The client serves this path. Reads see unsaved buffers, and writes land in the editor's
    /// document model where its buffer state and undo history stay coherent.
    Delegated,
    /// No client delegate exists at all (the screen, the HTTP server, a client without the `fs`
    /// capability). There is no editor view to diverge from, so nothing to disclose.
    Local,
    /// A client exists and was asked, and answered that it cannot serve this path. The call runs
    /// against the local filesystem and says so.
    LocalUnservable,
    /// The client serves this path but offers no `fs.writeTextFile`, so the call reads and writes
    /// the disk. Distinct from [`FileRoute::LocalUnservable`] because here the client does hold a
    /// buffer for the file, which the local write diverges from.
    LocalWriteUnsupported,
}

impl FileRoute {
    fn is_delegated(self) -> bool {
        self == FileRoute::Delegated
    }

    /// Trailer appended to a *write* result that ended up on the local filesystem while a client
    /// was present. The tool call still carries its `Diff` metadata either way, so the change is
    /// visible in the client's agent panel; what it is missing is the editor's own view of the
    /// file, and that is the part worth saying out loud.
    fn write_disclosure(self) -> &'static str {
        match self {
            FileRoute::LocalUnservable => {
                "\n\nNote: your editor declined to serve this path, so Meka wrote it directly to \
                 disk. The change is in the diff for this tool call, but not in the editor's \
                 buffer or undo history."
            }
            FileRoute::LocalWriteUnsupported => {
                "\n\nNote: your editor serves this file but does not accept writes, so Meka wrote \
                 it directly to disk. If you have the file open with unsaved changes, they now \
                 differ from what is on disk."
            }
            FileRoute::Delegated | FileRoute::Local => "",
        }
    }
}

/// The file's current contents for `file_write`'s diff metadata: `Ok(None)` when it does not exist,
/// `Err` when it exists and cannot be read, and `Interrupted` ahead of either once `stop` fires.
///
/// Collapsed to `None`, the two are indistinguishable, and the staleness guard runs only on `Some`:
/// a file that exists but cannot be re-read (past the 16 MiB ceiling, or not valid UTF-8) would
/// skip the check entirely and be overwritten from a stale copy without a word. That is fail-open
/// on exactly the files where a blind overwrite costs most. `file_edit` refuses when it cannot
/// verify; this is the same posture, and `force` remains the escape hatch for both.
async fn local_old_text(
    target: &Path,
    stop: &tokio_util::sync::CancellationToken,
) -> Result<std::io::Result<Option<String>>> {
    Ok(match read_file_to_string(target, stop).await? {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    })
}

/// Read a file off the local filesystem, reporting failures as `tool_name`'s error with the path
/// the caller supplied rather than the canonicalized one, and a stop as `Interrupted`.
async fn read_local_text(
    canonical: &Path,
    tool_name: &str,
    path: &str,
    stop: &tokio_util::sync::CancellationToken,
) -> Result<String> {
    read_file_to_string(canonical, stop)
        .await?
        .map_err(|error| MekaError::ToolExecution {
            tool_name: tool_name.to_string(),
            message: format!("failed to read '{path}': {error}"),
        })
}

/// Write `content` to `target` through `route`, returning the route the write *actually* took.
///
/// The returned route is not always the one passed in: a client that answers the write
/// [`Delegation::Local`] leaves it on disk. The disclosure has to be built from what happened
/// rather than from what was planned, or that case reports nothing while being the one where the
/// client holds a buffer the write has just diverged from.
async fn apply_write(
    files: &Arc<dyn meka_base::ports::Files>,
    route: FileRoute,
    target: &Path,
    path: &str,
    content: &str,
    tool_name: &str,
) -> Result<FileRoute> {
    if route.is_delegated() {
        match files.write(target, content).await {
            Delegation::Served(()) => return Ok(FileRoute::Delegated),
            // Stopping the turn is not the client failing, and it is emphatically not a reason to
            // write the file locally instead: the editor may hold unsaved changes this content was
            // never diffed against.
            Delegation::Failed(error) if error.is_canceled() => {
                return Err(MekaError::Interrupted);
            }
            // The client serves this path, so a write failure is never a reason to write behind
            // its back: it may be about to show the user its own view of the file.
            Delegation::Failed(error) => {
                return Err(MekaError::ToolExecution {
                    tool_name: tool_name.to_string(),
                    message: format!("failed to write '{path}': {error}"),
                });
            }
            Delegation::Local => {}
        }
    }

    write_file_bytes(target, content.as_bytes())
        .await
        .map_err(|error| MekaError::ToolExecution {
            tool_name: tool_name.to_string(),
            message: format!("failed to write '{path}': {error}"),
        })?;

    Ok(match route {
        FileRoute::Delegated => FileRoute::LocalWriteUnsupported,
        already_local => already_local,
    })
}

pub(super) struct ReadFileTool {
    pub(crate) read_tracker: ReadTracker,
    pub(crate) site: crate::session::ToolSite,
}

#[async_trait]
impl Tool for ReadFileTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "file_read".to_string(),
            description: "Read text or a supported raster image. Text reads return the lines from `start` to `end`; `regex` returns matching `line:text` rows instead, whose line numbers are valid `start` values. Image reads ignore those text options and require image input to be enabled. Non-native image formats are converted to PNG.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "The file path to read."
                    },
                    "start": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "First line to return, counted from 1. Default: 1."
                    },
                    "end": {
                        "type": "integer",
                        "minimum": 1,
                        "description": format!(
                            "Last line to return, inclusive. Default: {DEFAULT_WINDOW_LINES} \
                             lines from `start`. A windowed read ends with the range shown and \
                             the file's line count, and says where to continue when it stopped \
                             short."
                        )
                    },
                    "regex": {
                        "type": "string",
                        "description": format!(
                            "If provided, search the file with this regex pattern \
                             and return matching lines (max {} matches) instead of \
                             a line range. Skipped for image files.",
                            MAX_SEARCH_MATCHES,
                        )
                    },
                    "scratchpad": {
                        "type": "string",
                        "description": "If provided, save the output to the scratchpad under this name instead of returning it inline."
                    }
                },
                "required": ["path"]
            }),
            ..Default::default()
        }
    }

    fn required_permission(&self) -> Permission {
        Permission::Read
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        context: crate::ToolContext,
    ) -> Result<ToolOutput> {
        let cancellation = context.cancellation.clone();
        let path = super::util::require_str(&input, "path", "file_read")?;

        let canonical = super::util::admit_read("file_read", &self.site, &path).await?;

        // Detect image files and return multimodal content, converting non-native formats (TIFF,
        // ICO, etc.) to PNG along the way.
        let extension = canonical
            .extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| ext.to_lowercase());

        let handling = extension
            .as_deref()
            .map(classify_extension)
            .unwrap_or(ImageHandling::Unsupported);

        if !matches!(handling, ImageHandling::Unsupported) {
            let data = read_file_bytes(&canonical, &cancellation)
                .await?
                .map_err(|error| MekaError::ToolExecution {
                    tool_name: "file_read".to_string(),
                    message: format!("failed to read '{path}': {error}"),
                })?;

            // The extension only gates whether to *try* the image path; the bytes decide both the
            // media type and whether this is an image at all. A `.png` holding something else
            // falls through to the text read below instead of shipping a block the provider will
            // reject, and a `.png` holding a JPEG is labeled `image/jpeg`.
            let sniffed = meka_base::image::classify_bytes(&data);
            if !matches!(sniffed, ImageHandling::Unsupported) {
                // Decoding and re-encoding a multi-megapixel image is tens of milliseconds of pure
                // CPU, and on the runtime it blocks every other task on that worker: a `serve`
                // process would stall unrelated sessions' streams behind one agent's screenshot.
                let prepared = tokio::task::spawn_blocking({
                    let data = data.clone();
                    move || prepare_image_payload(sniffed, &data)
                })
                .await
                .map_err(|error| MekaError::ToolExecution {
                    tool_name: "file_read".to_string(),
                    message: format!("image decode task failed: {error}"),
                })?;
                let (media_type, payload) = match prepared {
                    Ok(pair) => pair,
                    Err(message) => {
                        return Ok(ToolOutput::failed(format!("image '{path}': {message}")));
                    }
                };

                let base64_data = base64::engine::general_purpose::STANDARD.encode(&payload);

                record_read(&self.read_tracker, canonical).await;

                return Ok(ToolOutput {
                    content: vec![
                        // The caption naming the file read, beside the image itself.
                        ToolResultContent::ImageCaption {
                            caption: format!("Image: {path}"),
                        },
                        ToolResultContent::Image {
                            source: ImageSource::Base64 {
                                media_type: media_type.to_string(),
                                data: base64_data,
                            },
                        },
                    ],
                    is_error: false,
                    is_output: false,
                    spill_hint: crate::SpillHint::default(),
                    metadata: None,
                    structured: None,
                });
            }
        }

        let range = line_range(&input, "file_read")?;
        let regex = optional_str(&input, "regex", "file_read")?;

        // Text reads delegate to the editor when it takes both reads and writes, so the model is
        // shown the document the editor will apply an edit against rather than the bytes under it.
        // An editor that takes no writes leaves every edit to the disk, so the read is of the disk
        // too: what the model reads is what its edit is computed from, and its stamp is the one
        // the edit's freshness check compares.
        //
        // Including a regex read: there is no `fs/*` analog for searching, so the file is fetched
        // through the same route and filtered here, or a find-then-edit would search the disk while
        // `file_edit` edited the buffer, with a stamp the freshness check cannot compare. Image
        // reads stay local: they are bytes, not text, and nothing edits them. The delegate is asked
        // for the whole document, never a window, and the windowing below is applied to what it
        // returns: a stamp of the slice would make every later `file_edit` report a false change,
        // and a cut at exactly `limit` lines would be indistinguishable from a file that ends
        // there.
        let delegated = if !context.files.accepts_writes() {
            Delegation::Local
        } else {
            context.files.read(&canonical, None, None).await
        };
        let delegated = match delegated {
            Delegation::Served(content) => Some(content),
            // The client will not serve this path, so it holds no buffer for it either: the local
            // bytes are not a degraded substitute for the delegate's view, they are the same view.
            // Fall through and read them, rather than turning a readable file (a skill, a prompt,
            // a configuration file outside the project) into a tool error.
            Delegation::Failed(error) if error.is_unservable_path() => {
                let path = canonical.display();
                tracing::debug!(
                    "file_read: client cannot serve '{path}' ({error}); reading it locally"
                );
                None
            }
            // The turn was stopped while the client had the request. Reading locally instead would
            // be answering a question the user withdrew.
            Delegation::Failed(error) if error.is_canceled() => {
                return Err(MekaError::Interrupted);
            }
            // Any other failure leaves open that the client owns this file and has unsaved changes
            // in it. Reading disk bytes would silently hand the model a stale view of a file the
            // user is editing, so surface the failure instead.
            Delegation::Failed(error) => {
                return Err(MekaError::ToolExecution {
                    tool_name: "file_read".to_string(),
                    message: format!("failed to read '{path}': {error}"),
                });
            }
            Delegation::Local => None,
        };

        let content = match delegated {
            Some(content) => {
                record_delegated_read(&self.read_tracker, canonical.clone(), &content).await;
                content
            }
            None => {
                // A file past the ceiling is still readable a window at a time. Only this case
                // diverts: everything that fits is read whole, so the verbatim-CRLF return and the
                // freshness stamp below apply to it unchanged.
                if regex.is_none()
                    && let Some(range) = range
                    && tokio::fs::metadata(&canonical)
                        .await
                        .is_ok_and(|metadata| metadata.len() > MAX_READ_FILE_BYTES as u64)
                {
                    let start = range.first_index();
                    let span = range.count().unwrap_or(DEFAULT_WINDOW_LINES);
                    let (window, shown_lines, total_lines, cut_by_ceiling) = read_file_window(
                        &canonical,
                        start,
                        span,
                        MAX_READ_FILE_BYTES,
                        &cancellation,
                    )
                    .await?
                    .map_err(|error| MekaError::ToolExecution {
                        tool_name: "file_read".to_string(),
                        message: format!("failed to read '{path}': {error}"),
                    })?;
                    // Deliberately not stamped for freshness: this read saw a window, and a stamp
                    // taken from one would make every later `file_edit` on the file report a false
                    // change. The whole-document stamping the delegated path does exists for the
                    // same reason, and a file this size is not an edit target anyway.
                    return Ok(ToolOutput::text(
                        render_windowed_read(
                            &path,
                            window,
                            shown_lines,
                            start,
                            total_lines,
                            cut_by_ceiling,
                        ),
                        false,
                    ));
                }

                let content = read_file_to_string(&canonical, &cancellation)
                    .await?
                    .map_err(|error| MekaError::ToolExecution {
                        tool_name: "file_read".to_string(),
                        message: format!("failed to read '{path}': {error}"),
                    })?;
                record_read(&self.read_tracker, canonical).await;
                content
            }
        };

        if let Some(pattern) = regex {
            return search_lines(&content, pattern, "file_read");
        }

        let total_lines = content.lines().count();
        let range = range.unwrap_or(LineRange::WHOLE);
        let first_index = range.first_index();
        let window_lines = range.count().unwrap_or(DEFAULT_WINDOW_LINES);

        // A read that shows the whole file returns it verbatim, because the windowing below is also
        // a normalization: `lines()` drops `\r` and `join("\n")` drops the trailing newline. The
        // model then copies an `old_string` out of LF text and `file_edit` cannot find it in the
        // CRLF file it is actually editing, a "not found" whose cause is invisible in both the
        // read and the edit. Windowed reads still normalize; there is no way to slice lines and
        // keep their terminators without deciding which one each line ended with.
        if first_index == 0 && total_lines <= window_lines {
            return Ok(ToolOutput::text(content, false));
        }

        let taken: Vec<&str> = content
            .lines()
            .skip(first_index)
            .take(window_lines)
            .collect();
        if taken.is_empty() {
            return Ok(ToolOutput::text(
                no_lines_notice(range.start, &format!("'{path}'"), total_lines),
                false,
            ));
        }
        // Counted as taken, not by re-reading the joined text: `lines()` over the join drops a
        // blank line at the end of the window, and the notice would then name a range one short
        // and send the model back to a line it had already seen.
        let shown_lines = taken.len();
        let result = taken.join("\n");

        // Disclose the window whenever one was applied, not only for a bare `file_read`.
        //
        // The window defaults to `DEFAULT_WINDOW_LINES` regardless of whether `start` was given,
        // so gating the notice on *both* being absent leaves `file_read({path, start: 1})` on a
        // 50,000-line log returning exactly 2,000 lines with no marker and no line count, and the
        // model answering "the log contains no errors" from four percent of the file. This is the
        // failure the `file_find` / `file_search` disclosures exist to prevent; a
        // definitive-sounding answer drawn from a silent truncation is worse than an error. And
        // every window ends with the range it showed and the file's line count, whether or not
        // it reached the end: a bare reply would leave the model unable to tell a window that
        // ended at the last line from one that ended at `end`, and without the count it needs
        // for the next range.
        let last_shown = first_index.saturating_add(shown_lines);
        let result = format!(
            "{}\n\n... {}",
            result,
            lines_shown_notice(range.start, last_shown, total_lines, None),
        );

        Ok(ToolOutput::text(result, false))
    }
}

pub(super) struct EditFileTool {
    pub(crate) read_tracker: ReadTracker,
    pub(crate) site: crate::session::ToolSite,
    /// The write boundary. Live rather than snapshotted, so a mid-turn `/permission` change
    /// reaches the next edit.
    pub(crate) scope: meka_base::workspace::WriteScope,
}

#[async_trait]
impl Tool for EditFileTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "file_edit".to_string(),
            description: "Edit a file using an exact text anchor. Set exactly one of `new_string`, `insert_before`, or `insert_after`. Ambiguous matches are refused unless `replace_all` is true. Read the file first; changes since that read are refused unless `force` is true. Workspace write boundaries apply. Returns a short snippet around the first edit.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "The file path to edit."
                    },
                    "old_string": {
                        "type": "string",
                        "description": "The exact string to find (acts as anchor in insert modes)."
                    },
                    "new_string": {
                        "type": "string",
                        "description": "Replace mode: the replacement string (an empty string deletes old_string). Mutually exclusive with insert_before/insert_after."
                    },
                    "insert_before": {
                        "type": "string",
                        "description": "Insert mode: text inserted immediately before 'old_string' (anchor preserved). Mutually exclusive with new_string/insert_after."
                    },
                    "insert_after": {
                        "type": "string",
                        "description": "Insert mode: text inserted immediately after 'old_string' (anchor preserved). Mutually exclusive with new_string/insert_before."
                    },
                    "replace_all": {
                        "type": "boolean",
                        "default": false,
                        "description": "Apply to every occurrence. When false and `old_string` matches more than once, the edit is refused as ambiguous. Default: false."
                    },
                    "force": {
                        "type": "boolean",
                        "default": false,
                        "description": "Proceed despite the file not having been read with `file_read` first, or having changed since it was read. Default: false."
                    },
                    "scratchpad": {
                        "type": "string",
                        "description": "If provided, save the output to the scratchpad under this name instead of returning it inline."
                    }
                },
                "required": ["path", "old_string"]
            }),
            ..Default::default()
        }
    }

    fn required_permission(&self) -> Permission {
        Permission::Workspace
    }

    /// The first of the two judgments `execute` makes, so the answer here is the one the edit
    /// would meet: the path as spelled, with the components that exist resolved, so a target
    /// outside the workspace is refused whether or not it exists.
    async fn refusal_at_level(
        &self,
        level: Permission,
        input: &serde_json::Value,
    ) -> Option<ToolOutput> {
        let Ok(Some(path)) = optional_str(input, "path", "file_edit") else {
            return None;
        };
        let resolved = meka_base::workspace::resolve_against_cwd(&self.site.cwd, path);
        let refusal = self
            .scope
            .admit_shown_at(
                level,
                &self.site.cwd,
                &resolved,
                &meka_base::workspace::resolve_existing_prefix(&resolved),
            )
            .err()?;
        Some(ToolOutput::failed(refusal))
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        context: crate::ToolContext,
    ) -> Result<ToolOutput> {
        let path = require_str(&input, "path", "file_edit")?;
        let old_string = require_str(&input, "old_string", "file_edit")?;
        let replace_all =
            super::util::optional_bool(&input, "replace_all", "file_edit")?.unwrap_or(false);
        let force = super::util::optional_bool(&input, "force", "file_edit")?.unwrap_or(false);

        // An empty `new_string` is the replacement that deletes `old_string`; an empty insertion
        // would insert nothing, so it counts as not asked for.
        let new_string_opt = optional_str_allowing_empty(&input, "new_string", "file_edit")?;
        let insert_before_opt = optional_str(&input, "insert_before", "file_edit")?;
        let insert_after_opt = optional_str(&input, "insert_after", "file_edit")?;

        let mode_count = [
            new_string_opt.is_some(),
            insert_before_opt.is_some(),
            insert_after_opt.is_some(),
        ]
        .into_iter()
        .filter(|present| *present)
        .count();

        if mode_count == 0 {
            return Ok(ToolOutput::failed(
                "provide one of 'new_string', 'insert_before', or 'insert_after'",
            ));
        }
        if mode_count > 1 {
            return Ok(ToolOutput::failed(
                "'new_string', 'insert_before', and 'insert_after' are mutually exclusive",
            ));
        }

        let effective_new_string = if let Some(new) = new_string_opt {
            new.to_string()
        } else if let Some(prefix) = insert_before_opt {
            format!("{prefix}{old_string}")
        } else {
            // Safe by mode_count == 1 above.
            format!("{}{}", old_string, insert_after_opt.unwrap_or(""))
        };

        // Judged as spelled first, with the components that exist resolved, ahead of the
        // canonicalization that fails on a missing file: a target outside the workspace is then
        // refused the same way whether or not it exists, and the refusal names the spelling the
        // model used rather than where a link leads.
        let resolved = meka_base::workspace::resolve_against_cwd(&self.site.cwd, &path);
        if let Err(refusal) = self.scope.admit_shown(
            &self.site.cwd,
            &resolved,
            &meka_base::workspace::resolve_existing_prefix(&resolved),
        ) {
            return Ok(ToolOutput::failed(refusal));
        }

        // Canonicalize once. All subsequent I/O goes through this path so a symlink swap between
        // the tracker check and the actual read/write can't redirect us onto a different file.
        let canonical = canonicalize_for_tool("file_edit", &resolved).await?;

        // Judged again on the canonical path, which is also the one every branch below reads and
        // writes, so a symlink out of the workspace is judged by where it lands rather than where
        // it is named.
        if let Err(refusal) = self
            .scope
            .admit_shown(&self.site.cwd, &resolved, &canonical)
        {
            return Ok(ToolOutput::failed(refusal));
        }

        // An edit reads the file before it writes it, and below `unrestricted` a read takes no
        // device's contents and no socket's, as `file_read`'s does not.
        if let Some(refusal) = self
            .site
            .read_scope()
            .fence(&self.site.cwd)
            .refusal_of_contents(&resolved, &canonical)
        {
            return Ok(ToolOutput::failed(refusal));
        }

        // Serialize everything from here to the write against other writers of this same file.
        //
        // An edit is read → check-freshness → modify → write with `.await` at every step, and the
        // agent dispatches all the tool calls in one assistant message concurrently
        // (`futures::future::join_all`). Two `file_edit` calls on one file therefore both read the
        // original, both pass the freshness gate (the tracker stamp is still the pre-edit one for
        // both), and the second write silently discards the first while both results report
        // success. The freshness machinery cannot catch this on its own: it compares against a
        // stamp taken before either write.
        let _write_guard = self
            .scope
            .lock_path(&canonical, &context.cancellation)
            .await?;

        // Bound the guard to a `let` rather than matching on it directly: a temporary in a match
        // scrutinee lives for the whole match, which would hold the lock across the `of_path` await
        // below.
        let recorded = self.read_tracker.read().await.get(&canonical).copied();
        if !force && recorded.is_none() {
            return Ok(ToolOutput::failed(format!(
                "file '{path}' must be read before editing. \
                 Use file_read first, or set force=true to bypass."
            )));
        }

        // The pre-read picks the route for the whole edit. Prefer the editor's in-buffer view: it
        // is the document the editor will apply the edit against.
        let (content, route) = match context.files.read(&canonical, None, None).await {
            // The write will land on disk, so the edit is computed from disk: one computed from
            // the buffer would carry the buffer's text over every edit already written.
            Delegation::Served(_) if !context.files.accepts_writes() => (
                read_local_text(&canonical, "file_edit", &path, &context.cancellation).await?,
                FileRoute::LocalWriteUnsupported,
            ),
            Delegation::Served(text) => (text, FileRoute::Delegated),
            // The client cannot serve this path, so it holds no buffer for it and will not
            // accept the write either. Run the whole edit locally rather than refusing: an
            // editor's project boundary should not decide which files the agent can edit.
            Delegation::Failed(error) if error.is_unservable_path() => {
                let displayed = canonical.display();
                tracing::debug!(
                    "file_edit: client cannot serve '{displayed}' ({error}); editing it locally"
                );
                (
                    read_local_text(&canonical, "file_edit", &path, &context.cancellation).await?,
                    FileRoute::LocalUnservable,
                )
            }
            // The turn was stopped mid-request. Same short-circuit as below, reported as the stop
            // it is.
            Delegation::Failed(error) if error.is_canceled() => {
                return Err(MekaError::Interrupted);
            }
            // The write goes to disk whatever the probe said, so disk is what the edit reads.
            Delegation::Failed(_) if !context.files.accepts_writes() => (
                read_local_text(&canonical, "file_edit", &path, &context.cancellation).await?,
                FileRoute::LocalWriteUnsupported,
            ),
            // Any other failure has to short-circuit. The client may own this file and hold
            // unsaved changes; diffing against on-disk bytes and then writing the result
            // through the delegate would overwrite the user's unsaved work with an edit
            // computed from stale input.
            Delegation::Failed(error) => {
                return Err(MekaError::ToolExecution {
                    tool_name: "file_edit".to_string(),
                    message: format!("failed to read '{path}': {error}"),
                });
            }
            Delegation::Local => (
                read_local_text(&canonical, "file_edit", &path, &context.cancellation).await?,
                FileRoute::Local,
            ),
        };

        // Checked here, after the read, because a delegated record can only be checked against
        // what the same source serves now, and that is the text just fetched. Each stamp is
        // compared against its own kind of source; a record and a route that disagree (the editor
        // has since disowned the file, or adopted it) prove nothing about each other and pass.
        //
        // Deliberately not the "must be read" message below. The file *was* read, and the agent's
        // next move differs: re-read to see what changed, then decide whether the edit still
        // applies. Sending it to `file_read` for the wrong reason hides that something else is
        // writing here.
        if !force
            && let Some(stale) =
                stale_read_complaint(recorded, route, false, &content, &canonical, &path).await
        {
            return Ok(ToolOutput::failed(stale));
        }

        let (new_content, count, first_match_byte) = match super::util::replace_anchored(
            &content,
            &old_string,
            &effective_new_string,
            replace_all,
        ) {
            Ok(applied) => applied,
            Err(super::util::AnchorMiss::NotFound) => {
                // Name the line endings when they are the likely cause. A windowed `file_read`
                // shows the model LF text, so an `old_string` spanning a line break will not
                // match a CRLF file, and nothing in a bare "not found" points at an invisible
                // difference.
                let crlf_hint = if content.contains("\r\n")
                    && old_string.contains('\n')
                    && !old_string.contains("\r\n")
                {
                    " (this file uses CRLF line endings; old_string uses LF)"
                } else {
                    ""
                };
                return Ok(ToolOutput::failed(format!(
                    "'{}' not found in '{}'{}",
                    truncate_string(&old_string, 100),
                    path,
                    crlf_hint
                )));
            }
            // Silently editing the first of several matches is almost never intended. The count
            // lets the caller add surrounding context, or ask for every occurrence on purpose.
            Err(super::util::AnchorMiss::Ambiguous(match_count)) => {
                return Ok(ToolOutput::failed(format!(
                    "'{}' matches {} times in '{}'; add surrounding context to make old_string \
                     unique, or set replace_all=true to change every occurrence",
                    truncate_string(&old_string, 100),
                    match_count,
                    path
                )));
            }
        };

        // Write back through whichever filesystem produced `content`. Re-deciding here instead of
        // reusing the route is what would let a diff taken from the editor's buffer land on disk.
        let route = apply_write(
            &context.files,
            route,
            &canonical,
            &path,
            &new_content,
            "file_edit",
        )
        .await?;

        // Re-stamp: this edit is itself a change to the file, so without it the next `file_edit`
        // would compare against the pre-edit stamp and report the agent's own write as somebody
        // else's. Consecutive edits to one file are the common case, so that would be a constant
        // false alarm.
        record_write(&self.read_tracker, canonical.clone(), route, &new_content).await;

        let snippet = build_context_snippet(&new_content, first_match_byte, 3);
        let trailer = if count > 1 {
            format!(" ... (showing context for first of {count} occurrences)")
        } else {
            String::new()
        };

        Ok(ToolOutput::text(
            format!(
                "Successfully edited '{}': {} occurrence(s){}\n\n{}{}",
                path,
                count,
                trailer,
                snippet,
                route.write_disclosure(),
            ),
            false,
        )
        .with_metadata(meka_base::ports::ToolOutputMetadata::Diff {
            path: Some(canonical.clone()),
            old_text: Some(content),
            new_text: Some(new_content),
        }))
    }
}

/// Render a ±`lines_around` snippet around the line containing `change_byte_offset` in `content`.
/// Each line is prefixed with a right-aligned 1-based line number and a `|` separator, and
/// truncated to 200 chars to keep the response compact.
pub(super) fn build_context_snippet(
    content: &str,
    change_byte_offset: usize,
    lines_around: usize,
) -> String {
    let safe_offset = change_byte_offset.min(content.len());
    let line_index = content[..safe_offset]
        .bytes()
        .filter(|byte| *byte == b'\n')
        .count();

    let lines: Vec<&str> = content.lines().collect();
    if lines.is_empty() {
        return String::new();
    }
    let start = line_index.saturating_sub(lines_around);
    let end = (line_index + lines_around + 1).min(lines.len());

    let mut output = String::new();
    for (index, line) in lines.iter().enumerate().take(end).skip(start) {
        let display = truncate_string(line, 200);
        output.push_str(&format!("{:>5} | {}\n", index + 1, display));
    }
    output
}

pub(super) struct WriteFileTool {
    /// Shared with `ReadFileTool` / `EditFileTool`. After a successful write we insert the
    /// canonical target so a follow-up `file_edit` against the same path doesn't require a
    /// redundant `file_read` or `force: true`; the agent obviously knows the content it just
    /// wrote.
    pub(crate) read_tracker: ReadTracker,
    pub(crate) site: crate::session::ToolSite,
    /// The write boundary. See [`EditFileTool::scope`].
    pub(crate) scope: meka_base::workspace::WriteScope,
}

#[async_trait]
impl Tool for WriteFileTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "file_write".to_string(),
            description: "Create or overwrite a file with the given content, creating parent \
                          directories as needed. A path outside the workspace is refused unless \
                          the level is `unrestricted`."
                .to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "The file path to write."
                    },
                    "content": {
                        "type": "string",
                        "description": "The content to write to the file."
                    },
                    "force": {
                        "type": "boolean",
                        "default": false,
                        "description": "Proceed despite the file having changed since it was read, or existing but being unreadable. Default: false."
                    },
                    "scratchpad": {
                        "type": "string",
                        "description": "If provided, save the output to the scratchpad under this name instead of returning it inline."
                    }
                },
                "required": ["path", "content"]
            }),
            ..Default::default()
        }
    }

    /// `Workspace` is the *lowest* level at which this tool is usable, which is what
    /// `required_permission` means: it drives the `[Available tools]` catalog, the denial message
    /// and admission. Where a write may actually land is settled at the write
    /// door against the workspace roots, not by the level, so naming the top rung here would tell
    /// the model it needs an authority it does not.
    ///
    /// The same reasoning applies to `file_edit` and `scratchpad_save_file`, the other two tools
    /// that write a path the user named.
    fn required_permission(&self) -> Permission {
        Permission::Workspace
    }

    async fn refusal_at_level(
        &self,
        level: Permission,
        input: &serde_json::Value,
    ) -> Option<ToolOutput> {
        write_fence_refusal("file_write", &self.site.cwd, &self.scope, level, input)
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        context: crate::ToolContext,
    ) -> Result<ToolOutput> {
        let path = require_str(&input, "path", "file_write")?;
        let content = super::util::require_str_allowing_empty(&input, "content", "file_write")?;
        let force = super::util::optional_bool(&input, "force", "file_write")?.unwrap_or(false);

        let (target, _write_guard) = resolve_write_target(
            "file_write",
            &self.site.cwd,
            &self.scope,
            &path,
            &context.cancellation,
        )
        .await?;

        // A write reads what it replaces first, and below `unrestricted` a read takes no
        // device's contents and no socket's, as `file_read`'s does not. Worded with the spelling
        // the model used, as the write fence's refusals are.
        let spelled = meka_base::workspace::resolve_against_cwd(&self.site.cwd, &path);
        if let Some(refusal) = self
            .site
            .read_scope()
            .fence(&self.site.cwd)
            .refusal_of_contents(&spelled, &target)
        {
            return Err(MekaError::ToolExecution {
                tool_name: "file_write".to_string(),
                message: refusal,
            });
        }

        // Snapshot the existing content (if any) so hosts can render a proper diff. `None` means
        // the file did not exist (this is a create); we use the `not_found` ErrorKind to
        // distinguish from a permissions error so the latter surfaces normally.
        //
        // When the client offers `fs.read_text_file`, ask the editor for its view first; buffers
        // with unsaved changes give a more accurate `old_text` than the on-disk bytes. A delegate
        // error is non-fatal here (diff metadata is informational), so we fall back to the local
        // read on `Delegation::Failed(_)` too.
        //
        // Some clients return `Ok("")` for files that don't exist (rather than an error). To avoid
        // reporting `old_text: Some("")` for what is actually a fresh-file create, we probe local
        // metadata: if the file is absent on disk AND the delegate returned an empty string, treat
        // it as "new file" (`None`). The probe is one stat; cost is negligible and the heuristic is
        // conservative: a truly-empty existing file still loses `old_text`, but the diff content is
        // identical either way.
        //
        // The probe also picks the route for the write, the same way `file_edit`'s pre-read does:
        // a client may report an unservable path on a read but not on a write (Zed's
        // `read_text_file` maps a path outside the open project to `ResourceNotFound` while its
        // `write_text_file` returns a generic error), so routing the write on its own error code
        // would never recognize the case. The read is unambiguous: a file that does not exist yet
        // inside the project still maps to a project path, so it comes back as `Ok("")` rather
        // than as not-found. `degraded_pre_read` is set by the arm below: the write still goes to
        // the delegate, but the `old_text` Meka reasons from came off disk.
        let mut degraded_pre_read = false;
        let (old_text, route) = match context.files.read(&target, None, None).await {
            // As in `file_edit`: the write lands on disk, so disk is what it is judged against.
            Delegation::Served(_) if !context.files.accepts_writes() => (
                local_old_text(&target, &context.cancellation).await?,
                FileRoute::LocalWriteUnsupported,
            ),
            Delegation::Served(text) => {
                let old = if text.is_empty() && !target.exists() {
                    None
                } else {
                    Some(text)
                };
                // The client served it, so there is nothing unreadable to refuse over.
                (Ok(old), FileRoute::Delegated)
            }
            Delegation::Failed(error) if error.is_unservable_path() => {
                let path = target.display();
                tracing::debug!(
                    "file_write: client cannot serve '{path}' ({error}); writing it locally"
                );
                (
                    local_old_text(&target, &context.cancellation).await?,
                    FileRoute::LocalUnservable,
                )
            }
            // Not a degraded probe: the user stopped the turn, so there is no write to do. Falling
            // through here would carry on and write the file after the stop.
            Delegation::Failed(error) if error.is_canceled() => {
                return Err(MekaError::Interrupted);
            }
            // As above: the write goes to disk, so disk is the text it is judged against.
            Delegation::Failed(_) if !context.files.accepts_writes() => (
                local_old_text(&target, &context.cancellation).await?,
                FileRoute::LocalWriteUnsupported,
            ),
            // The client did not disown the path, it just failed this probe. The write still goes
            // to it; only the `old_text` is degraded. The route stays `Delegated` (the write really
            // does go to the client, and the disclosure has to say so) and the staleness check is
            // told separately, through `degraded_pre_read`, that the text it is judging came from
            // disk: `stale_read_complaint` picks its fingerprint by that, and matching a disk hash
            // against one recorded from the editor's buffer would refuse every write over an
            // unsaved change with advice (re-read) that cannot clear it.
            Delegation::Failed(error) => {
                let path = target.display();
                tracing::debug!(
                    "file_write: client pre-read of '{path}' failed ({error}); falling back to a \
                     local read for the diff"
                );
                degraded_pre_read = true;
                (
                    local_old_text(&target, &context.cancellation).await?,
                    FileRoute::Delegated,
                )
            }
            Delegation::Local => (
                local_old_text(&target, &context.cancellation).await?,
                FileRoute::Local,
            ),
        };

        // A file that exists but could not be read is refused rather than silently overwritten.
        let old_text = match old_text {
            Ok(text) => text,
            Err(error) if force => {
                let path = target.display();
                tracing::debug!(
                    "file_write: failed to pre-read '{path}' ({error}); force was set, writing anyway"
                );
                None
            }
            Err(error) => {
                return Ok(ToolOutput::failed(format!(
                    "'{path}' exists but could not be read ({error}), so Meka cannot tell whether \
                     it changed since you read it. Pass force to overwrite."
                )));
            }
        };

        // Refuse to clobber a file that changed since the agent last read it, as `file_edit`
        // does: the model reading `config.toml`, the user editing and saving it, and the model
        // then writing the whole file back from its stale copy would otherwise overwrite the
        // user's change with no error. Creating a new file stays unguarded (there is nothing to
        // lose), and `force` is the same escape hatch.
        if !force && let Some(existing) = old_text.as_deref() {
            let recorded = self.read_tracker.read().await.get(&target).copied();
            if let Some(stale) =
                stale_read_complaint(recorded, route, degraded_pre_read, existing, &target, &path)
                    .await
            {
                return Ok(ToolOutput::failed(stale));
            }
        }

        // Write through whichever filesystem the probe selected. Same shape as `file_edit`.
        let route = apply_write(
            &context.files,
            route,
            &target,
            &path,
            &content,
            "file_write",
        )
        .await?;

        // Record the canonical path so subsequent `file_edit` calls accept it without `force:
        // true`. We just produced the content, so the "must read first" safety check has nothing to
        // gain.
        record_write(&self.read_tracker, target.clone(), route, &content).await;

        Ok(ToolOutput::text(
            format!(
                "Successfully wrote {} bytes to '{}'{}",
                content.len(),
                path,
                route.write_disclosure(),
            ),
            false,
        )
        .with_metadata(meka_base::ports::ToolOutputMetadata::Diff {
            path: Some(target),
            old_text,
            new_text: Some(content.to_string()),
        }))
    }
}

#[cfg(test)]
mod tests;
