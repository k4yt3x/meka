//! Writing skills to disk and removing them: the file layout, the template a new skill starts from,
//! and the refusal to touch a skill Meka did not put there.
//!
//! Every refusal here names the skill and logs the path. These functions serve seven doors, and
//! five of them answer someone who is not the operator: `PUT`/`DELETE /v1/skills/{name}` put the
//! string in a 409 or 422 body, and the three writing `skill_*` tools hand it to the model. An
//! absolute path
//! out of the operator's `config.toml` is a fact about someone else's host, so the sentence carries
//! the name and the `warn!` beside it carries the path.
//!
//! [`ForeignSkill`] is the exception: `meka skill` answers someone at this installation with
//! several roots configured, for whom which root is the whole answer, so that one refusal carries
//! the location as data and each door renders the audience it has.

use super::*;

/// Refuse to create or overwrite `name` because it belongs to a read-only root, or `None`.
///
/// `[skills] additional_directories` roots are scanned but never written to, and
/// [`SkillCache::root`] only ever names Meka's own, so a write to a name that already resolves
/// elsewhere would not update that skill: it would put a second one in Meka's store that shadows
/// it.
///
/// One function for all seven doors (`skill_write`, `skill_edit`, `meka skill add` and
/// `PUT /v1/skills`, and through [`refuse_foreign_delete`] `skill_delete`, `meka skill remove` and
/// `DELETE /v1/skills`), because copies of a rule drift: checked against loaded skills, every site
/// misses a shadowed file that does not parse.
///
/// The path is carried rather than written into the sentence, so each door renders the audience it
/// has: see [`ForeignSkill`].
pub fn refuse_foreign_write(
    index: &SkillIndex,
    name: &str,
    native_root: &Path,
) -> Option<ForeignSkill> {
    Some(ForeignSkill {
        name: name.to_string(),
        source_dir: foreign_location(index, name, native_root)?,
        remedy: "edit it where it lives",
    })
}
/// The same rule for a delete, with the remedy a delete has.
pub(crate) fn refuse_foreign_delete(
    index: &SkillIndex,
    name: &str,
    native_root: &Path,
) -> Option<ForeignSkill> {
    Some(ForeignSkill {
        name: name.to_string(),
        source_dir: foreign_location(index, name, native_root)?,
        remedy: "remove it where it lives",
    })
}
/// A skill a write or delete door may not touch, because the name resolves under a root `[skills]
/// additional_directories` names.
///
/// Two renderings of one refusal, because the doors have different audiences. `meka skill` and the
/// `skill_*` tools answer someone at this installation, for whom the file's location is the
/// actionable part; they take [`Self::where_it_lives`]. `PUT` and `DELETE /v1/skills/{name}` answer
/// whoever holds a token, for whom an absolute path out of the operator's `config.toml` is a fact
/// about someone else's machine; they use `Display` and log the location themselves.
///
/// A type rather than two functions because the rule is one: [`foreign_location`] decides, and
/// nothing else may re-derive it.
pub struct ForeignSkill {
    name: String,
    pub(crate) source_dir: PathBuf,
    /// What to do about it, which differs between writing and deleting.
    remedy: &'static str,
}

impl std::fmt::Display for ForeignSkill {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&crate::error::read_only_skill_sentence(
            &self.name,
            self.remedy,
        ))
    }
}

impl From<ForeignSkill> for crate::error::MekaError {
    fn from(refusal: ForeignSkill) -> Self {
        Self::SkillInReadOnlyRoot {
            name: refusal.name,
            source_dir: refusal.source_dir,
            remedy: refusal.remedy,
        }
    }
}

impl ForeignSkill {
    /// The same refusal with the file's location, for a door whose reader is the person who wrote
    /// the configuration.
    pub fn where_it_lives(&self) -> String {
        crate::error::read_only_skill_located(&self.name, self.remedy, &self.source_dir)
    }
}
/// The refusal for a skill whose directory or file is a symlink.
///
/// [`crate::fs::reject_symlinked_path`] answers with the path, which is right for its other
/// callers and wrong for this store's; its own `warn!` is what keeps the path visible. One sentence
/// for the two levels, because which link it was is a fact about the store rather than the skill.
fn symlinked(name: &str) -> String {
    format!("skill '{name}' is a symlink, which Meka refuses to follow; remove the link")
}
/// The refusal to rewrite a skill whose `SKILL.md` does not parse: nobody can see what would be
/// overwritten.
fn not_a_valid_skill(name: &str, reason: &str) -> String {
    format!("skill '{name}' exists but is not a valid skill ({reason}); refusing to overwrite it")
}
/// The text of a skill's file as a host draws it changed, when the file is a regular one: a link is
/// not read, since what it points at is not the skill's, and a file that cannot be read has no text
/// to show.
fn stored_text(file: &Path) -> Option<String> {
    std::fs::symlink_metadata(file)
        .ok()
        .filter(|metadata| metadata.is_file())
        .and_then(|_| std::fs::read_to_string(file).ok())
}
/// The store's cross-process lock, which every write and delete holds across its checks and its
/// change.
fn lock(root: &Path) -> Result<crate::fs::StoreLock, String> {
    // Said ahead of the wait, which is silent for as long as another process holds the store.
    tracing::debug!(
        "taking the skill store's lock at {root}",
        root = root.display()
    );
    crate::fs::lock_store(root).map_err(|error| {
        tracing::warn!(
            "failed to lock the skill store at {root}: {error}",
            root = root.display()
        );
        format!("failed to lock the skill store: {error}")
    })
}
/// Refuse `name` when another skill's directory differs from it only by case. The directory is
/// read rather than the discovered index: this must see what is on disk right now, including a
/// skill written since the index was built.
fn refuse_a_case_collision(root: &Path, name: &str) -> Result<(), String> {
    if let Ok(entries) = std::fs::read_dir(root) {
        let names: Vec<String> = entries
            .flatten()
            .filter(|entry| entry.path().is_dir())
            .filter_map(|entry| entry.file_name().to_str().map(str::to_string))
            .collect();
        crate::entry::check_case_collision(name, names.iter().map(String::as_str), "skill")?;
    }
    Ok(())
}
/// The directory `name` occupies when that directory is not Meka's own to write to.
pub(super) fn foreign_location(
    index: &SkillIndex,
    name: &str,
    native_root: &Path,
) -> Option<PathBuf> {
    let (root, source_dir) = index.location(name)?;
    (root != native_root).then_some(source_dir)
}
/// Write one skill's `SKILL.md`, creating its directory if needed, and return the skill as written.
///
/// The written skill, not the requested one: a caller reports what it did, and the only honest
/// source is the bytes that reached disk, which [`OpenedSkill::commit`] already parses for its
/// guard.
///
/// `body: None` preserves whatever the existing file said, as `memory_write` does: a call that
/// changes only the description or the priority is one the schema invites, and rendering an absent
/// body as empty would silently delete everything the skill documented. `Some("")` empties it,
/// which renders as a bare `# <name>` heading, because a file whose body is zero bytes gives
/// `skill_read` nothing to return but the base-directory header.
///
/// Rebuilds the file from the [`Skill`] the existing one parsed to, changing only what was asked
/// for, so every frontmatter key survives a rewrite, including `metadata` entries Meka has no
/// meaning for. `author` is only stamped on a skill that does not already claim one, since
/// overwriting a human's attribution loses information nothing else records.
pub(crate) fn write_skill(
    root: &Path,
    name: &str,
    description: &str,
    priority: u8,
    author: Option<&str>,
    body: Option<&str>,
) -> Result<WrittenSkill, String> {
    // Ahead of the description check, so a caller that got both wrong hears about the identity
    // first; `open` validates again as the backstop for the join.
    validate_skill_name(name)?;
    // An empty description parses back as a missing required field, so without this a write
    // succeeds and produces a skill that can never be loaded again; the length ceiling is the
    // spec's, refused here and only warned about on read.
    if let Some(problem) = description_problem(description) {
        return Err(problem);
    }
    let opened = OpenedSkill::open(root, name)?;

    let body = match body {
        Some(body) => body.to_string(),
        None => opened
            .existing
            .as_ref()
            .map(|(text, _)| skill_body_of(text).to_string())
            .unwrap_or_default(),
    };

    // Start from what the file said and change only what was asked for. Rebuilding from a fixed
    // list of fields loses every frontmatter key Meka does not model.
    let mut merged = match &opened.existing {
        Some((_, existing)) => existing.clone(),
        None => Skill {
            name: name.to_string(),
            source_dir: opened.dir.clone(),
            description: String::new(),
            license: None,
            compatibility: None,
            allowed_tools: None,
            priority,
            metadata: None,
            extra: yaml_serde::Mapping::new(),
            conformance: Conformance::default(),
            body_path: opened.skill_file.clone(),
            root: root.to_path_buf(),
        },
    };
    merged.description = description.to_string();
    merged.priority = priority;
    // Only when the skill does not already claim one, in either spelling: [`Skill::author`] rather
    // than `metadata` alone, because a hand-written file keeps its claim at the top level, and
    // reading only the nested spelling would let an agent rewriting that skill sign it.
    let claims_an_author = merged.author().is_some();
    if let Some(author) = author
        && !claims_an_author
        && let yaml_serde::Value::Mapping(map) = merged
            .metadata
            .get_or_insert_with(|| yaml_serde::Value::Mapping(yaml_serde::Mapping::new()))
    {
        map.insert(yaml_serde::Value::from(META_AUTHOR), author.into());
    }

    opened.commit(name, merged, &body)
}

/// Replace a skill's body only while it still reads `expected`, leaving the frontmatter as it is.
///
/// The compare-and-swap `skill_edit` needs: the edit is computed from a body read outside the
/// store lock, and a `meka skill add`, a `PUT /v1/skills/{name}` or an editor save that lands in
/// between would otherwise be overwritten with text computed against what it replaced. The
/// comparison is made under the lock, against the body [`load_skill_source`] returns now.
pub(crate) fn write_skill_body(
    root: &Path,
    name: &str,
    expected: &str,
    body: &str,
) -> Result<BodyWrite, String> {
    let opened = OpenedSkill::open(root, name)?;
    let Some((text, skill)) = &opened.existing else {
        return Ok(BodyWrite::Gone);
    };
    if skill_body_of(text) != expected {
        return Ok(BodyWrite::ChangedUnderneath);
    }
    let skill = skill.clone();
    Ok(BodyWrite::Saved(Box::new(
        opened.commit(name, skill, body)?,
    )))
}

/// What [`write_skill_body`] did.
#[derive(Debug)]
pub enum BodyWrite {
    Saved(Box<WrittenSkill>),
    /// The body is no longer the one the caller computed against.
    ChangedUnderneath,
    /// No skill at that name any more.
    Gone,
}

/// A skill opened for writing: the store lock, and what is at the name under it.
///
/// Every write door's checks, made once and acted on under one lock. The name is joined onto
/// `root` here, so [`validate_skill_name`] has to run before any of it; callers validate too, and
/// this is the backstop that makes the join safe regardless.
struct OpenedSkill {
    /// Held across everything below, and across processes: the collision and symlink checks read
    /// the store and the write acts on what they read, so two writers that both checked before
    /// either locked would both pass (`Foo/` beside `foo/`, or a link planted after the check),
    /// and the read-modify-write of `meka skill add` and a turn's `skill_write` would lose one
    /// edit.
    _store_lock: crate::fs::StoreLock,
    root: PathBuf,
    dir: PathBuf,
    skill_file: PathBuf,
    /// The file as it is and the skill it parses to; `None` when there is no file.
    existing: Option<(String, Skill)>,
}

impl OpenedSkill {
    /// Lock the store and read what is at `name`, refusing what no write may touch.
    ///
    /// Refuses outright when the file exists but does not parse. Such a file is in no index and no
    /// listing, so neither the caller nor the model can know what is about to be overwritten.
    fn open(root: &Path, name: &str) -> Result<Self, String> {
        validate_skill_name(name)?;
        let store_lock = lock(root)?;
        refuse_a_case_collision(root, name)?;

        let dir = root.join(name);
        // Whichever spelling is already there, so an edit changes the skill rather than creating a
        // second file beside it: a skill stored as `skill.md` would otherwise read as absent and be
        // clobbered.
        let skill_file = skill_file_in(&dir);
        // Both levels: a skill is a directory, so either the directory or the file inside it can be
        // the redirect. See [`crate::fs::reject_symlinked_path`], which warns with the path it
        // refused; what comes back here says which skill, for the reason the module header gives.
        crate::fs::reject_symlinked_path(&dir, "skill").map_err(|_| symlinked(name))?;
        crate::fs::reject_symlinked_path(&skill_file, "skill").map_err(|_| symlinked(name))?;

        // A read error is not "there is no file here": a `SKILL.md` in Latin-1 or at mode 000
        // would otherwise be replaced by a stub, because `body: None` then means "there was no
        // body".
        let text = match std::fs::read_to_string(&skill_file) {
            Ok(content) => Some(content),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                tracing::warn!(
                    "refusing to write skill '{name}': failed to read {path}: {error}",
                    path = skill_file.display()
                );
                return Err(format!(
                    "skill '{name}' exists but failed to read ({error}); refusing to overwrite \
                     contents Meka cannot see, so repair the file or remove the skill first"
                ));
            }
        };
        let existing = match text {
            Some(content) => {
                match parse_skill_definition(name, root, &dir, &skill_file, &content) {
                    Ok(skill) => Some((content, skill)),
                    Err(reason) => {
                        tracing::warn!(
                            "refusing to write skill '{name}': {path} is not a valid skill: \
                             {reason}",
                            path = skill_file.display()
                        );
                        return Err(not_a_valid_skill(name, &reason));
                    }
                }
            }
            None => None,
        };
        // Refused rather than worked around: the spec says `metadata` is a map, and a file where it
        // is not leaves Meka nowhere spec-legal to put `meka-priority` or `author`. Reading such a
        // skill still works; only rewriting it is refused.
        if let Some((_, existing)) = existing.as_ref()
            && existing
                .metadata
                .as_ref()
                .is_some_and(|value| !value.is_mapping())
        {
            tracing::warn!(
                "refusing to rewrite skill '{name}': {path} has a `metadata` that is not a map",
                path = skill_file.display()
            );
            return Err(format!(
                "skill '{name}' has a `metadata` that is not a map; make it the map of string to \
                 string the Agent Skills spec describes"
            ));
        }
        Ok(Self {
            _store_lock: store_lock,
            root: root.to_path_buf(),
            dir,
            skill_file,
            existing,
        })
    }

    /// Render `skill` over `body`, prove the result parses back, and write it in place of the
    /// file read under the lock.
    fn commit(self, name: &str, mut skill: Skill, body: &str) -> Result<WrittenSkill, String> {
        // The struct is about to be rendered and parsed back, and the parse-back is what every
        // caller reads. Leaving stale conformance on it would be a `Skill` that contradicts its
        // own file.
        skill.conformance = Conformance::default();
        let rendered = render_skill_file(&skill, body);

        // Parse the bytes about to be written, exactly as discovery will: a file the renderer got
        // wrong would otherwise report success and then be skipped by discovery forever, refused
        // by `open`'s own clobber guard, so the agent could not even repair it.
        let written =
            parse_skill_definition(name, &self.root, &self.dir, &self.skill_file, &rendered)
                .map_err(|error| {
                    format!("refusing to write a skill that would not parse back: {error}")
                })?;

        // Atomic, like every other store write: `fs::write` truncates in place, so an interrupted
        // write leaves a half-file that discovery rejects and the guard above then refuses to
        // overwrite.
        crate::fs::write_file_atomic(&self.skill_file, &rendered).map_err(|error| {
            tracing::warn!(
                "failed to write skill '{name}' to {path}: {error}",
                path = self.skill_file.display()
            );
            format!("failed to write skill '{name}': {error}")
        })?;
        Ok(WrittenSkill {
            skill: written,
            previous: self.existing.map(|(text, _)| text),
            text: rendered,
        })
    }
}
/// What [`write_skill`] wrote: the skill as its file parses back, with the file's text before and
/// after, which a host draws as the change.
#[derive(Debug, Clone)]
pub struct WrittenSkill {
    pub skill: Skill,
    /// The file as it was; `None` when the write created it.
    pub previous: Option<String>,
    /// The file as written.
    pub text: String,
}
/// What [`SkillCache::delete`] removed: the directory, the skill file inside it, and that file's
/// text as it was, which a host draws as the change. The text is `None` when the file could not be
/// read, since a skill Meka cannot read is still one it must be able to remove.
#[derive(Debug, Clone)]
pub struct DeletedSkill {
    pub dir: PathBuf,
    pub file: PathBuf,
    pub text: Option<String>,
}
/// [`remove_skill`], the removal [`SkillCache::delete`] makes, with its refusals as text, for the
/// tests of the rules the removal holds.
#[cfg(test)]
pub(crate) fn delete_skill(root: &Path, name: &str) -> Result<DeletedSkill, String> {
    remove_skill(root, name).map_err(|failure| match failure {
        Removal::NotFound => format!("skill '{name}' not found"),
        Removal::Refused(refusal) => refusal,
    })
}
/// Why [`remove_skill`] removed nothing: there is no skill at the name, or a refusal or a failure
/// in its own words.
enum Removal {
    NotFound,
    Refused(String),
}
impl From<String> for Removal {
    fn from(refusal: String) -> Self {
        Self::Refused(refusal)
    }
}
/// Delete one skill's whole directory, returning the path removed, or why nothing was: a name with
/// no skill, told apart from every other reason. The removal [`SkillCache::delete`] makes.
///
/// The directory, not just `SKILL.md`: a skill's bundled scripts and data files are part of it, and
/// leaving them behind would turn a delete into a broken half-skill that discovery keeps warning
/// about. Matches `meka skill remove`.
fn remove_skill(root: &Path, name: &str) -> Result<DeletedSkill, Removal> {
    // Lookup rules, not write rules. A name the spec refuses does not load, but it is still named
    // by the startup warning and by the skipped list, so the door that removes it must accept what
    // the user was just told to remove. See `validate_addressable_name`.
    validate_addressable_name(name)?;
    let dir = root.join(name);
    // Held across the check and the removal, as `write_skill` holds it across its checks and the
    // write: a link planted between the two by a sibling process would be checked under one
    // filesystem and removed under another.
    let _store_lock = lock(root)?;
    // `remove_dir_all` does not follow the link, so a symlinked entry would lose the link and keep
    // whatever it pointed at, which is not the deleted skill it would be reported as.
    crate::fs::reject_symlinked_path(&dir, "skill").map_err(|_| symlinked(name))?;
    if !dir.is_dir() {
        return Err(Removal::NotFound);
    }
    // Read ahead of the removal, under the same lock, so what is reported removed is what was
    // removed rather than what a sibling writer put there since. A link is removed as a link, so
    // the file it points at is not what goes away and is not read.
    let file = skill_file_in(&dir);
    let text = stored_text(&file);
    std::fs::remove_dir_all(&dir).map_err(|error| {
        tracing::warn!(
            "failed to remove skill '{name}' at {path}: {error}",
            path = dir.display()
        );
        Removal::Refused(format!("failed to remove skill '{name}': {error}"))
    })?;
    Ok(DeletedSkill { dir, file, text })
}
/// Render a complete `SKILL.md` in the shape the Agent Skills spec defines. Shared by
/// [`write_skill`] and [`render_template`] so the frontmatter key order has one owner.
///
/// Takes the whole [`Skill`] rather than a field list, which is what lets a rewrite preserve keys
/// Meka does not model: [`Skill::metadata`] and [`Skill::extra`] are both emitted back out.
///
/// The frontmatter is built as a YAML mapping and handed to the serializer rather than written line
/// by line: hand-rolled quoting gets a newline in a `license` or in a metadata key wrong, and each
/// produces a file that either loses content silently or can never be written again.
///
/// Every optional key is omitted when unset, `metadata` is omitted entirely when empty, and the
/// rank is omitted at its default, so a minimal skill renders as exactly the spec's minimal
/// example: `name` and `description` and nothing else.
pub(super) fn render_skill_file(skill: &Skill, body: &str) -> String {
    use yaml_serde::{Mapping, Value};

    let mut front = Mapping::new();
    front.insert("name".into(), skill.name.as_str().into());
    // Normalized, not merely quoted: the description is a one-line label everywhere it is rendered,
    // and `entry::normalize_description` is what guarantees that regardless of the file it came
    // from.
    front.insert(
        "description".into(),
        crate::entry::normalize_description(&skill.description).into(),
    );
    for (key, value) in [
        ("license", skill.license.as_deref()),
        ("compatibility", skill.compatibility.as_deref()),
        ("allowed-tools", skill.allowed_tools.as_deref()),
    ] {
        if let Some(value) = value {
            front.insert(key.into(), value.into());
        }
    }

    // The file's own `metadata`, with the rank put back. Re-inserted here rather than kept in the
    // map so `Skill::priority` is its single owner between parse and render, and appended rather
    // than sorted in so the rest of the map keeps the order its author wrote.
    //
    // Always a map or nothing: [`write_skill`] refuses a file whose `metadata` is anything else,
    // rather than growing a second arm here that writes the value back and quietly drops the rank.
    let mut metadata = match skill.metadata.clone() {
        Some(Value::Mapping(map)) => map,
        _ => Mapping::new(),
    };
    if skill.priority != crate::entry::DEFAULT_PRIORITY {
        metadata.insert(META_PRIORITY.into(), skill.priority.to_string().into());
    }
    if !metadata.is_empty() {
        front.insert("metadata".into(), Value::Mapping(metadata));
    }
    // Last, so a key the spec defines never sorts below one it does not, and so a file Meka wrote
    // reads top-down as the spec's own field order. Safe against clobbering the fields above:
    // `metadata` is a named field, so `flatten` cannot route one here.
    for (key, value) in &skill.extra {
        front.insert(key.clone(), value.clone());
    }

    let mut out = String::from("---\n");
    // A serializer failure here would mean a YAML value that cannot be represented as YAML, which
    // this map cannot hold. The empty string it degrades to is caught by `write_skill`'s
    // parse-back guard rather than reaching disk.
    out.push_str(&yaml_serde::to_string(&Value::Mapping(front)).unwrap_or_default());
    out.push_str("---\n\n");
    if body.trim().is_empty() {
        out.push_str(&format!("# {}\n", skill.name));
    } else {
        out.push_str(body.trim_start_matches('\n'));
        if !out.ends_with('\n') {
            out.push('\n');
        }
    }
    out
}
/// Render the default `SKILL.md` template for a new skill. Optional fields are emitted only when
/// set, so the resulting file stays as minimal as the user's input.
pub fn render_template(
    name: &str,
    description: &str,
    priority: u8,
    metadata: BTreeMap<String, String>,
) -> String {
    // `--metadata key=value` can only produce strings, so the conversion is total and one-way; the
    // richer [`Skill::metadata`] type exists for values that arrive from a file. Absent rather than
    // an empty map when nothing was given, so a minimal skill renders as the spec's minimal
    // example.
    let metadata = (!metadata.is_empty()).then(|| {
        yaml_serde::Value::Mapping(
            metadata
                .into_iter()
                .map(|(key, value)| (key.as_str().into(), value.as_str().into()))
                .collect(),
        )
    });
    let skill = Skill {
        name: name.to_string(),
        source_dir: PathBuf::new(),
        description: description.to_string(),
        license: None,
        compatibility: None,
        allowed_tools: None,
        priority,
        metadata,

        extra: yaml_serde::Mapping::new(),
        conformance: Conformance {
            declares_name: true,
            ..Default::default()
        },
        body_path: PathBuf::new(),
        root: PathBuf::new(),
    };
    render_skill_file(
        &skill,
        &format!(
            "# {name}\n\nSkill body. Reference files bundled in this skill's directory by relative \
             path\n(e.g. `scripts/helper.sh`); they resolve against the directory this file is \
             in.\n"
        ),
    )
}
/// A skill as a door hands it to [`SkillCache::write`].
#[derive(Debug, Clone)]
pub enum SkillWrite {
    /// Create the skill at `name`, or update it keeping what the call leaves out: an omitted
    /// description, priority or body is the stored one, and `author` is stamped only on a skill
    /// that claims none.
    Fields {
        name: String,
        description: Option<String>,
        priority: Option<u8>,
        body: Option<String>,
        author: Option<String>,
    },
    /// A whole `SKILL.md`, as a template rendered or a file copied, which `from` names for a
    /// refusal about what the file says. Refused when the name is taken, unless `replace`, which
    /// replaces the skill, bundled files included.
    File {
        name: String,
        text: String,
        from: Option<PathBuf>,
        replace: bool,
    },
}
impl SkillWrite {
    /// The skill the write is for.
    fn name(&self) -> &str {
        match self {
            Self::Fields { name, .. } | Self::File { name, .. } => name,
        }
    }
}
/// What [`SkillCache::write`] did.
#[derive(Debug, Clone)]
pub struct SavedSkill {
    pub written: WrittenSkill,
    /// The files of the directory a [`SkillWrite::File`] replaced that could not be removed, by
    /// name; empty for every other write.
    pub kept: Vec<String>,
}
impl SkillCache {
    /// Write one skill into Meka's own root, then make this cache read the store again: the one
    /// write of a skill's fields or file every door of the store converges on, the model's tools
    /// among them; a body edit is [`Self::write_body`].
    ///
    /// Asked in this order: the name, by the write rule, before anything else reads it or joins it
    /// onto the root; the priority; a name in a read-only root, whose refusal says where the skill
    /// lives, which a broken file there needs as much as a sound one; a file of Meka's own that
    /// does not parse; and last the description, since an omitted one is resolved from the stored
    /// skill, and a file that does not parse is in no index, where the answer would otherwise be
    /// that no skill exists.
    pub async fn write(&self, write: SkillWrite) -> crate::error::Result<SavedSkill> {
        use crate::error::MekaError;
        validate_skill_name(write.name()).map_err(MekaError::Usage)?;
        let root = self.writable_root()?;
        let installed = self.current().await;
        let saved = match write {
            SkillWrite::Fields {
                name,
                description,
                priority,
                body,
                author,
            } => {
                if priority.is_some_and(|priority| priority > crate::entry::MAX_PRIORITY) {
                    return Err(MekaError::Usage(format!(
                        "priority must be between {} and {}",
                        crate::entry::MIN_PRIORITY,
                        crate::entry::MAX_PRIORITY
                    )));
                }
                if let Some(refusal) = refuse_foreign_write(&installed, &name, &root) {
                    return Err(refusal.into());
                }
                if let Some(reason) = installed.skip_reason(&name) {
                    return Err(MekaError::Usage(not_a_valid_skill(&name, reason)));
                }
                let existing = installed.find(&name);
                // Omitted keeps the stored rank, which orders the index and decides what its cap
                // drops; the default is for a skill being created.
                let priority = priority.unwrap_or_else(|| {
                    existing.map_or(crate::entry::DEFAULT_PRIORITY, |skill| skill.priority)
                });
                let description = match description {
                    Some(description) => crate::entry::normalize_description(&description),
                    // Cut to what the write accepts, because it is carried rather than authored:
                    // a skill can load with a longer one, which the spec's ceiling only warns
                    // about on read.
                    None => match existing {
                        Some(skill) => skill
                            .description
                            .chars()
                            .take(MAX_DESCRIPTION_CHARS)
                            .collect(),
                        None => {
                            return Err(MekaError::Usage(format!(
                                "no skill named '{name}' exists, so a description is required to \
                                 create it"
                            )));
                        }
                    },
                };
                let written = blocking(move || {
                    write_skill(
                        &root,
                        &name,
                        &description,
                        priority,
                        author.as_deref(),
                        body.as_deref(),
                    )
                    .map_err(MekaError::Usage)
                })
                .await?;
                SavedSkill {
                    written,
                    kept: Vec::new(),
                }
            }
            SkillWrite::File {
                name,
                text,
                from,
                replace,
            } => {
                if let Some(refusal) = refuse_foreign_write(&installed, &name, &root) {
                    return Err(refusal.into());
                }
                blocking(move || write_whole(&root, &name, &text, from.as_deref(), replace)).await?
            }
        };
        self.invalidate().await;
        Ok(saved)
    }

    /// Replace one skill's body in Meka's own root while it still reads `expected`
    /// ([`write_skill_body`]), then make this cache read the store again, whatever the answer: a
    /// body that changed underneath is the store moving under the index too. `skill_edit`'s
    /// write, held to [`Self::write`]'s rules: the name by the write rule, a name in a read-only
    /// root, and a file of Meka's own that does not parse.
    pub async fn write_body(
        &self,
        name: &str,
        expected: String,
        body: String,
    ) -> crate::error::Result<BodyWrite> {
        use crate::error::MekaError;
        validate_skill_name(name).map_err(MekaError::Usage)?;
        let root = self.writable_root()?;
        let installed = self.current().await;
        if let Some(refusal) = refuse_foreign_write(&installed, name, &root) {
            return Err(refusal.into());
        }
        if let Some(reason) = installed.skip_reason(name) {
            return Err(MekaError::Usage(not_a_valid_skill(name, reason)));
        }
        let name = name.to_string();
        let written = blocking(move || {
            write_skill_body(&root, &name, &expected, &body).map_err(MekaError::Usage)
        })
        .await;
        self.invalidate().await;
        written
    }

    /// Delete one skill's whole directory from Meka's own root, then make this cache read the
    /// store again. A name in a read-only root is refused, and one with no skill is
    /// [`crate::error::MekaError::SkillNotFound`], answered by the check the removal makes under
    /// the store's lock.
    ///
    /// A skill whose `SKILL.md` does not parse is removed like any other: that is how a person gets
    /// rid of one. The model's tool refuses such a skill itself, ahead of this call.
    pub async fn delete(&self, name: &str) -> crate::error::Result<DeletedSkill> {
        use crate::error::MekaError;
        let root = self.writable_root()?;
        validate_addressable_name(name).map_err(MekaError::Usage)?;
        let installed = self.current().await;
        if let Some(refusal) = refuse_foreign_delete(&installed, name, &root) {
            return Err(refusal.into());
        }
        let name = name.to_string();
        let deleted = blocking(move || {
            remove_skill(&root, &name).map_err(|failure| match failure {
                Removal::NotFound => MekaError::SkillNotFound { name },
                Removal::Refused(refusal) => MekaError::Usage(refusal),
            })
        })
        .await?;
        self.invalidate().await;
        Ok(deleted)
    }

    /// The root a write lands in: none only when no config directory resolved.
    fn writable_root(&self) -> crate::error::Result<PathBuf> {
        self.root()
            .map(Path::to_path_buf)
            .ok_or_else(|| crate::error::MekaError::io("failed to determine the config directory"))
    }
}
/// Run a change of the store on the blocking pool: it takes a cross-process `flock` with no bound
/// and `fsync`s, either of which parks the thread it runs on, and on a runtime worker that is every
/// other task scheduled there waiting.
async fn blocking<T: Send + 'static>(
    change: impl FnOnce() -> crate::error::Result<T> + Send + 'static,
) -> crate::error::Result<T> {
    tokio::task::spawn_blocking(change).await.map_err(|error| {
        crate::error::MekaError::Internal(format!("failed to run a skill store change: {error}"))
    })?
}
/// [`SkillWrite::File`] under the store's lock, so what it checks is what it acts on: the name is
/// free (or `replace`), no other skill's directory differs from it only by case, neither level is a
/// symlink, and the text parses back as a skill that declares its name and keeps its description
/// within the spec's ceiling. A replacement then clears every other file of the directory.
///
/// The existing file is not parsed, only kept as the text a host draws the change from: replacing a
/// skill whose `SKILL.md` does not parse is how one is repaired.
fn write_whole(
    root: &Path,
    name: &str,
    text: &str,
    from: Option<&Path>,
    replace: bool,
) -> crate::error::Result<SavedSkill> {
    use crate::error::MekaError;
    let _store_lock = lock(root).map_err(MekaError::Usage)?;
    let dir = root.join(name);
    if dir.exists() && !replace {
        return Err(MekaError::SkillExists {
            name: name.to_string(),
            at: dir,
        });
    }
    refuse_a_case_collision(root, name).map_err(MekaError::Usage)?;
    // Written in the spec's spelling: a replacement clears a lowercase `skill.md` with the rest.
    let skill_file = dir.join("SKILL.md");
    crate::fs::reject_symlinked_path(&dir, "skill")
        .map_err(|_| MekaError::Usage(symlinked(name)))?;
    crate::fs::reject_symlinked_path(&skill_file, "skill")
        .map_err(|_| MekaError::Usage(symlinked(name)))?;
    let skill = parse_skill_definition(name, root, &dir, &skill_file, text).map_err(|error| {
        MekaError::Usage(format!(
            "refusing to write a skill that would not parse back: {error}"
        ))
    })?;
    // Measured raw, as the reference validator measures it.
    if skill.conformance.description_chars > MAX_DESCRIPTION_CHARS {
        return Err(MekaError::Usage(description_too_long(
            skill.conformance.description_chars,
        )));
    }
    // Every other write renders `name:` from the directory; a file copied whole may lack it.
    if !skill.conformance.declares_name {
        let file = from.map_or_else(
            || "the file".to_string(),
            |path| crate::entry::sanitize_stored_description(&path.display().to_string()),
        );
        return Err(MekaError::Usage(format!(
            "{file} declares no `name`, which the Agent Skills spec requires; add `name: {name}` \
             to its frontmatter"
        )));
    }
    let previous = stored_text(&skill_file_in(&dir));
    // The replacement lands first and the old bundled files are cleared after: a directory holding
    // a read-only subdirectory would otherwise lose its `SKILL.md` and then fail to clear,
    // leaving nothing.
    crate::fs::write_file_atomic(&skill_file, text).map_err(|error| {
        MekaError::io(format!(
            "failed to write {}: {}",
            skill_file.display(),
            error
        ))
    })?;
    let mut kept = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            if entry.file_name() == "SKILL.md" {
                continue;
            }
            let path = entry.path();
            // `remove_file` for a link, which `remove_dir_all` would take as the directory.
            let removed = match entry.file_type() {
                Ok(file_type) if file_type.is_dir() => std::fs::remove_dir_all(&path),
                _ => std::fs::remove_file(&path),
            };
            if let Err(error) = removed {
                tracing::warn!("failed to remove {path}: {error}", path = path.display());
                kept.push(entry.file_name().to_string_lossy().into_owned());
            }
        }
    }
    kept.sort();
    Ok(SavedSkill {
        written: WrittenSkill {
            skill,
            previous,
            text: text.to_string(),
        },
        kept,
    })
}
