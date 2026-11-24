//! The two registry meta-tools. `tool_load` makes a deferred tool's full schema visible to the
//! model on subsequent turns: the active tool set is derived by scanning the conversation for its
//! successful calls ([`crate::tools::load_tool::extract_loaded_tool_names_from_events`]), so its
//! `execute` only renders the description and schema as `tool_result` text and never mutates the
//! registry. `tool_search` finds a tool by keyword across names and descriptions, deferred ones
//! included. Both say what a call would do at the session's live level, through the door dispatch
//! uses, so a model never loads a tool only to find the call refused.

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, RwLock, Weak},
};

use async_trait::async_trait;
use meka_base::{
    conversation::{ContentBlock, Event, Message, ToolResultContent},
    error::{MekaError, Result},
    permission::{Permission, SharedPermission},
};

use super::{
    Admission, LOAD_TOOL_NAME, SEARCH_TOOL_NAME, TOOL_SEARCH_MAX_RESULTS, Tool, ToolOutput,
    admit_tool_call,
    registry::{is_carried_by_wire, not_carried_refusal, wire_delivery},
    util::{require_str, string_or_list},
};
use crate::provider::{DeferredToolDelivery, ToolDefinition, load_door, search_tool_parameters};

type ToolSet = Weak<RwLock<super::registry::Registered>>;
type DeferredSet = Weak<RwLock<HashSet<String>>>;

/// Meta-tool that makes a deferred tool's schema visible for use. Held by the
/// [`super::ToolRegistry`] like any other tool, so the same `Arc` lifecycle applies. The `Weak`
/// handles avoid a self-referential cycle (registry → `Arc<dyn Tool>` → `Arc<RwLock<…>>` →
/// registry).
#[derive(Clone)]
pub(super) struct LoadToolTool {
    pub(super) tools: ToolSet,
    pub(super) deferred: DeferredSet,
    /// Filled once the registry is attached to an MCP manager. Lets an unfindable name be
    /// explained by its server's state instead of reported as unknown; a server that never
    /// connected registers no tools, so `tool_load` is the first place the agent hears about it.
    pub(super) mcp_manager: Weak<std::sync::OnceLock<Weak<crate::mcp::McpClientManager>>>,
    /// The registry's `[tools.tool_permissions]` overrides, so a result states the level a call
    /// is judged against, the way `tool_catalog` computes it.
    pub(super) permission_overrides: Arc<HashMap<String, Permission>>,
    /// The session's live level and approvals switch, read at call time as dispatch reads them, so
    /// a result says what a call would do now rather than at registration.
    pub(super) permission: SharedPermission,
    /// The session's published profile, read at call time as the registry reads it: on a wire that
    /// declares its deferred tools a load answers with references the wire expands, and carries no
    /// schema text of its own.
    pub(super) profile: Arc<std::sync::OnceLock<crate::provider::PublishedProfile>>,
}

impl LoadToolTool {
    /// The message for a name that resolved to nothing: the edit-distance hint when a registered
    /// name is close, else the keyword matches for the name, so a model that typed a bare word gets
    /// the tools that word finds rather than a dead end.
    fn not_registered(
        &self,
        name: &str,
        tools: &Arc<RwLock<super::registry::Registered>>,
    ) -> String {
        let hint = self.near_miss_hint(name, tools);
        let mut message = format!(
            "Error: tool '{name}' is not registered.{hint} Check the names listed under `[Tool \
             discovery]` in the conversation context, or search with `{SEARCH_TOOL_NAME}`."
        );
        if hint.is_empty() {
            let registered = self.carried_tools(tools);
            let deferred = deferred_names(&self.deferred);
            if let Some((matches, _)) = render_search(
                &registered,
                &deferred,
                &self.permission_overrides,
                &self.permission,
                name,
            ) {
                message.push_str("\n\n");
                message.push_str(&matches);
            }
        }
        message
    }

    /// The registered tools this session's wire carries: what a search may answer with.
    fn carried_tools(
        &self,
        tools: &Arc<RwLock<super::registry::Registered>>,
    ) -> Vec<Arc<dyn Tool>> {
        meka_base::sync::read(tools)
            .iter()
            .filter(|entry| is_carried_by_wire(&self.profile, &entry.definition.name))
            .map(|entry| Arc::clone(&entry.tool))
            .collect()
    }

    /// The state of the MCP server behind `name`, when the name is unfindable *because* its
    /// server isn't connected. `None` for every other reason, leaving the generic message.
    async fn unavailable_server_reason(&self, name: &str) -> Option<String> {
        let slot = self.mcp_manager.upgrade()?;
        let manager = slot.get()?.upgrade()?;
        manager.unavailable_tool_reason(name).await
    }

    /// `" Did you mean …?"` against the registry, for a name that resolved to nothing. Takes the
    /// already-upgraded handle so the caller's read lock discipline stays in one place.
    fn near_miss_hint(
        &self,
        name: &str,
        tools: &std::sync::Arc<RwLock<super::registry::Registered>>,
    ) -> String {
        let registered: Vec<String> = meka_base::sync::read(tools)
            .names()
            .filter(|name| is_carried_by_wire(&self.profile, name))
            .map(str::to_string)
            .collect();
        crate::tools::did_you_mean_hint(name, registered.iter().map(String::as_str))
    }
}

#[async_trait]
impl Tool for LoadToolTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: LOAD_TOOL_NAME.to_string(),
            description: "Load schemas by exact tool name or a list of names. Resolved schemas \
                are available on your next model request within this turn. The result reports \
                permission eligibility; loading does not grant permission to execute."
                .to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "name": {
                        "type": ["string", "array"],
                        "items": {"type": "string"},
                        "description": format!(
                            "Exact name of the tool to load, or an array of up to {} names.",
                            crate::tools::MAX_LOAD_TOOL_BATCH,
                        ),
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
        // The live door reads by the one rule every list is read by, refusing an entry that is
        // not a name; `load_tool_names` below reads the same call the way it reads a recorded one.
        let Some(asked) = string_or_list(&input, "name", LOAD_TOOL_NAME)? else {
            return Err(MekaError::ToolExecution {
                tool_name: LOAD_TOOL_NAME.to_string(),
                message: "missing 'name' parameter".to_string(),
            });
        };
        if asked.is_empty() {
            return Err(MekaError::ToolExecution {
                tool_name: LOAD_TOOL_NAME.to_string(),
                message: "'name' names no tool; give a name or a list of names".to_string(),
            });
        }
        let names = crate::tools::load_tool_names(&input);

        let Some(tools) = self.tools.upgrade() else {
            return Ok(ToolOutput::text(
                "Error: tool registry is no longer available.".to_string(),
                true,
            ));
        };

        let delivery = wire_delivery(&self.profile);
        let declares = delivery.declares();
        let mut sections: Vec<String> = Vec::new();
        let mut references: Vec<ToolResultContent> = Vec::new();
        let mut resolved = 0usize;
        let mut unresolved = 0usize;
        for name in &names {
            let tool = meka_base::sync::read(&tools)
                .get(name)
                .map(|entry| Arc::clone(&entry.tool));

            let Some(tool) = tool else {
                unresolved += 1;
                sections.push(match self.unavailable_server_reason(name).await {
                    Some(reason) => reason,
                    None => self.not_registered(name, &tools),
                });
                continue;
            };
            if !is_carried_by_wire(&self.profile, name) {
                unresolved += 1;
                sections.push(not_carried_refusal(name));
                continue;
            }
            let definition = tool.definition();

            // A tool that is not deferred is already in the active set, so this is a no-op success:
            // the scanner records a name that was already there.
            let is_deferred = self
                .deferred
                .upgrade()
                .map(|d| meka_base::sync::read(&d).contains(name))
                .unwrap_or(false);

            resolved += 1;
            // Stated for an active tool as well: "call it directly" without the level would send
            // the model into a refusal `tool_search` would have named.
            let status = callability(
                name,
                crate::tools::effective_permission(
                    &self.permission_overrides,
                    name,
                    tool.required_permission(),
                ),
                tool.runs_outside_confinement(),
                &self.permission,
            );
            if !is_deferred {
                sections.push(format!(
                    "Tool '{name}' is already in the API catalog and {status}."
                ));
                continue;
            }
            if declares {
                references.push(ToolResultContent::ToolReference {
                    tool_name: name.clone(),
                });
                continue;
            }

            let schema = serde_json::to_string_pretty(&definition.parameters)
                .unwrap_or_else(|_| definition.parameters.to_string());
            sections.push(format!(
                "# {}\n\nThis tool {}.\n\n{}\n\n## Schema\n\n```json\n{}\n```",
                name, status, definition.description, schema,
            ));
        }

        // Say so when the cap bit. Loading 10 of 15 while reporting success would leave the model
        // believing it holds five schemas it has never seen, which is the exact failure this tool's
        // advisories exist to prevent.
        let dropped = crate::tools::requested_tool_names(&input)
            .len()
            .saturating_sub(names.len());
        // The wire expands a reference into the definition where the result sits, and takes a
        // result made of references alone: text beside one is rejected ("Tool definitions/code
        // execution functions cannot be mixed with other content"). So a load the references can
        // answer says nothing else, and one they cannot (a name that resolved to nothing, a batch
        // past the cap) loads nothing and says why, as an error so no name is recorded as loaded.
        if !references.is_empty() {
            if unresolved == 0 && dropped == 0 {
                let mut output = ToolOutput::text(String::new(), false);
                output.content = references;
                return Ok(output);
            }
            let door = load_door(delivery.loads_by_search());
            let remedy = if dropped > 0 {
                format!(
                    "Nothing was loaded: a call loads at most {} names. Call `{door}` again with \
                     at most that many.",
                    crate::tools::MAX_LOAD_TOOL_BATCH
                )
            } else {
                format!(
                    "Nothing was loaded. Call `{door}` again with the names that are registered."
                )
            };
            sections.push(remedy);
            return Ok(ToolOutput::text(sections.join("\n\n---\n\n"), true));
        }
        let capped = if dropped > 0 {
            format!(
                " Only the first {} names were loaded; {} more were not. Call `tool_load` again \
                 for those.",
                crate::tools::MAX_LOAD_TOOL_BATCH,
                dropped,
            )
        } else {
            String::new()
        };
        // A completely failed load must not promise schemas on the next request.
        let body = if resolved == 0 {
            sections.join("\n\n---\n\n")
        } else {
            format!(
                "{}\n\nResolved schemas are available on your next model request within this turn. \
                 Loading does not grant permission to execute.{}",
                sections.join("\n\n---\n\n"),
                capped,
            )
        };
        // Errors are reported per name, but the call only *fails* when nothing resolved: a batch
        // that loaded three of four tools must stay non-error so the three are recorded as active.
        Ok(ToolOutput::text(body, resolved == 0))
    }
}

/// Meta-tool that finds a tool by keyword, and loads by name where the wire's own search item has
/// one door for both.
pub(super) struct ToolSearchTool {
    /// The loader this search answers `names` through, and whose handles it searches with: the
    /// Responses wire's search item takes `names` where Meka's function tool takes `tool_load`.
    pub(super) loader: LoadToolTool,
}

#[async_trait]
impl Tool for ToolSearchTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: SEARCH_TOOL_NAME.to_string(),
            description: format!(
                "Search every registered tool by keyword, deferred tools included: the words in \
                 `query` are matched against tool names and descriptions, near misses tolerated, \
                 best matches first, up to {TOOL_SEARCH_MAX_RESULTS} per call. Each result says \
                 whether your current permission level allows a call and whether the tool is \
                 deferred. Use `tool_load` when its schema is absent from the API catalog."
            ),
            // Read at call time, as dispatch reads it for the advisory: the shape is the wire's.
            parameters: search_tool_parameters(wire_delivery(&self.loader.profile)),
            ..Default::default()
        }
    }

    fn required_permission(&self) -> Permission {
        Permission::Read
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        context: crate::tools::ToolContext,
    ) -> Result<ToolOutput> {
        let delivery = wire_delivery(&self.loader.profile);
        // Where the endpoint's own search item is the one door that loads, a call naming tools is
        // a load, whatever else it says; elsewhere `names` is not declared and `tool_load` loads.
        if delivery == DeferredToolDelivery::Searched
            && let Some(names) = string_or_list(&input, "names", SEARCH_TOOL_NAME)?
            && !names.is_empty()
        {
            return self
                .loader
                .execute(serde_json::json!({ "name": names }), context)
                .await;
        }
        // `require_str` refuses a missing or blank query, so the matcher never sees an empty one.
        let query = require_str(&input, "query", SEARCH_TOOL_NAME)?
            .trim()
            .to_string();
        let Some(tools) = self.loader.tools.upgrade() else {
            return Ok(ToolOutput::text(
                "Error: tool registry is no longer available.".to_string(),
                true,
            ));
        };
        let registered = self.loader.carried_tools(&tools);
        let deferred = deferred_names(&self.loader.deferred);
        let Some((text, matched_deferred)) = render_search(
            &registered,
            &deferred,
            &self.loader.permission_overrides,
            &self.loader.permission,
            &query,
        ) else {
            return Ok(ToolOutput::text(
                format!("No tool matches '{query}'."),
                true,
            ));
        };
        // On a wire that declares its deferred tools, every deferred match is loaded with the
        // answer, as a reference the wire expands into the definition: a search is then one round
        // trip, not two. The references stand alone, since the wire rejects text beside them; an
        // active match is in the model's catalog already.
        if delivery.declares() && !matched_deferred.is_empty() {
            let mut output = ToolOutput::text(String::new(), false);
            output.content = matched_deferred
                .into_iter()
                .map(|tool_name| ToolResultContent::ToolReference { tool_name })
                .collect();
            return Ok(output);
        }
        Ok(ToolOutput::text(text, false))
    }
}

/// The names a registry currently defers, or none once the registry is gone.
fn deferred_names(deferred: &DeferredSet) -> HashSet<String> {
    deferred
        .upgrade()
        .map(|set| meka_base::sync::read(&set).clone())
        .unwrap_or_default()
}

/// What the permission door says about a call of `name` now, in one clause: the decision is
/// `admit_tool_call`'s, the same door dispatch and the checkpoint use. Only the wording
/// distinguishes the door's two reasons, by the same `allows` it consulted: a level the call is
/// above, or a boundary `workspace` cannot apply to a tool that runs outside Meka's confinement.
///
/// "Allowed" and "would need", not "runs" and "is submitted": a tool may still refuse on its own
/// terms once called (a shell with no sandbox, a path outside the roots), and those doors take the
/// arguments, which a search does not have.
fn callability(
    name: &str,
    required: Permission,
    unconfinable: bool,
    permission: &SharedPermission,
) -> String {
    let level = permission.get();
    let approvals = permission.approvals();
    let reason = if level.allows(required) {
        format!("cannot be confined at `{level}`")
    } else {
        format!("is above your level (requires `{required}`, you are at `{level}`)")
    };
    match admit_tool_call(name, required, level, approvals, unconfinable) {
        Admission::Run => "is allowed at your level".to_string(),
        Admission::Ask => format!("{reason}; a call would need the user's approval"),
        Admission::Refuse(_) => format!("{reason}; a call is refused"),
    }
}

/// Points a query that is a tool's whole name, or its final `__` segment, earns on top of its
/// terms: past every keyword score a query of that many terms can reach, so the tool asked for by
/// name is first however many longer names share its words, and never cut by the result limit.
const EXACT_NAME_SCORE: usize = 1_000;
const EXACT_SEGMENT_SCORE: usize = 500;
/// Points a query term earns against a name or a description, by how it matched: a whole word, a
/// substring, or a word within [`crate::tools::fuzzy_threshold`] edits. A name outranks a
/// description at every rung because a name is what the model will type.
const NAME_WORD_SCORE: usize = 4;
const NAME_SUBSTRING_SCORE: usize = 3;
const NAME_NEAR_MISS_SCORE: usize = 2;
const DESCRIPTION_WORD_SCORE: usize = 2;
const DESCRIPTION_SUBSTRING_SCORE: usize = 1;
const DESCRIPTION_NEAR_MISS_SCORE: usize = 1;

/// One tool a query matched, with the score that ranks it.
struct ToolMatch {
    tool: Arc<dyn Tool>,
    definition: ToolDefinition,
    score: usize,
}

/// Every registered tool `query` matches, best first: by score descending, then the shorter name,
/// then by name.
///
/// The query is lowercased and split into terms on anything that is not a letter or a digit; a
/// tool's name and its full description (not the clipped summary) are split into words the same
/// way. A term scores by its best match against each of the two, name over description and whole
/// word over substring over near miss, and the two are not summed: the better of them is the
/// term's score. Scores sum over terms, a query that is a tool's whole name or final segment adds
/// [`EXACT_NAME_SCORE`] or [`EXACT_SEGMENT_SCORE`], and a tool qualifies above zero. The shorter
/// name breaks a tie because `get_item` and `get_account_item` earn the same words from
/// `get item`, and the shorter one is the one those words name. Shared by `tool_search` and
/// `tool_load`'s miss path: one definition of what a match is.
fn match_tools(tools: &[Arc<dyn Tool>], query: &str) -> Vec<ToolMatch> {
    let lowered = query.trim().to_lowercase();
    let terms: Vec<&str> = words_of(&lowered).collect();
    if terms.is_empty() {
        return Vec::new();
    }
    let mut matches: Vec<ToolMatch> = tools
        .iter()
        .filter_map(|tool| {
            let definition = tool.definition();
            let name = definition.name.to_lowercase();
            let description = definition.description.to_lowercase();
            let mut score: usize = terms
                .iter()
                .map(|term| term_score(term, &name, &description))
                .sum();
            if name == lowered {
                score += EXACT_NAME_SCORE;
            } else if name.rsplit("__").next() == Some(lowered.as_str()) {
                score += EXACT_SEGMENT_SCORE;
            }
            (score > 0).then(|| ToolMatch {
                tool: Arc::clone(tool),
                definition,
                score,
            })
        })
        .collect();
    matches.sort_by(|left, right| {
        right
            .score
            .cmp(&left.score)
            .then_with(|| left.definition.name.len().cmp(&right.definition.name.len()))
            .then_with(|| left.definition.name.cmp(&right.definition.name))
    });
    matches
}

/// The words of `text`: runs of letters and digits.
fn words_of(text: &str) -> impl Iterator<Item = &str> {
    text.split(|character: char| !character.is_alphanumeric())
        .filter(|word| !word.is_empty())
}

/// The better of a term's score against the name and against the description.
fn term_score(term: &str, name: &str, description: &str) -> usize {
    let against = |text: &str, whole: usize, substring: usize, near_miss: usize| -> usize {
        if words_of(text).any(|word| word == term) {
            return whole;
        }
        if text.contains(term) {
            return substring;
        }
        let threshold = crate::tools::fuzzy_threshold(term);
        // Counted in characters, as the threshold is, and banded before the matrix as every other
        // caller of `edit_distance` is: a 2 KB description is hundreds of words per tool.
        let term_chars = term.chars().count();
        if words_of(text).any(|word| {
            term_chars.abs_diff(word.chars().count()) <= threshold
                && crate::tools::edit_distance(term, word) <= threshold
        }) {
            return near_miss;
        }
        0
    };
    against(
        name,
        NAME_WORD_SCORE,
        NAME_SUBSTRING_SCORE,
        NAME_NEAR_MISS_SCORE,
    )
    .max(against(
        description,
        DESCRIPTION_WORD_SCORE,
        DESCRIPTION_SUBSTRING_SCORE,
        DESCRIPTION_NEAR_MISS_SCORE,
    ))
}

/// The `tool_search` result for `query` over `tools`, or `None` when nothing matched: the
/// `[Tool discovery]` line per match, then what a call would do now and whether the tool is
/// deferred, the top [`TOOL_SEARCH_MAX_RESULTS`] with the rest counted. Beside the text, the
/// deferred tools among the matches shown, for a wire that loads what a search finds.
fn render_search(
    tools: &[Arc<dyn Tool>],
    deferred: &HashSet<String>,
    overrides: &HashMap<String, Permission>,
    permission: &SharedPermission,
    query: &str,
) -> Option<(String, Vec<String>)> {
    let matches = match_tools(tools, query);
    if matches.is_empty() {
        return None;
    }
    let shown = matches.len().min(TOOL_SEARCH_MAX_RESULTS);
    let mut out = format!("Tools matching '{query}':\n");
    let mut matched_deferred = Vec::new();
    for found in matches.iter().take(shown) {
        let name = &found.definition.name;
        if deferred.contains(name) {
            matched_deferred.push(name.clone());
        }
        let required =
            crate::tools::effective_permission(overrides, name, found.tool.required_permission());
        let summary = meka_base::text::short_description(&found.definition.description);
        let status = callability(
            name,
            required,
            found.tool.runs_outside_confinement(),
            permission,
        );
        out.push_str(&format!("- **{name}** (level `{required}`)"));
        if !summary.is_empty() {
            out.push_str(&format!(": {summary}"));
        }
        out.push_str(&format!("\n  {status}"));
        if deferred.contains(name) {
            out.push_str(
                "; deferred: use `tool_load` if its schema is absent from the API catalog",
            );
        }
        out.push('\n');
    }
    let hidden = matches.len() - shown;
    if hidden > 0 {
        out.push_str(&format!("\n{hidden} more match; narrow the query.\n"));
    }
    Some((out, matched_deferred))
}

/// Walk events and collect the names of tools loaded via successful `tool_load` calls and the
/// tool references in successful results, which is how a declaring wire's `tool_search` loads.
/// The only door for this question: a scan of the materialized slice cannot see a load whose
/// exchange a compaction has summarized away or a repair has emptied, so this clears the pending
/// uses inside the summarized window, whose results are below the view's logical start, and at
/// the boundary absorbs [`Event::CompactBoundary::loaded_tools_snapshot`] under an appending
/// `delivery`, whose array carries a load, or forgets every earlier load under a declaring one,
/// whose references carried them and went with the window.
///
/// Returns names in load order, de-duplicated, so a resumed conversation builds the array its
/// live turns built rather than one in the registry's order.
pub(crate) fn extract_loaded_tool_names_from_events(
    events: &[Event],
    delivery: DeferredToolDelivery,
) -> Vec<String> {
    use std::collections::HashMap;
    let mut loaded: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut pending: HashMap<String, Vec<String>> = HashMap::new();

    let absorb = |message: &Message,
                  pending: &mut HashMap<String, Vec<String>>,
                  seen: &mut HashSet<String>,
                  loaded: &mut Vec<String>| {
        for block in &message.content {
            match block {
                ContentBlock::ToolUse {
                    id, name, input, ..
                } if name == crate::tools::LOAD_TOOL_NAME => {
                    let names = crate::tools::load_tool_names(input);
                    if !names.is_empty() {
                        pending.insert(id.clone(), names);
                    }
                }
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                    ..
                } => {
                    if *is_error {
                        pending.remove(tool_use_id);
                        continue;
                    }
                    // A batch load appends its names in call order, keeping the tools array's
                    // growth append-only exactly as a sequence of single loads would.
                    let by_call = pending.remove(tool_use_id).unwrap_or_default();
                    let by_reference = content.iter().filter_map(|item| match item {
                        ToolResultContent::ToolReference { tool_name } => Some(tool_name.clone()),
                        _ => None,
                    });
                    for loaded_name in by_call.into_iter().chain(by_reference) {
                        if seen.insert(loaded_name.clone()) {
                            loaded.push(loaded_name);
                        }
                    }
                }
                _ => {}
            }
        }
    };

    for event in events {
        match event {
            Event::Append(message) => absorb(message, &mut pending, &mut seen, &mut loaded),
            // A repair never *un*-loads a tool: the array is a cache prefix that may only grow, and
            // rewinding past a `tool_load` would drop an entry from its middle and re-cache the
            // whole conversation behind it. Pending uses inside the replaced window are dropped the
            // same way a boundary drops them, since their results are gone from the view.
            Event::Repair { messages, .. } => {
                pending.clear();
                for message in messages {
                    absorb(message, &mut pending, &mut seen, &mut loaded);
                }
            }
            // Touches images only; no tool call is added or removed by it.
            Event::Redact { .. } | Event::Unsign | Event::CompactionFailed(_) => {}
            Event::CompactBoundary {
                loaded_tools_snapshot,
                ..
            } => {
                // Pending uses inside the summarized window are gone from the model's view; their
                // would-be results are also gone. Drop them and absorb the snapshot.
                pending.clear();
                if delivery.declares() {
                    // The references that showed the model each schema went with the window; the
                    // catalog still lists the tool as deferred, so the model loads it again.
                    loaded.clear();
                    seen.clear();
                    continue;
                }
                // In the snapshot's own order, by name. Continuity with the pre-boundary order
                // isn't needed: compaction rewrites the head of the conversation and re-caches
                // everything anyway. What matters is that every turn *after* the boundary agrees
                // on the order.
                for name in loaded_tools_snapshot {
                    if seen.insert(name.clone()) {
                        loaded.push(name.clone());
                    }
                }
            }
        }
    }

    loaded
}
#[cfg(test)]
mod tests;
