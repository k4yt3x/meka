//! Tool registry and built-in tool modules. Owns the [`ToolRegistry`] type that the agent loop
//! consults to resolve tool names to executable handlers, plus the per-tool submodules (file, find,
//! grep, scratchpad, shell, etc.).

// A test panics on failure by design, so the workspace's `[workspace.lints.clippy]` panic lints
// are relaxed for test builds alone.
#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::unreachable,
        clippy::indexing_slicing,
        clippy::match_wildcard_for_single_variants,
        clippy::significant_drop_tightening,
        clippy::redundant_clone,
        clippy::unused_async
    )
)]

pub mod background;
pub mod checklist;
pub(crate) mod context;
mod conversation;
pub(crate) mod file;
mod find;
mod grep;
pub mod load_tool;
pub mod mcp_adapter;
pub(crate) mod mcp_resources;
mod memory;
mod render_image;
pub mod schedule;
pub mod scratchpad;
pub mod session;
pub mod shell;
mod skill;
pub mod subagent;
pub mod task_tools;
pub(crate) mod util;
pub mod web;
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::Arc,
};

use async_trait::async_trait;
#[cfg(any(test, feature = "testing"))]
use meka_base::conversation::ContentBlock;
#[cfg(any(test, feature = "testing"))]
use meka_base::conversation::Message;
use meka_base::{conversation::ToolResultContent, error::Result, permission::Permission};
use meka_provider::ToolDefinition;
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
pub use web::build_web_client;

mod gate;
mod registry;

pub use self::{gate::*, registry::*};

/// Most unused parameters one advisory will name before it starts costing more context than the
/// discovery is worth.
const MAX_ADVISED_PARAMETERS: usize = 5;

/// The universal output-redirection parameter every tool accepts, handled by the agent loop rather
/// than by the tool itself. See [`crate::scratchpad::save_explicit_scratchpad_results`].
pub(crate) const SCRATCHPAD_PARAMETER: &str = "scratchpad";

/// The detach parameter, offered on the tools that can run in the background and consumed by the
/// agent loop. Where `scratchpad` changes *where* a tool's output goes, this changes *when* it
/// arrives. See [`crate::background`].
pub(crate) const BACKGROUND_PARAMETER: &str = "background";

/// Whether `background` in this call means the *tool's* `background`, not Meka's.
///
/// [`offer_background`] refuses to shadow a name the tool already advertises, so a tool whose
/// schema declares `background` at all never received Meka's splice and owns the name outright.
/// The consumption side has to ask the same question: an image tool with `background:
/// "transparent"`, or an exec server with a detach flag of its own, would otherwise have its
/// argument eaten before dispatch and the call quietly detached Meka's way instead.
fn tool_owns_background(schema: &serde_json::Value) -> bool {
    declared_type(schema, BACKGROUND_PARAMETER).is_some()
}

/// Whether `scratchpad` in this call means the tool's own parameter.
///
/// A weaker test than [`tool_owns_background`], because it has to be: Meka's builtins declare
/// `scratchpad` themselves, as a string, so its presence in a schema proves nothing. Only a
/// different declared *type* says the tool means something else by the name.
fn tool_owns_scratchpad(schema: &serde_json::Value) -> bool {
    matches!(declared_type(schema, SCRATCHPAD_PARAMETER), Some(kind) if kind != "string")
}

/// The `type` a schema declares for one property, or `None` when it declares neither.
fn declared_type<'a>(schema: &'a serde_json::Value, name: &str) -> Option<&'a str> {
    let property = schema.get("properties")?.as_object()?.get(name)?;
    // A property declared with no `type` (or a union) is still declared. Report it as the empty
    // string so `tool_owns_background` sees a declaration while `tool_owns_scratchpad`, which is
    // looking for a conflicting type, also treats it as the tool's.
    Some(
        property
            .get("type")
            .and_then(serde_json::Value::as_str)
            .unwrap_or(""),
    )
}

/// Reject a call whose Meka-owned parameters are the wrong type, naming what was expected.
///
/// These two are validated where every other argument is left to the tool because Meka is the one
/// that consumes them, and both change what a call *does* rather than what it is called with:
/// `background` decides whether the turn waits for the result, `scratchpad` decides whether the
/// output is kept. Reading a wrong type as "absent" makes each of those a silent no-op, so the
/// model asks for a detached call and blocks for twenty minutes, or asks for its output to be saved
/// and finds nothing saved, with no way to discover why. An error costs one round trip and says
/// exactly what to send instead.
///
/// Guessing is the third option and the worst one: reading `"true"` as `true` would leave `"yes"`,
/// `1` and `"1"` still silently false, so the contract becomes "some wrong types work", which is
/// harder to write against than either strict rule.
///
/// A tool's *own* arguments are deliberately not checked here. The tool, or a remote MCP server, is
/// the authority on what it accepts, and refusing a call the server would have honored would take
/// away capability to enforce a schema Meka does not own. Those get an advisory instead; see
/// [`schema_disagreement`]. That includes these two names when the tool turns out to own them: see
/// [`tool_owns_background`] and [`tool_owns_scratchpad`].
///
/// `null` counts as absent throughout: models emit it for optional arguments they are not using,
/// and refusing that would be pedantry rather than a bug caught.
pub(crate) fn meka_parameter_error(
    input: &serde_json::Value,
    schema: &serde_json::Value,
) -> Option<String> {
    let object = input.as_object()?;
    let wrong_type = |key: &str, want: &str, value: &serde_json::Value| {
        format!(
            "`{key}` must be {want}, but this call sent {}. Send that, or leave `{key}` out.",
            json_type_name(value),
        )
    };

    if let Some(value) = object.get(BACKGROUND_PARAMETER)
        && !tool_owns_background(schema)
        && !value.is_null()
        && !value.is_boolean()
    {
        return Some(wrong_type(
            BACKGROUND_PARAMETER,
            "a boolean (`true` or `false`, unquoted)",
            value,
        ));
    }
    if let Some(value) = object.get(SCRATCHPAD_PARAMETER)
        && !tool_owns_scratchpad(schema)
        && !value.is_null()
        && !value.is_string()
    {
        return Some(wrong_type(
            SCRATCHPAD_PARAMETER,
            "a string naming the entry to save under",
            value,
        ));
    }
    None
}

/// What a JSON value is, for an error message aimed at whoever sent it.
fn json_type_name(value: &serde_json::Value) -> &'static str {
    match value {
        serde_json::Value::Null => "null",
        serde_json::Value::Bool(_) => "a boolean",
        serde_json::Value::Number(_) => "a number",
        serde_json::Value::String(_) => "a string",
        serde_json::Value::Array(_) => "an array",
        serde_json::Value::Object(_) => "an object",
    }
}

/// Split `background` out of a call's arguments, returning what the tool should receive and whether
/// it asked to be detached.
///
/// Removing rather than ignoring is the point: the property is spliced in by
/// [`ToolRegistry::active_tools`] and is Meka's, so forwarding it would hand an
/// MCP server a key it never advertised.
///
/// Unless the tool advertised it first, in which case the argument is passed straight through and
/// the call does not detach. [`offer_background`] declines to shadow a name a tool already uses,
/// and stripping what it declined to splice would be the same collision one step later, with the
/// tool losing an argument it does declare.
///
/// Only a real boolean detaches. A wrong type never reaches here, having been refused by
/// [`meka_parameter_error`]; `null` and absent both mean the call was not asking to detach.
pub(crate) fn take_background_flag(
    input: &serde_json::Value,
    schema: &serde_json::Value,
) -> (serde_json::Value, bool) {
    let Some(object) = input.as_object() else {
        return (input.clone(), false);
    };
    if !object.contains_key(BACKGROUND_PARAMETER) || tool_owns_background(schema) {
        return (input.clone(), false);
    }
    let mut object = object.clone();
    let detach = object
        .remove(BACKGROUND_PARAMETER)
        .and_then(|value| value.as_bool())
        .unwrap_or(false);
    (serde_json::Value::Object(object), detach)
}

/// What every door does with a call's arguments before a tool sees them, so no door can forget a
/// step. A call whose arguments were not a JSON object (see
/// `meka_provider::finalize_tool_arguments`) is refused with the reason, `unparsed` being what
/// the model sent; a door with no call behind it, the schedule gate, passes `None`. Meka's own
/// parameters are type-checked, because a wrong type read as absent would be a silent no-op the
/// model has no way to notice. And `background` is taken out, since it is spliced into the schema
/// by the registry and consumed by the dispatcher, so no tool, least of all a remote MCP server,
/// sees a key it never advertised; a tool that declares `background` itself keeps its argument.
///
/// Returns the arguments the tool receives and whether the call asked to detach; the error is the
/// output the model reads instead. `definition` is `tool`'s own, which the caller already holds.
pub fn admit_arguments(
    tool: &dyn Tool,
    definition: &ToolDefinition,
    input: &serde_json::Value,
    unparsed: Option<&meka_base::conversation::UnparsedArguments>,
) -> std::result::Result<(serde_json::Value, bool), ToolOutput> {
    let (name, schema) = (&definition.name, &definition.parameters);
    if let Some(unparsed) = unparsed {
        return Err(ToolOutput::failed(&unparsed.error));
    }
    if let Some(complaint) = meka_parameter_error(input, schema) {
        return Err(ToolOutput::failed(complaint));
    }
    let (input, detach) = take_background_flag(input, schema);
    if detach && tool.as_detachable().is_none() {
        return Err(ToolOutput::failed(format!(
            "`{name}` cannot run in the background; call it without `background`."
        )));
    }
    Ok((input, detach))
}

/// A call's arguments as a built-in that does not own `background` received them: the flag Meka
/// spliced is stripped ahead of dispatch, so a reader of the recorded call, the checklist's
/// replay, reads what the tool read rather than refusing a key the tool never saw.
pub(crate) fn without_background_flag(input: &serde_json::Value) -> serde_json::Value {
    take_background_flag(input, &serde_json::Value::Null).0
}

/// The level a call to `name` must clear: the `[tools.tool_permissions]` override when one names
/// it, else `own`, the level the tool declares. The one spelling of the rule that decides whether
/// a call runs, for every site that asks: dispatch, the gate, `tool_load`'s listing and the
/// catalog.
pub(crate) fn effective_permission(
    overrides: &HashMap<String, Permission>,
    name: &str,
    own: Permission,
) -> Permission {
    overrides.get(name).copied().unwrap_or(own)
}

/// Splice `background` into one tool's schema.
///
/// Done here, on the definitions handed to the provider, rather than declared per-tool the way
/// `scratchpad` is: one insertion point, config-gated in one place, and it reaches MCP tools too,
/// which matters because a slow MCP call is exactly the kind worth detaching. That is a deliberate
/// exception to passing an MCP server's `input_schema` through verbatim (see `meka_mcp`): the
/// property is Meka's own, and [`take_background_flag`] strips it before the adapter forwards the
/// arguments.
fn offer_background(parameters: &mut serde_json::Value) -> bool {
    let Some(object) = parameters.as_object_mut() else {
        return false;
    };
    // A schema with no `properties` describes a tool taking no arguments in the shape every
    // provider expects; creating the map here would change what the tool advertises.
    let Some(properties) = object
        .get_mut("properties")
        .and_then(serde_json::Value::as_object_mut)
    else {
        return false;
    };
    // Never shadow a real parameter: a server that already advertises `background` owns the name.
    if properties.contains_key(BACKGROUND_PARAMETER) {
        return false;
    }
    properties.insert(BACKGROUND_PARAMETER.to_string(), background_property());
    true
}

/// The `background` property as spliced into a schema.
fn background_property() -> serde_json::Value {
    serde_json::json!({
        "type": "boolean",
        "default": false,
        "description":
            "Return a task id and continue without waiting; the result is delivered as the system prompt's background rules say. Keeps this tool's timeout.",
    })
}

/// What [`offer_background`] adds to a schema's cost, for the gauge; the same for every tool, so
/// measured once.
static BACKGROUND_PROPERTY_TOKENS: std::sync::LazyLock<u64> = std::sync::LazyLock::new(|| {
    meka_base::tokens::estimate_text(BACKGROUND_PARAMETER).saturating_add(
        meka_base::tokens::estimate_text(&background_property().to_string()),
    )
});

/// The note added to a `tool_result` when the call and the tool's advertised schema disagree, or
/// `None` when they don't.
///
/// Two disagreements are worth reporting, and they are mirror images:
///
/// - **Parameters the schema documents that the call omitted.** Only raised for a deferred tool the
///   model never loaded, because that is the case where it was working from a truncated one-line
///   summary and could not have known. This is the `send_file(as_photo)` failure: the call
///   succeeds, the default is silently wrong, and nothing anywhere says a knob existed.
/// - **Arguments the schema doesn't declare.** Servers almost universally ignore unknown keys, so
///   without this the model concludes the parameter "didn't work" rather than "was never
///   delivered", which is what a server binary older than its own source looks like from the
///   outside.
pub fn schema_disagreement(
    tool_name: &str,
    input: &serde_json::Value,
    schema: &serde_json::Value,
    report_unused: bool,
) -> Option<String> {
    let properties = schema.get("properties")?.as_object()?;
    // A schema that declares no properties at all describes nothing to disagree with. Servers do
    // ship these for tools that genuinely take arguments, so treating every key as undeclared would
    // be noise rather than a finding.
    if properties.is_empty() {
        return None;
    }
    let passed: std::collections::BTreeSet<&str> = input
        .as_object()
        .map(|object| object.keys().map(String::as_str).collect())
        .unwrap_or_default();

    let mut lines: Vec<String> = Vec::new();

    let undeclared: Vec<&str> = passed
        .iter()
        .copied()
        .filter(|key| !properties.contains_key(*key))
        // `scratchpad` and `background` are Meka's own, consumed by the agent loop rather than by
        // the tool. Neither appears in the raw definition this function reads, so flagging them
        // would fire on documented features.
        .filter(|key| *key != SCRATCHPAD_PARAMETER && *key != BACKGROUND_PARAMETER)
        .collect();
    // An explicit `additionalProperties: true` means the server documented that it takes more than
    // it lists, so an undeclared key there is intentional rather than a mistake.
    let open = schema
        .get("additionalProperties")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    if !undeclared.is_empty() && !open {
        lines.push(format!(
            "Sent but not declared in this tool's schema; check the result before relying on these arguments: {}.",
            undeclared.join(", "),
        ));
    }

    if report_unused {
        let mut unused: Vec<String> = properties
            .iter()
            .filter(|(key, _)| !passed.contains(key.as_str()))
            .filter_map(|(key, spec)| {
                let description = spec
                    .get("description")
                    .and_then(serde_json::Value::as_str)?;
                let default = spec
                    .get("default")
                    .map(|value| format!(", default {value}"))
                    .unwrap_or_default();
                let kind = spec
                    .get("type")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("any");
                Some(format!("{key} ({kind}{default}): {description}"))
            })
            .collect();
        if !unused.is_empty() {
            let dropped = unused.len().saturating_sub(MAX_ADVISED_PARAMETERS);
            unused.truncate(MAX_ADVISED_PARAMETERS);
            let tail = if dropped > 0 {
                format!("\n  (+{dropped} more)")
            } else {
                String::new()
            };
            lines.push(format!(
                "Called without loading its schema. These documented parameters were omitted:\n  {}{}",
                unused.join("\n  "),
                tail,
            ));
        }
    }

    if lines.is_empty() {
        return None;
    }
    // Only point at `tool_load` when the schema is genuinely still hidden; telling a model to load
    // something it already loaded reads as noise and trains it to skim these.
    if report_unused {
        lines.push(format!(
            "Call `tool_load` with \"{tool_name}\" for the full contract.",
        ));
    }
    Some(lines.join("\n"))
}

/// `" Did you mean `a` or `b`?"` for a tool name that isn't registered, or `""` when nothing is
/// close. The leading space lets it slot into a sentence unconditionally.
///
/// Plain edit distance is a poor fit for this namespace: omitting the `mcp__<server>__` prefix is
/// the likeliest mistake by far and puts the right answer seventeen edits away. So an exact match
/// on the final `__` segment is tried first and wins outright; distance is only the fallback for
/// genuine typos.
///
/// A bare noun that has since become a family prefix (`skill` for `skill_read` / `skill_write`)
/// is matched the same way: the threshold scales with the typed name, so a five-character needle
/// allows one edit while the answer is five away, and a resumed session reaching for the old name
/// is exactly the case a rename most needs to cover.
pub fn did_you_mean_hint<'a>(target: &str, candidates: impl Iterator<Item = &'a str>) -> String {
    const MAX_SUGGESTIONS: usize = 3;
    let needle = target.to_ascii_lowercase();
    let needle_tail = needle.rsplit("__").next().unwrap_or(needle.as_str());
    let family_prefix = format!("{needle}_");
    let threshold = (needle.chars().count() / 3).clamp(1, 5);

    let mut by_segment: Vec<&str> = Vec::new();
    let mut by_distance: Vec<(usize, &str)> = Vec::new();
    let needle_chars = needle.chars().count();
    let needle_words = sorted_words(&needle);
    for candidate in candidates {
        let lowered = candidate.to_ascii_lowercase();
        if lowered == needle
            || lowered.rsplit("__").next() == Some(needle.as_str())
            || lowered == needle_tail
            || lowered.starts_with(&family_prefix)
            || sorted_words(&lowered) == needle_words
        {
            by_segment.push(candidate);
            continue;
        }
        // Two strings whose lengths differ by more than the threshold cannot be within it, so
        // this rejects them without building the matrix: an unbounded argument would otherwise
        // run a matrix per stored name, synchronously on a runtime worker. This is what lets the
        // lookup doors accept any name the column holds rather than capping length.
        //
        // Counted in characters, because `threshold` and `edit_distance` both are; `len()` would
        // measure bytes and silently discard non-ASCII candidates inside the threshold.
        if needle_chars.abs_diff(lowered.chars().count()) > threshold {
            continue;
        }
        let distance = edit_distance(&needle, &lowered);
        if distance <= threshold {
            by_distance.push((distance, candidate));
        }
    }

    let mut suggestions: Vec<&str> = if by_segment.is_empty() {
        by_distance.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)));
        by_distance.into_iter().map(|(_, name)| name).collect()
    } else {
        // Destructive members last, then alphabetical: a whole family can exceed
        // `MAX_SUGGESTIONS`, and leading a retry with the destructive verb is the one ordering
        // worth ruling out.
        by_segment.sort_unstable_by_key(|name| (is_destructive(name), *name));
        by_segment
    };
    suggestions.truncate(MAX_SUGGESTIONS);

    if suggestions.is_empty() {
        return String::new();
    }
    let rendered: Vec<String> = suggestions.iter().map(|name| format!("`{name}`")).collect();
    format!(" Did you mean {}?", rendered.join(" or "))
}

/// A name's `_`-separated words in sorted order, so two names that differ only in word order
/// compare equal: a rename that moves the noun first puts the old name as many edits from the new
/// one as the words are long, past any threshold, while a resumed session or a config list
/// reaching for the old order is the case a rename most needs to cover.
fn sorted_words(name: &str) -> Vec<&str> {
    let mut words: Vec<&str> = name.split('_').filter(|word| !word.is_empty()).collect();
    words.sort_unstable();
    words
}

/// Whether a tool name reads as one that destroys something, by its verb.
///
/// Only used to order suggestions. A suggestion list is read by a model about to retry, so which
/// member of a family it sees first is not cosmetic.
fn is_destructive(name: &str) -> bool {
    name.ends_with("_delete") || name.ends_with("_cancel") || name.ends_with("_remove")
}

#[cfg(test)]
thread_local! {
    /// Counts entries into [`edit_distance`] on this thread, so a test can assert the *matrix* was
    /// skipped rather than that the candidate was visited.
    ///
    /// The distinction is the whole point of the length band in [`did_you_mean_hint`] and it is
    /// not observable any other way: skipping costs work, not output, and a counter placed in the
    /// caller's iterator increments before the band is consulted. Per thread rather than
    /// process-wide because the tests run in parallel and `memory_search` and `tool_search` reach
    /// this function too, so a shared count would read another test's work.
    pub(crate) static EDIT_DISTANCE_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Edit distance in chars: `strsim`'s optimal string alignment, which is Levenshtein with a
/// transposition counted as one edit, since the commonest typo (`Tokoy` for `Tokyo`) is one. Only
/// ever runs on an error path or inside a search, so the quadratic cost over the registry is not
/// worth optimizing away.
///
/// Shared with `memory_search` and `tool_search`, whose last-resort tiers are the same idea applied
/// to names and descriptions instead of tool names: when full-text matching finds nothing, the
/// query was probably misspelled rather than absent.
pub(crate) fn edit_distance(left: &str, right: &str) -> usize {
    #[cfg(test)]
    EDIT_DISTANCE_CALLS.with(|calls| calls.set(calls.get() + 1));
    strsim::osa_distance(left, right)
}

/// Largest edit distance a search's last-resort tier accepts between a query term and a word in a
/// name or description.
///
/// Two for anything five characters or longer, so a second slip in a long word is still caught; a
/// threshold of one, which is what [`did_you_mean_hint`] uses for tool names, is right for a name
/// the model typed as a call and too strict for a search term. Short words stay at one, where two
/// edits would match almost anything.
pub(crate) fn fuzzy_threshold(term: &str) -> usize {
    let length = term.chars().count();
    if length < 5 {
        return 1;
    }
    (length / 3).clamp(2, 4)
}

/// What the door decided about one tool call.
pub enum Admission {
    /// Within the level: run it.
    Run,
    /// Above the level, and the session submits such calls for approval.
    Ask,
    /// Above the level, with nobody to ask: the result the model gets instead.
    ///
    /// Boxed because a `ToolOutput` alone crosses clippy's `large_enum_variant` threshold on
    /// Windows, where `PathBuf` is eight bytes wider.
    Refuse(Box<ToolOutput>),
}

/// The one rule for whether a tool call runs, is submitted for approval, or is refused.
///
/// Dispatch, the checkpoint, and the two registry meta-tools (`tool_search` and `tool_load`, which
/// tell the model what a call would do before it makes one) all ask this, so no two doors can
/// disagree. The level bounds what runs unattended and the approvals switch decides what happens
/// at the edge of it. An approved call still runs *at the level*: the write fence and the shell's
/// confinement read the same cell, so approval never widens reach, it only turns a refusal into a
/// question.
///
/// `unconfinable` is the door `Permission::allows` cannot provide for a tool Meka cannot confine.
/// `allows` treats `workspace` and `unrestricted` as equal on purpose, so a tool requiring
/// `unrestricted` dispatches at `workspace` with no prompt; every built-in that matters has its
/// own door downstream (the write fence, or `shell_execute`'s refusal when it cannot be
/// sandboxed), and an MCP adapter has neither. Such a call is a question when approvals are on and
/// a refusal otherwise, the way the shell refuses when its sandbox is unavailable: half a boundary
/// reported as a whole one is worse than an error saying so. Only `workspace` promises a boundary
/// it might fail to apply, so only there does the flag matter.
pub fn admit_tool_call(
    name: &str,
    required: Permission,
    permission: Permission,
    approvals: bool,
    unconfinable: bool,
) -> Admission {
    if !permission.allows(required) {
        if approvals {
            return Admission::Ask;
        }
        return Admission::Refuse(Box::new(ToolOutput::failed(format!(
            "'{name}' requires `{required}`; the session is at `{permission}`. Ask for \
             `{required}` if the task needs it."
        ))));
    }
    if permission == Permission::Workspace && !required.is_within(permission) && unconfinable {
        if approvals {
            return Admission::Ask;
        }
        return Admission::Refuse(Box::new(ToolOutput::failed(format!(
            "'{name}' runs inside its MCP server's own process, which Meka does not sandbox, so \
             `workspace` cannot confine what it writes. Ask the user for `unrestricted`, or grant \
             it explicitly with `[mcp.servers.*].tool_permissions` in the config."
        ))));
    }
    Admission::Run
}

/// What a file looked like when a tool last read it, so a later `file_edit` can tell "you never
/// read this" from "this moved under you".
///
/// Compared against whatever the same source says at edit time, which is why this is an enum: a
/// file read through an editor's hosted filesystem and a file read off the disk are two different
/// documents that happen to share a path, and checking one against the other produces a false
/// alarm every time the user saves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReadStamp {
    /// Read from the filesystem. Metadata rather than a content hash: both fields come off the
    /// `stat` the read already performs, so recording them is free, and any edit that changes a
    /// file changes at least one of them in practice.
    ///
    /// `mtime` is `None` on the platforms and filesystems that don't report one; two `None` stamps
    /// compare equal, so such a filesystem degrades to length-only detection rather than to a false
    /// "changed on disk" on every edit.
    Disk {
        mtime: Option<std::time::SystemTime>,
        len: u64,
    },
    /// Served by the client through [`meka_base::ports::Files`], which is the editor's document and
    /// not the bytes on disk.
    ///
    /// Fingerprints what was served, because that is the only thing the disk cannot answer for. An
    /// editor serves its buffer for any file it owns, saved or not, so a disk comparison here is
    /// wrong in both directions: it fires when the user saves (the buffer did not change) and stays
    /// silent when the user types (the disk did not change).
    Delegated { fingerprint: u64 },
}

impl ReadStamp {
    pub(crate) fn from_metadata(metadata: &std::fs::Metadata) -> Self {
        Self::Disk {
            mtime: metadata.modified().ok(),
            len: metadata.len(),
        }
    }

    /// The stamp for a path, or `None` when it can't be stated.
    pub(crate) async fn of_path(path: &std::path::Path) -> Option<Self> {
        tokio::fs::metadata(path)
            .await
            .ok()
            .map(|metadata| Self::from_metadata(&metadata))
    }

    /// The stamp for text the client served, or that Meka wrote back through it.
    pub(crate) fn of_delegated(text: &str) -> Self {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        text.hash(&mut hasher);
        Self::Delegated {
            fingerprint: hasher.finish(),
        }
    }
}

/// Files a tool has read this session, and what they looked like at the time.
///
/// A set of paths answers only "has this been read", which is a weaker question. It could not
/// answer "is that read still valid", so an edit against a file rewritten in between (by a shell
/// command, a concurrent agent, or the user's editor) silently clobbered.
pub(crate) type ReadTracker = Arc<RwLock<HashMap<PathBuf, ReadStamp>>>;

/// What a tool told the spill pass about its result. The dispatcher keeps it per call id until
/// [`crate::scratchpad::persist_oversized_results`] runs, which is after the output has
/// become a conversation block that cannot carry it.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SpillHint {
    /// The name to spill under instead of the tool's own. MCP adapters set it so the entry is
    /// named `mcp_<server>_<remote_tool>`.
    pub name: Option<String>,
    /// The tool bounded this result itself, against the
    /// [`crate::context::ContextGauge`] when the window is known and at the inline bound
    /// when it is not, so the spill pass leaves it inline however large. Only a tool that did so
    /// may say so; an unbounded result over the bound would go out unbounded.
    pub(crate) sized_to_context: bool,
}

impl SpillHint {
    /// Spill under `name`.
    pub(crate) fn under(name: String) -> Self {
        Self {
            name: Some(name),
            sized_to_context: false,
        }
    }

    /// Never spill: the tool bounded what it returns.
    pub(crate) fn sized_to_context() -> Self {
        Self {
            name: None,
            sized_to_context: true,
        }
    }

    /// A hint spilling under `name` when given, and saying the tool bounded its result when
    /// `sized_to_context`, for a test above that builds a tool's output.
    #[cfg(any(test, feature = "testing"))]
    pub fn for_test(name: Option<String>, sized_to_context: bool) -> Self {
        Self {
            name,
            sized_to_context,
        }
    }
}

#[derive(Debug, Default)]
pub struct ToolOutput {
    pub content: Vec<ToolResultContent>,
    pub is_error: bool,
    /// What the spill pass is to make of a result over the inline bound; the default spills it
    /// under the tool's name.
    pub spill_hint: SpillHint,
    /// Tool-specific structured side-channel for hosts that know how to render it (e.g. ACP's
    /// `diff` content block). Tools that don't produce extra structure leave this as `None`; the
    /// regular `content` text remains the source of truth for the model.
    pub metadata: Option<meka_base::ports::ToolOutputMetadata>,
    /// The machine-readable half of the result, for callers that compute on it rather than read
    /// it.
    ///
    /// Set from MCP's `structuredContent`. That value is *also* rendered into `content` as a
    /// fenced JSON block so the model can reason over it, but that rendering is a presentation
    /// choice and the format string is free to change. Anything evaluating a result (a
    /// schedule's gate predicate is the one caller today) must read this field rather
    /// than parse the markdown back out, or a readability tweak to the block silently changes
    /// what the predicate decides.
    ///
    /// `None` is the common case: most tools produce prose, and plenty of MCP servers send only
    /// text. A caller that needs JSON from one of those falls back to parsing `content` itself,
    /// where there is no fence to confuse it.
    pub structured: Option<serde_json::Value>,
    /// Whether this is the tool's output, which the `scratchpad` parameter may redirect, as
    /// opposed to a word about the call, which stays inline whatever the call asked: Meka's own (a
    /// refusal, an argument error, an interruption, a panic, a background start notice) or the
    /// tool's, a failure it reports, unless [`Tool::reports_failure_as_output`] makes that failure
    /// its output. Never set for a tool whose result has to come back inline
    /// ([`Tool::keeps_result_inline`]). Set at the one door a tool's result comes through, the
    /// dispatcher's `tool_result`: the caller asked for the output, and a sentence about the call
    /// is neither large nor sensitive.
    pub is_output: bool,
}

impl ToolOutput {
    pub fn text(content: String, is_error: bool) -> Self {
        Self {
            content: vec![ToolResultContent::Text { text: content }],
            is_error,
            spill_hint: SpillHint::default(),
            metadata: None,
            structured: None,
            is_output: false,
        }
    }

    /// What the model reads when a tool fails. One spelling for the dispatcher, which converts an
    /// `Err` from `execute`, and for a tool stating the same refusal through
    /// [`Tool::refusal_at_level`] before it runs. A tool's own failure is its message alone, since
    /// the model has just called that tool and the error's `Display`, written for a log, names it.
    pub fn from_error(error: &meka_base::error::MekaError) -> Self {
        use meka_base::error::MekaError;
        match error {
            MekaError::ToolExecution { message, .. } => Self::failed(message),
            MekaError::McpToolExecution {
                server_name,
                message,
                ..
            } => Self::failed(format!("MCP server '{server_name}': {message}")),
            other => Self::failed(other),
        }
    }

    /// A failure stated as a result rather than returned as a
    /// [`MekaError`](meka_base::error::MekaError): `message` under the label [`Self::from_error`]
    /// puts an error under, so the model reads one word for a failed call whoever states it.
    ///
    /// The rule: a result marked `is_error` that Meka words itself, for a call that could not run
    /// or did not do what it asked, reads under the label, a refusal at the session's level among
    /// them. Two kinds stay without it, because their words are not Meka's verdict on the call: a
    /// person's decision about the call (a denial or a cancellation at the approval prompt), and
    /// another party's own words carried as the result (a command's output with a failing exit
    /// status, an MCP server's own error content, a sub-agent's reply).
    pub fn failed(message: impl std::fmt::Display) -> Self {
        Self::text(failure_text(message), true)
    }

    /// Attach the structured metadata hosts render to an existing output, e.g. the pre/post text
    /// from a successful `file_edit`. Chains after any other builder so the call site reads as
    /// `ToolOutput::text(...).with_metadata(diff)`.
    #[must_use]
    pub(crate) fn with_metadata(mut self, metadata: meka_base::ports::ToolOutputMetadata) -> Self {
        self.metadata = Some(metadata);
        self
    }

    /// Add a note Meka writes to the model-visible result, as an item of its own that every wire
    /// renders behind Meka's label, so it never reads as part of the tool's own output. A result
    /// made of tool references takes none: the wire rejects text beside a reference, and the
    /// endpoint expands the references into the very schemas a note would describe.
    pub fn push_note(&mut self, note: String) {
        if self
            .content
            .iter()
            .any(|item| matches!(item, ToolResultContent::ToolReference { .. }))
        {
            return;
        }
        self.content.push(ToolResultContent::HarnessNote { note });
    }
}

/// The text of a failed call: `message` under the failure label, spelled here and nowhere else so
/// every failure reads under one word. Chat Completions has no error flag on a tool result, so on
/// that wire the label is the only mark of a failure. A failed section of a batch takes the text
/// alone, since the batch as a whole may still succeed.
pub(crate) fn failure_text(message: impl std::fmt::Display) -> String {
    format!("Tool error: {message}")
}

/// What a tool call knows about the session it runs in, handed to [`Tool::execute`] by whoever
/// dispatches it. One per call, and the only way a tool learns any of it: the inline dispatch,
/// the background spawn, the checkpoint turn and a gate probe each build one, so a tool cannot
/// tell which door it came through and none of the doors can forget a field.
#[derive(Clone)]
pub struct ToolContext {
    /// The session the call belongs to, or `None` for a call outside any session.
    pub session_id: Option<uuid::Uuid>,
    /// The provider's id for this tool use when a model made the call. A tool that streams output
    /// tags its chunks with it, and an MCP call carries it to the server in `_meta`.
    pub tool_call_id: Option<String>,
    /// The prompt the turn making this call answers, so a worker spawned by the call bills its
    /// work to the same prompt.
    pub prompt_id: Option<uuid::Uuid>,
    /// Where this call's progress and live output are told.
    pub events: Arc<dyn meka_base::ports::Events>,
    /// Who this call's questions are put to: an MCP server's elicitations.
    pub asks: Arc<dyn meka_base::ports::Asks>,
    /// The files a client holds for the session, which a file tool reads and writes in place of
    /// the disk.
    pub files: Arc<dyn meka_base::ports::Files>,
    /// Canceled when this call, or the turn carrying it, is stopped.
    pub cancellation: CancellationToken,
    /// The background task this call runs as, when it was detached with `background: true`, so
    /// a tool that starts something long-lived can record it on the task's row.
    pub task_id: Option<String>,
}

impl ToolContext {
    /// The id of the call a live view is open on: the call's own id while it runs inline, `None`
    /// once it runs in the background, since its call returned when it detached and a chunk or an
    /// activity row sent under the id would land on whatever the id names next. Asked wherever a
    /// call addresses the view of the call it came from.
    pub fn live_call_id(&self) -> Option<&str> {
        match self.task_id {
            Some(_) => None,
            None => self.tool_call_id.as_deref(),
        }
    }

    /// A call outside any session: no ids, nobody attending, the given token.
    #[cfg(any(test, feature = "testing"))]
    pub fn for_test(cancellation: CancellationToken) -> Self {
        Self {
            session_id: None,
            tool_call_id: None,
            prompt_id: None,
            events: Arc::new(meka_base::ports::Unattended),
            asks: Arc::new(meka_base::ports::Unattended),
            files: Arc::new(meka_base::ports::Unattended),
            cancellation,
            task_id: None,
        }
    }
}

/// A callable tool surfaced to the model. Built-in tools live under `crates/meka-tools/src/`; MCP
/// tools are wrapped at registration time. Implementors must be safe to invoke concurrently; the
/// dispatch loop runs all tool calls in a single assistant message in parallel via `join_all`.
#[async_trait]
pub trait Tool: Send + Sync {
    /// Schema surfaced to the model (name + description + JSON-schema for parameters). Called when
    /// the tool is registered, which keeps the answer, and once per call for its schema; never per
    /// lookup, so a built-in may construct it from `json!` each time.
    fn definition(&self) -> ToolDefinition;
    /// Lowest permission level that may invoke this tool. The dispatch loop refuses the call, or
    /// submits it for approval, when the current level is below this.
    fn required_permission(&self) -> Permission;
    /// The refusal this call meets at `level` whatever the user answers, or `None` when the level
    /// alone settles nothing.
    ///
    /// An approved call runs *at the level*: the write fence and the shell's confinement read it,
    /// so approval turns a refusal into a question without widening reach. A tool whose `execute`
    /// would refuse the call for a reason the level and the arguments already decide states it
    /// here, and the door returns it in place of the approval prompt, so the user is never asked a
    /// question whose yes cannot matter. The wording is the one `execute` would have used.
    async fn refusal_at_level(
        &self,
        _level: Permission,
        _input: &serde_json::Value,
    ) -> Option<ToolOutput> {
        None
    }
    /// Whether this tool's work happens in a process Meka does not confine.
    ///
    /// True only for MCP adapters today: the call is forwarded to a server Meka spawned but does
    /// not sandbox, so no boundary Meka can express reaches it. The dispatch gate needs this
    /// because `Permission::allows` deliberately treats `Workspace` and `Unrestricted` as equal
    /// (scope is enforced at the write door, and the tools array must stay byte-identical across
    /// level toggles for the prompt cache), which works for built-ins, which have a door; an MCP
    /// adapter has none, so `Workspace.allows(Unrestricted)` alone would let an unannotated tool
    /// write anywhere from inside the confined level.
    fn runs_outside_confinement(&self) -> bool {
        false
    }
    /// Whether a failure this tool reports is its output: what the call produced, which the
    /// `scratchpad` parameter redirects as it would a success. True for a command, whose exit
    /// code and output are the result however it ended. False, the default, for a tool whose
    /// failed result is a word about the call (a refusal, bad arguments, a status with no body,
    /// an MCP server's `isError` reply, which the protocol means for the model to read and
    /// correct by), which stays inline whatever the call asked, since the caller redirected the
    /// output and not the sentence about it.
    fn reports_failure_as_output(&self) -> bool {
        false
    }
    /// Whether this tool's result has to come back inline, so the `scratchpad` parameter does not
    /// redirect it. True for a tool whose result reports on what the model keeps: the scratchpad,
    /// where an entry the call named would take the place of what the call wrote, the checklist,
    /// and the context. False, the default, for every other tool.
    fn keeps_result_inline(&self) -> bool {
        false
    }
    /// The tool's start step, when its call can run in the background; `None`, the default, for
    /// every other tool. The one definition of "may this call detach": the registry offers
    /// `background` on exactly the tools that answer, and [`admit_arguments`] refuses it on the
    /// rest. A tool answers when its call can outlast a round and nothing reads its effect back
    /// from its recorded result; see AGENTS.md, "Background calls". A tool that answers implements
    /// [`Self::execute`] as [`start_and_run`], so an inline call runs the same code.
    fn as_detachable(&self) -> Option<&dyn Detachable> {
        None
    }
    /// Run the tool. Long-running implementations must observe `context.cancellation` (e.g. via
    /// `tokio::select!`) so a user interrupt or turn-level abort unblocks promptly.
    async fn execute(&self, input: serde_json::Value, context: ToolContext) -> Result<ToolOutput>;
}

/// The start step of a tool whose call can run in the background.
#[async_trait]
pub trait Detachable: Send + Sync {
    /// Everything that can refuse the call, and what its run needs: read the arguments, resolve
    /// and create what the work uses, and hand back the rest as [`Running`]. Nothing created here
    /// may outlive the process without a record, since the dispatcher records the task before
    /// this runs and nothing after: a process the work owns is spawned by the run.
    async fn start(&self, input: serde_json::Value, context: &ToolContext) -> Result<Started>;
}

/// What a [`Detachable::start`] came to.
pub enum Started {
    /// The call ended while starting, a refusal most often: this is its result.
    Answered(ToolOutput),
    /// The call's work, ready to run wherever the caller runs it.
    Running(Running),
}

/// The work a started call has left to do, and what it drives.
pub struct Running {
    /// The sub-agent the run drives, for `agent_spawn` and `agent_followup`: the id the started
    /// answer names, and the one the task's row links to.
    pub subagent: Option<Uuid>,
    run: Run,
}

/// The work itself. It takes its context from the caller, which gives a detached run a token of
/// its own and the task it runs as, so it owns everything it touches.
type Run =
    Box<dyn FnOnce(ToolContext) -> futures::future::BoxFuture<'static, Result<ToolOutput>> + Send>;

impl Started {
    /// A start that leaves `work` to run, driving `subagent` when it runs one.
    pub(crate) fn running<Work, Future>(subagent: Option<Uuid>, work: Work) -> Self
    where
        Work: FnOnce(ToolContext) -> Future + Send + 'static,
        Future: std::future::Future<Output = Result<ToolOutput>> + Send + 'static,
    {
        Self::Running(Running {
            subagent,
            run: Box::new(move |context| Box::pin(work(context))),
        })
    }

    /// [`Self::running`], for a test above whose tool starts work of its own.
    #[cfg(any(test, feature = "testing"))]
    pub fn running_for_test<Work, Future>(subagent: Option<Uuid>, work: Work) -> Self
    where
        Work: FnOnce(ToolContext) -> Future + Send + 'static,
        Future: std::future::Future<Output = Result<ToolOutput>> + Send + 'static,
    {
        Self::running(subagent, work)
    }
}

impl Running {
    /// Do the work under `context`.
    pub async fn run(self, context: ToolContext) -> Result<ToolOutput> {
        (self.run)(context).await
    }
}

/// Any tool given a start step that leaves everything to the run, so a test can send a fixture to
/// the background without writing a start step of its own.
#[cfg(any(test, feature = "testing"))]
pub struct DetachableForTest(pub Arc<dyn Tool>);

#[cfg(any(test, feature = "testing"))]
#[async_trait]
impl Tool for DetachableForTest {
    fn definition(&self) -> ToolDefinition {
        self.0.definition()
    }

    fn required_permission(&self) -> Permission {
        self.0.required_permission()
    }

    async fn refusal_at_level(
        &self,
        level: Permission,
        input: &serde_json::Value,
    ) -> Option<ToolOutput> {
        self.0.refusal_at_level(level, input).await
    }

    fn runs_outside_confinement(&self) -> bool {
        self.0.runs_outside_confinement()
    }

    fn reports_failure_as_output(&self) -> bool {
        self.0.reports_failure_as_output()
    }

    fn keeps_result_inline(&self) -> bool {
        self.0.keeps_result_inline()
    }

    fn as_detachable(&self) -> Option<&dyn Detachable> {
        Some(self)
    }

    async fn execute(&self, input: serde_json::Value, context: ToolContext) -> Result<ToolOutput> {
        start_and_run(self, input, context).await
    }
}

#[cfg(any(test, feature = "testing"))]
#[async_trait]
impl Detachable for DetachableForTest {
    async fn start(&self, input: serde_json::Value, _context: &ToolContext) -> Result<Started> {
        let tool = Arc::clone(&self.0);
        Ok(Started::running(None, move |context| async move {
            tool.execute(input, context).await
        }))
    }
}

/// [`Tool::execute`] for a detachable tool: start, then run in place under the same context.
pub(crate) async fn start_and_run(
    tool: &dyn Detachable,
    input: serde_json::Value,
    context: ToolContext,
) -> Result<ToolOutput> {
    match tool.start(input, &context).await? {
        Started::Answered(output) => Ok(output),
        Started::Running(running) => running.run(context).await,
    }
}

/// [`start_and_run`], for a test above whose detachable tool runs in place.
#[cfg(any(test, feature = "testing"))]
pub async fn start_and_run_for_test(
    tool: &dyn Detachable,
    input: serde_json::Value,
    context: ToolContext,
) -> Result<ToolOutput> {
    start_and_run(tool, input, context).await
}

/// The text of a tool result, concatenated, without a note Meka added to it. Images carry nothing
/// a predicate can judge.
fn flatten_tool_text(output: &ToolOutput) -> String {
    output
        .content
        .iter()
        .filter(|block| !matches!(block, ToolResultContent::HarnessNote { .. }))
        .filter_map(|block| match block.wire_part() {
            meka_base::conversation::ResultPart::Text(text) => Some(text),
            meka_base::conversation::ResultPart::ToolReference(tool_name) => {
                Some(std::borrow::Cow::Borrowed(tool_name))
            }
            meka_base::conversation::ResultPart::Image(_) => None,
        })
        .collect::<Vec<_>>()
        .concat()
}

/// The argument of a built-in that is a program, and the language it is written in: what the
/// screen highlights as code rather than showing as a value. The tool's own fact, kept beside
/// the primary-parameter table it extends.
pub fn builtin_code_param(name: &str) -> Option<(&'static str, &'static str)> {
    match name {
        "shell_execute" => Some(("command", "bash")),
        _ => None,
    }
}

/// The arguments of a built-in that its reported change already shows: the text a write puts in
/// a file, the strings an edit swaps, the fields of a memory or a skill its rendering carries. A
/// screen drawing the change leaves these out of the argument block, where they would say the
/// same thing twice.
pub fn builtin_change_params(name: &str) -> &'static [&'static str] {
    match name {
        "file_write" => &["content"],
        "file_edit" | "memory_edit" | "skill_edit" => &["old_string", "new_string"],
        "memory_write" => &[
            "body",
            "description",
            "expires",
            "load",
            "priority",
            "references",
            "source",
            "tags",
            "verified",
        ],
        "skill_write" => &["body", "description", "priority"],
        _ => &[],
    }
}

/// The argument a tool call is shown by beside its name, on every surface and in the approval
/// prompt: the one the built-in map names for a built-in, and for an MCP tool, whose arguments are
/// authored upstream, the call's first argument that is text, else its first that reads as text
/// (a number, a flag, a list), other than Meka's own `background` and `scratchpad`: a limit or a
/// switch written ahead of the query says nothing of what the call is for. Read off the call
/// alone, so a call replayed from the log, where no tool's schema is at hand, is shown as it was
/// live; Meka's two are told from a tool's own by their type, a flag and a name, which a tool that
/// owns either name declares otherwise.
pub fn resolve_primary_param(name: &str, input: &serde_json::Value) -> Option<String> {
    if registry::server_of_tool(name).is_some() {
        let meka_s_own = |key: &str, value: &serde_json::Value| match key {
            BACKGROUND_PARAMETER => value.is_boolean(),
            SCRATCHPAD_PARAMETER => value.is_string(),
            _ => false,
        };
        let mut arguments = input
            .as_object()?
            .iter()
            .filter(|(key, value)| !meka_s_own(key, value));
        return arguments
            .clone()
            .filter(|(_, value)| value.is_string())
            .find_map(|(_, value)| coerce_display_value(value))
            .or_else(|| arguments.find_map(|(_, value)| coerce_display_value(value)));
    }
    builtin_primary_param(name, input)
}
/// Whether [`builtin_primary_param`] answers for `name` given an input shaped like `parameters`.
///
/// The probe is built from the tool's own declared properties, not from a fixed list of keys: a
/// rule keyed to a parameter the tool does not declare (a typo, or a parameter renamed long
/// afterwards) satisfies a hand-written probe while returning `None` for every real call, and the
/// tool silently goes back to rendering bare.
///
/// Drives `every_tool_with_arguments_can_show_a_primary_param`, below.
#[cfg(test)]
pub(crate) fn primary_param_answers_for_schema(name: &str, parameters: &serde_json::Value) -> bool {
    let mut probe = serde_json::Map::new();
    if let Some(properties) = parameters.get("properties").and_then(|p| p.as_object()) {
        for (key, property) in properties {
            // Typed, because a rule may read a value rather than only its presence: `task_cancel`
            // branches on `all` being `true`, and a string there would take the wrong arm.
            let value = match property.get("type").and_then(|t| t.as_str()) {
                Some("integer" | "number") => serde_json::json!(1),
                Some("boolean") => serde_json::json!(true),
                Some("array") => serde_json::json!(["x"]),
                Some("object") => serde_json::json!({"x": "y"}),
                _ => serde_json::json!("x"),
            };
            probe.insert(key.clone(), value);
        }
    }
    builtin_primary_param(name, &serde_json::Value::Object(probe)).is_some()
}
/// The built-ins that take no argument of their own, and so need no rule below.
///
/// The complement of [`builtin_primary_param`]'s coverage over [`BUILTIN_TOOL_NAMES`]. Stated
/// rather than derived because most of these are `list` tools that could grow a filter later, and a
/// new property on one of them must be a decision to revisit the entry rather than a silent
/// exemption; `every_tool_with_arguments_can_show_a_primary_param` checks every entry against the
/// tool's real schema and fails either way round.
#[cfg(test)]
pub(crate) const BUILTINS_WITHOUT_ARGUMENTS: &[&str] = &[
    "agent_list",
    "checklist_read",
    "context_check",
    "mcp_resource_updates_list",
    "schedule_list",
    "scratchpad_list",
    "session_list",
    "task_list",
];
/// The argument a tool-call indicator shows next to the tool's name.
///
/// One rule per name in [`BUILTIN_TOOL_NAMES`] that takes an argument, the complement of
/// `BUILTINS_WITHOUT_ARGUMENTS`. Covering every one of them is what the map is for: a built-in
/// missing from here is shown bare everywhere.
fn builtin_primary_param(name: &str, input: &serde_json::Value) -> Option<String> {
    // `image_render` accepts either `from_scratchpad` or inline `base64`. Show the scratchpad name
    // when present; for inline base64 the payload is opaque so there's nothing useful to display.
    if name == "image_render" {
        if let Some(from) = input.get("from_scratchpad").and_then(|v| v.as_str()) {
            return Some(from.to_string());
        }
        if input.get("base64").is_some() {
            return Some("<inline base64>".to_string());
        }
        return None;
    }

    // `checklist_edit` is about a transition, so the id and the status it moves to are shown
    // together; an edit that only rewords or re-reasons shows the id alone.
    if name == meka_base::checklist::EDIT_TOOL_NAME {
        let id = input.get("id").and_then(coerce_display_value)?;
        return Some(
            match input.get("status").and_then(|status| status.as_str()) {
                Some(status) => format!("#{id} {status}"),
                None => format!("#{id}"),
            },
        );
    }

    // `task_cancel` takes either an id or `all`, so neither key alone says what it cancels, and a
    // cancellation is the one call that must be specific about it.
    if name == "task_cancel" {
        if input
            .get("all")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
        {
            return Some("all".to_string());
        }
        return input.get("id").and_then(|v| v.as_str()).map(str::to_string);
    }

    // Coerced rather than read as a string: `tool_load` takes a name or a list of them,
    // `memory_search` takes a list of phrasings, and `conversation_read` takes a number, and
    // `as_str` alone would leave all three shown bare.
    input
        .get(builtin_primary_key(name)?)
        .and_then(coerce_display_value)
}

/// Whether a built-in's call is shown by a path, which a screen shows as it shows a directory.
pub fn builtin_path_param(name: &str) -> bool {
    builtin_primary_key(name) == Some("path")
}

/// The argument [`builtin_primary_param`] shows for the built-ins whose rule is one key.
fn builtin_primary_key(name: &str) -> Option<&'static str> {
    // Sorted like `BUILTIN_TOOL_NAMES`, so the two can be read against each other. Where a call
    // names both the server it is addressed to and the thing it acts on, the object is what a
    // reader wants (`mcp_resource_read` shows the URI, not which server holds it).
    Some(match name {
        "agent_delete" | "agent_followup" | "agent_steer" => "id",
        "agent_spawn" => "prompt",
        "checklist_add" => "items",
        "context_compact" => "instructions",
        "context_replace" => "summary",
        "conversation_read" => "start",
        "conversation_search" => "query",
        "file_edit" | "file_read" | "file_write" => "path",
        "file_find" => "glob",
        "file_search" => "pattern",
        "mcp_prompt_get" => "name",
        "mcp_prompt_list" | "mcp_resource_list" => "server",
        "mcp_resource_read" | "mcp_resource_subscribe" | "mcp_resource_unsubscribe" => "uri",
        "memory_delete" | "memory_edit" | "memory_read" | "memory_write" => "name",
        "memory_search" => "queries",
        "schedule_cancel" => "id",
        "schedule_create" => "prompt",
        "scratchpad_delete"
        | "scratchpad_edit"
        | "scratchpad_read"
        | "scratchpad_save_file"
        | "scratchpad_write" => "name",
        "scratchpad_load_file" => "path",
        "scratchpad_merge" => "sources",
        "scratchpad_rename" => "old",
        "session_search" => "query",
        "shell_execute" => "command",
        "skill_delete" | "skill_edit" | "skill_read" | "skill_write" => "name",
        "skill_search" => "pattern",
        "tool_load" => "name",
        "tool_search" => "query",
        "web_fetch" => "url",
        _ => return None,
    })
}
/// A value as the short text a call is shown by: a string that is not blank, a number, a
/// boolean, or a list of those joined; `None` for anything else, an object included.
fn coerce_display_value(value: &serde_json::Value) -> Option<String> {
    match value {
        serde_json::Value::String(s) => {
            if meka_base::text::is_blank(s) {
                None
            } else {
                Some(s.clone())
            }
        }
        serde_json::Value::Number(n) => Some(n.to_string()),
        serde_json::Value::Bool(b) => Some(b.to_string()),
        serde_json::Value::Array(arr) => {
            let parts: Vec<String> = arr
                .iter()
                .filter_map(|v| match v {
                    serde_json::Value::String(s) if !meka_base::text::is_blank(s) => {
                        Some(s.clone())
                    }
                    serde_json::Value::Number(n) => Some(n.to_string()),
                    serde_json::Value::Bool(b) => Some(b.to_string()),
                    _ => None,
                })
                .collect();
            if parts.is_empty() {
                None
            } else {
                Some(parts.join(", "))
            }
        }
        _ => None,
    }
}

#[cfg(any(test, feature = "testing"))]
impl ToolOutput {
    /// The text blocks of the result joined, with each image standing in as `[Image]`.
    pub fn text_content(&self) -> String {
        ContentBlock::tool_result_text_content(&self.content)
    }
}

/// A no-op tool for the deferred-loading tests: registered after `build_default_for_test` and then
/// deferred, so `tool_load` is exercised against a tool that is genuinely deferred rather than by
/// re-deferring a production tool that ships active. It stands in for an MCP tool, so it can run
/// in the background as one can.
#[cfg(any(test, feature = "testing"))]
pub struct FixtureDeferredTool {
    pub name: String,
}

#[cfg(any(test, feature = "testing"))]
#[async_trait::async_trait]
impl Tool for FixtureDeferredTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition::new(
            self.name.clone(),
            format!("test fixture: deferred tool {}", self.name),
            serde_json::json!({"type": "object", "properties": {}}),
        )
    }

    fn required_permission(&self) -> Permission {
        Permission::Read
    }

    fn as_detachable(&self) -> Option<&dyn Detachable> {
        Some(self)
    }

    async fn execute(&self, input: serde_json::Value, context: ToolContext) -> Result<ToolOutput> {
        start_and_run(self, input, context).await
    }
}

#[cfg(any(test, feature = "testing"))]
#[async_trait]
impl Detachable for FixtureDeferredTool {
    async fn start(&self, _input: serde_json::Value, _context: &ToolContext) -> Result<Started> {
        Ok(Started::running(None, |_| async {
            Ok(ToolOutput::text("ok".to_string(), false))
        }))
    }
}

/// Helpers the tools' tests share with the fixtures the tests above them borrow.
#[cfg(any(test, feature = "testing"))]
pub(crate) mod testing {
    use super::*;

    pub(crate) fn shared_permission_for_test() -> meka_base::permission::SharedPermission {
        meka_base::permission::SharedPermission::new(
            Permission::Unrestricted,
            meka_base::permission::EnabledPermissions::ALL,
        )
    }
}

#[cfg(test)]
mod tests;
