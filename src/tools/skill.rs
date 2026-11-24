//! The `skill_*` tools: the agent's access to the installed skill store ([`meka_base::skills`]).
//!
//! All five gate at [`Permission::Read`], for the reason spelled out on [`crate::tools::memory`]:
//! `workspace` in Meka means "may modify the user's tree", and these write to a store Meka owns
//! under its own config directory. `agent_spawn` is a read-tier tool too, so the dispatcher
//! deployment these exist for runs at read permission permanently; gating them at `workspace` would
//! withhold them from the only configuration that wants them.
//!
//! `skill_write`, `skill_edit` and `skill_delete` are registered only when `[skills] agent_managed`
//! is on, and never for a sub-agent. The authorization lives in that flag rather than in the
//! permission tier.

use std::sync::Arc;

use async_trait::async_trait;
use meka_base::{
    error::{MekaError, Result},
    permission::Permission,
    skills::{self, SkillCache},
};

use super::{
    Tool, ToolOutput,
    util::{
        MAX_SEARCH_MATCHES, compile_user_regex, optional_str, optional_str_allowing_empty,
        require_str,
    },
};
use crate::provider::ToolDefinition;

pub(super) struct SkillReadTool {
    /// Shared skill cache with the agent. Dispatch reads through `current().await` so the tool
    /// sees any auto-reloads that happened during the turn.
    pub(crate) skills: Arc<SkillCache>,
}

#[async_trait]
impl Tool for SkillReadTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "skill_read".to_string(),
            description: "Load the full content of a named skill. Skills are knowledge \
                          files that document procedures, tools, and non-standard \
                          knowledge. Call this tool with the skill name (as listed in \
                          the conversation context) to get its full instructions."
                .to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "The name of the skill to load."
                    }
                },
                "required": ["name"]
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
        _context: crate::tools::ToolContext,
    ) -> Result<ToolOutput> {
        let name = require_str(&input, "name", "skill_read")?;
        let skills = self.skills.current().await;

        let skill = match skills.find(&name) {
            Some(skill) => skill,
            // "No such skill" and "it is right there and Meka cannot read it" call for opposite
            // responses: collapsed into "not found", a model handed a procedure whose file has a
            // typo in its frontmatter improvises one.
            None => {
                let hint = match skills.skip_reason(&name) {
                    Some(reason) => format!(
                        "Error: skill '{name}' exists on disk but could not be read: {reason}. Tell the user; \
                         they need to fix that file. Do not substitute your own version of it."
                    ),
                    None => {
                        let available: Vec<&str> =
                            skills.skills.iter().map(|s| s.name.as_str()).collect();
                        let hint = if available.is_empty() {
                            "No skills are installed.".to_string()
                        } else {
                            format!("Available skills: {}", available.join(", "))
                        };
                        format!("Error: skill '{name}' not found. {hint}")
                    }
                };
                return Ok(ToolOutput::text(hint, true));
            }
        };

        let body = skills::load_skill_body(skill, self.skills.root())
            .await
            .map_err(|error| MekaError::ToolExecution {
                tool_name: "skill_read".to_string(),
                message: error,
            })?;

        Ok(ToolOutput::text(body, false))
    }
}

/// Resolve the skills root, or fail naming the cause rather than reporting an empty store. Mirrors
/// `require_root` in [`crate::tools::memory`].
fn require_root(cache: &SkillCache, tool_name: &str) -> Result<std::path::PathBuf> {
    cache
        .root()
        .map(|root| root.to_path_buf())
        .ok_or_else(|| MekaError::ToolExecution {
            tool_name: tool_name.to_string(),
            message: "skills are disabled, or no config directory resolved".to_string(),
        })
}

/// Refuse to touch a directory that holds a `SKILL.md` discovery could not parse.
///
/// Absent from the index is not the same as absent from disk: such a file is skipped, so neither
/// the model nor this tool can say what is in it, and its only copy is that file.
///
/// Answered from the index rather than by probing the filesystem: discovery has already read every
/// one of these files and recorded why each failed, and an `is_file()` probe could say "not a
/// valid skill" but never why.
///
/// The `meka skill remove` remedy is only offered when the file is one that command can reach; for
/// a broken skill under a read-only `additional_directories` root it answers "not found", so the
/// refusal names the path instead.
///
/// [`skills::write_skill`] refuses the same case independently; this exists so the refusal arrives
/// as a readable tool result rather than a tool error, and so `skill_delete` gets it too.
fn reject_unreadable(
    name: &str,
    installed: &skills::SkillIndex,
    native_root: &std::path::Path,
) -> Option<ToolOutput> {
    // A skill that loaded is not here, and that is [`skills::SkillIndex`]'s disjointness invariant
    // rather than a check of this function's own: a working `deploy` in Meka's store beside a
    // broken `deploy/` in a read-only root would otherwise put the name in both halves, and
    // re-checking `find` here would leave the other readers of `skipped` to each remember it.
    //
    // A bare `skills/<name>/` with no `SKILL.md` is not here either, because discovery skips such a
    // directory silently rather than recording it: it is a half-finished `meka skill add` or the
    // residue of an interrupted write, and `write_skill` should finish it.
    let reason = installed.skip_reason(name)?;
    let remedy = match installed.location(name) {
        Some((root, source_dir)) if root != native_root => format!(
            "It lives at {}, which Meka reads but does not write to, so ask the user to fix or \
             remove it there.",
            source_dir.display()
        ),
        _ => format!(
            "Use a different name, or ask the user to fix or remove it with \
             `meka skill remove {name}`."
        ),
    };
    Some(ToolOutput::text(
        format!(
            "Error: '{name}' exists on disk but its SKILL.md is not a valid skill ({reason}), so it is in no \
             index and its contents cannot be shown. Leaving it untouched rather than overwriting \
             something neither of us can see. {remedy}"
        ),
        true,
    ))
}

pub(super) struct SkillSearchTool {
    pub(crate) skills: Arc<SkillCache>,
}

#[async_trait]
impl Tool for SkillSearchTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "skill_search".to_string(),
            description: "Search the full text of every installed skill by regex. Searches bodies \
                as well as frontmatter, so it finds skills whose one-line description does not \
                mention the term, and skills the index did not list."
                .to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "pattern": {
                        "type": "string",
                        "description": "Rust regex matched against each line of every skill."
                    }
                },
                "required": ["pattern"]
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
        _context: crate::tools::ToolContext,
    ) -> Result<ToolOutput> {
        let pattern = require_str(&input, "pattern", "skill_search")?;
        let regex = compile_user_regex(&pattern, "skill_search")?;
        let skills = self.skills.current().await;

        let mut matches = Vec::new();
        let mut truncated = false;
        for skill in skills.skills.iter() {
            let content = match tokio::fs::read_to_string(&skill.body_path).await {
                Ok(content) => content,
                Err(error) => {
                    let path = skill.body_path.display();
                    tracing::warn!("skill_search skipping {path}: {error}");
                    continue;
                }
            };
            for (index, line) in content.lines().enumerate() {
                if !regex.is_match(line) {
                    continue;
                }
                if matches.len() >= MAX_SEARCH_MATCHES {
                    truncated = true;
                    break;
                }
                matches.push(format!("{}:{}: {}", skill.name, index + 1, line.trim()));
            }
            if truncated {
                break;
            }
        }

        if matches.is_empty() {
            return Ok(ToolOutput::text(
                "No skills matched that pattern.".to_string(),
                false,
            ));
        }

        let mut out = matches.join("\n");
        if truncated {
            out.push_str(&format!(
                "\n\n(stopped at {MAX_SEARCH_MATCHES} matches; narrow the pattern to see the rest)"
            ));
        }
        Ok(ToolOutput::text(out, false))
    }
}

pub(super) struct SkillWriteTool {
    pub(crate) skills: Arc<SkillCache>,
}

#[async_trait]
impl Tool for SkillWriteTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "skill_write".to_string(),
            description: "Create or update a skill: a reusable procedure a later session or \
                sub-agent can follow without being told again. Writing to an existing name \
                updates it: omitted fields keep their values, and a given `body` replaces the \
                whole body (`skill_edit` changes part of one). Prefer a skill over a memory for a \
                *method* rather than a fact, \
                especially one to hand to `agent_spawn`."
                .to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "Identifier: lowercase letters, digits and hyphens (e.g. 'triage-build-failure')."
                    },
                    "description": {
                        "type": "string",
                        "description": "One line stating what the skill is for, used in the bounded skill index. Required when creating a \
                                        skill; omit it to leave an existing skill's description \
                                        untouched."
                    },
                    "priority": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 9,
                        "default": meka_base::entry::DEFAULT_PRIORITY,
                        "description": "Lower sorts higher in the index and survives truncation. \
                                        0-2 procedures you reach for constantly, 5 default, 6-9 \
                                        rarely relevant. Omit it to leave an existing skill's \
                                        priority untouched."
                    },
                    "body": {
                        "type": "string",
                        "description": "The procedure itself, loaded only when skill_read is \
                                        called or the skill is spawned. Replaces the existing \
                                        body whole; omit it to leave it untouched, or pass an \
                                        empty string to clear it."
                    }
                },
                "required": ["name"]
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
        _context: crate::tools::ToolContext,
    ) -> Result<ToolOutput> {
        let root = require_root(&self.skills, "skill_write")?;
        let name = require_str(&input, "name", "skill_write")?;
        // Before the join below, and again inside `write_skill`. Same layered guard `memory_write`
        // applies: these tools run at read permission, so the character class is what keeps this
        // from being an arbitrary-file-write primitive.
        skills::validate_skill_name(&name).map_err(|message| MekaError::ToolExecution {
            tool_name: "skill_write".to_string(),
            message,
        })?;
        // Omit-to-keep, like `body` and `priority` below: the only copy of a description the agent
        // can see is the `[Skills]` index's, elided to 500 characters, so requiring it would make a
        // body-only refinement rewrite a long description as its elision.
        let requested_description =
            optional_str(&input, "description", "skill_write")?.map(str::to_string);
        // `Some("")` is an explicit request to clear the body, as it is on `memory_write`.
        let body: Option<String> =
            optional_str_allowing_empty(&input, "body", "skill_write")?.map(str::to_string);
        let requested_priority = super::util::optional_i64(&input, "priority", "skill_write")?
            .map(|raw| meka_base::entry::parse_priority(Some(raw), "skill", &name));

        let installed = self.skills.current().await;
        // Omitted means "leave it alone", as `PUT /v1/skills` has it: reading the absence as the
        // default would demote a prioritized skill every time the agent refined its text, and
        // priority decides which entries the index cap drops.
        let priority = requested_priority.unwrap_or_else(|| {
            installed
                .find(&name)
                .map_or(meka_base::entry::DEFAULT_PRIORITY, |skill| skill.priority)
        });
        // Unreadable first, because it is the more specific answer: a file that is both foreign and
        // unparseable needs its parse error named, which the plain foreign refusal cannot carry.
        //
        // Both run before the description is resolved: `SkillIndex` keeps loaded and skipped
        // skills disjoint, so a skill whose `SKILL.md` is present but unparseable is absent from
        // `installed.find`, and resolving first would answer a body-only write with "no skill
        // named 'x' exists".
        if let Some(refusal) = reject_unreadable(&name, &installed, &root) {
            return Ok(refusal);
        }
        if let Some(refusal) = skills::refuse_foreign_write(&installed, &name, &root) {
            return Ok(ToolOutput::text(
                format!("Error: {}", refusal.where_it_lives()),
                true,
            ));
        }

        let existing = installed.find(&name);
        // Resolved against the same snapshot `priority` used, so both answer "what does the skill
        // already say" from one read. A write that creates the skill has nothing to keep, so the
        // description is required there and the refusal says which case this is.
        let description = match requested_description {
            Some(description) => description,
            None => match existing {
                // Truncated to what `write_skill` will accept, because it is being carried rather
                // than authored: `parse_skill_definition` only warns about an over-long
                // description, so a skill imported from a repository loads with one, and handing
                // it straight back would make `write_skill` refuse over a field the call never
                // mentioned. Truncated to the spec's 1024, not the index's 500, which would
                // reintroduce the silent rewrite omit-to-keep exists to prevent.
                Some(skill) => skill
                    .description
                    .char_indices()
                    .nth(skills::MAX_DESCRIPTION_CHARS)
                    .map_or_else(
                        || skill.description.clone(),
                        |(cut, _)| skill.description[..cut].to_string(),
                    ),
                None => {
                    return Err(MekaError::ToolExecution {
                        tool_name: "skill_write".to_string(),
                        message: format!(
                            "no skill named '{name}' exists, so a description is required to create it"
                        ),
                    });
                }
            },
        };
        // On the blocking pool, for the same reason `memory_write` is: the write goes through
        // `write_file_atomic`, which `fsync`s, and a `fsync` parks the calling thread for as long
        // as the filesystem takes. On a runtime worker that is every other session's turn waiting.
        let written = {
            let root = root.clone();
            let name = name.clone();
            let description = description.clone();
            let body = body.clone();
            tokio::task::spawn_blocking(move || {
                skills::write_skill(
                    &root,
                    &name,
                    &description,
                    priority,
                    Some(AGENT_AUTHOR),
                    body.as_deref(),
                )
            })
            .await
            .map_err(|error| MekaError::ToolExecution {
                tool_name: "skill_write".to_string(),
                message: format!("write task failed: {error}"),
            })?
            .map_err(|message| MekaError::ToolExecution {
                tool_name: "skill_write".to_string(),
                message,
            })?
        };
        // The write is only visible to the next `current()` if the cache notices it, and a
        // `(mtime, size)` snapshot cannot see a same-tick rewrite of the same length; the
        // dispatcher flow writes a skill and hands it to `agent_spawn(skill:)` in the same turn.
        self.skills.invalidate().await;

        let skills::WrittenSkill {
            skill,
            previous,
            text,
        } = written;
        // From the text the write read under its lock: whether there was a body to keep rather
        // than merely a file, or the confirmation would claim to have kept the body of a skill
        // that had none.
        let kept_existing_body = body.is_none()
            && previous
                .as_deref()
                .and_then(meka_base::entry::split_frontmatter)
                .is_some_and(|(_, body)| !body.trim().is_empty());

        let path = skill.body_path.display();
        tracing::info!("saved skill to {path}");
        Ok(ToolOutput::text(
            // The rank the *file* now carries, read back from the bytes rather than echoed from
            // the request. Deliberately promises reachability by name rather than a place in the
            // index: the index is capped, so a low-priority skill in a large store may not be
            // listed there, and `skill_read` / `agent_spawn` work either way.
            format!(
                "Saved skill '{}' (priority {}){}. From the next turn on you can load it with \
                 skill_read, or hand it to a worker with agent_spawn(skill: \"{}\").",
                name,
                skill.priority,
                if kept_existing_body {
                    ", keeping the existing body"
                } else {
                    ""
                },
                name
            ),
            false,
        )
        .with_metadata(meka_base::frontend::ToolOutputMetadata::Diff {
            path: Some(skill.body_path),
            old_text: previous,
            new_text: Some(text),
        }))
    }
}

/// Stamped into the `author` frontmatter of a skill the agent *creates*.
///
/// Only on creation: [`skills::write_skill`] keeps an existing `author`, so refining a skill you
/// wrote does not quietly reassign it. Informational only, using a field skills already had. It
/// exists so `meka skill list` is legible about where an entry came from, not as a guard: nothing
/// branches on it.
const AGENT_AUTHOR: &str = "Meka (agent-authored)";

pub(super) struct SkillEditTool {
    pub(crate) skills: Arc<SkillCache>,
}

#[async_trait]
impl Tool for SkillEditTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "skill_edit".to_string(),
            description: "Replace an exact string in a skill's body and leave the rest as it is. \
                Refused when `old_string` matches more than once unless `replace_all` is true. \
                For a small change; `skill_write` replaces the whole body."
                .to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "Name of the skill, as listed in the skills index."
                    },
                    "old_string": {
                        "type": "string",
                        "description": "The exact text to find in the body as stored; the header skill_read prepends is not part of it."
                    },
                    "new_string": {
                        "type": "string",
                        "description": "The replacement; an empty string deletes `old_string`."
                    },
                    "replace_all": {
                        "type": "boolean",
                        "default": false,
                        "description": "Change every occurrence. When false and `old_string` matches more than once, the edit is refused as ambiguous. Default: false."
                    }
                },
                "required": ["name", "old_string", "new_string"]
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
        _context: crate::tools::ToolContext,
    ) -> Result<ToolOutput> {
        let root = require_root(&self.skills, "skill_edit")?;
        let name = require_str(&input, "name", "skill_edit")?;
        // Write rules, as `skill_write` applies them: an edit rewrites the file, and the name is
        // joined onto the root.
        skills::validate_skill_name(&name).map_err(|message| MekaError::ToolExecution {
            tool_name: "skill_edit".to_string(),
            message,
        })?;
        let old_string = require_str(&input, "old_string", "skill_edit")?;
        let new_string =
            super::util::require_str_allowing_empty(&input, "new_string", "skill_edit")?;
        let replace_all =
            super::util::optional_bool(&input, "replace_all", "skill_edit")?.unwrap_or(false);

        let installed = self.skills.current().await;
        // Unreadable first, for the reason `skill_write` gives.
        if let Some(refusal) = reject_unreadable(&name, &installed, &root) {
            return Ok(refusal);
        }
        if let Some(refusal) = skills::refuse_foreign_write(&installed, &name, &root) {
            return Ok(ToolOutput::text(
                format!("Error: {}", refusal.where_it_lives()),
                true,
            ));
        }
        let Some(skill) = installed.find(&name) else {
            return Err(MekaError::ToolExecution {
                tool_name: "skill_edit".to_string(),
                message: format!(
                    "no skill named '{}'.{}",
                    name,
                    crate::tools::did_you_mean_hint(
                        &name,
                        installed.skills.iter().map(|skill| skill.name.as_str())
                    )
                ),
            });
        };
        // The body as stored rather than as `skill_read` shows it: the base-directory header is
        // a render-time line, so an anchor matched against it is one the file cannot contain.
        let body =
            skills::load_skill_source(skill)
                .await
                .map_err(|message| MekaError::ToolExecution {
                    tool_name: "skill_edit".to_string(),
                    message,
                })?;
        let (edited, count, first_match_byte) =
            match super::util::replace_anchored(&body, &old_string, &new_string, replace_all) {
                Ok(applied) => applied,
                Err(super::util::AnchorMiss::NotFound) => {
                    // Named when it is the likely cause, as `file_edit` does: a hand-written
                    // `SKILL.md` can carry CRLF, and nothing in a bare "not found" points at an
                    // invisible difference.
                    let crlf_hint = if body.contains("\r\n")
                        && old_string.contains('\n')
                        && !old_string.contains("\r\n")
                    {
                        " (this skill uses CRLF line endings; old_string uses LF)"
                    } else {
                        ""
                    };
                    return Ok(ToolOutput::text(
                        format!(
                            "Error: '{}' not found in the body of skill '{name}'{crlf_hint}",
                            super::util::truncate_string(&old_string, 100)
                        ),
                        true,
                    ));
                }
                Err(super::util::AnchorMiss::Ambiguous(count)) => {
                    return Ok(ToolOutput::text(
                        format!(
                            "Error: '{}' matches {count} times in skill '{name}'; add surrounding \
                             context to make old_string unique, or set replace_all=true to change \
                             every occurrence",
                            super::util::truncate_string(&old_string, 100)
                        ),
                        true,
                    ));
                }
            };

        // On the blocking pool for the reason `skill_write` gives, and compared against the body
        // read above under the store lock: the read happened outside it, so a write that landed in
        // between is refused rather than overwritten.
        let outcome = {
            let root = root.clone();
            let name = name.clone();
            let body = body.clone();
            let edited = edited.clone();
            tokio::task::spawn_blocking(move || {
                skills::write_skill_body(&root, &name, &body, &edited)
            })
            .await
            .map_err(|error| MekaError::ToolExecution {
                tool_name: "skill_edit".to_string(),
                message: format!("write task failed: {error}"),
            })?
            .map_err(|message| MekaError::ToolExecution {
                tool_name: "skill_edit".to_string(),
                message,
            })?
        };
        // See the note in `skill_write`; on a refusal the store moved under the index, which is
        // one more reason to read it again.
        self.skills.invalidate().await;
        let written = match outcome {
            skills::BodyWrite::Saved(written) => *written,
            skills::BodyWrite::ChangedUnderneath => {
                return Ok(ToolOutput::text(
                    format!(
                        "Error: skill '{name}' changed while the edit was computed; read it again \
                         and retry"
                    ),
                    true,
                ));
            }
            skills::BodyWrite::Gone => {
                return Err(MekaError::ToolExecution {
                    tool_name: "skill_edit".to_string(),
                    message: format!("skill '{name}' was deleted while the edit was computed"),
                });
            }
        };

        let path = written.skill.body_path.display();
        tracing::info!("edited skill at {path}");
        // The stored body opens with the blank line the renderer leaves after the fence; the
        // snippet numbers the procedure's own lines from 1.
        let (shown, shown_match_byte) = match edited.strip_prefix('\n') {
            Some(rest) if first_match_byte > 0 => (rest, first_match_byte - 1),
            _ => (edited.as_str(), first_match_byte),
        };
        let snippet = super::file::build_context_snippet(shown, shown_match_byte, 3);
        Ok(ToolOutput::text(
            format!("Edited skill '{name}': {count} occurrence(s).\n\n{snippet}"),
            false,
        )
        .with_metadata(meka_base::frontend::ToolOutputMetadata::Diff {
            path: Some(written.skill.body_path),
            old_text: written.previous,
            new_text: Some(written.text),
        }))
    }
}

pub(super) struct SkillDeleteTool {
    pub(crate) skills: Arc<SkillCache>,
}

#[async_trait]
impl Tool for SkillDeleteTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "skill_delete".to_string(),
            description: "Delete a skill permanently, including any files bundled with it. To \
                revise one instead, call skill_write or skill_edit with the same name."
                .to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "Name of the skill to delete."
                    }
                },
                "required": ["name"]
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
        _context: crate::tools::ToolContext,
    ) -> Result<ToolOutput> {
        let root = require_root(&self.skills, "skill_delete")?;
        let name = require_str(&input, "name", "skill_delete")?;
        // Lookup rules: a skill whose name predates the spec is still listed and still readable, so
        // it has to be removable too.
        skills::validate_addressable_name(&name).map_err(|message| MekaError::ToolExecution {
            tool_name: "skill_delete".to_string(),
            message,
        })?;

        let installed = self.skills.current().await;
        // Unreadable first, for the reason `skill_write` gives.
        if let Some(refusal) = reject_unreadable(&name, &installed, &root) {
            return Ok(refusal);
        }
        if let Some(refusal) = skills::refuse_foreign_delete(&installed, &name, &root) {
            return Ok(ToolOutput::text(
                format!("Error: {}", refusal.where_it_lives()),
                true,
            ));
        }
        if installed.find(&name).is_none() {
            return Ok(ToolOutput::text(
                format!("Error: skill '{name}' not found."),
                true,
            ));
        }

        let removed =
            skills::delete_skill(&root, &name).map_err(|message| MekaError::ToolExecution {
                tool_name: "skill_delete".to_string(),
                message,
            })?;
        // See the note in `skill_write`: the index must not keep listing a skill that is gone.
        self.skills.invalidate().await;

        let path = removed.dir.display();
        tracing::info!("deleted skill {path}");
        let output = ToolOutput::text(
            format!("Deleted skill '{name}' and everything in its directory."),
            false,
        );
        // The frontend's one chance to show what the skill said: the file is gone. A skill whose
        // file could not be read is reported removed with no change to draw.
        Ok(match removed.text {
            Some(text) => output.with_metadata(meka_base::frontend::ToolOutputMetadata::Diff {
                path: Some(removed.file),
                old_text: Some(text),
                new_text: None,
            }),
            None => output,
        })
    }
}

#[cfg(test)]
mod tests;
