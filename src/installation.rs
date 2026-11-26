//! The installation as `config.toml` and the store hold it, edited: the accounts and their
//! credentials, the profiles, and the MCP servers. One set of doors for every surface that writes
//! them, `meka account`, `meka profile` and `meka mcp` in a shell and `/v1/accounts`,
//! `/v1/profiles` and `/v1/mcp` on a running `meka serve`, so the file keeps its comments and
//! its order whoever edits it, the same refusals apply in the same words, and a secret goes to
//! the database and never to the file. What a surface adds is its own: a prompt, a printed
//! table, a request body.

pub(crate) mod account;
pub(crate) mod mcp;
pub(crate) mod profile;

/// A setting on an edit: left as it is, removed so the documented default applies, or set. On the
/// wire a key left out keeps, `null` removes and a value sets; a string key reads a blank value as
/// a removal too, since a form that clears a field and one that sends `null` ask for the same
/// thing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) enum Patch<T> {
    #[default]
    Keep,
    Remove,
    Set(T),
}

/// Which of the three a [`Patch`] is, for a caller that names keys without reading values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PatchState {
    Keep,
    Remove,
    Set,
}

impl<T> Patch<T> {
    /// Which of the three this is.
    pub(crate) fn state(&self) -> PatchState {
        match self {
            Self::Keep => PatchState::Keep,
            Self::Remove => PatchState::Remove,
            Self::Set(_) => PatchState::Set,
        }
    }
}

impl Patch<String> {
    /// The patch with a blank value read as a removal, the rule every string key follows.
    pub(crate) fn blank_removes(self) -> Self {
        match self {
            Self::Set(value) if value.trim().is_empty() => Self::Remove,
            other => other,
        }
    }
}

impl<'de, T: serde::Deserialize<'de>> serde::Deserialize<'de> for Patch<T> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(match Option::<T>::deserialize(deserializer)? {
            Some(value) => Self::Set(value),
            None => Self::Remove,
        })
    }
}

/// A door's refusal of what it was asked, in words meant for whoever asked: the class every
/// surface answers as a refusal of the request rather than as a fault, a 422 on HTTP.
pub(crate) fn refusal(message: impl Into<String>) -> meka_base::error::MekaError {
    meka_base::error::MekaError::Usage(message.into())
}

/// Refuse an account or profile name nothing could name back: empty, or with whitespace at
/// either end, which a flag, a path segment and a TOML key each read differently. Asked by every
/// door that adds or renames one, so a name means the same wherever it was typed.
pub(crate) fn refuse_an_unusable_name(noun: &str, name: &str) -> meka_base::error::Result<()> {
    if name.trim().is_empty() {
        return Err(refusal(format!("{noun} name cannot be empty")));
    }
    if name.trim() != name {
        return Err(refusal(format!(
            "{noun} name '{name}' has whitespace at either end; drop it"
        )));
    }
    Ok(())
}

/// Where a write of the standing instructions lands, or why it would change nothing: the
/// conventional file is read only when nothing above it in the resolution is set, and the
/// directory form beside it takes precedence over it.
pub(crate) fn instructions_target(
    config: &meka_base::config::ResolvedConfig,
) -> std::result::Result<std::path::PathBuf, String> {
    use meka_base::config::StandingInstructions;
    let above = match &config.standing_instructions {
        StandingInstructions::Flag(_) => Some("`--instructions`"),
        StandingInstructions::Inline(_) => Some("`MEKA_INSTRUCTIONS`"),
        StandingInstructions::File(_) => Some("`MEKA_INSTRUCTIONS_FILE`"),
        StandingInstructions::Conflict => Some("`MEKA_INSTRUCTIONS` and `MEKA_INSTRUCTIONS_FILE`"),
        StandingInstructions::Conventional => None,
    };
    if let Some(source) = above {
        return Err(format!(
            "the standing instructions come from {source}, which `instructions.md` does not change"
        ));
    }
    if meka_base::instructions::discover_directory(&config.directories).is_some() {
        return Err(
            "the standing instructions come from the `instructions/` directory, which takes \
             precedence over `instructions.md`"
                .to_string(),
        );
    }
    meka_base::instructions::instructions_file(&config.directories)
        .ok_or_else(|| "failed to determine the config directory".to_string())
}

/// Write `content` as the standing instructions at `path`, or remove the file when `content` is
/// blank, which is nothing to do when the file is absent already.
pub(crate) fn write_instructions_file(
    path: &std::path::Path,
    content: &str,
) -> std::io::Result<()> {
    if content.trim().is_empty() {
        match std::fs::remove_file(path) {
            Ok(()) => tracing::info!("removed the standing instructions"),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    } else {
        meka_base::fs::write_file_atomic(path, content)?;
        tracing::info!(
            "wrote the standing instructions ({bytes} bytes)",
            bytes = content.len()
        );
    }
    Ok(())
}
