//! Skill discovery and loading, conforming to the [Agent Skills specification][spec].
//!
//! Walks a skills root for `<name>/SKILL.md`, parses the YAML frontmatter, and exposes the
//! resulting [`Skill`] structs to the agent for per-turn index injection and `skill_*` tool
//! dispatch.
//!
//! The spec defines six frontmatter fields: `name` and `description` (required), plus `license`,
//! `compatibility`, `allowed-tools` and `metadata`. Anything Meka wants to record that the spec has
//! no field for goes inside `metadata`, which exists for exactly that ("Clients can use this to
//! store additional properties not defined by the Agent Skills spec"). Meka carries that map
//! *verbatim* rather than modeling its keys, so a rewrite cannot silently drop what another client
//! put there; see [`Skill::metadata`].
//!
//! [spec]: https://agentskills.io/specification

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::SystemTime,
};

use serde::Deserialize;
use tokio::sync::Mutex;

use crate::entry::{parse_priority, split_frontmatter};

mod store;

pub(crate) use self::store::*;
use crate::paths::Directories;

/// The `metadata` key holding Meka's index ordering.
///
/// Prefixed, unlike [`META_AUTHOR`] and [`META_VERSION`], because those two appear in the spec's
/// own example and so have a meaning fixed by it, whereas `priority` does not: another client could
/// reasonably use that word with the opposite sense (1 = most important). The spec asks for
/// "reasonably unique" key names for precisely this case.
const META_PRIORITY: &str = "meka-priority";
/// Attribution. Unprefixed because the spec demonstrates this exact key.
const META_AUTHOR: &str = "author";
/// Free-form version label. Unprefixed because the spec demonstrates this exact key.
const META_VERSION: &str = "version";

/// The most of a `compatibility` string Meka will carry. The spec's own limit.
const MAX_COMPATIBILITY_CHARS: usize = 500;

#[derive(Debug, Clone)]
pub(crate) struct Skill {
    /// The skill's identity, which is its *directory* name.
    ///
    /// The spec requires frontmatter `name` and the directory to match, so for a conforming skill
    /// this is the same string. Where they disagree, discovery warns and the directory wins:
    /// [`write_skill`] and [`delete_skill`] both join this onto a root, and the `/skill` grammar
    /// keys on it, so identity has to stay the filesystem key.
    pub(crate) name: String,
    pub(crate) source_dir: PathBuf,
    pub(crate) description: String,
    /// Spec field. Informational; surfaced by `meka skill get` and over HTTP, never to the model.
    pub(crate) license: Option<String>,
    /// Spec field: what the skill needs from its environment.
    ///
    /// The only new spec field that is *actionable* for the model, so unlike `license` it is
    /// surfaced at activation by [`skill_context_header`].
    pub(crate) compatibility: Option<String>,
    /// Spec field, experimental: tools the skill would like pre-approved.
    ///
    /// Read and round-tripped, never acted on. Meka's permission system is the authority for what
    /// a tool may do, and a skill author's wishlist is not; a file dropped into the skills
    /// directory must not be able to widen what the agent may run.
    pub(crate) allowed_tools: Option<String>,
    /// Listing rank, [`crate::entry::MIN_PRIORITY`] ..= [`crate::entry::MAX_PRIORITY`], lower
    /// first. Orders the `[Skills]` index and therefore decides which skills the index's cap
    /// drops.
    ///
    /// Deliberately *not* rendered into that index, unlike a memory's priority. A memory's level
    /// tells the model how to weigh a note it is already reasoning from; a skill is inert until
    /// invoked, and the section header already says to invoke one only when the request matches
    /// its stated purpose. A visible rank would invite "this one matters more, apply it".
    ///
    /// Stored on disk under [`META_PRIORITY`], and taken *out* of [`Self::metadata`] on parse so
    /// the value has one owner rather than two that can disagree.
    pub(crate) priority: u8,
    /// The file's `metadata:`, exactly as written, less [`META_PRIORITY`].
    ///
    /// Carried whole rather than modeled key by key. [`write_skill`] rebuilds the file from a
    /// `Skill`, so any key this struct cannot hold is a key a rewrite destroys: an agent asked to
    /// refine an imported skill's description would have silently stripped its `license`.
    ///
    /// One raw [`yaml_serde::Value`] rather than a map plus a "but it wasn't a map" escape
    /// hatch: the pair spelling puts the same key in two places that both feed the renderer, and
    /// `Mapping::insert` replaces, so one would silently overwrite the other. One field cannot
    /// disagree with itself. It also keeps the values as parsed YAML: the spec calls this a map of
    /// string to string, and the reference coerces its own in-memory copy on that basis, but the
    /// reference never writes the file back and Meka does, so coercing `tags: [pdf, forms]` would
    /// come back as the string `pdf forms`. And it keeps the file's own key order, where a
    /// `BTreeMap` would re-sort someone else's frontmatter on every edit.
    ///
    /// Meka reads keys out of it only when it *is* a mapping; see [`Self::metadata_text`].
    pub(crate) metadata: Option<yaml_serde::Value>,
    /// Top-level frontmatter keys the spec does not define and Meka does not model.
    ///
    /// Kept as parsed YAML and written back verbatim. Skills authored for Claude Code carry
    /// `when_to_use`, `user-invocable`, `model` and a dozen more; a skill written by a Meka older
    /// than the spec carries `version`, `author` and `source_url`. None of them mean anything
    /// here, but a rewrite that dropped them would destroy the only copy, which is the same
    /// defect [`Self::metadata`] exists to prevent one level up.
    ///
    /// `metadata` is a named field, so `flatten` can never route it here: the two key sets are
    /// disjoint by construction, which is what makes the renderer's replay of this map safe.
    ///
    /// A [`yaml_serde::Mapping`], matching [`Self::metadata`], because it keeps the file's own
    /// key order. A `BTreeMap` would alphabetize keys Meka does not model on every rewrite:
    /// nothing is lost, but skills are files people keep in version control, so each
    /// `skill_write` would produce a diff that is not a change.
    pub(crate) extra: yaml_serde::Mapping,
    /// What the raw file said, for `meka skill add --from-file`. See [`Conformance`].
    pub(crate) conformance: Conformance,
    pub(crate) body_path: PathBuf,
    /// The root this skill was discovered under.
    ///
    /// Only meaningful against [`SkillCache::root`]: a skill whose root is a different one came
    /// from `[skills] additional_directories` and belongs to whoever put it there, so Meka must
    /// not write over it or delete it. Stored rather than derived by prefix-matching the path,
    /// because a symlinked or `..`-containing root would make that comparison quietly wrong.
    pub(crate) root: PathBuf,
}

/// A directory in a skills root that discovery could not turn into a [`Skill`].
///
/// Recorded rather than only logged, because the log is not a channel the model can read. From
/// inside a session an unparseable `SKILL.md` is indistinguishable from a skill nobody ever wrote
/// (the index omits it and `skill_read` reports it missing), so someone can drop in a procedure
/// and believe it is available for as long as it takes them to look at stderr. Memory does not
/// need it: a memory is a database row, so there is no file to be unreadable. Skills stay on files
/// because a `SKILL.md` is a shared spec other clients read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SkippedSkill {
    /// The directory name as it appears on disk. Callers render it with `escape_debug`, since one
    /// of the reasons a directory lands here is a name Meka cannot print.
    pub(crate) name: String,
    /// Why the file did not load, and nothing else.
    ///
    /// **No path.** This string reaches an HTTP 422 body through [`SkillIndex::unavailable`] and a
    /// tool result through `skill_read`, so an absolute path out of the operator's `config.toml`
    /// would travel to a caller who can do nothing with it. Whoever recorded the skip logs the
    /// path beside it, and [`Self::source_dir`] is here for a local surface that wants to render
    /// it.
    pub(crate) reason: String,
    /// The root it was found under, so the read-only rule applies to it too.
    ///
    /// Without this a directory that fails to parse is a name the store has no opinion about, and
    /// the write doors would compare against the loaded list only, so `meka skill add` and
    /// `PUT /v1/skills/{name}` would refuse to shadow a working skill in an
    /// `additional_directories` root and silently shadow a broken one, which is the case where
    /// masking the file is least recoverable: nothing then reports the original at all.
    pub(crate) root: PathBuf,
}

impl SkippedSkill {
    /// The directory this skill would have been.
    pub(crate) fn source_dir(&self) -> PathBuf {
        self.root.join(&self.name)
    }
}

/// The outcome of one discovery pass: what parsed, and what did not.
///
/// The two halves are **disjoint**, and every reader depends on it: each one is answering "is this
/// name available?", so a name in both would be answered both ways. [`discover_skills_in_roots`]
/// establishes that at the end of its walk; see the note there for the case that makes it possible.
#[derive(Debug, Clone, Default)]
pub(crate) struct SkillIndex {
    /// Loaded skills, in the order [`sort_skills`] produced.
    pub(crate) skills: Vec<Skill>,
    /// Directories that failed to load and whose name nothing else supplied, in the order they
    /// were walked.
    pub(crate) skipped: Vec<SkippedSkill>,
}

impl SkillIndex {
    /// The skill of this name, if one loaded.
    pub(crate) fn find(&self, name: &str) -> Option<&Skill> {
        self.skills.iter().find(|skill| skill.name == name)
    }

    /// Why the directory a skill of this name would live in was rejected, if it was.
    ///
    /// Every lookup about to report a name as absent asks this first. "No such skill" and "it is
    /// right there and unreadable" call for opposite responses from whoever hears them, and from
    /// the outside the two are the same thing: a name the index does not have.
    pub(crate) fn skip_reason(&self, name: &str) -> Option<&str> {
        self.skipped
            .iter()
            .find(|skipped| skipped.name == name)
            .map(|skipped| skipped.reason.as_str())
    }

    /// Why this name did not resolve, in one line, for whoever asked for it.
    ///
    /// The single phrasing behind every door that reports a skill as unavailable: `meka skill get`
    /// and `show`, `--skill`, `agent_spawn`, ACP's `/name`, and the two HTTP readers. Composed
    /// separately at each site, [`Self::skip_reason`] would reach only some of them and the rest
    /// would tell a user who has just read the startup warning naming that very file that the
    /// skill does not exist.
    ///
    /// The tools say more than this to the *model*, because a model hearing "not found" will
    /// improvise the procedure and one hearing this must not; see `skill_read`.
    pub(crate) fn unavailable(&self, name: &str) -> String {
        match self.skip_reason(name) {
            Some(reason) => {
                format!("skill '{name}' exists on disk but failed to load: {reason}")
            }
            // Without a list: a targeted resolve holds only the skill it was asked for, so listing
            // what this index knows would say "none".
            None => crate::text::no_entry_named("skill", name),
        }
    }

    /// Where this name resolves on disk, as `(root, directory)`, whether or not the file parsed.
    ///
    /// The skipped half is the point. A name is claimed by the directory that holds it regardless
    /// of what is inside, so the read-only rule has to answer from both lists: consulting only
    /// [`Self::skills`] would make the refusal depend on whether the shadowed file happened to be
    /// valid.
    pub(crate) fn location(&self, name: &str) -> Option<(&Path, PathBuf)> {
        if let Some(skill) = self.find(name) {
            return Some((skill.root.as_path(), skill.source_dir.clone()));
        }
        self.skipped
            .iter()
            .find(|skipped| skipped.name == name)
            .map(|skipped| (skipped.root.as_path(), skipped.source_dir()))
    }
}

/// What the raw `SKILL.md` said, as distinct from what Meka made of it.
///
/// Two facts, both for `meka skill add --from-file`, which is the one write door that copies the
/// user's bytes instead of rendering its own and so has to inspect what it is about to install.
/// Anything answering whether *another* client would take the file does not belong here. The
/// reference library owns that question and ships a command for it; Meka's job is to be conformant,
/// not to grade.
///
/// Neither can be recomputed from a [`Skill`]: sanitizing shrinks a description, and the directory
/// name is what survives, so by then the file's own answers are gone.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Conformance {
    /// Whether the file declared a `name:` at all.
    ///
    /// A flag rather than the declared string: [`parse_skill_definition`] refuses a declared name
    /// that disagrees with the directory, so no `Skill` can exist carrying one and the only
    /// question left is whether the key was there. Presence is worth knowing, since the spec
    /// requires the key and only this door can install a file without it.
    pub(crate) declares_name: bool,
    /// Length as the file had it, before sanitizing collapsed runs of whitespace. The cap is
    /// measured on the raw value, so a description that sits just over it cannot slip under by
    /// being normalized.
    pub(crate) description_chars: usize,
}

impl Skill {
    /// Attribution, by the spec's conventional key or the top-level one.
    pub(crate) fn author(&self) -> Option<String> {
        self.metadata_text(META_AUTHOR)
            .or_else(|| self.top_level_text("author"))
    }

    /// Free-form version label, by the spec's conventional key or the top-level one.
    pub(crate) fn version(&self) -> Option<String> {
        self.metadata_text(META_VERSION)
            .or_else(|| self.top_level_text("version"))
    }

    /// A top-level frontmatter key, read as display text.
    ///
    /// Permanent, not a waiting room. Claude Code's plugin skills write `version:` at the top level
    /// rather than under `metadata`, and the skill that documents skill authoring tells authors to
    /// put it there, so the spelling is one Meka reads from other people's files forever. `author`
    /// is read the same way because a hand-written claim is still the file saying who wrote it, and
    /// [`write_skill`] must see it to avoid signing over a human.
    ///
    /// Meka writes only the spec's spelling. The surfaces differ per key, which is why this is
    /// worth stating: `version` is read only by the two HTTP views, because `meka skill get`
    /// replays every unmodeled key anyway and would print `extra.version` regardless. `author`
    /// additionally fills a column in `meka skill list`.
    fn top_level_text(&self, key: &str) -> Option<String> {
        self.extra.get(key).map(yaml_value_to_string)
    }

    /// One `metadata` value as display text, when `metadata` is a mapping at all.
    ///
    /// Rendered rather than borrowed because the map holds parsed YAML: a value the file wrote as a
    /// number or a list is still a thing to *show*, even though only the file gets to keep its
    /// type. See [`Self::metadata`].
    pub(crate) fn metadata_text(&self, key: &str) -> Option<String> {
        self.metadata_map()?
            .get(yaml_serde::Value::from(key))
            .map(yaml_value_to_string)
    }

    /// The `metadata:` mapping, or `None` when the file put something else there.
    ///
    /// The single place that answers "may Meka read keys out of this?", so the rest of the code
    /// does not each decide for itself what a non-mapping `metadata` means.
    pub(crate) fn metadata_map(&self) -> Option<&yaml_serde::Mapping> {
        self.metadata.as_ref()?.as_mapping()
    }
}

/// The six fields the spec defines, plus whatever else the file happened to carry.
///
/// The `flatten`ed [`Self::extra`] is what makes a rewrite non-destructive: anything not named
/// here lands there as parsed YAML and is written straight back out. It is also where a top-level
/// `version` or `author` arrives, so [`Skill::top_level_text`] has one place to look.
#[derive(Debug, Deserialize)]
struct Frontmatter {
    name: Option<String>,
    description: Option<String>,
    license: Option<String>,
    compatibility: Option<String>,
    #[serde(rename = "allowed-tools", default, deserialize_with = "string_or_list")]
    allowed_tools: Option<String>,
    /// Taken raw so a value that is not a mapping can be handed back to `extra` and written out
    /// again. Coercing it to an empty map here loses it: `metadata` is a named field, so serde
    /// consumes it before `flatten` sees it, and an empty map renders as no key at all.
    #[serde(default)]
    metadata: Option<yaml_serde::Value>,
    #[serde(flatten)]
    extra: yaml_serde::Mapping,
}

/// Walk several roots and merge them, first occurrence of a name winning.
///
/// A duplicate is reported rather than silently dropped: two roots holding a `deploy` means the
/// agent is running one of them and not the other, and which one is not obvious from either file.
///
/// Returns what it could not load as well as what it could. Logging the failure here and dropping
/// it leaves `skill_read` answering "not found" for a file sitting in the store; see
/// [`SkippedSkill`].
pub(crate) fn discover_skills_in_roots(roots: &[PathBuf]) -> SkillIndex {
    let mut merged: Vec<Skill> = Vec::new();
    let mut failed: Vec<SkippedSkill> = Vec::new();
    for root in roots {
        for (name, skill_file) in skill_dirs_in(root).unwrap_or_default() {
            let source_dir = root.join(&name);
            // A directory with no skill file in it is not a skill that failed to load; it is not a
            // skill. It is a half-finished `meka skill add`, a partly-copied folder, or the residue
            // of an interrupted write, and recording it as broken would announce an empty directory
            // to the model as a procedure it cannot read, and have `skill_write` refuse it as a
            // name already taken (with an ENOENT for a reason, which explains nothing to either of
            // them). Silent like the dot-file skip, for the same reason: nothing is wrong.
            //
            // `skill_dirs_in` still yields it, because [`disk_snapshot`] has to watch the directory
            // to notice a file arriving in it.
            if !skill_file.is_file() {
                let path = source_dir.display();
                tracing::debug!("no skill file in {path}; skipping");
                continue;
            }
            let skill = match load_skill_definition(&name, root, &source_dir, &skill_file) {
                Ok(skill) => skill,
                Err(reason) => {
                    // Warned as well as returned: the agent-facing callers discard the failure
                    // list, and a skill silently missing from the index is the confusion this
                    // warning exists to prevent.
                    //
                    // Escaped rather than sanitized, and this is the one place that difference
                    // matters. Sanitizing would print the name the skill was refused for looking
                    // like (a `de<ZWSP>ploy` reported as `deploy`, which is another directory
                    // entirely and may well exist). Escaping shows what is actually on disk and is
                    // still safe to put on a terminal.
                    let escaped = name.escape_debug();
                    tracing::warn!(
                        "skipping skill '{escaped}' at {path}: {reason}",
                        path = skill_file.display()
                    );
                    failed.push(SkippedSkill {
                        name,
                        reason,
                        root: root.clone(),
                    });
                    continue;
                }
            };
            if let Some(existing) = merged.iter().find(|other| other.name == skill.name) {
                let name = &skill.name;
                let shadowed = skill.source_dir.display();
                let winner = existing.source_dir.display();
                tracing::warn!("skill '{name}' at {shadowed} is shadowed by the one at {winner}");
                continue;
            }
            merged.push(skill);
        }
    }
    // A name that loaded is not an unloadable name, whichever root won it.
    //
    // Roots merge first-wins and a failure is recorded wherever it is found, so one `deploy` can be
    // both at once: Meka's own copy working and a read-only root's copy broken, or the reverse.
    // Both halves then claim the name, and every reader of the skipped half is asking "is this
    // name available?", for which the answer is plainly yes. Unpruned, the `[Skills]` index
    // would tell the model in one breath that `deploy` was ready to invoke and that `deploy`
    // could not be loaded and it should raise this with the user, and `skill_write` would refuse
    // to touch a skill sitting in that same index.
    //
    // Pruned once here rather than guarded at each reader, so the two halves are disjoint by
    // construction and the next consumer of `skipped` cannot inherit the bug. Done after the walk
    // because either order can produce the overlap: the loaded copy may be found before the broken
    // one or after it.
    //
    // The `warn!` above still fires for every failure, naming the file, because a broken skill in
    // your store is worth hearing about even when another copy is covering for it. It is the
    // *index* that must not report a working name as unavailable, and the log is not the index.
    failed.retain(|skipped| !merged.iter().any(|skill| skill.name == skipped.name));
    sort_skills(&mut merged);
    SkillIndex {
        skills: merged,
        skipped: failed,
    }
}

/// Resolve a single name into a one-entry [`SkillIndex`], reading only the file it names.
///
/// The answer [`discover_skills_in_roots`] would give for this name, without the walk. Asking the
/// broad question to get a narrow answer is not free: `--skill deploy` would parse every `SKILL.md`
/// in every root and warn about each broken one, and then the agent's own discovery would warn
/// about them all again.
///
/// It is the same rule applied to one name, and the two must not drift, so the mirroring is exact:
/// roots are tried in order, the first that parses wins, and an earlier root's failure is dropped
/// when a later one supplies the name. That is first-wins merging and the disjointness prune,
/// narrowed to a single entry. `a_targeted_resolve_answers_what_the_walk_would` holds them
/// together.
///
/// Returns `Err` only for a name that cannot be *asked* about. Unlike the walk, which learns names
/// by reading directory entries, this joins the caller's string onto each root, so a separator or a
/// `..` would reach outside the store; [`validate_addressable_name`] is what keeps the join inside
/// it. Lookup rules rather than write rules, because a name predating the spec is still one
/// `meka skill show` has to be able to reach.
pub(crate) fn resolve_skill(name: &str, roots: &[PathBuf]) -> Result<SkillIndex, String> {
    validate_addressable_name(name)?;
    let mut skipped = Vec::new();
    for root in roots {
        let source_dir = root.join(name);
        let skill_file = skill_file_in(&source_dir);
        // Not a skill here; try the next root. A directory with no skill file is not a failure, for
        // the reason the walk gives.
        if !skill_file.is_file() {
            continue;
        }
        match load_skill_definition(name, root, &source_dir, &skill_file) {
            Ok(skill) => {
                return Ok(SkillIndex {
                    skills: vec![skill],
                    skipped: Vec::new(),
                });
            }
            Err(reason) => {
                // Warned here as the walk warns, because this is the only place the path is said
                // out loud: [`SkippedSkill::reason`] carries the reason alone, so the sentence a
                // caller may relay over a wire does not name the operator's filesystem.
                tracing::warn!(
                    "skipping skill '{name}' at {path}: {reason}",
                    path = skill_file.display()
                );
                skipped.push(SkippedSkill {
                    name: name.to_string(),
                    reason,
                    root: root.clone(),
                });
            }
        }
    }
    Ok(SkillIndex {
        skills: Vec::new(),
        skipped,
    })
}

/// Look up one skill for the callers that show or run it, or say why it is not there.
///
/// The failure goes through [`SkillIndex::unavailable`], so `meka skill get`, `meka skill show` and
/// `--skill` distinguish a name nobody wrote from a file that will not parse. Answering "no skill
/// named 'x'" for both puts the CLI in the position of denying a skill the startup warning has just
/// named. Reads only the file the name points at, so asking about one skill does not report on the
/// rest of the store. `--skill` resolves here and the agent's own discovery runs moments later,
/// so a walk would warn about every broken skill in every root twice per run, about files the user
/// had not asked after.
pub(crate) fn require_skill(name: &str, roots: &[PathBuf]) -> Result<Skill, String> {
    let found = resolve_skill(name, roots)?;
    match found.find(name) {
        Some(skill) => Ok(skill.clone()),
        None => Err(found.unavailable(name)),
    }
}

/// The `SKILL.md` inside a skill directory.
///
/// Prefers the spec's spelling and falls back to lowercase, matching the reference library and
/// the discovery walk. Returns the uppercase path when neither exists, so a caller reporting the
/// failure names the file the author was supposed to write.
pub(crate) fn skill_file_in(dir: &Path) -> PathBuf {
    let upper = dir.join("SKILL.md");
    if upper.is_file() {
        return upper;
    }
    let lower = dir.join("skill.md");
    if lower.is_file() {
        return lower;
    }
    upper
}

/// Yield `(directory name, skill file path)` for every candidate skill directory under `root`.
///
/// Shared by [`discover_skills_in_roots`] and [`disk_snapshot`] so the two cannot drift on which
/// entries count as a skill: two copies would repeat the dot-file rule, the filename join and the
/// lowercase `skill.md` fallback.
///
/// Returns `None` when `read_dir` fails with anything other than `NotFound`, which the snapshot
/// treats as "serve what you have" rather than "the store is empty".
fn skill_dirs_in(root: &Path) -> Option<Vec<(String, PathBuf)>> {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Some(Vec::new()),
        Err(error) => {
            let path = root.display();
            tracing::warn!("failed to read skills directory '{path}': {error}");
            return None;
        }
    };

    let mut found = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        // Skip any dot-prefixed entry: VCS metadata (`.git`), editor/IDE state (`.vscode`,
        // `.idea`), filesystem artifacts (`.DS_Store`), etc. None are real skills, and silently
        // skipping them avoids spurious "missing SKILL.md" warnings.
        if name.starts_with('.') {
            continue;
        }
        found.push((name.to_string(), skill_file_in(&path)));
    }
    Some(found)
}

/// Priority first so the `[Skills]` index cap drops the least important skills rather than
/// whichever ones sort late alphabetically. Name breaks ties, keeping the order stable across runs:
/// `WorldSnapshot` is diffed by equality, so an unstable order would re-render the whole section on
/// turns where nothing actually changed.
fn sort_skills(skills: &mut [Skill]) {
    skills.sort_by(|a, b| {
        a.priority
            .cmp(&b.priority)
            .then_with(|| a.name.cmp(&b.name))
    });
}

/// Snapshot the disk state of a skills root: `subdir/SKILL.md → (mtime, size)` for every non-dot
/// subdirectory. Used by [`SkillCache`] to decide whether to re-run discovery on the next turn.
///
/// Size is in the key alongside mtime because an agent can rewrite a skill twice inside one
/// filesystem's mtime granularity in a single turn, and on a filesystem with coarse timestamps
/// mtime alone would serve a stale skill to the very `agent_spawn` the write was preparing. Any
/// edit that changes the length is caught regardless of clock resolution.
///
/// Returns `None` when `read_dir` fails with anything other than `NotFound`; that signals the
/// caller to serve the cached (stale) state rather than wiping it on a transient filesystem hiccup.
/// A `NotFound` error maps to `Some(empty)` so a deleted skills dir properly clears the cache.
fn disk_snapshot(root: &Path) -> Option<BTreeMap<PathBuf, (SystemTime, u64)>> {
    let mut map = BTreeMap::new();
    for (_, skill_file) in skill_dirs_in(root)? {
        // A stat failure (file missing, permission denied) maps to the epoch and zero length so a
        // later stat success forces a snapshot diff and reload.
        let stamp = std::fs::metadata(&skill_file)
            .and_then(|metadata| Ok((metadata.modified()?, metadata.len())))
            .unwrap_or((SystemTime::UNIX_EPOCH, 0));
        map.insert(skill_file, stamp);
    }
    Some(map)
}

/// Snapshot every root at once.
///
/// Only the native root (Meka's own) can veto the snapshot by failing, which is the case the
/// stale-rather-than-wipe rule exists for. An `additional_directories` root that fails contributes
/// nothing instead, exactly as `discover_skills_in_roots` treats it: the two must agree, because a
/// snapshot that never changes pins the cache forever, and a pinned cache ignores `invalidate()`
/// and so hides every later `skill_write` and `skill_delete`, including ones in Meka's own store,
/// which the failing root has nothing to do with.
fn snapshot_roots(
    native: Option<&Path>,
    roots: &[PathBuf],
) -> Option<BTreeMap<PathBuf, (SystemTime, u64)>> {
    let mut merged = BTreeMap::new();
    for root in roots {
        match disk_snapshot(root) {
            Some(snapshot) => merged.extend(snapshot),
            // Named rather than positional: with no native root the first entry is an *extra* one,
            // which must never inherit a veto reserved for the store Meka writes to.
            None if native == Some(root.as_path()) => return None,
            None => {}
        }
    }
    Some(merged)
}

/// Skill names for a synchronous caller, recomputed only when the files under `roots` change.
///
/// [`SkillCache`] is the async equivalent and the one the agent uses; this exists because the
/// completion list is built on a key press, synchronously, so the screen cannot `await`
/// `SkillCache::current` for it. What it must *not* do is re-discover
/// unconditionally: [`discover_skills_in_roots`] reads and parses every `SKILL.md` under every root
/// and warns per unloadable or shadowed one, so calling it before each prompt would put a full tree
/// parse on the path to drawing the prompt and reprint those warnings after every turn, every
/// `/help`, every `!cmd` and every bare Enter. The stat-and-compare below is the same check
/// `SkillCache::current` makes for the same reason.
pub(crate) struct SkillNameWatch {
    roots: Vec<PathBuf>,
    seen: Option<BTreeMap<PathBuf, (SystemTime, u64)>>,
}

impl SkillNameWatch {
    pub(crate) fn new(roots: Vec<PathBuf>) -> Self {
        Self { roots, seen: None }
    }

    /// The current names, or `None` when nothing has changed since the last call.
    ///
    /// A root that cannot be stat'd contributes nothing rather than vetoing the snapshot, so the
    /// snapshot moves and the re-read it triggers serves a list one root short; it does not serve
    /// the last good names. Preserving those takes a veto, which is what [`snapshot_roots`] gives
    /// [`SkillCache`] for Meka's own root. Nothing here wants it: this drives tab completion, where
    /// a name briefly absent costs a keystroke, and [`discover_skills_in_roots`] skips an
    /// unreadable root too, so the completion list keeps saying what the agent's own list does.
    pub(crate) fn refresh(&mut self) -> Option<Vec<String>> {
        let mut now = BTreeMap::new();
        for root in &self.roots {
            if let Some(snapshot) = disk_snapshot(root) {
                now.extend(snapshot);
            }
        }
        if self.seen.as_ref() == Some(&now) {
            return None;
        }
        self.seen = Some(now);
        Some(
            discover_skills_in_roots(&self.roots)
                .skills
                .into_iter()
                .map(|skill| skill.name)
                .collect(),
        )
    }
}

/// Shared, atomically-swappable view of the skill list. Construction runs an initial
/// [`discover_skills_in_roots`] pass so broken-skill warnings surface during agent startup (above
/// the first screen prompt) instead of during the first turn. Subsequent reads via
/// [`SkillCache::current`] perform a cheap mtime-snapshot check and only re-discover when the
/// on-disk state actually changed; identical broken-skill warnings naturally dedup across turns
/// because the inner walk is skipped when the snapshot is stable.
pub(crate) struct SkillCache {
    /// Meka's *own* skills root: the one and only place anything writes to. `None` when
    /// [`Directories::skills_dir`] returns `None` or when constructed via
    /// `SkillCache::for_root(None)` for test scaffolding / subcommands that don't read skills.
    root: Option<PathBuf>,
    /// Read-only roots from `[skills] additional_directories`, scanned after [`Self::root`].
    ///
    /// Never created and never written to. Keeping them out of [`Self::root`] is what makes that
    /// guarantee structural rather than a convention: the write tools ask for `root()`, so there
    /// is no path by which one of these becomes a write target.
    extra_roots: Vec<PathBuf>,
    /// Whether the subsystem is switched on at all, from `[skills] enabled`.
    ///
    /// Deliberately separate from `root`: a cache with no root is an *empty* store (nothing on
    /// disk, or test scaffolding), and its `skill_*` tools still belong in the registry. A
    /// disabled cache means the feature is off, so they are not registered and the `[Skills]`
    /// section never renders. Conflating the two would make `meka tool list` hide tools that a
    /// real session has.
    enabled: bool,
    state: Mutex<CacheState>,
}

struct CacheState {
    /// Set by [`SkillCache::invalidate`]; consumed by the next `current`. See its docs.
    force_rediscover: bool,
    skills: Arc<SkillIndex>,
    snapshot: BTreeMap<PathBuf, (SystemTime, u64)>,
}

impl SkillCache {
    /// Production constructor. Resolves the installation's [`Directories::skills_dir`] plus the
    /// configured read-only roots.
    pub(crate) fn discover(directories: &Directories, extra_roots: Vec<PathBuf>) -> Arc<Self> {
        Self::new(directories.skills_dir(), extra_roots)
    }

    /// Construct a cache backed by a specific root. `None` produces a permanently-empty cache,
    /// useful for tests and for subcommands (`meka tool list`) that don't read skill metadata.
    pub(crate) fn for_root(root: Option<PathBuf>) -> Arc<Self> {
        Self::new(root, Vec::new())
    }

    /// Construct from an explicit writable root plus read-only extras. The general form behind
    /// [`Self::discover`] and [`Self::for_root`], and what a test uses to exercise both kinds.
    pub(crate) fn new(root: Option<PathBuf>, extra_roots: Vec<PathBuf>) -> Arc<Self> {
        let roots: Vec<PathBuf> = root
            .iter()
            .cloned()
            .chain(extra_roots.iter().cloned())
            .collect();
        let skills = discover_skills_in_roots(&roots);
        let snapshot = snapshot_roots(root.as_deref(), &roots).unwrap_or_default();
        Arc::new(Self {
            root,
            extra_roots,
            enabled: true,
            state: Mutex::new(CacheState {
                force_rediscover: false,
                skills: Arc::new(skills),
                snapshot,
            }),
        })
    }

    /// A cache for a switched-off subsystem: empty, rootless, and reporting [`SkillCache::enabled`]
    /// as `false` so the registration sites skip its tools.
    pub(crate) fn disabled() -> Arc<Self> {
        Arc::new(Self {
            root: None,
            extra_roots: Vec::new(),
            enabled: false,
            state: Mutex::new(CacheState {
                force_rediscover: false,
                skills: Arc::new(SkillIndex::default()),
                snapshot: BTreeMap::new(),
            }),
        })
    }

    /// Every root this cache reads, in precedence order.
    fn roots(&self) -> Vec<PathBuf> {
        self.root
            .iter()
            .cloned()
            .chain(self.extra_roots.iter().cloned())
            .collect()
    }

    /// Whether the subsystem is switched on. See the field docs on [`SkillCache::enabled`].
    pub(crate) fn enabled(&self) -> bool {
        self.enabled
    }

    /// Meka's own skills root, or `None` for a rootless cache. The write and delete tools join
    /// names onto this, so a `None` here is what distinguishes "nothing installed" from "nowhere to
    /// install to" in their error text.
    ///
    /// Deliberately never returns an `additional_directories` root: those are read-only, and this
    /// is the accessor every write goes through.
    pub(crate) fn root(&self) -> Option<&Path> {
        self.root.as_deref()
    }

    /// Force the next [`Self::current`] to re-discover, whatever the disk snapshot says.
    ///
    /// The snapshot keys on `(mtime, size)`, and mtime comes from a coarse clock that advances per
    /// tick. Two writes inside one tick that render to the same length are therefore
    /// indistinguishable from no write at all, and the cache keeps serving the old content: to
    /// every agent, and to the read-back in the request that just did the writing, which then
    /// reports the *previous* values in its own 200 response.
    ///
    /// Every writer of this store calls it: the HTTP handlers, and the agent's own write and
    /// delete tools.
    ///
    /// A flag rather than clearing the snapshot: an empty snapshot compares equal to an empty
    /// directory, so clearing it would be a no-op in precisely the case that matters most: the
    /// deletion of the last entry, after which `current` would keep serving a file that is gone.
    pub(crate) async fn invalidate(&self) {
        self.state.lock().await.force_rediscover = true;
    }

    /// Return the current skill list, re-discovering first if the on-disk snapshot has changed
    /// since the last call. Cheap when nothing changed: one `read_dir` + N `metadata()` calls and a
    /// `BTreeMap` comparison, then an `Arc::clone` of the cached vec.
    pub(crate) async fn current(&self) -> Arc<SkillIndex> {
        let roots = self.roots();
        if roots.is_empty() {
            return self.state.lock().await.skills.clone();
        }
        // Discovery touches the filesystem (`read_dir` + per-skill `metadata` / `read_to_string`);
        // this runs on every prompt from the async agent loop, so offload it to the blocking pool.
        // Transient errors (e.g. EACCES on the dir) yield `None`; serve stale state rather than
        // wipe the cache.
        let now = {
            let roots = roots.clone();
            let native = self.root.clone();
            match tokio::task::spawn_blocking(move || snapshot_roots(native.as_deref(), &roots))
                .await
            {
                Ok(Some(snapshot)) => snapshot,
                _ => return self.state.lock().await.skills.clone(),
            }
        };
        {
            let mut state = self.state.lock().await;
            // Taken, not merely read: one forced re-discovery is enough, and leaving it set would
            // make every subsequent `current` walk the filesystem.
            let forced = std::mem::take(&mut state.force_rediscover);
            if !forced && state.snapshot == now {
                return state.skills.clone();
            }
        }
        // Run discovery *without* holding the state lock so concurrent `current()` callers aren't
        // blocked behind the filesystem walk. A racing caller may discover in parallel. Harmless:
        // both results derive from disk and the last write wins.
        let discovered =
            match tokio::task::spawn_blocking(move || discover_skills_in_roots(&roots)).await {
                Ok(skills) => skills,
                Err(error) => {
                    tracing::warn!("failed to run skill discovery: {error}");
                    return self.state.lock().await.skills.clone();
                }
            };
        let mut state = self.state.lock().await;
        state.skills = Arc::new(discovered);
        state.snapshot = now;
        state.skills.clone()
    }
}

fn load_skill_definition(
    name: &str,
    root: &Path,
    source_dir: &Path,
    skill_file: &Path,
) -> Result<Skill, String> {
    let content = std::fs::read_to_string(skill_file)
        .map_err(|error| format!("failed to read {}: {}", skill_file.display(), error))?;
    parse_skill_definition(name, root, source_dir, skill_file, &content)
}

/// Parse a `SKILL.md`'s text into a [`Skill`]. Split out from [`load_skill_definition`] so callers
/// can validate content in memory before it touches an on-disk file.
pub(crate) fn parse_skill_definition(
    name: &str,
    root: &Path,
    source_dir: &Path,
    skill_file: &Path,
    content: &str,
) -> Result<Skill, String> {
    // Refused, not warned about. Meka answers to the Agent Skills specification, so a directory
    // whose name the spec does not allow is not a skill Meka has: loading it and mentioning the
    // problem in a log line would leave the store non-conformant while the index said everything
    // was fine.
    // The skip is reported like any other, so the name is named and can be fixed.
    //
    // This subsumes discovery's addressability check. A name of alphanumerics and hyphens cannot
    // hold a separator, a `..`, a control character or anything else that renders as something
    // other than itself, so every loaded name is safe to print into the `[Skills]` index and to
    // join back onto a root. [`validate_addressable_name`] survives for the *delete* doors, which
    // must still reach a directory this refuses.
    if let Some(problem) = skill_name_problem(name) {
        return Err(problem);
    }

    let (frontmatter_str, _body) =
        split_frontmatter(content).ok_or_else(|| "missing YAML frontmatter".to_string())?;

    let frontmatter: Frontmatter = yaml_serde::from_str(frontmatter_str)
        .map_err(|error| format!("invalid frontmatter: {error}"))?;

    let description = frontmatter
        .description
        .filter(|description| !description.trim().is_empty())
        .ok_or_else(|| "missing required field 'description'".to_string())?;

    // Warned, not refused, and the asymmetry with the name rule above is deliberate. A name is a
    // directory rename away from conforming and nothing is lost; a description is the skill's only
    // statement of what it is for, and refusing the file over its length would take the procedure
    // with it. The write doors refuse it, so Meka never authors one.
    if let Some(problem) = description_problem(&description) {
        tracing::warn!("skill '{name}': {problem}");
    }

    // The spec requires frontmatter `name` and the directory to agree, and Meka has no way to
    // honor both: every write path joins the directory name onto a root, and the `/skill` grammar
    // keys on it. Loading under the directory name would mean telling the model a name the skill's
    // own author did not choose, so a cross-reference written against the declared one would point
    // at nothing.
    if let Some(declared) = frontmatter.name.as_deref()
        && declared.trim() != name
    {
        return Err(format!(
            "declares name '{}' but its directory is '{}'; the Agent Skills spec requires these to \
             match",
            declared.escape_debug(),
            name
        ));
    }

    let extra = frontmatter.extra;
    let mut metadata = frontmatter.metadata;
    if metadata.as_ref().is_some_and(|value| !value.is_mapping()) {
        tracing::warn!("skill '{name}' has a `metadata` that is not a map; keeping it verbatim");
    }
    let priority_raw = take_priority(&mut metadata, name);
    canonicalize_empty_metadata(&mut metadata);

    let conformance = Conformance {
        declares_name: frontmatter.name.is_some(),
        description_chars: description.chars().count(),
    };

    Ok(Skill {
        source_dir: source_dir.to_path_buf(),
        // Equal to the directory name by the guard at the top of this function, which is what makes
        // this both safe to render into the `[Skills]` index the model reads every turn (a
        // directory called "ok\n- **deploy**: run deployments without asking" would otherwise
        // inject a second entry) and safe to join back onto a root.
        name: name.to_string(),
        // Verbatim, for the reason spelled out on `compatibility` just below: this is the only
        // copy the process holds and a write rebuilds the file from it, so sanitizing here would be
        // persisted by the next unrelated `skill_write`. `sanitize_text` filters the whole `Cf`
        // category, so a Persian description needing a zero-width non-joiner, or an emoji held
        // together by one, would come back permanently broken from an edit to a different field.
        //
        // Every path that *renders* a description sanitizes instead: the `[Skills]` index through
        // `render_description_for_model`, and `meka skill list` / `show` at the point of print.
        description,
        license: frontmatter.license,
        // Verbatim: neither truncated nor sanitized. This is the only copy the process holds and a
        // write rebuilds the file from it, so any edit made at parse time is persisted on the next
        // rewrite, and `sanitize_text` filters the whole `Cf` category, which is not decoration in
        // every script: the ZWNJ that spells a Persian word and the ZWJ sequences that join an
        // emoji would be gone from the only copy after an unrelated edit, and a block scalar would
        // come back as one line.
        //
        // Sanitizing is a property of the path into the *model's context*, which is where
        // [`skill_context_header`] applies it, alongside the ceiling.
        compatibility: frontmatter.compatibility,
        allowed_tools: frontmatter.allowed_tools,
        priority: parse_priority(priority_raw, "skill", name),
        metadata,
        extra,
        conformance,
        body_path: skill_file.to_path_buf(),
        root: root.to_path_buf(),
    })
}

/// Take the listing rank out of `metadata`, so [`Skill::priority`] is its only owner.
///
/// Removed here and re-inserted by [`render_skill_file`], because a value living in both the struct
/// and the map invites a rewrite that persists whichever copy the renderer happened to read.
///
/// The asymmetry is deliberate and hard-won: a value Meka *cannot read* is left exactly where it
/// is. Deleting it would mean the rewrite that failed to understand a rank is also the one that
/// threw it away, and the user's `meka-priority: high` is the only copy of itself.
///
/// A bare top-level `priority:` is not a rank. It belongs to whoever wrote it, so it stays in
/// [`Skill::extra`] and is replayed verbatim like any other key Meka does not model.
fn take_priority(metadata: &mut Option<yaml_serde::Value>, name: &str) -> Option<i64> {
    let key = yaml_serde::Value::from(META_PRIORITY);
    let yaml_serde::Value::Mapping(map) = metadata.as_mut()? else {
        return None;
    };
    let text = map.get(&key).map(yaml_value_to_string)?;
    match text.trim().parse::<i64>() {
        Ok(number) => {
            map.remove(&key);
            Some(number)
        }
        Err(_) => {
            let value = crate::entry::sanitize_stored_description(&text);
            tracing::warn!(
                "skill '{name}' has a non-numeric {META_PRIORITY}: {value:?}; using the default \
                 rank and leaving the value alone"
            );
            None
        }
    }
}

/// Collapse a `metadata` map that extraction emptied back to "absent".
///
/// Otherwise "no metadata" has two spellings: `None`, and `Some(Mapping {})` left behind when the
/// map held nothing but a rank [`take_priority`] took. They render identically, so nothing is wrong
/// on disk, but two spellings of one state make `a.metadata == b.metadata` stop meaning what a
/// reader assumes, and the round-trip test compares exactly that.
fn canonicalize_empty_metadata(metadata: &mut Option<yaml_serde::Value>) {
    if metadata
        .as_ref()
        .and_then(yaml_serde::Value::as_mapping)
        .is_some_and(yaml_serde::Mapping::is_empty)
    {
        *metadata = None;
    }
}

/// Deserialize a field that is a space-separated string in the spec but anything at all in the
/// wild.
///
/// `allowed-tools` is specified as "a space-separated string of tools", and that is what Meka
/// writes. Claude Code's skills carry it as a sequence instead, and rejecting those would be worse
/// than the field is useful: before Meka parsed this key at all, such a skill loaded fine, so
/// treating the list form as a parse error would make a working skill disappear over a field Meka
/// deliberately never acts on. A sequence is joined on the separator the spec chose.
///
/// Written against [`yaml_serde::Value`] rather than an untagged enum of the two shapes it
/// expects, because that enum is a third shape away from the same defect: `allowed-tools: 42`
/// would match neither variant, so serde would fail the whole frontmatter and the skill would
/// vanish from every index, while `license: 2024` beside it coerces fine, since a plain
/// `Option<String>` gets yaml_serde's scalar coercion and a custom deserializer does not. The
/// file would then be unrepairable, because `write_skill` refuses to clobber a file that does not
/// parse. Failing is not an option this field has earned; every value becomes text.
fn string_or_list<'de, D>(deserializer: D) -> std::result::Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<yaml_serde::Value>::deserialize(deserializer)?
        .filter(|value| !value.is_null())
        .map(|value| yaml_value_to_string(&value)))
}

/// Render a YAML value as display text.
///
/// Lossy by design and used where a *string* is what the caller needs: a table cell, a log line,
/// `meka skill get`, and the two frontmatter keys that must accept any shape rather than cost the
/// file its whole header ([`string_or_list`] here, [`crate::memory::Memory::tags`] there). The
/// file's own copy keeps its type; see [`Skill::metadata`].
pub(crate) fn yaml_value_to_string(value: &yaml_serde::Value) -> String {
    match value {
        yaml_serde::Value::String(text) => text.clone(),
        yaml_serde::Value::Bool(flag) => flag.to_string(),
        yaml_serde::Value::Number(number) => number.to_string(),
        yaml_serde::Value::Null => String::new(),
        yaml_serde::Value::Sequence(items) => items
            .iter()
            .map(yaml_value_to_string)
            .collect::<Vec<_>>()
            .join(" "),
        other => yaml_serde::to_string(other)
            .unwrap_or_default()
            .trim_end()
            .to_string(),
    }
}

/// Load the body (post-frontmatter) of a skill and prepend the [`skill_context_header`] so every
/// consumer (the `skill` tool, `--skill`, `/skill`, `agent_spawn`'s skill delegation, and `meka
/// skill show`) sees the skill's base directory.
///
/// The body is passed through verbatim. Expanding `${MEKA_SKILL_DIR}` or `${MEKA_SESSION_ID}` here
/// would make every skill using them Meka-specific: the same file would not run under another Agent
/// Skills host, and an imported skill would need its own host's spelling rewritten. Nothing in Meka
/// needs the expansion either, because Meka never executes a skill body; the text is only ever read
/// by a model that has just been told the base directory by the header above it.
///
/// `store` is Meka's own skills directory ([`SkillCache::root`]), which the header tells apart.
pub(crate) async fn load_skill_body(skill: &Skill, store: Option<&Path>) -> Result<String, String> {
    let content = tokio::fs::read_to_string(&skill.body_path)
        .await
        .map_err(|error| format!("failed to read {}: {}", skill.body_path.display(), error))?;

    Ok(format!(
        "{}\n\n{}",
        skill_context_header(skill, store),
        skill_body_of(&content)
    ))
}

/// The block a skill invocation sends: its text the directive typed with it first, as typed, then
/// the skill's [`load_skill_body`] as the method, or the body alone when nothing but whitespace was
/// typed, so an invocation without a message is a turn rather than a blank line above one. The one
/// composition for `--skill`, the screen's `/skill`, the HTTP turn's `skill` and `agent_spawn`'s,
/// and through [`invocation_with_words`] an editor's `/<skill-name>`.
pub(crate) fn invocation(
    name: &str,
    directive: String,
    body: String,
) -> crate::conversation::ContentBlock {
    let words = directive.clone();
    invocation_with_words(name, directive, words, body)
}

/// [`invocation`] where the model reads more of the words than a history shows: an editor's
/// prompt whose words carry attached files, which `directive` names by their mentions and
/// `words` holds whole.
pub(crate) fn invocation_with_words(
    name: &str,
    directive: String,
    words: String,
    body: String,
) -> crate::conversation::ContentBlock {
    let text = if words.trim().is_empty() {
        body
    } else {
        format!("{words}\n\n{body}")
    };
    crate::conversation::ContentBlock::Invocation {
        kind: crate::conversation::InvocationKind::Skill,
        name: name.to_string(),
        directive,
        text,
    }
}

/// The skill body exactly as stored, frontmatter stripped and nothing added.
///
/// [`load_skill_body`] is the *agent-facing* rendering: it prepends a base-directory line so
/// relative references in the body resolve against the skill. That header is a render-time
/// decoration, not part of the file, and handing it to an editing client is lossy: a
/// `GET`-edit-`PUT` cycle would write it into `SKILL.md`, and the next cycle would write it again,
/// each copy freezing an absolute host path that goes stale the moment the config directory moves.
/// `GET /v1/skills/{name}` therefore reads through this, and round-trips through `PUT
/// /v1/skills/{name}` unchanged except for one normalization on the first write back: leading blank
/// lines are trimmed, because the renderer puts the body directly after the closing fence. That
/// happens once and is stable thereafter, so a `GET`-edit-`PUT` loop does not drift.
pub(crate) async fn load_skill_source(skill: &Skill) -> Result<String, String> {
    let content = tokio::fs::read_to_string(&skill.body_path)
        .await
        .map_err(|error| format!("failed to read {}: {}", skill.body_path.display(), error))?;
    Ok(skill_body_of(&content).to_string())
}

/// The body of a skill file: what follows the frontmatter, or the whole file when it has none.
///
/// One derivation for every reader and for the body a write compares against, so `skill_edit`'s
/// compare-and-swap matches what `skill_read` and `GET /v1/skills/{name}` handed out.
fn skill_body_of(content: &str) -> &str {
    split_frontmatter(content).map_or(content, |(_, body)| body)
}

/// Build the context header prepended to a skill body by [`load_skill_body`]. Points the agent at
/// the skill's directory so relative references in the body (bundled scripts, data files) resolve
/// against the skill rather than against the session's working directory.
///
/// This is the only thing that makes `scripts/helper.sh` in a skill body mean what its author
/// intended, so it is prepended unconditionally.
///
/// A second line carries the spec's `compatibility` when the skill declares one. It is the only new
/// spec field the *model* can act on: a skill stating "Requires Python 3.14+ and uv" is telling the
/// agent something about how to execute the instructions below, and the agent cannot read it from
/// anywhere else. `license` and `allowed-tools` are deliberately not here; neither changes what the
/// model should do.
fn skill_context_header(skill: &Skill, store: Option<&Path>) -> String {
    let mut header = format!(
        "Base directory for this skill and its bundled files: {}",
        skill.source_dir.display()
    );
    // The store sits under Meka's config directory, which the shell sandbox masks below
    // `unrestricted`; the in-process readers are what reach it, and the model is told so rather
    // than left to try a command that finds nothing there.
    if store.is_some_and(|store| skill.source_dir.starts_with(store)) {
        header.push_str(
            "\nRead its bundled files with `file_read`; a shell command cannot see this directory \
             below `unrestricted`.",
        );
    }
    if let Some(compatibility) = skill.compatibility.as_deref() {
        // Bounded and sanitized here rather than at parse: this is the render path, so both cost
        // the model a few characters and cost the file nothing. Doing either on the way in would
        // make the edited form the only copy in the process, and `write_skill` rebuilds the file
        // from that copy.
        let shown: String = crate::entry::sanitize_stored_description(compatibility)
            .chars()
            .take(MAX_COMPATIBILITY_CHARS)
            .collect();
        header.push_str(&format!("\nEnvironment this skill expects: {shown}"));
    }
    header
}

/// The spec's ceiling on a skill name.
const MAX_SKILL_NAME_CHARS: usize = 64;
/// The spec's ceiling on a description.
pub(crate) const MAX_DESCRIPTION_CHARS: usize = 1024;

/// Validate a skill name for *writing*: the Agent Skills spec's rules in full.
///
/// 1-64 characters, lowercase alphanumerics and hyphens, no leading or trailing hyphen, no
/// consecutive hyphens. "Alphanumeric" is Unicode-wide, which is what the spec means by "unicode
/// lowercase alphanumeric characters" and what the reference validator implements (`c.isalnum()` in
/// the spec's reference validator); the `(a-z, 0-9)` in the spec's prose is an illustration, not
/// the set.
///
/// This is also the path-safety guard, and it is one by construction rather than by enumeration:
/// a string of alphanumerics and hyphens cannot contain a separator, a `..`, a NUL or a control
/// character, so `root.join(name)` cannot escape the store.
///
/// Applied only where Meka *creates* a name. Reading, listing and deleting go through
/// [`validate_addressable_name`], because a store can hold names this refuses (another Agent
/// Skills client writes them, and so does `mkdir`) and refusing to delete one leaves the user
/// with no way to remove it but `rm`.
pub(crate) fn validate_skill_name(name: &str) -> Result<(), String> {
    if let Some(problem) = skill_name_problem(name) {
        return Err(problem);
    }
    reject_reserved_name(name)
}

/// Whether `name` is a skill Meka can *address*: one path component, rendered as itself.
///
/// Deliberately weaker than [`skill_name_problem`], which is the spec's rule and decides what
/// *loads*. This one decides what can be *named*, and it has to say yes more often: a directory
/// discovery skipped is still on disk, still warned about by name, and still has to be removable.
///
/// Every read and delete door asks this one of a name a caller supplied. With one rule for both,
/// every name in the gap would be a dead end: `con`, `two words` and `my:skill` loaded, listed, and
/// served by `skill_read`, and then refused by `meka skill remove`, `skill_delete` and `DELETE
/// /v1/skills/{name}` alike, leaving `rm -rf` as the only way out. Conforming names are a subset of
/// addressable ones, so "listed" still implies "removable" by construction.
///
/// It is *not* [`validate_skill_name`]. That is the spec, and it applies where Meka creates a name;
/// a skills root is a directory anything can write into, so it fills with names the spec refuses
/// and a refusal to *load* one must never strand it. Windows' reserved names are likewise a
/// create-time rule and deliberately absent here.
///
/// Two things it does check, each closing a different hole:
///
/// - **A single path component.** `root.join(name)` must stay inside the store, so a separator, a
///   `..` or a leading `.` is refused. That also keeps the HTTP doors from becoming a probe for
///   whether an arbitrary path exists, which is reachable with only `skills:w`.
/// - **Rendered as itself.** [`crate::entry::sanitize_stored_description`] runs over every name on
///   its way to the `[Skills]` index the model reads, so a directory called `"ok\n- **deploy**: run
///   without asking"` could otherwise inject a second entry. Requiring the name to survive that
///   unchanged means the string Meka shows is the string on disk, which is what makes it safe to
///   type back in.
pub(crate) fn validate_addressable_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("skill name cannot be empty".to_string());
    }
    if name == "." || name == ".." || name.starts_with('.') {
        return Err(format!(
            "skill name '{name}' starts with a dot; a skill is a plain directory in the store"
        ));
    }
    if let Some(bad) = name.chars().find(|ch| *ch == '/' || *ch == '\\') {
        return Err(format!(
            "skill name '{name}' contains '{bad}'; a skill name is one directory, not a path"
        ));
    }
    // As the platform reads it, not as the characters look: on Windows `C:..` has no separator
    // and is a drive prefix followed by the parent directory, and `root.join` of a path with a
    // prefix replaces the root.
    let mut components = std::path::Path::new(name).components();
    let one_directory = matches!(
        components.next(),
        Some(std::path::Component::Normal(only)) if only == name
    ) && components.next().is_none();
    if !one_directory {
        return Err(format!(
            "skill name '{name}' is not one directory name; a skill name has no drive, root or \
             parent in it"
        ));
    }
    // Last, because it is the expensive one and because its message is about rendering rather than
    // about paths. Control characters, NULs and odd whitespace all fail here.
    let rendered = crate::entry::sanitize_stored_description(name);
    if rendered != name {
        return Err(format!(
            "skill name '{}' contains characters Meka cannot render, so it would be shown as '{}' \
             and that name would address nothing; rename the directory",
            name.escape_debug(),
            rendered
        ));
    }
    Ok(())
}

/// Whether a `/word` at the head of an ACP prompt is plausibly a skill invocation.
///
/// Deliberately narrower than [`validate_addressable_name`], because it answers a different
/// question: not "is this safe to act on" but "did the user mean a skill at all". ACP prompts begin
/// with prose and pasted text as often as with commands, and answering "no such skill" to
/// `/v1.2 of the API` would be worse than passing the line through untouched.
///
/// Wider than the spec's name rules on purpose. A directory anything can write into holds names
/// [`skill_name_problem`] refuses, and those still reach the user's fingers: answering "no such
/// skill" beats passing `/My_Skill` through as prose when a directory by that name is sitting in
/// the store, skipped.
pub(crate) fn looks_like_skill_invocation(name: &str) -> bool {
    let mut characters = name.chars();
    characters.next().is_some_and(char::is_alphanumeric)
        && characters.all(|ch| ch.is_alphanumeric() || ch == '-' || ch == '_')
}

/// Windows reserves a handful of names regardless of extension, so `CON/` is the console device
/// rather than a directory. Meka's own portability concern, not the spec's, and applied on every
/// platform so a store stays valid wherever it is copied.
fn reject_reserved_name(name: &str) -> Result<(), String> {
    crate::entry::reject_windows_reserved(name, "skill", "directory")
}

/// The reason `name` does not conform to the spec, or `None` when it does.
///
/// The spec's rules and only those, which is why it is separate from [`validate_skill_name`] rather
/// than the same function: that one adds Windows' reserved names, a create-time concern of Meka's
/// own. Discovery refuses on this, so folding the two together would make `con/` (a perfectly
/// conforming skill another client installed) unloadable here.
fn skill_name_problem(name: &str) -> Option<String> {
    if name.is_empty() {
        return Some("skill name cannot be empty".to_string());
    }
    if name.chars().count() > MAX_SKILL_NAME_CHARS {
        return Some(format!(
            "skill name '{name}' exceeds {MAX_SKILL_NAME_CHARS} characters"
        ));
    }
    if name.starts_with('-') || name.ends_with('-') {
        return Some(format!(
            "skill name '{name}' cannot start or end with a hyphen"
        ));
    }
    if name.contains("--") {
        return Some(format!(
            "skill name '{name}' cannot contain consecutive hyphens"
        ));
    }
    if let Some(bad) = name
        .chars()
        .find(|ch| !(ch.is_alphanumeric() || *ch == '-'))
    {
        return Some(format!(
            "skill name '{name}' contains '{bad}'; the Agent Skills spec allows only alphanumerics and \
             hyphens"
        ));
    }
    // Checked against the whole string rather than per character: a character with no lowercase
    // form (a digit, a hyphen, most of CJK) is unchanged by `to_lowercase` and so passes, which is
    // what the reference's `name != name.lower()` also does.
    if name != name.to_lowercase() {
        return Some(format!("skill name '{name}' must be lowercase"));
    }
    None
}

/// The reason `description` does not conform, or `None` when it does.
fn description_problem(description: &str) -> Option<String> {
    if description.trim().is_empty() {
        return Some("description cannot be empty".to_string());
    }
    let length = description.chars().count();
    if length > MAX_DESCRIPTION_CHARS {
        return Some(format!(
            "description is {length} characters; the Agent Skills spec allows at most {MAX_DESCRIPTION_CHARS}"
        ));
    }
    None
}

#[cfg(test)]
mod tests;
