//! Shared plumbing for the two entry stores Meka owns: skills
//! (`~/.config/meka/skills/<name>/SKILL.md`, [`crate::skills`]) and memories (the `memories` table
//! in `MEKA_DATA_DIR`, [`crate::memory`]).
//!
//! What they still share is the vocabulary of an *indexed entry*: a name, a one-line description
//! and a priority, rendered into a per-turn index the model reads. That is why
//! [`normalize_description`], [`parse_priority`] and [`validate_entry_name`] live here.
//!
//! What they do not share is storage. Memories are rows, so [`crate::fs::lock_store`],
//! [`crate::fs::reject_symlinked_path`] and [`check_case_collision`] are the skill store's alone:
//! a `UNIQUE COLLATE NOCASE` column and a transaction do all three jobs on the database side.
//! [`split_frontmatter`] serves skills and `meka memory import`, which reads the frontmatter an
//! export wrote.

/// Split a file into (frontmatter, body) if it starts with a `---` fence. Returns None when no
/// valid frontmatter block is present.
///
/// The closing fence may end the file. Requiring a newline after it would report a `SKILL.md`
/// written by any editor that does not add a trailing newline (and by any other client following
/// the same spec) as "missing YAML frontmatter", naming the one thing the file plainly has. The
/// body in that case is empty, which the callers already handle.
///
/// A fence is a whole line, so `----` and `--- x` are not closing fences and the search continues
/// past them.
pub(crate) fn split_frontmatter<'a>(content: &'a str) -> Option<(&'a str, &'a str)> {
    let rest = content
        .strip_prefix("---\n")
        .or_else(|| content.strip_prefix("---\r\n"))?;

    // What follows the three dashes decides whether they closed the block: a line ending, or the
    // end of the file.
    let body_after_fence = |after: &'a str| -> Option<&'a str> {
        if let Some(body) = after.strip_prefix("\r\n") {
            Some(body)
        } else if let Some(body) = after.strip_prefix('\n') {
            Some(body)
        } else if after.is_empty() {
            Some("")
        } else {
            None
        }
    };

    // An empty block (`---\n---`) closes on the first line, with no newline in front of the fence
    // to search for.
    if let Some(after) = rest.strip_prefix("---")
        && let Some(body) = body_after_fence(after)
    {
        return Some(("", body));
    }

    let mut searched = 0;
    while let Some(found) = rest[searched..].find("\n---") {
        let fence = searched + found;
        if let Some(body) = body_after_fence(&rest[fence + 4..]) {
            return Some((&rest[..fence], body));
        }
        searched = fence + 4;
    }
    None
}

/// Serializes tests that set `$EDITOR` / `$VISUAL`, which are process-global.
///
/// `unix` as well as `test`: every test that takes it drives a real `$EDITOR` through a shell
/// script, so all three are `#[cfg(unix)]` and the lock has nobody to serialize elsewhere.
#[cfg(all(test, unix))]
pub(crate) static EDITOR_ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Build the command that opens `path` in the user's editor, or `None` when neither `$VISUAL` nor
/// `$EDITOR` is set to anything.
///
/// The whole value is tried as a program name first, and only split on whitespace if nothing is
/// there. Both halves are needed and each breaks the other's case:
///
/// - `$EDITOR` is conventionally a command *line*, so `code --wait`, `emacsclient -nw` and `subl
///   -w` are ordinary settings that `Command::new(whole_string)` looks up as a binary literally
///   called `code --wait`.
/// - An editor whose path contains a space is equally ordinary, and splitting alone turns `/opt/my
///   editor/bin/ed` into a missing binary called `/opt/my`.
///
/// Deliberately not a shell: a value holding a quote, a `;` or a `$` must not come to mean
/// something the user did not write.
///
/// `$VISUAL` first, matching the convention: it names the full-screen editor, and `$EDITOR` is the
/// line-mode fallback for a terminal that cannot run one.
pub(crate) fn editor_command(path: &std::path::Path) -> Option<std::process::Command> {
    let configured = ["VISUAL", "EDITOR"]
        .into_iter()
        .filter_map(|name| std::env::var(name).ok())
        .find(|value| !value.trim().is_empty())?;
    let configured = configured.trim();
    let mut command = if std::path::Path::new(configured).is_file() {
        std::process::Command::new(configured)
    } else {
        let mut parts = configured.split_whitespace();
        let mut command = std::process::Command::new(parts.next()?);
        command.args(parts);
        command
    };
    command.arg(path);
    Some(command)
}

/// Collapse a description to the single line it is contractually meant to be.
///
/// Load-bearing rather than cosmetic, and the reason it lives here rather than in either store: a
/// description is one line of the per-turn index the model reads, so an embedded newline, or a
/// bare `\r`, would let it open what looks like a new section there. `split_whitespace` handles
/// every such character in one pass.
pub(crate) fn normalize_description(description: &str) -> String {
    description.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The most of a description Meka will carry into every session's `<context>`.
///
/// A description is a one-line label, and the index that renders it is read by the model on every
/// turn. A file Meka did not author (a skill pulled from a repository, a memory synced from another
/// machine) can carry a thousand-line one.
const MAX_DESCRIPTION_CHARS: usize = 500;

/// Make a description read from disk safe to render, whoever wrote the file.
///
/// The write path normalizes through [`normalize_description`]; without the same normalization on
/// the way in, a file authored by anything other than Meka reaches the `[Skills]` / `[Memory]`
/// index verbatim. That index is prose the model reads every turn, so an embedded newline lets a
/// description open what looks like a new section, and a control character reaches the terminal
/// that renders it. Normalizing on the way in makes the file's provenance stop mattering.
pub(crate) fn sanitize_stored_description(description: &str) -> String {
    normalize_description(&crate::text::sanitize_text(description))
}

/// Cap a description for *display* in the per-turn index.
///
/// Length is bounded here and not in [`sanitize_stored_description`], because that one runs at
/// parse time and its result is the only copy of the description the process holds. Truncating
/// there is destructive: an imported skill whose `description:` runs to 900 characters (ordinary
/// in the Agent Skills ecosystem) would be silently rewritten to 500 plus an ellipsis by the next
/// `skill_write` / `memory_write` that touched the file, with nothing said at any verbosity. The
/// index still needs the bound so one pathological entry cannot crowd out the rest; it just belongs
/// on the render path, where being lossy costs nothing.
pub(crate) fn elide_description_for_index(description: &str) -> String {
    match description.char_indices().nth(MAX_DESCRIPTION_CHARS) {
        Some((cut, _)) => format!("{}...", &description[..cut]),
        None => description.to_string(),
    }
}

/// Priority assigned when frontmatter omits the field. The midpoint of [`MIN_PRIORITY`] ..=
/// [`MAX_PRIORITY`], so an unranked entry sorts below deliberate standing rules and above
/// deliberate noise.
pub(crate) const DEFAULT_PRIORITY: u8 = 5;
/// The most important an entry can be: a standing rule.
pub(crate) const MIN_PRIORITY: u8 = 0;
/// The least important an entry can be.
pub(crate) const MAX_PRIORITY: u8 = 9;

/// Clamp a frontmatter `priority` into [`MIN_PRIORITY`] ..= [`MAX_PRIORITY`], defaulting to
/// [`DEFAULT_PRIORITY`] when absent. `noun` names the store in the warning text ("skill",
/// "memory"), the same way [`validate_entry_name`] takes it.
///
/// Out-of-range values are clamped rather than rejected: a nonsense priority is not a reason to
/// make the entry itself unreachable.
pub(crate) fn parse_priority(raw: Option<i64>, noun: &str, name: &str) -> u8 {
    let Some(value) = raw else {
        return DEFAULT_PRIORITY;
    };
    let clamped = value.clamp(MIN_PRIORITY as i64, MAX_PRIORITY as i64);
    if clamped != value {
        tracing::warn!(
            "{noun} '{name}' has priority {value} outside {MIN_PRIORITY}..={MAX_PRIORITY}; clamped to {clamped}"
        );
    }
    clamped as u8
}

/// Maximum length of a store entry's name, in characters. Bounded so an index line in the per-turn
/// context stays readable and per-line bounded.
pub(crate) const MAX_ENTRY_NAME_CHARS: usize = 64;

/// Bound a name a caller is *looking up*, without demanding it be one this store would write.
///
/// [`validate_entry_name`] is a write-door rule: it decides what may enter a store, and rejecting
/// everything outside `[A-Za-z0-9_-]` is what makes a name safe to put in a path or a prompt.
/// Applied to a lookup it decides something else entirely (what may be *found*), and there it
/// wedges. A row whose name reached the column past the tools is listed to the model in the
/// `[Memory]` index and then refused by `memory_read`, `memory_delete`, `meka memory remove` and
/// `DELETE /v1/memories/{name}` alike, while `meka memory export` refuses the whole run on its
/// account. Nothing Meka ships could remove it; the only exit was raw `sqlite3`, which is what this
/// store was built to stop needing.
///
/// There is deliberately no length cap, so no stored name can be beyond reach.
///
/// The cost worth bounding is `memory_read`'s miss path: it loads the index and runs an edit
/// distance per stored name, synchronously on a runtime worker with the cancellation token ignored,
/// which for a 200,000-character argument against 20,000 memories takes tens of seconds. A length
/// cap here would bound that and re-create the exact wedge this function exists to end, one length
/// short. The cost is bounded where it is incurred instead: [`crate::tools::did_you_mean_hint`]
/// skips any candidate whose length differs from the argument by more than the edit threshold,
/// which no distance calculation can bridge, so a pathological argument costs one pass over itself
/// rather than one matrix per stored name.
pub(crate) fn validate_lookup_name(name: &str, noun: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err(format!("{noun} name cannot be empty"));
    }
    Ok(())
}

/// Validate that `name` is a safe filesystem-and-prompt-embeddable identifier for a store entry:
/// `[A-Za-z0-9][A-Za-z0-9_-]*`, at most [`MAX_ENTRY_NAME_CHARS`] characters. `noun` names the store
/// in the error text ("skill", "memory").
///
/// Rejecting everything outside the character class rules out `..`, path separators, absolute
/// paths, and dot-files *by construction* rather than by enumerating the attacks. That matters most
/// for memory, whose tools run at [`crate::permission::Permission`] `Read`: without this check
/// `memory_write` would be an arbitrary-file-write primitive reachable at `read`.
///
/// This is the *write* rule, and the character class is the whole of why it is safe to put a name
/// that passed it into a path. A caller that only needs to find a row wants
/// [`validate_lookup_name`], which shares neither the character class nor a length bound, and
/// must never be mistaken for this one.
pub(crate) fn validate_entry_name(name: &str, noun: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err(format!("{noun} name cannot be empty"));
    }
    // Characters, as the message says. The class below is ASCII, so a name that passes it counts
    // the same either way; a name that will not pass it was refused here first, for a length
    // the reader could see was under the limit.
    if name.chars().count() > MAX_ENTRY_NAME_CHARS {
        return Err(format!(
            "{noun} name '{name}' exceeds {MAX_ENTRY_NAME_CHARS} characters"
        ));
    }
    let mut chars = name.chars();
    #[allow(
        clippy::expect_used,
        reason = "`name.is_empty()` returned above, so the first char is always `Some`"
    )]
    let first = chars.next().expect("non-empty checked above");
    if !first.is_ascii_alphanumeric() {
        return Err(format!(
            "{noun} name '{name}' must start with a letter or digit"
        ));
    }
    for ch in chars {
        if !(ch.is_ascii_alphanumeric() || ch == '_' || ch == '-') {
            return Err(format!(
                "{noun} name '{name}' contains invalid character '{ch}'; only [A-Za-z0-9_-] are allowed"
            ));
        }
    }
    reject_windows_reserved(name, noun, "file")?;
    Ok(())
}

/// Reject a name Windows reserves as a device, whatever the extension.
///
/// `CON.md` is the console device, not a file, and `CON/` is not a directory. Creating one fails
/// with an error naming none of this, and the same store then works on Linux and not on Windows.
/// Applied on every platform so a store stays portable rather than valid only where it was written.
///
/// Shared by both stores rather than spelled out in each: the list is a fact about Windows, and
/// two copies of a fact drift. `kind` is the noun for what the name becomes there; a memory is a
/// file, a skill is a directory.
pub(crate) fn reject_windows_reserved(name: &str, noun: &str, kind: &str) -> Result<(), String> {
    const WINDOWS_RESERVED: &[&str] = &[
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
        "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    if WINDOWS_RESERVED
        .iter()
        .any(|reserved| name.eq_ignore_ascii_case(reserved))
    {
        return Err(format!(
            "{noun} name '{name}' is reserved by Windows and cannot be a {kind} name"
        ));
    }
    Ok(())
}

/// Refuse a name that differs from an existing entry only by ASCII case.
///
/// macOS and Windows filesystems are case-insensitive, so writing `Notes` where `notes` exists
/// overwrites it there and creates a second entry on Linux. The same store then means different
/// things on different machines, and on the case-insensitive one an entry is silently gone.
/// `existing` is the names already discovered; `name` has already passed [`validate_entry_name`].
pub(crate) fn check_case_collision<'a>(
    name: &str,
    mut existing: impl Iterator<Item = &'a str>,
    noun: &str,
) -> Result<(), String> {
    match existing.find(|other| *other != name && other.eq_ignore_ascii_case(name)) {
        Some(other) => Err(format!(
            "{noun} name '{name}' differs from the existing '{other}' only by case, which is the same \
             file on macOS and Windows; pick a distinct name"
        )),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests;
