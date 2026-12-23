//! Scratchpad: session-scoped, persisted key/value text store. Oversized tool outputs are
//! automatically redirected here and replaced inline with a preview + handle, keeping the
//! conversation context bounded. Provides write/read/edit/list/delete operations plus a regex
//! search mode.

use std::collections::HashMap;

use async_trait::async_trait;
use meka_base::{
    conversation::{ContentBlock, MAX_INLINE_RESULT_BYTES, Message, ToolResultContent},
    error::{MekaError, Result},
    permission::Permission,
    text::format_size,
};
use meka_provider::ToolDefinition;
use meka_store::{ScratchpadEntry, Store};
use uuid::Uuid;

use super::{
    SpillHint, Tool, ToolOutput,
    context::ContextGauge,
    util::{
        LineRange, MAX_SEARCH_MATCHES, line_range, lines_shown_notice, no_lines_notice,
        optional_str, optional_str_allowing_empty, resolve_session_id, search_lines,
        string_or_list,
    },
};

/// Number of bytes included in the inline preview.
const PREVIEW_BYTES: usize = 2_000;

/// Build a map from tool_use_id to (tool_name, input) for the ToolUse blocks in an assistant
/// message. A call that stands for another is that call here ([`crate::load_tool::named_call`]):
/// the entry its output goes to and the name a spill takes are the named tool's.
fn build_tool_use_map(assistant_message: &Message) -> HashMap<String, (String, serde_json::Value)> {
    let mut map = HashMap::new();
    for block in &assistant_message.content {
        if let ContentBlock::ToolUse {
            id, name, input, ..
        } = block
        {
            let call = match crate::load_tool::named_call(name, input) {
                Some(named) => (named.name.to_string(), named.arguments()),
                None => (name.clone(), input.clone()),
            };
            map.insert(id.clone(), call);
        }
    }
    map
}

/// What a call that named a scratchpad entry is answered with in place of its output.
pub(crate) fn build_scratchpad_reference(name: &str, size: usize) -> String {
    format!(
        "Output saved to scratchpad entry '{name}' ({size} bytes). \
         Use scratchpad_read to access it.",
    )
}

/// [`build_scratchpad_reference`], for a test above.
#[cfg(any(test, feature = "testing"))]
pub fn build_scratchpad_reference_for_test(name: &str, size: usize) -> String {
    build_scratchpad_reference(name, size)
}

/// What a result too large to keep inline becomes once its text is saved under `scratchpad_entry`:
/// the entry, the size and the opening, which every wire renders as a reference to read it by.
fn large_output(scratchpad_entry: String, text: &str) -> ToolResultContent {
    let preview_end = text.floor_char_boundary(PREVIEW_BYTES.min(text.len()));
    ToolResultContent::LargeOutput {
        scratchpad_entry,
        size_bytes: text.len(),
        preview: text[..preview_end].to_string(),
    }
}

/// Save tool results to the scratchpad when the agent explicitly requested it via the `scratchpad`
/// parameter on a tool call. Replaces the inline result with a brief reference.
///
/// `inherited_names` are the entries a parent lent this session read-only. The
/// `scratchpad_*` tools refuse to write those, and this door has to as well: it is the universal
/// parameter every tool takes, so `shell_execute({.., scratchpad: "<inherited>"})` would write a
/// local row under the parent's name and every later `scratchpad_read` find the shadow first. The
/// result stays inline, with the same refusal the tools give, so the model learns why.
///
/// `inline` names the calls whose result is a word about the call rather than the tool's output
/// ([`crate::ToolOutput::is_output`]): Meka's refusal, an argument error, an interruption,
/// or a failure from a tool whose failed result is a complaint. Those stay inline whatever the call
/// asked: the caller redirected the output, a sentence about the call is neither large nor
/// sensitive, and redirected it tells the caller only that the call failed, with a read of the
/// entry owed to learn why. A command's failure, its output with its exit code, is its output and
/// goes to the entry as asked. A result its tool keeps inline
/// ([`crate::Tool::keeps_result_inline`]) is named there too.
pub async fn save_explicit_scratchpad_results(
    store: &Store,
    session_id: Uuid,
    inherited_names: &[String],
    inline: &[String],
    assistant_message: &Message,
    results: &mut [ContentBlock],
) -> Result<()> {
    let tool_use_map = build_tool_use_map(assistant_message);

    for block in results.iter_mut() {
        if let ContentBlock::ToolResult {
            tool_use_id,
            content,
            ..
        } = block
        {
            let scratchpad_name = tool_use_map
                .get(tool_use_id.as_str())
                .and_then(|(_, input)| requested_entry(input));

            let Some(name) = scratchpad_name else {
                continue;
            };
            if inline.iter().any(|id| id == tool_use_id) {
                continue;
            }
            save_to_named_entry(store, session_id, inherited_names, name, content).await?;
        }
    }
    Ok(())
}

/// Save the output `content` holds under `name`, the entry its call named, and leave the reference
/// to it in its place with Meka's notes about the call; or, where `name` is one a parent lent,
/// leave the output with the refusal beside it. What a round's call
/// ([`save_explicit_scratchpad_results`]) and a checkpoint's call save their output through.
pub async fn save_to_named_entry(
    store: &Store,
    session_id: Uuid,
    inherited_names: &[String],
    name: &str,
    content: &mut Vec<ToolResultContent>,
) -> Result<()> {
    match redirect(inherited_names, name, content) {
        None => {}
        Some(Redirect::Refused(note)) => content.push(ToolResultContent::Text { text: note }),
        Some(Redirect::Save {
            name,
            text,
            reference,
        }) => {
            store
                .save_scratchpad_entry(session_id, &name, &text)
                .await?;
            let notes = notes_of(content);
            *content = std::iter::once(ToolResultContent::Text { text: reference })
                .chain(notes)
                .collect();
        }
    }
    Ok(())
}

/// What a call that asked for its output under an entry comes to: decided once, for a round's
/// results and a background run's report alike.
pub enum Redirect {
    /// The whole text goes to the entry `name`, and the call reads `reference` in its place.
    Save {
        name: String,
        text: String,
        reference: String,
    },
    /// The entry is one a parent lent read-only: the output stays where it is, with this note
    /// beside it, the refusal the `scratchpad_*` tools give.
    Refused(String),
}

/// The [`Redirect`] for output `content` asked to go under `name`, or `None` when it says
/// nothing to save. What goes to the entry is the tool's output; a note Meka wrote about the call
/// is not output, and stays with the call (see [`notes_of`]). `inherited_names` are the entries a
/// parent lent this session read-only.
pub fn redirect(
    inherited_names: &[String],
    name: &str,
    content: &[ToolResultContent],
) -> Option<Redirect> {
    let output: Vec<ToolResultContent> = content
        .iter()
        .filter(|item| !matches!(item, ToolResultContent::HarnessNote { .. }))
        .cloned()
        .collect();
    let text = ContentBlock::tool_result_text_content(&output);
    if text.is_empty() {
        return None;
    }
    if is_inherited(inherited_names, name) {
        return Some(Redirect::Refused(format!(
            "\n\n[Not saved to the scratchpad: {}]",
            inherited_refusal(name)
        )));
    }
    Some(Redirect::Save {
        name: name.to_string(),
        reference: build_scratchpad_reference(name, text.len()),
        text,
    })
}

/// The notes Meka wrote in `content` about the call, which stay with it when its output goes to an
/// entry.
pub fn notes_of(content: &[ToolResultContent]) -> Vec<ToolResultContent> {
    content
        .iter()
        .filter(|item| matches!(item, ToolResultContent::HarnessNote { .. }))
        .cloned()
        .collect()
}

/// Save `text` whole under a fresh entry named after `wanted`, for a result over its bound: the
/// one spill a round's results and a background run's report both take. Returns the entry's name.
pub async fn spill(store: &Store, session_id: Uuid, text: &str, wanted: String) -> Result<String> {
    let name = free_scratchpad_name(store, session_id, wanted).await?;
    store.save_scratchpad_entry(session_id, &name, text).await?;
    Ok(name)
}

/// Take each image in `content` out for a scratchpad entry of its base64 bytes, which
/// `image_render` reads, under a name after `wanted` that the session holds no entry under, and say
/// in its place where it goes; answers each entry's name and content, for the caller to write. For
/// a background run's report, which carries text alone: an image dropped from it is an answer the
/// model asked for and never got.
pub async fn image_entries(
    store: &Store,
    session_id: Uuid,
    content: &mut [ToolResultContent],
    wanted: &str,
) -> Result<Vec<(String, String)>> {
    let mut entries = Vec::new();
    let mut placed = Vec::new();
    let mut count = 0;
    // Named first and replaced after, so a read that fails leaves every image as it was rather
    // than some pointing at entries nobody writes.
    for (index, item) in content.iter().enumerate() {
        let ToolResultContent::Image { source } = item else {
            continue;
        };
        let data = match source {
            meka_base::image::ImageSource::Base64 { data, .. } => data.clone(),
            meka_base::image::ImageSource::Blob { hash, .. } => {
                use base64::Engine;
                let stored = store.load_blobs(vec![hash.clone()]).await?;
                match stored.first() {
                    Some(blob) => base64::engine::general_purpose::STANDARD.encode(&blob.bytes),
                    None => {
                        tracing::warn!("image {hash} is missing from the store; left as [Image]");
                        continue;
                    }
                }
            }
        };
        count += 1;
        let name =
            free_scratchpad_name(store, session_id, format!("{wanted}_image_{count}")).await?;
        placed.push((index, name.clone()));
        entries.push((name, data));
    }
    for (index, name) in placed {
        if let Some(item) = content.get_mut(index) {
            *item = ToolResultContent::Text {
                text: format!("[Image in scratchpad entry '{name}']"),
            };
        }
    }
    Ok(entries)
}

/// The entry a call asked its result to be saved under: its `scratchpad` argument, unless blank.
pub fn requested_entry(input: &serde_json::Value) -> Option<&str> {
    input
        .get(crate::SCRATCHPAD_PARAMETER)
        .and_then(|value| value.as_str())
        .filter(|name| !meka_base::text::is_blank(name))
}

/// Check each text block in tool results. If oversized, persist to DB and replace with a preview +
/// handle. Names are derived from the tool call's [`SpillHint`] (MCP adapters) or the tool name
/// otherwise, with a numeric suffix on collision. A result its tool sized to the context stays
/// inline whatever its size: it is already in the scratchpad, or was cut to fit, and spilling it
/// again would hand the model a preview of what it just asked for. So does one whose text the
/// model has to be shown whole, a load's schemas where no request declares the tool. `hints` is
/// typically the per-turn map owned by the agent; empty is fine.
pub async fn persist_oversized_results(
    store: &Store,
    session_id: Uuid,
    assistant_message: &Message,
    results: &mut [ContentBlock],
    hints: &std::collections::HashMap<String, SpillHint>,
) -> Result<()> {
    let tool_use_map = build_tool_use_map(assistant_message);
    let mut counter: usize = 0;

    for block in results.iter_mut() {
        if let ContentBlock::ToolResult {
            tool_use_id,
            content,
            ..
        } = block
        {
            let hint = hints.get(tool_use_id.as_str());
            if hint.is_some_and(|hint| hint.stays_inline) {
                continue;
            }
            let base_name = hint.and_then(|hint| hint.name.clone()).unwrap_or_else(|| {
                tool_use_map
                    .get(tool_use_id.as_str())
                    .map(|(name, _)| name.clone())
                    .unwrap_or_else(|| "unknown".to_string())
            });

            for item in content.iter_mut() {
                if let ToolResultContent::Text { text } = item {
                    if text.len() <= MAX_INLINE_RESULT_BYTES {
                        continue;
                    }

                    counter += 1;
                    // `counter` restarts at zero on every invocation (this runs once per
                    // assistant message) and `save_scratchpad_entry` is `INSERT OR REPLACE`
                    // keyed on `(session, name)`, so a name that repeats replaces an earlier
                    // spill under the handle the model still holds. The call id disambiguates
                    // where the provider mints one per call, and the store is asked where it does
                    // not: an OpenAI-compatible server may number calls from zero every turn, or
                    // send none.
                    let wanted =
                        format!("{}_{}_{}", base_name, short_call_id(tool_use_id), counter);
                    let name = spill(store, session_id, text, wanted).await?;
                    *item = large_output(name, text);
                }
            }
        }
    }
    Ok(())
}

/// `wanted`, or the first `wanted_<n>` the session holds no entry under.
pub async fn free_scratchpad_name(
    store: &Store,
    session_id: Uuid,
    wanted: String,
) -> meka_base::error::Result<String> {
    let mut name = wanted.clone();
    let mut attempt = 1;
    while store
        .load_scratchpad_entry(session_id, &name)
        .await?
        .is_some()
    {
        attempt += 1;
        name = format!("{wanted}_{attempt}");
    }
    Ok(name)
}

/// The `Created` column: an RFC 3339 stamp's date and time without its offset. Cut by characters,
/// since an imported archive may carry a stamp Meka did not write.
fn created_at_column(created_at: &str) -> String {
    created_at.chars().take(19).collect()
}

/// A short, name-safe slice of a provider tool-call id, for disambiguating scratchpad entries.
///
/// Ids run to ~30 characters (`toolu_01A9…`, `call_abc…`) and the whole thing in every entry name
/// would make `scratchpad_list` unreadable and the handles tedious for the model to quote back. The
/// tail is used rather than the head because providers put their fixed prefix at the front, so the
/// last few characters carry the entropy. Restricted to `[A-Za-z0-9]` because the name is also an
/// entry key.
fn short_call_id(tool_use_id: &str) -> String {
    let cleaned: String = tool_use_id
        .chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .collect();
    let tail: String = cleaned
        .chars()
        .rev()
        .take(6)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    if tail.is_empty() {
        "call".to_string()
    } else {
        tail
    }
}

pub(super) struct ScratchpadWriteTool {
    pub(crate) store: Store,
    pub(crate) site: crate::session::ToolSite,
    /// Names the parent has lent this sub-agent read-only. Writing to any of these is rejected so
    /// the child can't silently shadow the parent's copy. Empty on the root agent's registry.
    pub(crate) inherited_names: Vec<String>,
}

fn inherited_write_error(name: &str) -> Result<ToolOutput> {
    Ok(ToolOutput::failed(inherited_refusal(name)))
}

/// The one sentence every write door gives for an inherited name.
fn inherited_refusal(name: &str) -> String {
    format!(
        "scratchpad entry '{name}' is inherited read-only from the parent. \
         Pick a different name (e.g. \"{name}_local\") for your own scratchpad state.",
    )
}

fn is_inherited(inherited_names: &[String], name: &str) -> bool {
    inherited_names.iter().any(|candidate| candidate == name)
}

/// The entry `name` as the session sees it: its own, else its parent's when the parent lent it
/// that name, refused by `tool_name` when neither holds it. The one read every tool that takes an
/// entry by name goes through, so an entry `scratchpad_list` shows as inherited is one each of
/// them can open; a session's own entry shadows a lent one of the same name.
pub(crate) async fn load_visible_entry(
    store: &Store,
    session_id: Uuid,
    parent_session_id: Option<Uuid>,
    inherited_names: &[String],
    name: &str,
    tool_name: &str,
) -> Result<String> {
    let mut content = store.load_scratchpad_entry(session_id, name).await?;
    if content.is_none()
        && let Some(parent_session_id) = parent_session_id
        && is_inherited(inherited_names, name)
    {
        content = store.load_scratchpad_entry(parent_session_id, name).await?;
    }
    content.ok_or_else(|| MekaError::ToolExecution {
        tool_name: tool_name.to_string(),
        message: format!("scratchpad entry '{name}' not found"),
    })
}

#[async_trait]
impl Tool for ScratchpadWriteTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "scratchpad_write".to_string(),
            description: "Create or overwrite a session-scoped scratchpad entry. Stored content survives compaction and is loaded on demand. Use it for working notes or intermediate results; a tool call's `scratchpad` parameter saves its output directly. Inherited parent entries are read-only.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "Name for the scratchpad entry."
                    },
                    "content": {
                        "type": "string",
                        "description": "The content to store."
                    }
                },
                "required": ["name", "content"]
            }),
            ..Default::default()
        }
    }

    fn required_permission(&self) -> Permission {
        Permission::Read
    }

    fn keeps_result_inline(&self) -> bool {
        true
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        _context: crate::ToolContext,
    ) -> Result<ToolOutput> {
        let name = &super::util::require_str(&input, "name", "scratchpad_write")?;
        let content =
            &super::util::require_str_allowing_empty(&input, "content", "scratchpad_write")?;

        if is_inherited(&self.inherited_names, name) {
            return inherited_write_error(name);
        }

        let session_id = resolve_session_id(&self.site.session_id, "scratchpad_write")?;

        self.store
            .save_scratchpad_entry(session_id, name, content)
            .await?;

        Ok(ToolOutput::text(
            format!(
                "Stored {} bytes as scratchpad entry '{}'",
                content.len(),
                name,
            ),
            false,
        ))
    }
}

pub(super) struct ScratchpadReadTool {
    pub(crate) store: Store,
    pub(crate) site: crate::session::ToolSite,
    /// Sub-agent fallback: when the read misses the active (child) session, retry against this
    /// parent session for names listed in [`Self::inherited_names`]. `None` on the root agent's
    /// registry; no fallback path is taken.
    pub(crate) parent_session_id: Option<Uuid>,
    /// Allowlist of parent-scoped scratchpad names the sub-agent is permitted to read. Empty on
    /// the root agent.
    pub(crate) inherited_names: Vec<String>,
    /// What a whole read is sized against, so a read the model asked for at full size arrives
    /// whole where it fits and cut where it would not, rather than spilled back into the
    /// scratchpad it came from.
    pub(crate) gauge: ContextGauge,
}

#[async_trait]
impl Tool for ScratchpadReadTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "scratchpad_read".to_string(),
            description: format!(
                "Read a scratchpad entry, including `<large-output>` references and granted parent \
                 entries. Returns the lines from `start` to `end`, cut to what fits in the context \
                 window, and says where to continue. `regex` returns up to {MAX_SEARCH_MATCHES} \
                 matching `line:text` rows instead, whose line numbers are valid `start` values. \
                 Reads are not spilled back to the scratchpad."
            ),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "The scratchpad entry name."
                    },
                    "start": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "First line to return, counted from 1. Default: 1."
                    },
                    "end": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Last line to return, inclusive. Default: the last line of \
                                        the entry."
                    },
                    "regex": {
                        "type": "string",
                        "description": format!(
                            "If provided, search the entry with this regex pattern \
                             and return matching lines (max {MAX_SEARCH_MATCHES} matches) instead of a line range."
                        )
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

    fn keeps_result_inline(&self) -> bool {
        true
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        _context: crate::ToolContext,
    ) -> Result<ToolOutput> {
        let name = &super::util::require_str(&input, "name", "scratchpad_read")?;
        // Parsed ahead of the load and of the regex path, as `file_read` parses it ahead of its
        // I/O, so a malformed range is refused the same way whichever tool and mode it came with.
        let range = line_range(&input, "scratchpad_read")?.unwrap_or(LineRange::WHOLE);

        let session_id = resolve_session_id(&self.site.session_id, "scratchpad_read")?;

        let content = load_visible_entry(
            &self.store,
            session_id,
            self.parent_session_id,
            &self.inherited_names,
            name,
            "scratchpad_read",
        )
        .await?;

        if let Some(pattern) = optional_str(&input, "regex", "scratchpad_read")? {
            return search_lines(&content, pattern, "scratchpad_read");
        }

        read_mode(name, &content, range, &self.gauge)
    }
}

/// The lines of an entry from `start` to `end`, bounded to what may go into the context: by the
/// gauge when the window is known, and at the inline bound, as any other tool's result is, when it
/// is not. The cut lands on the last line boundary inside the grant, so a reply never ends
/// mid-line and the model continues from a line it has not seen, except when the first line asked
/// for is itself larger than the grant, which the reply says. The reply is marked as sized so the
/// spill pass leaves it inline; a regex search is not, being bounded by its match cap, and so
/// still spills when a few enormous lines match.
fn read_mode(
    name: &str,
    content: &str,
    range: LineRange,
    gauge: &ContextGauge,
) -> Result<ToolOutput> {
    let total_lines = content.lines().count();
    let Some((span_start, span_end)) = line_span(content, range.first_index(), range.count())
    else {
        return Ok(ToolOutput::text(
            no_lines_notice(range.start, &format!("entry '{name}'"), total_lines),
            false,
        ));
    };
    let wanted = &content[span_start..span_end];

    // The grant is charged before the cut is snapped back to a line boundary, so the partial line
    // is paid for and not sent. The over-charge is at most that one line, which a blob can make
    // large, and it lasts only until the round's measurement replaces the reservation; the bound
    // errs on that side by design.
    let granted = match gauge.reserve(wanted) {
        Some(granted) => granted,
        None => MAX_INLINE_RESULT_BYTES.min(wanted.len()),
    };
    let granted = wanted.floor_char_boundary(granted);
    let mut shown = wanted;
    let mut cut_short = false;
    let mut first_line_cut = false;
    if granted < wanted.len() {
        cut_short = true;
        // A newline at the grant's edge ends a line the grant holds whole; otherwise the last
        // newline inside the grant ends the last whole line. Searching only inside the grant
        // would report a line that fit exactly as one that did not.
        let boundary = if wanted.as_bytes().get(granted) == Some(&b'\n') {
            Some(granted)
        } else {
            wanted[..granted].rfind('\n')
        };
        match boundary {
            Some(at) => shown = wanted[..at].strip_suffix('\r').unwrap_or(&wanted[..at]),
            None => {
                shown = &wanted[..granted];
                first_line_cut = true;
            }
        }
    }

    let notice = if first_line_cut {
        let first_line_bytes = wanted
            .find('\n')
            .map_or(wanted.len(), |at| wanted[..at].trim_end_matches('\r').len());
        format!(
            "(line {} is {} and does not fit in the context window; showing its first {}. Save \
             the entry to a file with scratchpad_save_file and cut it with the shell)",
            range.start,
            format_size(first_line_bytes),
            format_size(shown.len()),
        )
    } else {
        // `shown` never ends with its last line's terminator, so its newlines separate lines.
        let last = range.start.saturating_add(shown.matches('\n').count());
        lines_shown_notice(
            range.start,
            last,
            total_lines,
            cut_short.then_some("cut to what fits in the context window now"),
        )
    };
    let mut output = ToolOutput::text(format!("{shown}\n\n{notice}"), false);
    output.spill_hint = SpillHint::sized_to_context();
    Ok(output)
}

/// The byte span of `count` lines from the 0-based line `first`, or every line from it when
/// `count` is `None`, ending before the last line's terminator so the notice after the lines
/// stands apart from them. `None` when `first` is past the last line.
fn line_span(content: &str, first: usize, count: Option<usize>) -> Option<(usize, usize)> {
    let mut offset = 0;
    let mut start = None;
    let mut end = 0;
    for (index, piece) in content.split_inclusive('\n').enumerate() {
        if index == first {
            start = Some(offset);
        }
        if index >= first {
            let body = piece.strip_suffix('\n').unwrap_or(piece);
            let body = body.strip_suffix('\r').unwrap_or(body);
            end = offset + body.len();
            if count.is_some_and(|count| index + 1 - first >= count) {
                break;
            }
        }
        offset += piece.len();
    }
    start.map(|start| (start, end))
}

pub(super) struct ScratchpadEditTool {
    pub(crate) store: Store,
    pub(crate) site: crate::session::ToolSite,
    /// See [`ScratchpadWriteTool::inherited_names`].
    pub(crate) inherited_names: Vec<String>,
}

#[async_trait]
impl Tool for ScratchpadEditTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "scratchpad_edit".to_string(),
            description: "Edit a scratchpad entry. Supply either `content` to overwrite it, or `old_string` and `new_string` for replacement. Replacement changes the first match unless `replace_all` is true; duplicate matches are not refused. Inherited parent entries are read-only.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "The scratchpad entry name to edit."
                    },
                    "content": {
                        "type": "string",
                        "description": "Full replacement content (mutually exclusive with `old_string`/`new_string`)."
                    },
                    "old_string": {
                        "type": "string",
                        "description": "The exact string to find and replace."
                    },
                    "new_string": {
                        "type": "string",
                        "description": "The replacement string."
                    },
                    "replace_all": {
                        "type": "boolean",
                        "default": false,
                        "description": "Replace every occurrence. Default: false."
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

    fn keeps_result_inline(&self) -> bool {
        true
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        _context: crate::ToolContext,
    ) -> Result<ToolOutput> {
        let name = &super::util::require_str(&input, "name", "scratchpad_edit")?;

        if is_inherited(&self.inherited_names, name) {
            return inherited_write_error(name);
        }

        let session_id = resolve_session_id(&self.site.session_id, "scratchpad_edit")?;

        // Full overwrite mode; an empty `content` empties the entry, as `scratchpad_write` would.
        if let Some(new_content) =
            optional_str_allowing_empty(&input, "content", "scratchpad_edit")?
        {
            let updated = self
                .store
                .update_scratchpad_entry(session_id, name, new_content)
                .await?;

            return if updated {
                Ok(ToolOutput::text(
                    format!(
                        "Scratchpad entry '{}' overwritten ({} bytes)",
                        name,
                        new_content.len()
                    ),
                    false,
                ))
            } else {
                Ok(ToolOutput::failed(format!(
                    "scratchpad entry '{name}' not found"
                )))
            };
        }

        // String replacement mode
        let old_string =
            optional_str(&input, "old_string", "scratchpad_edit")?.ok_or_else(|| {
                MekaError::ToolExecution {
                    tool_name: "scratchpad_edit".to_string(),
                    message: "provide either 'content' for full overwrite \
                    or 'old_string'/'new_string' for replacement"
                        .to_string(),
                }
            })?;
        // Empty is the replacement that deletes `old_string`.
        let new_string = optional_str_allowing_empty(&input, "new_string", "scratchpad_edit")?
            .ok_or_else(|| MekaError::ToolExecution {
                tool_name: "scratchpad_edit".to_string(),
                message: "missing 'new_string' parameter".to_string(),
            })?;
        let replace_all =
            super::util::optional_bool(&input, "replace_all", "scratchpad_edit")?.unwrap_or(false);

        let (wanted, replacement) = (old_string.to_string(), new_string.to_string());
        let replaced = self
            .store
            .edit_scratchpad_entry(session_id, name, move |existing| {
                if !existing.contains(&wanted) {
                    return (None, None);
                }
                let (updated, count) = if replace_all {
                    let count = existing.matches(&wanted).count();
                    (existing.replace(&wanted, &replacement), count)
                } else {
                    (existing.replacen(&wanted, &replacement, 1), 1)
                };
                let bytes = updated.len();
                (Some(updated), Some((count, bytes)))
            })
            .await?
            .ok_or_else(|| MekaError::ToolExecution {
                tool_name: "scratchpad_edit".to_string(),
                message: format!("scratchpad entry '{name}' not found"),
            })?;

        let Some((count, bytes)) = replaced else {
            return Ok(ToolOutput::failed(format!(
                "'{}' not found in scratchpad entry '{}'",
                super::util::truncate_string(old_string, 100),
                name,
            )));
        };

        Ok(ToolOutput::text(
            format!("Scratchpad entry '{name}': replaced {count} occurrence(s) ({bytes} bytes)"),
            false,
        ))
    }
}

pub(super) struct ScratchpadListTool {
    pub(crate) store: Store,
    pub(crate) site: crate::session::ToolSite,
    /// Sub-agent fallback: list also enumerates parent entries filtered by
    /// [`Self::inherited_names`], rendered in a trailing `(inherited)` section. `None` on the
    /// root agent.
    pub(crate) parent_session_id: Option<Uuid>,
    /// Allowlist of parent-scoped scratchpad names visible to this sub-agent. Empty on the primary
    /// agent.
    pub(crate) inherited_names: Vec<String>,
}

#[async_trait]
impl Tool for ScratchpadListTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "scratchpad_list".to_string(),
            description: "List scratchpad entries in the current session with their name, size, \
                creation time, and origin. Sub-agent entries inherited read-only from the \
                parent session appear in the same table with origin `inherited`."
                .to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {}
            }),
            ..Default::default()
        }
    }

    fn required_permission(&self) -> Permission {
        Permission::Read
    }

    fn keeps_result_inline(&self) -> bool {
        true
    }

    async fn execute(
        &self,
        _input: serde_json::Value,
        _context: crate::ToolContext,
    ) -> Result<ToolOutput> {
        let session_id = resolve_session_id(&self.site.session_id, "scratchpad_list")?;

        let own = self.store.list_scratchpad_entries(session_id).await?;

        // Inherited (parent) entries, filtered to the allowlist so the sub-agent never sees parent
        // state it wasn't explicitly granted.
        let mut rows: Vec<(ScratchpadEntry, &'static str)> =
            own.into_iter().map(|entry| (entry, "own")).collect();
        if let Some(parent_sid) = self.parent_session_id
            && !self.inherited_names.is_empty()
        {
            let parent_entries = self.store.list_scratchpad_entries(parent_sid).await?;
            rows.extend(
                parent_entries
                    .into_iter()
                    .filter(|entry| is_inherited(&self.inherited_names, &entry.name))
                    .map(|entry| (entry, "inherited")),
            );
        }

        if rows.is_empty() {
            return Ok(ToolOutput::text("Scratchpad is empty.".to_string(), false));
        }

        let table_rows: Vec<Vec<String>> = rows
            .iter()
            .map(|(entry, origin)| {
                vec![
                    entry.name.clone(),
                    format_size(entry.size),
                    created_at_column(&entry.created_at),
                    origin.to_string(),
                ]
            })
            .collect();
        let mut output =
            meka_base::text::format_columns(&["Name", "Size", "Created", "Origin"], &table_rows);
        output.push_str(&format!("\n{} entries total", rows.len()));

        Ok(ToolOutput::text(output, false))
    }
}

pub(super) struct ScratchpadMergeTool {
    pub(crate) store: Store,
    pub(crate) site: crate::session::ToolSite,
    /// See [`ScratchpadReadTool::parent_session_id`]. Sources may be inherited from the parent's
    /// scratchpad.
    pub(crate) parent_session_id: Option<Uuid>,
    /// See [`ScratchpadWriteTool::inherited_names`]. The `target` is blocked if listed here;
    /// sources are also matched against this set for the parent-fallback read.
    pub(crate) inherited_names: Vec<String>,
}

#[async_trait]
impl Tool for ScratchpadMergeTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "scratchpad_merge".to_string(),
            description: "Combine entries without returning their contents inline. Joins `sources` in the given order, then own entries matching `prefix` in name order, excluding `target`. Keeps the sources and overwrites the target. Inherited entries may be sources but not the target.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "sources": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Names of scratchpad entries to combine, in this order. \
                                        Optional when `prefix` is given."
                    },
                    "prefix": {
                        "type": "string",
                        "description": "Also combine every own entry whose name starts with this, \
                                        in name order, after `sources`. `target` itself is never \
                                        selected."
                    },
                    "target": {
                        "type": "string",
                        "description": "Name to store the merged result under. Overwrites if it already exists."
                    },
                    "format": {
                        "type": "string",
                        "enum": ["concat_with_headers", "concat", "json_array"],
                        "default": "concat_with_headers",
                        "description": "`concat_with_headers` adds entry-name headings; `concat` joins with newlines; `json_array` parses each entry as JSON, or quotes it as a string."
                    }
                },
                "required": ["target"]
            }),
            ..Default::default()
        }
    }

    fn required_permission(&self) -> Permission {
        Permission::Read
    }

    fn keeps_result_inline(&self) -> bool {
        true
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        _context: crate::ToolContext,
    ) -> Result<ToolOutput> {
        let target = &super::util::require_str(&input, "target", "scratchpad_merge")?;

        if is_inherited(&self.inherited_names, target) {
            return inherited_write_error(target);
        }

        let mut sources: Vec<String> =
            string_or_list(&input, "sources", "scratchpad_merge")?.unwrap_or_default();
        let prefix = optional_str(&input, "prefix", "scratchpad_merge")?;
        if sources.is_empty() && prefix.is_none() {
            return Ok(ToolOutput::failed(
                "name at least one entry in 'sources', or give a 'prefix'",
            ));
        }

        let format =
            optional_str(&input, "format", "scratchpad_merge")?.unwrap_or("concat_with_headers");

        let session_id = resolve_session_id(&self.site.session_id, "scratchpad_merge")?;

        // The prefix selects this session's own entries, in name order so the merge is the same
        // however the entries were written, after whatever `sources` named. The target is left
        // out: a merge into `report-all` from `report-` must not fold the previous result back in.
        if let Some(prefix) = prefix {
            let mut matched: Vec<String> = self
                .store
                .list_scratchpad_entries(session_id)
                .await?
                .into_iter()
                .map(|entry| entry.name)
                .filter(|name| {
                    name.starts_with(prefix) && name != target && !sources.contains(name)
                })
                .collect();
            matched.sort();
            sources.extend(matched);
            if sources.is_empty() {
                return Ok(ToolOutput::failed(format!(
                    "no scratchpad entry starts with '{prefix}'"
                )));
            }
        }

        // Any missing source aborts the merge, so the target is never partially written.
        let mut loaded: Vec<(String, String)> = Vec::with_capacity(sources.len());
        for name in &sources {
            let content = load_visible_entry(
                &self.store,
                session_id,
                self.parent_session_id,
                &self.inherited_names,
                name,
                "scratchpad_merge",
            )
            .await?;
            loaded.push((name.clone(), content));
        }

        let merged = match format {
            "concat" => loaded
                .iter()
                .map(|(_, body)| body.as_str())
                .collect::<Vec<_>>()
                .join("\n"),
            "json_array" => {
                let values: Vec<serde_json::Value> = loaded
                    .iter()
                    .map(|(_, body)| {
                        serde_json::from_str::<serde_json::Value>(body)
                            .unwrap_or_else(|_| serde_json::Value::String(body.clone()))
                    })
                    .collect();
                serde_json::to_string(&values).map_err(|error| MekaError::ToolExecution {
                    tool_name: "scratchpad_merge".to_string(),
                    message: format!("failed to serialize merged JSON array: {error}"),
                })?
            }
            "concat_with_headers" => {
                let mut output = String::new();
                for (index, (name, body)) in loaded.iter().enumerate() {
                    if index > 0 {
                        output.push('\n');
                    }
                    output.push_str(&format!("--- {name} ---\n"));
                    output.push_str(body);
                }
                output
            }
            other => {
                return Ok(ToolOutput::failed(format!(
                    "unknown `format` value '{other}' (expected \
                     'concat_with_headers', 'concat', or 'json_array')",
                )));
            }
        };

        let merged_size = merged.len();
        self.store
            .save_scratchpad_entry(session_id, target, &merged)
            .await?;

        Ok(ToolOutput::text(
            format!(
                "Merged {} entries into scratchpad entry '{}' ({} bytes)",
                loaded.len(),
                target,
                merged_size,
            ),
            false,
        ))
    }
}

pub(super) struct ScratchpadDeleteTool {
    pub(crate) store: Store,
    pub(crate) site: crate::session::ToolSite,
    /// See [`ScratchpadWriteTool::inherited_names`].
    pub(crate) inherited_names: Vec<String>,
}

#[async_trait]
impl Tool for ScratchpadDeleteTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "scratchpad_delete".to_string(),
            description: "Delete a scratchpad entry by name to free up space. When you are \
                a sub-agent, names inherited read-only from the parent cannot be deleted."
                .to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "The scratchpad entry name to delete."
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

    fn keeps_result_inline(&self) -> bool {
        true
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        _context: crate::ToolContext,
    ) -> Result<ToolOutput> {
        let name = &super::util::require_str(&input, "name", "scratchpad_delete")?;

        if is_inherited(&self.inherited_names, name) {
            return inherited_write_error(name);
        }

        let session_id = resolve_session_id(&self.site.session_id, "scratchpad_delete")?;

        let deleted = self.store.delete_scratchpad_entry(session_id, name).await?;

        if deleted {
            Ok(ToolOutput::text(
                format!("Scratchpad entry '{name}' deleted"),
                false,
            ))
        } else {
            Ok(ToolOutput::failed(format!(
                "scratchpad entry '{name}' not found"
            )))
        }
    }
}

pub(super) struct ScratchpadRenameTool {
    pub(crate) store: Store,
    pub(crate) site: crate::session::ToolSite,
    /// See [`ScratchpadWriteTool::inherited_names`].
    pub(crate) inherited_names: Vec<String>,
}

#[async_trait]
impl Tool for ScratchpadRenameTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "scratchpad_rename".to_string(),
            description: "Rename a scratchpad entry from `old` to `new` without round-tripping \
                the content through the conversation. Errors if `old` doesn't exist, if `new` \
                already exists, or (for sub-agents) if either name is inherited read-only from \
                the parent."
                .to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "old": {
                        "type": "string",
                        "description": "Current scratchpad entry name."
                    },
                    "new": {
                        "type": "string",
                        "description": "Replacement scratchpad entry name."
                    }
                },
                "required": ["old", "new"]
            }),
            ..Default::default()
        }
    }

    fn required_permission(&self) -> Permission {
        Permission::Read
    }

    fn keeps_result_inline(&self) -> bool {
        true
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        _context: crate::ToolContext,
    ) -> Result<ToolOutput> {
        let old = &super::util::require_str(&input, "old", "scratchpad_rename")?;
        let new = &super::util::require_str(&input, "new", "scratchpad_rename")?;

        // Block both ends. Renaming away from an inherited source would be a no-op against the
        // parent's row but implies the sub-agent owns the name; renaming to an inherited target
        // would create a child shadow. Either way: reject early with the same error text the other
        // mutators use, naming the offending entry.
        if is_inherited(&self.inherited_names, old) {
            return inherited_write_error(old);
        }
        if is_inherited(&self.inherited_names, new) {
            return inherited_write_error(new);
        }

        if old == new {
            return Ok(ToolOutput::failed(format!(
                "scratchpad entry '{old}' is already named that"
            )));
        }

        let session_id = resolve_session_id(&self.site.session_id, "scratchpad_rename")?;

        let outcome = self
            .store
            .rename_scratchpad_entry(session_id, old, new)
            .await?;

        match outcome {
            meka_store::RenameOutcome::Renamed => Ok(ToolOutput::text(
                format!("Renamed scratchpad entry '{old}' to '{new}'"),
                false,
            )),
            meka_store::RenameOutcome::NotFound => Ok(ToolOutput::failed(format!(
                "scratchpad entry '{old}' not found"
            ))),
            meka_store::RenameOutcome::TargetExists => Ok(ToolOutput::failed(format!(
                "scratchpad entry '{new}' already exists; delete it first or pick a different \
                 name",
            ))),
        }
    }
}

pub(super) struct ScratchpadLoadFileTool {
    pub(crate) store: Store,
    pub(crate) site: crate::session::ToolSite,
    /// See [`ScratchpadWriteTool::inherited_names`].
    pub(crate) inherited_names: Vec<String>,
}

#[async_trait]
impl Tool for ScratchpadLoadFileTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "scratchpad_load_file".to_string(),
            description: "Read a file's contents directly into the scratchpad without routing \
                the bytes through the conversation. Useful for staging a large captured log or \
                document that you want to hand to sub-agents via `inherit_scratchpad` on \
                `agent_spawn`; the model never sees the payload. UTF-8 text only; binary \
                files are refused with the detected MIME type. For binary content, pass the \
                file path directly to whatever tool will consume it; sub-agents inherit the \
                parent's filesystem access. Overwrites an existing entry of the same name. \
                Sub-agents cannot load into a name inherited read-only from the parent."
                .to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "The file path to read."
                    },
                    "name": {
                        "type": "string",
                        "description": "Name to store the contents under in the scratchpad."
                    }
                },
                "required": ["path", "name"]
            }),
            ..Default::default()
        }
    }

    fn required_permission(&self) -> Permission {
        Permission::Read
    }

    fn keeps_result_inline(&self) -> bool {
        true
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        context: crate::ToolContext,
    ) -> Result<ToolOutput> {
        let path = super::util::require_str(&input, "path", "scratchpad_load_file")?;
        let name = &super::util::require_str(&input, "name", "scratchpad_load_file")?;

        if is_inherited(&self.inherited_names, name) {
            return inherited_write_error(name);
        }

        let session_id = resolve_session_id(&self.site.session_id, "scratchpad_load_file")?;

        let canonical = super::util::admit_read("scratchpad_load_file", &self.site, &path).await?;

        // Raw bytes rather than a `String`, so a UTF-8 failure can be sniffed once and the model
        // told what kind of binary it tried to load. The happy path pays one extra allocation,
        // negligible at the sizes this tool is meant for.
        let bytes = super::file::read_file_bytes(&canonical, &context.cancellation)
            .await?
            .map_err(|error| MekaError::ToolExecution {
                tool_name: "scratchpad_load_file".to_string(),
                message: format!("failed to read '{path}': {error}"),
            })?;

        let content = match String::from_utf8(bytes) {
            Ok(text) => text,
            Err(utf8_error) => {
                let bytes = utf8_error.as_bytes();
                let detected = infer::get(bytes)
                    .map(|kind| format!(" Detected MIME type: {}.", kind.mime_type()))
                    .unwrap_or_default();
                return Ok(ToolOutput::failed(format!(
                    "'{}' is not valid UTF-8: {}.{}",
                    path,
                    utf8_error.utf8_error(),
                    detected,
                )));
            }
        };

        let byte_count = content.len();
        self.store
            .save_scratchpad_entry(session_id, name, &content)
            .await?;

        Ok(ToolOutput::text(
            format!("Loaded {byte_count} bytes from '{path}' into scratchpad entry '{name}'",),
            false,
        ))
    }
}

pub(super) struct ScratchpadSaveFileTool {
    /// The write boundary, shared with `file_write`. This tool reads as the scratchpad's
    /// `file_write` and lands bytes at a path the user named, so it is fenced the same way.
    pub(crate) scope: meka_base::workspace::WriteScope,
    pub(crate) store: Store,
    pub(crate) site: crate::session::ToolSite,
    /// See [`ScratchpadReadTool::parent_session_id`].
    pub(crate) parent_session_id: Option<Uuid>,
    /// See [`ScratchpadReadTool::inherited_names`].
    pub(crate) inherited_names: Vec<String>,
    /// The same tracker `file_write` and `file_edit` stamp.
    ///
    /// This tool is described to the model as the scratchpad's `file_write`, and it lands bytes at
    /// a path the user named, so it has to leave the same record: otherwise the tracker keeps the
    /// pre-save stamp and the next `file_write` or `file_edit` on that path is refused as if
    /// something else had written it.
    pub(crate) read_tracker: crate::ReadTracker,
}

#[async_trait]
impl Tool for ScratchpadSaveFileTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "scratchpad_save_file".to_string(),
            description: "Save a scratchpad entry to a UTF-8 file without returning its contents inline. Creates parent directories and refuses to replace an existing file unless `force` is true. Workspace write boundaries apply. Inherited entries may be saved.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "The scratchpad entry to read from."
                    },
                    "path": {
                        "type": "string",
                        "description": "The file path to write to."
                    },
                    "force": {
                        "type": "boolean",
                        "default": false,
                        "description": "Proceed despite the file already existing, or existing but \
                                        being unreadable. Default: false."
                    }
                },
                "required": ["name", "path"]
            }),
            ..Default::default()
        }
    }

    fn required_permission(&self) -> Permission {
        Permission::Workspace
    }

    fn keeps_result_inline(&self) -> bool {
        true
    }

    async fn refusal_at_level(
        &self,
        level: Permission,
        input: &serde_json::Value,
    ) -> Option<ToolOutput> {
        super::file::write_fence_refusal(
            "scratchpad_save_file",
            &self.site.cwd,
            &self.scope,
            level,
            input,
        )
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        context: crate::ToolContext,
    ) -> Result<ToolOutput> {
        let name = &super::util::require_str(&input, "name", "scratchpad_save_file")?;
        let path = super::util::require_str(&input, "path", "scratchpad_save_file")?;

        let session_id = resolve_session_id(&self.site.session_id, "scratchpad_save_file")?;

        let content = load_visible_entry(
            &self.store,
            session_id,
            self.parent_session_id,
            &self.inherited_names,
            name,
            "scratchpad_save_file",
        )
        .await?;

        // Shared with `file_write` rather than mirrored, because the two must agree on the file
        // they name and on the lock they take, and a copy of the resolution here would agree on
        // neither.
        // Both are dispatched concurrently from one assistant message and both write through a temp
        // file derived from the target, so two calls naming one path could interleave.
        let (target, _write_guard) = super::file::resolve_write_target(
            "scratchpad_save_file",
            &self.site.cwd,
            &self.scope,
            &path,
            &context.cancellation,
        )
        .await?;

        // Asked under the write lock, so the answer is still true when the write happens. This
        // tool reads as the scratchpad's `file_write`, so it refuses to replace an existing file
        // the same way, and `force` is the same escape hatch, spelled the same way.
        let force =
            super::util::optional_bool(&input, "force", "scratchpad_save_file")?.unwrap_or(false);
        // "Cannot tell" is not "does not exist": a target that is there but cannot be stat'ed (a
        // symlink loop, an I/O error) must not be written over without `force`. `file_write`
        // refuses the same case with the same escape hatch.
        let replaced = match tokio::fs::metadata(&target).await {
            Ok(meta) => Some(meta.len()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) if force => {
                let path = target.display();
                tracing::debug!(
                    "scratchpad_save_file: failed to stat '{path}' ({error}); `force` is set, \
                     writing anyway"
                );
                None
            }
            Err(error) => {
                return Ok(ToolOutput::failed(format!(
                    "'{path}' exists but could not be read ({error}), so Meka cannot tell what \
                     saving would replace. Pass force=true to overwrite."
                )));
            }
        };
        if let Some(existing_bytes) = replaced
            && !force
        {
            return Ok(ToolOutput::failed(format!(
                "'{path}' already exists ({existing_bytes} bytes) and saving would replace it. \
                 Read it first if you need what it says, pick another path, or set force=true."
            )));
        }

        let byte_count = content.len();
        super::file::write_file_bytes(&target, content.as_bytes())
            .await
            .map_err(|error| MekaError::ToolExecution {
                tool_name: "scratchpad_save_file".to_string(),
                message: format!("failed to write '{path}': {error}"),
            })?;

        // Stamped like any other write Meka performs, so the next `file_write` or `file_edit` on
        // this path does not mistake Meka's own bytes for someone else's. `FileRoute::Local`
        // because this wrote to disk directly rather than through an editor delegate.
        super::file::record_write(
            &self.read_tracker,
            target.clone(),
            super::file::FileRoute::Local,
            &content,
        )
        .await;

        Ok(ToolOutput::text(
            format!(
                "Saved {} bytes from scratchpad entry '{}' to '{}'{}",
                byte_count,
                name,
                path,
                match replaced {
                    Some(existing_bytes) => format!(", replacing {existing_bytes} bytes"),
                    None => String::new(),
                }
            ),
            false,
        ))
    }
}

#[cfg(test)]
mod tests;
