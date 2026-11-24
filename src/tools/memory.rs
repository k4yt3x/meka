//! The `memory_*` tools: the agent's read/write access to its own durable notes
//! ([`meka_base::memory`]).
//!
//! All of them gate at [`Permission::Read`], matching `scratchpad_*` and `checklist_*`: these write
//! to a store Meka owns in its own database, not to the user's tree, and the motivating deployment
//! runs at read permission permanently. Gating them at `workspace` would mean an agent that can
//! never remember anything, which defeats the feature.
//!
//! [`meka_base::memory::validate_memory_name`] is checked at every door that *writes* a name. The
//! name is not a path, so it is not a file-write primitive, but it is what `meka memory export`
//! turns into a file name and it is text the model reads in every turn's index.
//!
//! The doors that only look a name up (`memory_read` and `memory_delete`) check
//! [`meka_base::memory::validate_memory_lookup`] instead, which requires only that the name is not
//! empty: applying the write rule to them would leave a row that reached the column past the tools
//! listed to the model in the `[Memory]` index and refused by every door that could open or remove
//! it. The cost a length bound would have capped is bounded in `did_you_mean_hint` instead.

use std::sync::Arc;

use async_trait::async_trait;
use meka_base::{
    error::{MekaError, Result},
    memory,
    permission::Permission,
};

use super::{
    Tool, ToolOutput,
    util::{optional_str, optional_str_allowing_empty, require_str, string_or_list},
};
use crate::{
    provider::ToolDefinition,
    store::memory::{MemoryStore, MemoryView, SearchResults, Terms, WriteRequest},
};

/// Turn a store error into the tool's own failure, so the model sees which call failed.
fn tool_error(tool_name: &str, error: impl std::fmt::Display) -> MekaError {
    MekaError::ToolExecution {
        tool_name: tool_name.to_string(),
        message: error.to_string(),
    }
}

/// The tiers the session in front of a tool sees: its project's beside the global tier, or the
/// global tier alone.
fn view_of(project: &crate::session::SharedProject) -> MemoryView {
    MemoryView::for_session(project.get().as_deref())
}

pub(super) struct MemoryWriteTool {
    pub(crate) memories: Arc<MemoryStore>,
    /// The session's project, read per call so a move mid-session changes what the next call
    /// sees.
    pub(crate) project: crate::session::SharedProject,
}

#[async_trait]
impl Tool for MemoryWriteTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "memory_write".to_string(),
            description: "Save preferences, constraints, decisions, or facts that later sessions need. Update an existing name to refine it: omitted fields keep their values, and a given `body` replaces the whole body (`memory_edit` changes part of one). Temporary task state and large outputs belong in the scratchpad, which later sessions do not read. Write a description that states the useful fact on its own.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "Identifier, letters/digits/-/_ only (e.g. 'alice-timezone')."
                    },
                    "description": {
                        "type": "string",
                        "description": "One line stating the fact itself, used in the bounded memory index. Required when creating a memory; \
                                        omit it to leave an existing memory's description untouched."
                    },
                    "priority": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 9,
                        "default": meka_base::entry::DEFAULT_PRIORITY,
                        "description": "Importance, 0 (highest) to 9: decides index order and search weight, not what loads. 0-1 standing directives, 2-4 durable facts, 6-9 situational. Default: 5."
                    },
                    "tags": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "Lowercase labels ([a-z0-9-], at most 10), e.g. ['infra', \
                                        'deploy']. Indexed as words, so memory_search finds them. \
                                        Omit to leave an existing memory's tags untouched; pass \
                                        [] to clear them."
                    },
                    "body": {
                        "type": "string",
                        "description": "Detail loaded by `memory_read`, and in context every turn when `load` is \
                                        `inline`. Replaces the existing body whole; omit it to leave it \
                                        untouched, or pass an empty string to clear it."
                    },
                    "load": {
                        "type": "string",
                        "enum": ["inline", "index", "search"],
                        "description": format!(
                            "How the memory reaches your context: `inline` puts the body in every \
                             turn, for a rule you must follow without looking it up, within the {} \
                             all inline bodies share; `index` lists the description every turn; \
                             `search` leaves it to memory_search alone. Default: index. Omit to keep.",
                            meka_base::text::format_size(self.memories.inline_max_bytes())
                        )
                    },
                    "references": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "What this memory depends on: other memory names, paths, URLs or \
                                        external ids, one line each, at most 20. memory_read shows what \
                                        references a memory, so a changed fact can be revisited wherever \
                                        it is cited. Omit to keep; pass [] to clear."
                    },
                    "source": {
                        "type": "string",
                        "description": "Where the fact came from, one line. Omit to keep; pass \"\" to clear."
                    },
                    "verified": {
                        "type": "boolean",
                        "default": false,
                        "description": "true when this write follows a check that the fact is current. The \
                                        only thing that moves the verification stamp memory_read reports."
                    },
                    "expires": {
                        "type": "string",
                        "description": "When the memory stops applying: RFC 3339, or YYYY-MM-DD for the whole \
                                        of that day. Past it the memory leaves the index and is found by \
                                        memory_search alone. Omit to keep; pass \"\" to clear."
                    },
                    "tier": {
                        "type": "string",
                        "enum": ["global", "project"],
                        "description": "Tier the memory lives in. A new memory takes the session's project, or global \
                                        when it has none; an existing one keeps its tier unless the other is \
                                        named, which moves it."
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
        let name = require_str(&input, "name", "memory_write")?;
        let name = name.as_str();
        memory::validate_memory_name(name).map_err(|message| MekaError::ToolExecution {
            tool_name: "memory_write".to_string(),
            message,
        })?;
        // Omit-to-keep, like `body`, `tags` and `priority`: the only copy of a description the
        // agent can see is the index's, elided to 500 characters, so requiring it would make a
        // body-only refinement rewrite a long description as its elision. The store resolves the
        // absence in SQL, and refuses it when the write would create the memory rather than update
        // one.
        let description = match optional_str(&input, "description", "memory_write")? {
            None => None,
            Some(text) => {
                // Whitespace is not the same question as "renders as nothing": format characters
                // are not whitespace, so three zero-width spaces would pass and render as blank in
                // the index the model reads every turn.
                if !memory::description_says_something(text) {
                    return Err(MekaError::ToolExecution {
                        tool_name: "memory_write".to_string(),
                        message: "'description' renders as nothing once formatting characters are \
                             stripped"
                            .to_string(),
                    });
                }
                Some(text.to_string())
            }
        };
        // An absent `body` means "leave it alone", not "make it empty": the schema marks the field
        // optional, so the call that changes only a priority is one the tool invites, and rendering
        // the absence as `""` would silently delete everything the memory said. `Some("")` is still
        // an explicit request to clear it.
        let body = optional_str_allowing_empty(&input, "body", "memory_write")?.map(str::to_string);
        // Same omit-to-keep rule as `body`, for the same reason: a call that changes only a
        // description would otherwise strip labels it never mentioned. `[]` still clears them.
        let tags: Option<Vec<String>> = string_or_list(&input, "tags", "memory_write")?;
        // Clamped rather than rejected, because this door's caller is a model rather than a
        // person: `meka memory add --priority 99` and `PUT /v1/memories/{name}` both refuse out of
        // range, and a human reads the error and retypes, where a model spends a turn on it. Read
        // as `i64` so a negative clamps to 0 instead of failing the `as_u64` cast outright.
        //
        // `None` means "leave it alone", which the upsert resolves in SQL: reading the absence as
        // the default would demote an inline standing directive every time the agent reworded
        // it.
        let priority = super::util::optional_i64(&input, "priority", "memory_write")?
            .map(|raw| memory::parse_priority(Some(raw), name));
        let load = match optional_str(&input, "load", "memory_write")? {
            None => None,
            Some(raw) => Some(
                raw.trim()
                    .parse::<memory::Load>()
                    .map_err(|message| tool_error("memory_write", message))?,
            ),
        };
        // The same omit-to-keep rule and the same refusal of a malformed list as `tags`.
        let references: Option<Vec<String>> =
            match string_or_list(&input, "references", "memory_write")? {
                None => None,
                Some(list) => Some(
                    memory::normalize_references(&list)
                        .map_err(|message| tool_error("memory_write", message))?,
                ),
            };
        // A blank is a value here, as it is in `body` and `expires`: `""` clears the source.
        let source = match optional_str_allowing_empty(&input, "source", "memory_write")? {
            None => None,
            Some(text) => Some(
                memory::normalize_source(text)
                    .map_err(|message| tool_error("memory_write", message))?,
            ),
        };
        let verified =
            super::util::optional_bool(&input, "verified", "memory_write")?.unwrap_or(false);
        // Three answers, like the store's field: absent keeps, `""` clears, anything else is a
        // moment the parser has to accept.
        let expires_at = match optional_str_allowing_empty(&input, "expires", "memory_write")? {
            None => None,
            Some(raw) if meka_base::text::is_blank(raw) => Some(None),
            Some(raw) => Some(Some(
                memory::parse_expiry(raw).map_err(|message| tool_error("memory_write", message))?,
            )),
        };
        // The tier, as the store takes it: `None` keeps a stored memory's tier and creates in
        // the session's own, an empty project is the global tier. `project` names the session's,
        // and a session on none has no such tier to name.
        let view = view_of(&self.project);
        let tier = parse_tier(&input, "memory_write")?;
        let project = match tier {
            None => None,
            Some(memory::Tier::Global) => Some(String::new()),
            Some(memory::Tier::Project) => match view.project() {
                "" => {
                    return Err(tool_error(
                        "memory_write",
                        "this session has no project; omit `tier` or use `global`",
                    ));
                }
                project => Some(project.to_string()),
            },
        };
        // The index lists a description every turn, so one that has grown into a paragraph is
        // spending the budget of several entries; said once, on the write that set it, and
        // never refused.
        let long_description = description
            .as_deref()
            .map(|description| description.chars().count())
            .filter(|length| *length > DESCRIPTION_NOTE_CHARS);

        // Held from here until after the write, so a second `memory_write` issued in the same turn
        // queues behind this one rather than racing it. Not for the write's sake (the upsert is
        // one transaction) but for the near-duplicate check below, which is a read.
        let _duplicate_guard = self.memories.lock_duplicate_check().await;

        // Normalized before the write so the doors agree on what a tag is: `Infra` and ` infra `
        // are the same label, and a duplicate would otherwise be stored twice in one column.
        let tags = match tags {
            Some(tags) => Some(
                memory::normalize_tags(&tags)
                    .map_err(|message| tool_error("memory_write", message))?,
            ),
            None => None,
        };

        // Read before the write, since the write is what creates the row, and kept whole: the
        // confirmation needs to know whether there was a body to keep rather than merely a row,
        // or it would claim to have kept the body of a memory that had none, and the change
        // reported to the frontend needs what the memory said.
        let existing = self
            .memories
            .get(name, &view_of(&self.project))
            .await
            .map_err(|error| tool_error("memory_write", error))?;
        let kept_existing_body = body.is_none()
            && existing
                .as_ref()
                .and_then(|existing| existing.body.as_deref())
                .is_some_and(|existing| !existing.trim().is_empty());

        // Also before the write, so the incoming description is compared against the store as it
        // was rather than against itself, and only when one was given: checking the stored
        // description would report every omit-to-keep update as a duplicate of itself.
        let duplicate = match description.as_deref() {
            Some(description) => self.near_duplicate_of(name, description).await,
            None => None,
        };

        // One statement, one transaction, and no `flock`: two writes to one name are two upserts,
        // and SQLite serializes them. Omit-to-keep is in the SQL, so there is no read here to go
        // stale between the check above and this.
        let written = self
            .memories
            .write(WriteRequest {
                name: name.to_string(),
                view: view.clone(),
                project,
                // Normalized to one line here rather than only at `PUT /v1/memories/{name}`, so all
                // three write doors store what `meka memory export` writes and a round trip is
                // byte-exact.
                description: description
                    .as_deref()
                    .map(meka_base::entry::normalize_description),
                tags,
                body,
                priority,
                load,
                references,
                source,
                expires_at,
                verified,
            })
            .await
            .map_err(|error| tool_error("memory_write", error))?;

        let name = &written.name;
        tracing::info!("saved memory '{name}'");
        // Both sides rendered as the export writes them, so a reworded description or a moved
        // priority shows as one changed frontmatter line and a rewritten body as the body.
        let change = meka_base::frontend::ToolOutputMetadata::Diff {
            path: None,
            old_text: existing.as_ref().map(memory::export_memory),
            new_text: Some(memory::export_memory(&written)),
        };
        let now = std::time::SystemTime::now();
        let mut text = format!(
            "Saved memory '{}' (priority {}{}{}){}.",
            written.name,
            // What landed, not what was asked for: an omitted priority is resolved from the
            // stored row, so echoing the argument would report a number the store does not
            // carry.
            written.priority,
            // The load only when it is not the default, the way the export writes it.
            if written.load == memory::Load::default() {
                String::new()
            } else {
                format!(", {}", written.load)
            },
            // The tier only when it is not the session's own: a global note from a project
            // session is one every project now reads.
            if written.project.is_empty() && !view.project().is_empty() {
                ", global"
            } else {
                ""
            },
            // Stated so the two calls are distinguishable from the result alone: a metadata
            // update and a rewrite otherwise report identically, and the difference is the
            // whole body of the note.
            if kept_existing_body {
                ", keeping the existing body"
            } else {
                ""
            },
        );
        if let Some(length) = long_description {
            text.push_str(&format!(
                "\n\nNote: the description is {length} characters and the index lists it every \
                 turn; keep the fact there and the detail in the body."
            ));
        }
        if written.is_expired(now) {
            text.push_str(&format!(
                "\n\nNote: this memory {}, so it is reachable through memory_search alone; pass \
                 `expires: \"\"` to clear the expiry.",
                memory::render_expiry(written.expires_at.unwrap_or(now), now)
            ));
        }
        if let Some(existing) = duplicate {
            text.push_str(&format!(
                "\n\nNote: '{existing}' already says something very similar. If this is the \
                 same fact, call memory_write on '{existing}' instead and delete '{name}'. Two \
                 near-copies both stay in the index for ever and neither supersedes the other."
            ));
        }
        Ok(ToolOutput::text(text, false).with_metadata(change))
    }
}

impl MemoryWriteTool {
    /// The name of an existing memory whose description says close to the same thing, if any.
    ///
    /// Advisory. It never blocks and never rewrites: this is the agent's decision to make, and the
    /// only failure worth preventing is the silent one where a store accumulates a hundred
    /// near-copies because nothing ever pointed out the ninety-nine.
    async fn near_duplicate_of(&self, name: &str, description: &str) -> Option<String> {
        // The cheap disqualifier first: a two-word description shares words with everything.
        let incoming = Terms::parse(&[description.to_string()]);
        if incoming.words().len() < DUPLICATE_MIN_TERMS {
            return None;
        }

        // Within the session's view: a near-copy in another project is not one this session
        // can see, read or delete.
        let hits = self
            .memories
            .search(
                incoming.match_expression(),
                &crate::store::memory::MemoryFilter {
                    view: view_of(&self.project),
                    ..Default::default()
                },
                5,
            )
            .await
            .inspect_err(|error| {
                tracing::debug!("duplicate check skipped: {error}");
            })
            .ok()?
            .hits;

        for hit in hits {
            // Rewriting a memory under its own name is an update, not a duplicate. Compared
            // case-insensitively because the column is: writing `POLICY` over an existing `policy`
            // updates that one row, and a case-sensitive check would report the row it had just
            // written as a near-copy and tell the model to `memory_delete` it.
            if hit.name.eq_ignore_ascii_case(name) {
                continue;
            }
            let existing = Terms::parse(std::slice::from_ref(&hit.description));
            let shared = incoming
                .words()
                .iter()
                .filter(|word| existing.words().contains(word))
                .count();
            let overlap = shared as f64 / incoming.words().len() as f64;
            if overlap >= DUPLICATE_TERM_OVERLAP {
                return Some(hit.name);
            }
        }
        None
    }
}

pub(super) struct MemoryEditTool {
    pub(crate) memories: Arc<MemoryStore>,
    /// The session's project, read per call so a move mid-session changes what the next call
    /// sees.
    pub(crate) project: crate::session::SharedProject,
}

#[async_trait]
impl Tool for MemoryEditTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "memory_edit".to_string(),
            description: "Replace an exact string in a memory's body and leave the rest as it is. Refused when `old_string` matches more than once unless `replace_all` is true. For a small change; `memory_write` replaces the whole body.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "Name of the memory, as listed in the memory index."
                    },
                    "old_string": {
                        "type": "string",
                        "description": "The exact text to find in the body."
                    },
                    "new_string": {
                        "type": "string",
                        "description": "The replacement; an empty string deletes `old_string`."
                    },
                    "replace_all": {
                        "type": "boolean",
                        "default": false,
                        "description": "Change every occurrence. When false and `old_string` matches more than once, the edit is refused as ambiguous. Default: false."
                    },
                    "verified": {
                        "type": "boolean",
                        "default": false,
                        "description": "true when this edit follows a check that the fact is current; moves the verification stamp."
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
        let name = require_str(&input, "name", "memory_edit")?;
        let name = name.as_str();
        let old_string = require_str(&input, "old_string", "memory_edit")?;
        let new_string =
            super::util::require_str_allowing_empty(&input, "new_string", "memory_edit")?;
        let replace_all =
            super::util::optional_bool(&input, "replace_all", "memory_edit")?.unwrap_or(false);
        let verified =
            super::util::optional_bool(&input, "verified", "memory_edit")?.unwrap_or(false);
        memory::validate_memory_lookup(name)
            .map_err(|message| tool_error("memory_edit", message))?;

        let Some(existing) = self
            .memories
            .get(name, &view_of(&self.project))
            .await
            .map_err(|error| tool_error("memory_edit", error))?
        else {
            let index = self
                .memories
                .index(&view_of(&self.project))
                .await
                .map_err(|error| tool_error("memory_edit", error))?;
            return Err(tool_error(
                "memory_edit",
                format!(
                    "{}.{}",
                    meka_base::text::no_entry_named("memory", name),
                    crate::tools::did_you_mean_hint(
                        name,
                        index.iter().map(|entry| entry.name.as_str())
                    )
                ),
            ));
        };
        let body = existing.body.clone().unwrap_or_default();
        let (edited, count, first_match_byte) =
            match super::util::replace_anchored(&body, &old_string, &new_string, replace_all) {
                Ok(applied) => applied,
                Err(super::util::AnchorMiss::NotFound) => {
                    return Ok(ToolOutput::text(
                        format!(
                            "Error: '{}' not found in the body of memory '{}'",
                            super::util::truncate_string(&old_string, 100),
                            existing.name
                        ),
                        true,
                    ));
                }
                Err(super::util::AnchorMiss::Ambiguous(count)) => {
                    return Ok(ToolOutput::text(
                        format!(
                            "Error: '{}' matches {count} times in memory '{}'; add surrounding \
                             context to make old_string unique, or set replace_all=true to \
                             change every occurrence",
                            super::util::truncate_string(&old_string, 100),
                            existing.name
                        ),
                        true,
                    ));
                }
            };

        // A compare-and-swap on the body that was read, so an edit computed against stale text
        // is refused rather than landing over somebody else's write: the same door the
        // `$EDITOR` round trip takes, for the same reason.
        let written = match self
            .memories
            .write_body(
                &existing.name,
                &view_of(&self.project),
                &body,
                edited.clone(),
                verified,
            )
            .await
            .map_err(|error| tool_error("memory_edit", error))?
        {
            crate::store::memory::BodyWrite::Saved => self
                .memories
                .get(&existing.name, &view_of(&self.project))
                .await
                .map_err(|error| tool_error("memory_edit", error))?,
            crate::store::memory::BodyWrite::Gone => None,
            crate::store::memory::BodyWrite::ChangedUnderneath => {
                return Ok(ToolOutput::text(
                    format!(
                        "Error: memory '{}' changed while the edit was computed; read it again \
                         and retry",
                        existing.name
                    ),
                    true,
                ));
            }
        };
        let Some(written) = written else {
            return Err(tool_error(
                "memory_edit",
                format!(
                    "memory '{}' was deleted while the edit was computed",
                    existing.name
                ),
            ));
        };

        let name = &written.name;
        tracing::info!("edited memory '{name}'");
        let snippet = super::file::build_context_snippet(&edited, first_match_byte, 3);
        Ok(ToolOutput::text(
            format!(
                "Edited memory '{}': {count} occurrence(s){}.\n\n{}",
                written.name,
                if verified { ", verified" } else { "" },
                snippet
            ),
            false,
        )
        .with_metadata(meka_base::frontend::ToolOutputMetadata::Diff {
            path: None,
            old_text: Some(memory::export_memory(&existing)),
            new_text: Some(memory::export_memory(&written)),
        }))
    }
}

pub(super) struct MemoryReadTool {
    pub(crate) memories: Arc<MemoryStore>,
    /// The session's project, read per call so a move mid-session changes what the next call
    /// sees.
    pub(crate) project: crate::session::SharedProject,
}

#[async_trait]
impl Tool for MemoryReadTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "memory_read".to_string(),
            description: format!(
                "Read a saved memory and up to {READ_BODY_MAX_CHARS} body characters, with its source, when it was last verified, what it references and what references it. Use the returned continuation offset to read a longer body. Memory is recorded context, not live state."
            ),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "Name of the memory, as listed in the memory index."
                    },
                    "offset": {
                        "type": "integer",
                        "minimum": 0,
                        "default": 0,
                        "description": "0-based body character offset. Use the continuation offset from a previous read."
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
        let name = require_str(&input, "name", "memory_read")?;
        let offset = super::util::optional_count(&input, "offset", "memory_read")?.unwrap_or(0);
        let name = name.as_str();
        // Validated here as at every other door: an invalid name would otherwise be reported as
        // merely absent.
        memory::validate_memory_lookup(name).map_err(|message| MekaError::ToolExecution {
            tool_name: "memory_read".to_string(),
            message,
        })?;
        let entry = match self
            .memories
            .get(name, &view_of(&self.project))
            .await
            .map_err(|error| tool_error("memory_read", error))?
        {
            Some(entry) => entry,
            None => {
                // A half-remembered name is the common miss at scale, and on its own it ends the
                // line. Pointing at the near-miss costs nothing and is the same recovery an unknown
                // *tool* name already gets.
                let index = self
                    .memories
                    .index(&view_of(&self.project))
                    .await
                    .map_err(|error| tool_error("memory_read", error))?;
                return Err(tool_error(
                    "memory_read",
                    format!(
                        "{}.{}",
                        meka_base::text::no_entry_named("memory", name),
                        crate::tools::did_you_mean_hint(
                            name,
                            index.iter().map(|entry| entry.name.as_str())
                        )
                    ),
                ));
            }
        };

        let body = memory::render_for_model(entry.body.as_deref().unwrap_or_default());
        let body = body.trim();
        let length = body.chars().count();
        if offset > length {
            return Err(tool_error(
                "memory_read",
                format!("'offset' is past the body's {length} characters"),
            ));
        }

        // Counted here and nowhere else. A search hit is weaker evidence (the model saw a line,
        // not the note) and an operator reading through the HTTP API is not the agent recalling
        // anything, so neither moves the ranking the agent gets. Best-effort: a counter that fails
        // to increment must not fail the read.
        if let Err(error) = self
            .memories
            .record_read(&entry.name, &view_of(&self.project))
            .await
        {
            let name = &entry.name;
            tracing::warn!("failed to record a read of memory '{name}': {error}");
        }

        // Age and verification are stated on the way out, not just in the index: a memory is a
        // point-in-time observation, and detail that was true months ago is exactly what gets
        // asserted as current fact without a nudge.
        let now = std::time::SystemTime::now();
        let caption = memory::render_record_caption(&entry, now);
        let mut facts = String::new();
        if !entry.project.is_empty() {
            facts.push_str(&format!("\nProject: {}", entry.project));
        }
        if !entry.source.is_empty() {
            facts.push_str(&format!(
                "\nSource: {}",
                memory::render_description_for_model(&entry.source)
            ));
        }
        if let Some(expires) = entry.expires_at {
            let expiry = memory::render_expiry(expires, now);
            facts.push_str(&format!("\n{}{}", expiry[..1].to_uppercase(), &expiry[1..]));
            if entry.is_expired(now) {
                facts.push_str("; listed nowhere, reached by search alone.");
            } else {
                facts.push('.');
            }
        }
        // Resolved on the way out: a reference that names a memory shows that memory's
        // description beside it, and one that names nothing is shown as written, which is the
        // "worth writing later" marker and the typo both.
        if !entry.references.is_empty() {
            let mut rendered: Vec<String> = Vec::with_capacity(entry.references.len());
            for reference in &entry.references {
                let shown = memory::render_description_for_model(reference);
                match self
                    .memories
                    .get(reference, &view_of(&self.project))
                    .await
                    .map_err(|error| tool_error("memory_read", error))?
                {
                    Some(target) => rendered.push(format!(
                        "{shown} ({})",
                        meka_base::entry::elide_description_for_index(
                            &memory::render_description_for_model(&target.description)
                        )
                    )),
                    None => rendered.push(shown),
                }
            }
            facts.push_str(&format!("\nReferences: {}", rendered.join(", ")));
        }
        let backlinks = self
            .memories
            .referenced_by(&entry.name, &view_of(&self.project))
            .await
            .map_err(|error| tool_error("memory_read", error))?;
        if !backlinks.is_empty() {
            facts.push_str(&format!(
                "\nReferenced by: {}",
                render_backlinks(&entry.name, &backlinks)
            ));
        }
        let end = offset.saturating_add(READ_BODY_MAX_CHARS).min(length);
        let page: String = body.chars().skip(offset).take(end - offset).collect();
        let rendered = if length == 0 {
            "(no body: this memory's description is all of it)".to_string()
        } else if end < length {
            format!(
                "{page}\n\n[Body truncated: characters {offset}..{end} of {length}. Continue with `offset: {end}`.]"
            )
        } else if offset == length {
            "(end of body)".to_string()
        } else {
            page
        };
        Ok(ToolOutput::text(
            format!(
                "# {}\n\n{}\n\n{caption} This is what you recorded then, not live state; verify \
                 before relying on it.{facts}\n\n{}",
                entry.name,
                memory::render_description_for_model(&entry.description),
                rendered
            ),
            false,
        ))
    }
}

/// Default number of ranked entries `memory_search` returns.
///
/// An order of magnitude below the shared `MAX_SEARCH_MATCHES`, which sized a list of grep *lines*.
/// An entry here carries a description, an excerpt and often a whole short body, so ten of them is
/// already a substantial read and a hundred would crowd out the turn that asked for them.
const DEFAULT_SEARCH_LIMIT: usize = 10;
use crate::store::memory::MAX_SEARCH_LIMIT;

/// A hit whose body is at most this long is shown in full instead of an excerpt.
///
/// Most memories are shorter than this, which is the point: the common recall becomes one round
/// trip rather than a search followed by a `memory_read` per hit.
const INLINE_BODY_MAX_CHARS: usize = 800;

/// Ceiling on a body `memory_read` renders.
///
/// Generous, because this call is how the agent deliberately spends context on one note and a
/// bound that fights that is worse than none; but both search tiers excerpt so that this is the
/// considered way to load a note in full, and a 200 KB body reaching the window through it would
/// undo the arrangement.
const READ_BODY_MAX_CHARS: usize = 16_000;

/// Ceiling on the whole rendered result, inlined bodies included.
const SEARCH_RESULT_MAX_BYTES: usize = 6_144;

/// Past this many characters a written description earns a note: the index lists it every turn,
/// and the render cap sits at 500, so one this long is spending the budget of several entries.
const DESCRIPTION_NOTE_CHARS: usize = 200;

/// How many memories a read or a delete names as referencing the one at hand before pointing at
/// the filter instead.
const BACKLINKS_SHOWN_MAX: usize = 20;

/// Fraction of an incoming description's words that must already appear in an existing memory's
/// description before the write says so.
///
/// Term overlap rather than a `bm25` threshold, because bm25 is a corpus statistic: the same pair
/// of descriptions scores differently in a store of ten and a store of ten thousand, so a fixed
/// cut-off would fire constantly in one and never in the other. Overlap means the same thing at
/// every size, and it is the thing that can be explained in the message.
const DUPLICATE_TERM_OVERLAP: f64 = 0.6;

/// Below this many words an overlap ratio is noise: two three-word descriptions sharing two words
/// are usually unrelated notes that both mention the same noun.
const DUPLICATE_MIN_TERMS: usize = 3;

/// Which tier answered, so the result can say so.
///
/// Stated in the output rather than kept internal: a prefix or edit-distance answer is a *guess*
/// about what the caller meant, and a model that cannot tell it apart from an exact hit will
/// report the guess as a recalled fact.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Tier {
    Exact,
    Prefix,
    Substring,
    Fuzzy,
}

impl From<crate::store::memory::SearchTier> for Tier {
    fn from(tier: crate::store::memory::SearchTier) -> Self {
        match tier {
            crate::store::memory::SearchTier::Exact => Self::Exact,
            crate::store::memory::SearchTier::Prefix => Self::Prefix,
            crate::store::memory::SearchTier::Substring => Self::Substring,
        }
    }
}

impl Tier {
    fn preamble(self) -> &'static str {
        match self {
            Tier::Exact => "",
            Tier::Prefix => {
                "No exact matches. These are prefix matches, so treat them as \
                             near-misses rather than what you asked for.\n\n"
            }
            Tier::Substring => {
                "No word matches. These contain what you asked for as a literal \
                             substring, which is how text the word splitter does not divide \
                             (Chinese, Japanese, Thai, an identifier, a serial number) is found.\n\n"
            }
            Tier::Fuzzy => {
                "No full-text matches. These are the closest memory names and \
                            descriptions by spelling, so they may be unrelated.\n\n"
            }
        }
    }
}

pub(super) struct MemorySearchTool {
    pub(crate) memories: Arc<MemoryStore>,
    /// The session's project, read per call so a move mid-session changes what the next call
    /// sees.
    pub(crate) project: crate::session::SharedProject,
}

impl MemorySearchTool {
    /// The last-resort tier: rank by how close a query term comes to a word in each memory's name
    /// or description. Runs only when full-text matching found nothing at all, so its cost is paid
    /// on a query that was otherwise going to return an empty result.
    ///
    /// Names and descriptions only, because that is all the index carries. Substring matching,
    /// which needs the body too, is [`crate::store::memory::MemoryStore::substring_search`] and
    /// runs as its own tier ahead of this one.
    fn fuzzy_by_spelling(
        index: &[memory::Memory],
        terms: &[String],
        limit: usize,
    ) -> (Vec<(usize, memory::Memory)>, usize) {
        let mut scored: Vec<(usize, memory::Memory)> = Vec::new();
        for entry in index.iter() {
            let haystack = format!("{} {}", entry.name, entry.description).to_lowercase();
            let mut best = usize::MAX;
            for term in terms {
                let threshold = crate::tools::fuzzy_threshold(term);
                // Hoisted: invariant across the word loop, and the pre-filter below exists to be
                // O(1) per pair.
                let term_chars = term.chars().count();
                for word in haystack.split(|c: char| !c.is_alphanumeric() && c != '_') {
                    if word.is_empty() {
                        continue;
                    }
                    // Two strings whose lengths differ by more than the threshold cannot be
                    // within it, so this rejects them without building the matrix: a pasted blob
                    // (a stack trace, base64, a URL) is exactly what reaches this code, and a
                    // matrix per stored name would run for minutes on a runtime worker.
                    //
                    // Counted in characters, because `fuzzy_threshold` and `edit_distance` both
                    // are; `len()` measures bytes, which is the same number only for ASCII, and
                    // `東京都` against a stored `東京` is one edit and three bytes apart.
                    if term_chars.abs_diff(word.chars().count()) > threshold {
                        continue;
                    }
                    let distance = crate::tools::edit_distance(term, word);
                    if distance <= threshold {
                        best = best.min(distance);
                    }
                }
            }
            if best != usize::MAX {
                scored.push((best, entry.clone()));
            }
        }
        scored.sort_by(|left, right| {
            left.0
                .cmp(&right.0)
                .then_with(|| left.1.name.cmp(&right.1.name))
        });
        // Returned alongside the cut list, because everything past `limit` is something the caller
        // is not being shown, and it matters more here than in the ranked tier: the tie-break is
        // alphabetical and forty candidates can sit at one distance.
        let candidates = scored.len();
        scored.truncate(limit);
        (scored, candidates)
    }
}

#[async_trait]
impl Tool for MemorySearchTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "memory_search".to_string(),
            description: "Search saved memories, including those the context index leaves out. Supply alternative phrasings together in `queries`; matching is case-insensitive and handles word endings. `referencing`, `unverified` and `expired` narrow a search, or list memories on their own when no query is given.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "queries": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "One or more phrasings of what you are looking for. Include synonyms when you do not remember the wording. Optional when a filter is given."
                    },
                    "referencing": {
                        "type": "string",
                        "description": "Only memories whose references name this: a memory name, path, URL or id, matched whole."
                    },
                    "unverified": {
                        "type": "string",
                        "description": "Only memories not verified within this long, e.g. '90d' or '6months'."
                    },
                    "expired": {
                        "type": "boolean",
                        "default": false,
                        "description": "Only memories whose expiry has passed."
                    },
                    "tier": {
                        "type": "string",
                        "enum": ["global", "project"],
                        "description": "Only one tier: global, or the session's project. Default: both the session sees."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_SEARCH_LIMIT,
                        "default": DEFAULT_SEARCH_LIMIT,
                        "description": format!("Maximum memories to return. Default: {DEFAULT_SEARCH_LIMIT}.")
                    }
                },
                "required": []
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
        // "Missing" is for a parameter that is not there; a parameter that is there but yields
        // nothing searchable is a different mistake with a different fix, and reporting it as
        // missing sends the caller looking for a bug in how it built the call.
        let queries: Option<Vec<String>> = string_or_list(&input, "queries", "memory_search")?;
        let session_view = view_of(&self.project);
        let tier = parse_tier(&input, "memory_search")?;
        let view = match tier {
            None => session_view.clone(),
            Some(memory::Tier::Global) => MemoryView::Global,
            Some(memory::Tier::Project) => match session_view.project() {
                "" => {
                    return Err(tool_error(
                        "memory_search",
                        "this session has no project; omit `tier` or use `global`",
                    ));
                }
                project => MemoryView::Project(project.to_string()),
            },
        };
        // A global memory is marked as such where the session is on a project, since which tier a
        // hit is in decides where a correction to it goes.
        let mark_global = !session_view.project().is_empty();
        let filter = crate::store::memory::MemoryFilter {
            view,
            referencing: optional_str(&input, "referencing", "memory_search")?
                .map(|target| target.trim().to_string()),
            unverified_for: match optional_str(&input, "unverified", "memory_search")? {
                None => None,
                Some(window) => {
                    Some(memory::parse_unverified_window(window).map_err(|message| {
                        tool_error("memory_search", format!("'unverified': {message}"))
                    })?)
                }
            },
            expired: super::util::optional_bool(&input, "expired", "memory_search")?
                .unwrap_or(false),
        };
        let queries = queries.unwrap_or_default();
        if queries.is_empty() && filter.is_empty() && tier.is_none() {
            return Err(MekaError::ToolExecution {
                tool_name: "memory_search".to_string(),
                message: "give 'queries', or one of 'referencing', 'unverified', 'expired' and \
                          'tier'"
                    .to_string(),
            });
        }
        let described = describe_selection(&filter, tier);
        let limit = super::util::optional_count(&input, "limit", "memory_search")?
            .unwrap_or(DEFAULT_SEARCH_LIMIT)
            .clamp(1, MAX_SEARCH_LIMIT);

        let store = self.memories.as_ref();
        let now = std::time::SystemTime::now();
        // A filter and no words is a listing, in index order: every row matched the filter
        // equally, so there is no relevance to rank by.
        if queries.is_empty() {
            let results = store
                .filtered(&filter, limit)
                .await
                .map_err(|error| tool_error("memory_search", error))?;
            if results.hits.is_empty() {
                return Ok(ToolOutput::text(
                    format!("No memories {}.", described.as_deref().unwrap_or_default()),
                    false,
                ));
            }
            return Ok(ToolOutput::text(
                render_hits(
                    Tier::Exact,
                    ScannedTerms {
                        found: &[],
                        missed: &[],
                        beside_words: false,
                    },
                    &results,
                    limit,
                    now,
                    described.as_deref(),
                    mark_global,
                ),
                false,
            ));
        }
        let Some(found) = store
            .find(&queries, &filter, limit)
            .await
            .map_err(|error| tool_error("memory_search", error))?
        else {
            return Err(MekaError::ToolExecution {
                tool_name: "memory_search".to_string(),
                message: "'queries' contained no searchable words; try different wording"
                    .to_string(),
            });
        };
        let crate::store::memory::Found {
            tier,
            results,
            scanned,
            missed,
            beside_words,
            words,
        } = found;
        let tier = Tier::from(tier);

        if !results.hits.is_empty() {
            return Ok(ToolOutput::text(
                render_hits(
                    tier,
                    ScannedTerms {
                        found: &scanned,
                        missed: &missed,
                        beside_words,
                    },
                    &results,
                    limit,
                    now,
                    described.as_deref(),
                    mark_global,
                ),
                false,
            ));
        }

        // Only now is the whole listing loaded: the tiers above answer from SQL, and this one is
        // the last resort that has to scan. The listing rather than the index, so a memory the
        // index leaves out is still found by its spelling, under the same filter.
        let listing = self
            .memories
            .list(&filter)
            .await
            .map_err(|error| tool_error("memory_search", error))?;
        let (fuzzy, candidates) = Self::fuzzy_by_spelling(&listing, &words, limit);
        if fuzzy.is_empty() {
            return Ok(ToolOutput::text(
                format!(
                    "No memories matched {queries:?}{}. Try broader words, or several phrasings \
                     of the same idea in one call.",
                    if filter.is_empty() {
                        String::new()
                    } else {
                        format!(" {}", describe_filter(&filter))
                    }
                ),
                false,
            ));
        }
        Ok(ToolOutput::text(
            render_fuzzy(&fuzzy, candidates, now),
            false,
        ))
    }
}

/// What the substring scan did for the terms the index cannot match, for the result to state:
/// the model reads which part of its query was answered how, and never that a term matched when
/// no memory holds it.
struct ScannedTerms<'a> {
    /// Terms some memory holds as a literal substring.
    found: &'a [String],
    /// Terms no memory holds.
    missed: &'a [String],
    /// Whether the rest of the query was matched through the index, so the note can say so.
    beside_words: bool,
}

fn quoted_list(terms: &[String]) -> String {
    terms
        .iter()
        .map(|term| format!("'{term}'"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The filter and the tier a search named, as one phrase for its preamble, or `None` when the
/// call named neither and the hits need no qualifying.
fn describe_selection(
    filter: &crate::store::memory::MemoryFilter,
    tier: Option<memory::Tier>,
) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    if !filter.is_empty() {
        parts.push(describe_filter(filter));
    }
    match (tier, &filter.view) {
        (Some(memory::Tier::Global), _) => parts.push("in the global tier".to_string()),
        (Some(memory::Tier::Project), MemoryView::Project(project)) => {
            parts.push(format!("in project '{project}'"));
        }
        _ => {}
    }
    (!parts.is_empty()).then(|| parts.join(", "))
}

/// Parse the optional `tier` of a memory tool call.
fn parse_tier(input: &serde_json::Value, tool: &str) -> Result<Option<memory::Tier>> {
    optional_str(input, "tier", tool)?
        .map(|raw| {
            raw.trim()
                .parse::<memory::Tier>()
                .map_err(|message| tool_error(tool, message))
        })
        .transpose()
}

/// What a filter selected, for a header or a "nothing" line: "referencing 'x'", "not verified
/// in 90 days", "expired", joined with "and".
fn describe_filter(filter: &crate::store::memory::MemoryFilter) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(target) = &filter.referencing {
        parts.push(format!("referencing '{target}'"));
    }
    if let Some(window) = filter.unverified_for {
        parts.push(format!(
            "not verified in {}",
            meka_base::text::format_duration_words(window)
        ));
    }
    if filter.expired {
        parts.push("expired".to_string());
    }
    parts.join(" and ")
}

/// The memories that reference one, capped so a hub does not spend a read's whole result on its
/// backlinks; the filter reaches the rest.
fn render_backlinks(name: &str, backlinks: &[(String, String)]) -> String {
    let shown: Vec<String> = backlinks
        .iter()
        .take(BACKLINKS_SHOWN_MAX)
        .map(|(name, description)| {
            format!(
                "{} ({})",
                memory::render_description_for_model(name),
                meka_base::entry::elide_description_for_index(
                    &memory::render_description_for_model(description)
                )
            )
        })
        .collect();
    let more = backlinks.len().saturating_sub(BACKLINKS_SHOWN_MAX);
    if more > 0 {
        format!(
            "{}, and {more} more; `memory_search` with `referencing: '{name}'` lists them",
            shown.join(", ")
        )
    } else {
        shown.join(", ")
    }
}

/// Render ranked hits: one entry per memory, with its body inlined when short enough. With a
/// `filter`, the header names it; with no words behind the result, the order is the index's.
fn render_hits(
    tier: Tier,
    scanned: ScannedTerms<'_>,
    results: &SearchResults,
    limit: usize,
    now: std::time::SystemTime,
    described: Option<&str>,
    mark_global: bool,
) -> String {
    let hits = &results.hits;
    let mut out = String::from(tier.preamble());
    if !scanned.found.is_empty() {
        out.push_str(&format!(
            "{} matched as a literal substring, which is how text the word splitter does not \
             divide is found{}.\n\n",
            quoted_list(scanned.found),
            if scanned.beside_words {
                "; the other terms matched through the index"
            } else {
                ""
            }
        ));
    }
    if !scanned.missed.is_empty() {
        out.push_str(&format!(
            "No memory holds {}.\n\n",
            quoted_list(scanned.missed)
        ));
    }
    // The number of *matches*, not the number rendered. Reporting the truncated length as the
    // total reads as "this is everything that matched", which is how a full store becomes a
    // confidently incomplete answer.
    // A listing's hits carry no score, which is what tells it from a search here: "3 memories
    // referencing 'x', most important first" against "3 matching memories referencing 'x', most
    // relevant first".
    let listing = hits.iter().all(|hit| hit.score == 0.0);
    out.push_str(&format!(
        "{}{} {}{}{}, {}:\n\n",
        if results.pool_exhausted {
            "at least "
        } else {
            ""
        },
        results.matched,
        if listing { "" } else { "matching " },
        if results.matched == 1 {
            "memory"
        } else {
            "memories"
        },
        match described {
            Some(described) => format!(" {described}"),
            None => String::new(),
        },
        if listing {
            "most important first"
        } else {
            "most relevant first"
        }
    ));
    let mut shown = 0;
    let mut budget_bound = false;
    for hit in hits {
        let mut entry = String::new();
        entry.push_str(&format!(
            "- **{}** (p{}{}, created {}{}{}, read {}x)\n",
            hit.name,
            hit.priority,
            if mark_global && hit.project.is_empty() {
                ", global"
            } else {
                ""
            },
            memory::render_age(hit.created, now),
            // The verification only when there was one, as `memory_read`'s caption says it.
            if hit.verified != hit.created {
                format!(", verified {}", memory::render_age(hit.verified, now))
            } else {
                String::new()
            },
            match hit.expires {
                Some(expires) => format!(", {}", memory::render_expiry(expires, now)),
                None => String::new(),
            },
            hit.read_count
        ));
        // Elided, like every other rendered description: descriptions are unbounded at parse time,
        // and the always-emit-the-first-entry rule below would otherwise let one memory spend the
        // whole turn's budget on its description alone.
        entry.push_str(&format!(
            "  {}\n",
            meka_base::entry::elide_description_for_index(&memory::render_description_for_model(
                &hit.description
            ))
        ));
        let body = hit.body.trim();
        if !body.is_empty() {
            // The whole body when it is short, which most are: that turns the common recall into
            // one call instead of a search plus a `memory_read` per hit. Otherwise the excerpt
            // around the match, which is what a follow-up read is for.
            //
            // The excerpt is clipped as well as excerpted: `snippet()` bounds by tokens, not
            // bytes, and `unicode61` makes a whole CJK paragraph, a base64 blob or one unbroken
            // path a single token, so the "excerpt" can be the entire column.
            let rendered = if body.chars().count() <= INLINE_BODY_MAX_CHARS {
                memory::render_for_model(body)
            } else {
                format!(
                    "… {} …",
                    memory::render_for_model(&meka_base::text::clip_chars(
                        &hit.excerpt,
                        INLINE_BODY_MAX_CHARS
                    ))
                )
            };
            for line in rendered.lines() {
                entry.push_str(&format!("  {line}\n"));
            }
        }
        entry.push('\n');

        // Always emit the first entry: one pathological memory longer than the budget should still
        // be visible rather than collapsing the result to a bare count.
        if shown > 0 && out.len() + entry.len() > SEARCH_RESULT_MAX_BYTES {
            budget_bound = true;
            break;
        }
        out.push_str(&entry);
        shown += 1;
    }

    // Against `matched`, not `hits.len()`: entries dropped by `limit` and entries dropped by the
    // byte budget are both things the caller is not seeing, and counting only the latter would
    // understate the remainder by exactly the amount `limit` removed.
    let hidden = results.matched.saturating_sub(shown);
    if hidden > 0 {
        // Hedged for the same reason the header is: `matched` is capped at the candidate pool, so
        // once the pool is full this number is a floor, not a count.
        //
        // The remedy names the constraint that bound, and only one that can work: a `limit` above
        // the maximum is clamped on the way in, so "raise `limit`" at the ceiling, or when the
        // byte budget did the cutting, returns the identical result.
        out.push_str(&format!(
            "{}{hidden} further match(es) not shown here{}\n",
            if results.pool_exhausted {
                "at least "
            } else {
                ""
            },
            if budget_bound {
                "; the result hit its size limit, so narrow the query."
            } else if limit >= MAX_SEARCH_LIMIT {
                "; `limit` is already at its maximum, so narrow the query."
            } else {
                "; raise `limit` or narrow the query."
            }
        ));
    }
    out.push_str("Call `memory_read` for the full text of any of these.");
    out
}

/// Render the spelling-distance tier. These carry no body: they are candidates, not answers, and
/// padding a guess with content invites it to be read as one.
fn render_fuzzy(
    scored: &[(usize, memory::Memory)],
    candidates: usize,
    now: std::time::SystemTime,
) -> String {
    let mut out = String::from(Tier::Fuzzy.preamble());
    let mut rendered_count = 0;
    for (shown, (_, entry)) in scored.iter().enumerate() {
        // Budgeted like `render_hits`, and elided like every other index line: descriptions are
        // not bounded at parse time, and this is the tier that is explicitly "candidates, not
        // answers".
        let line = format!(
            "- **{}** (p{}, created {}, read {}x): {}\n",
            entry.name,
            entry.priority,
            memory::render_age(entry.created_at, now),
            entry.read_count,
            meka_base::entry::elide_description_for_index(&memory::render_description_for_model(
                &entry.description
            ))
        );
        if shown > 0 && out.len() + line.len() > SEARCH_RESULT_MAX_BYTES {
            break;
        }
        out.push_str(&line);
        rendered_count += 1;
    }
    // This tier truncates in two places (`limit` in `fuzzy_by_spelling` and the byte budget
    // above), and the tie-break past `limit` is alphabetical, which is arbitrary enough that not
    // saying so is the difference between a shortlist and a wrong answer.
    let hidden = candidates.saturating_sub(rendered_count);
    if hidden > 0 {
        out.push_str(&format!(
            "\n{hidden} further candidate(s) scored the same or worse and are not shown.\n"
        ));
    }
    out.push_str("\nCall `memory_read` to see whether one of these is what you meant.");
    out
}

pub(super) struct MemoryDeleteTool {
    pub(crate) memories: Arc<MemoryStore>,
    /// The session's project, read per call so a move mid-session changes what the next call
    /// sees.
    pub(crate) project: crate::session::SharedProject,
}

#[async_trait]
impl Tool for MemoryDeleteTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "memory_delete".to_string(),
            description: "Delete a saved memory permanently. Use when something you recorded has \
                turned out to be wrong or no longer applies. To revise a memory rather than drop \
                it, call memory_write with the same name instead."
                .to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "Name of the memory to delete."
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
        let name = require_str(&input, "name", "memory_delete")?;
        let name = name.as_str();
        memory::validate_memory_lookup(name).map_err(|message| MekaError::ToolExecution {
            tool_name: "memory_delete".to_string(),
            message,
        })?;

        // Asked before the delete, so the answer is what pointed at the row while it existed;
        // the references themselves stay where they are, as markers of a fact to revisit.
        let backlinks = self
            .memories
            .referenced_by(name, &view_of(&self.project))
            .await
            .map_err(|error| tool_error("memory_delete", error))?;

        // One `DELETE`, and the row carries its own read counts away with it. Separate steps
        // against a second table keyed by name let the doors disagree twice: one leaks the counters
        // the others clear, and one refuses a file the others remove.
        let Some(removed) = self
            .memories
            .delete(name, &view_of(&self.project))
            .await
            .map_err(|error| tool_error("memory_delete", error))?
        else {
            return Err(tool_error(
                "memory_delete",
                meka_base::text::no_entry_named("memory", name),
            ));
        };

        tracing::info!("deleted memory '{name}'");
        let mut text = format!("Deleted memory '{name}'.");
        if !backlinks.is_empty() {
            text.push_str(&format!(
                " Still referenced by {}; revisit those.",
                render_backlinks(name, &backlinks)
            ));
        }
        // The frontend's one chance to show what the note said: the row is gone and no history
        // table holds it.
        Ok(ToolOutput::text(text, false).with_metadata(
            meka_base::frontend::ToolOutputMetadata::Diff {
                path: None,
                old_text: Some(memory::export_memory(&removed)),
                new_text: None,
            },
        ))
    }
}

#[cfg(test)]
mod tests;
