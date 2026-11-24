//! The model's reading of the store's conversations: `conversation_search` / `conversation_read`
//! over the full log of one or more sessions, and `session_list` / `session_search` over the
//! sessions themselves.
//!
//! The conversation tools read a session's history as every surface shows it
//! ([`crate::store::Said`]), including turns that compaction summarized away and removed from the
//! model's context. Compaction never deletes (it appends a boundary, [`meka_base::conversation`]),
//! so every turn is still on disk in the `messages` table; these tools give the model a way back to
//! detail the summary may have dropped. Which sessions a call may
//! reach is one rule, [`readable_sessions`]: the caller's own and its direct children, or every
//! session at `unrestricted`.
//!
//! A rewind is the one thing that does remove turns from this view. That is deliberate: `/rewind`
//! exists to take a turn back, and a search that could hand it straight back to the model would
//! defeat it. Those turns remain on disk and in `meka session export`.

use async_trait::async_trait;
use meka_base::{
    conversation::{ContentBlock, Message},
    error::{MekaError, Result},
    permission::Permission,
};
use uuid::Uuid;

use super::{
    Tool, ToolOutput,
    util::{
        MAX_SEARCH_MATCHES, compile_user_regex, optional_str, require_str, resolve_session_id,
        string_or_list,
    },
};
use crate::{
    provider::ToolDefinition,
    store::{SessionFilter, SessionReach, Store},
};

/// Default number of matches `conversation_search` returns when the caller doesn't set `limit`.
const DEFAULT_CONVERSATION_SEARCH_LIMIT: usize = 20;
/// Hard cap on how many messages `conversation_read` returns in one call.
const MAX_CONVERSATION_READ_MESSAGES: usize = 20;
/// Each `conversation_search` match line is truncated to this many characters so the result stays
/// compact.
const SNIPPET_CHARS: usize = 200;
/// Rows `session_list` shows at most. What is older is `session_search`'s to find.
const SESSION_LIST_ROWS: u32 = 50;
/// Characters of a title a listing shows the model: enough to recognize a conversation by.
const TITLE_EXCERPT_CHARS: usize = 80;
/// Default number of sessions `session_search` returns when the caller doesn't set `limit`.
const DEFAULT_SESSION_SEARCH_LIMIT: usize = 10;

/// How many sessions one `conversation_search` call may name. Each is a whole log loaded and
/// scanned; the store-wide question belongs to `session_search`'s index.
const MAX_SEARCHED_SESSIONS: usize = 20;

/// The sessions a call from `site` may read, by the one rule every session-reading tool applies:
/// the caller's own and its direct children, or every session at `unrestricted`, the level defined
/// as no boundary and at which the shell reaches the store anyway. Read live, so a sub-agent's
/// reach moves with its parent's level. `include_children` is the store-wide switch and moot
/// within a tree, whose children are the point.
fn readable_sessions(
    site: &crate::session::ToolSite,
    include_children: bool,
    tool_name: &str,
) -> Result<SessionReach> {
    let own = resolve_session_id(&site.session_id, tool_name)?;
    // The level itself, not `allows`: `workspace` admits a tool that requires `unrestricted` to
    // the gate, and this is a boundary question, which only the top level disclaims.
    Ok(if site.permission.get() == Permission::Unrestricted {
        SessionReach::Store(crate::store::SessionFilter {
            include_children,
            ..Default::default()
        })
    } else {
        SessionReach::Tree(own)
    })
}

/// What a model passed as a session, resolved within `reach`: a full id, or a prefix exactly one
/// session there starts with.
///
/// Within a tree an id that is not there gets one answer whether or not it exists, so a probe
/// learns nothing about the sessions it may not read.
async fn resolve_readable_session(
    store: &Store,
    reach: &SessionReach,
    wanted: &str,
    tool_name: &str,
) -> Result<Uuid> {
    let wanted = wanted.trim();
    let root = match reach {
        SessionReach::Store(_) => {
            return store.resolve_session_id(wanted).await.map_err(|error| {
                MekaError::ToolExecution {
                    tool_name: tool_name.to_string(),
                    message: error.to_string(),
                }
            });
        }
        SessionReach::Tree(root) => *root,
    };
    let candidates: Vec<Uuid> = store
        .load_session_tree(root)
        .await?
        .into_iter()
        .filter(|row| row.id == root || row.parent_id == Some(root))
        .map(|row| row.id)
        .collect();
    let matches: Vec<Uuid> = if let Ok(id) = Uuid::parse_str(wanted) {
        candidates
            .into_iter()
            .filter(|candidate| *candidate == id)
            .collect()
    } else if meka_base::text::is_usable_id_prefix(wanted) {
        let prefix = meka_base::text::id_prefix_for_matching(wanted);
        candidates
            .into_iter()
            .filter(|candidate| candidate.to_string().starts_with(&prefix))
            .collect()
    } else {
        Vec::new()
    };
    match matches.as_slice() {
        [one] => Ok(*one),
        [] => Err(MekaError::ToolExecution {
            tool_name: tool_name.to_string(),
            message: format!(
                "no readable session '{wanted}': your own and your sub-agents' are readable, and \
                 any other at `unrestricted`"
            ),
        }),
        many => Err(MekaError::ToolExecution {
            tool_name: tool_name.to_string(),
            message: format!(
                "'{wanted}' names {} readable sessions: {}. Pass more of the id.",
                many.len(),
                many.iter()
                    .map(Uuid::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }),
    }
}

/// Flatten a message into searchable lines: every block's [`ContentBlock::search_text`], which
/// labels the non-text ones so a match is identifiable and skips what holds no words.
fn searchable_text(message: &Message) -> String {
    message
        .shown_content()
        .iter()
        .filter_map(ContentBlock::search_text)
        .collect::<Vec<_>>()
        .join("\n")
}

/// Full, untruncated rendering of a message for `conversation_read`.
fn render_message_full(message: &Message) -> String {
    let mut segments: Vec<String> = Vec::new();
    for block in message.shown_content().iter() {
        match block {
            // Labeled when another part comes first, so the words read apart from the reasoning
            // or call ahead of them.
            ContentBlock::Text { text, .. } if meka_base::text::is_blank(text) => {}
            ContentBlock::Text { text, .. } if segments.is_empty() => segments.push(text.clone()),
            ContentBlock::Text { text, .. } => segments.push(format!("[text]\n{text}")),
            // Meka's own per-turn preamble, restated every turn; not part of the conversation.
            ContentBlock::TurnContext { .. } => {}
            // What the model was sent back to work with, and what arrived for it, as it read them.
            ContentBlock::Nudge { .. }
            | ContentBlock::HarnessNote { .. }
            | ContentBlock::Summary { .. }
            | ContentBlock::Inbox { .. }
            | ContentBlock::Scheduled { .. }
            | ContentBlock::BackgroundReport { .. }
            | ContentBlock::Invocation { .. }
            | ContentBlock::Resource { .. } => {
                segments.extend(block.model_text().map(std::borrow::Cow::into_owned));
            }
            ContentBlock::Refusal { text, .. } => segments.push(format!("[refusal]\n{text}")),
            ContentBlock::Unrecognized { parts } => segments.push(format!(
                "[unrecognized]\n{}",
                serde_json::Value::Array(parts.clone())
            )),
            ContentBlock::Thinking { parts, .. } => {
                let reasoning = meka_base::conversation::reasoning_text(parts);
                if !meka_base::text::is_blank(&reasoning) {
                    segments.push(format!("[thinking]\n{reasoning}"));
                }
            }
            ContentBlock::RedactedThinking { .. } => {
                segments.push("[redacted thinking]".to_string())
            }
            ContentBlock::ToolUse {
                name,
                unparsed: Some(unparsed),
                ..
            } => segments.push(format!(
                "[tool call: {name}, refused: {}]\n{}",
                unparsed.error,
                unparsed.text.as_deref().unwrap_or_default()
            )),
            ContentBlock::ToolUse { name, input, .. } => {
                let pretty =
                    serde_json::to_string_pretty(input).unwrap_or_else(|_| input.to_string());
                segments.push(format!("[tool call: {name}]\n{pretty}"));
            }
            ContentBlock::ToolResult {
                content, is_error, ..
            } => {
                let label = if *is_error {
                    "[tool result (error)]"
                } else {
                    "[tool result]"
                };
                segments.push(format!(
                    "{label}\n{}",
                    ContentBlock::tool_result_text_content(content)
                ));
            }
            ContentBlock::Image { .. } => segments.push("[image]".to_string()),
        }
    }
    segments.join("\n")
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() > max_chars {
        let head: String = text.chars().take(max_chars).collect();
        format!("{head}…")
    } else {
        text.to_string()
    }
}

/// Literal-substring (case-insensitive) or regex matcher for one query.
enum Matcher {
    Substring(String),
    Regex(regex::Regex),
}

impl Matcher {
    fn build(query: &str, use_regex: bool) -> Result<Self> {
        if use_regex {
            Ok(Matcher::Regex(compile_user_regex(
                query,
                "conversation_search",
            )?))
        } else {
            Ok(Matcher::Substring(query.to_lowercase()))
        }
    }

    fn is_match(&self, line: &str) -> bool {
        match self {
            Matcher::Substring(needle) => line.to_lowercase().contains(needle.as_str()),
            Matcher::Regex(regex) => regex.is_match(line),
        }
    }
}

/// What a scan of one log found: the lines shown, how many matched in all, the index of the first
/// match, and how many messages were scanned.
struct Found {
    shown: Vec<String>,
    total: usize,
    first_index: Option<usize>,
    messages: usize,
}

/// Scan one history's `messages` for `matcher`, showing at most `room` lines.
fn find_in(messages: &[Message], matcher: &Matcher, room: usize) -> Found {
    let mut found = Found {
        shown: Vec::new(),
        total: 0,
        first_index: None,
        messages: messages.len(),
    };
    for (offset, message) in messages.iter().enumerate() {
        let index = offset + 1;
        let label = message.role.name();
        let text = searchable_text(message);
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || !matcher.is_match(line) {
                continue;
            }
            found.total += 1;
            found.first_index.get_or_insert(index);
            if found.shown.len() < room {
                found.shown.push(format!(
                    "#{index} [{label}] {}",
                    truncate_chars(line, SNIPPET_CHARS)
                ));
            }
        }
    }
    found
}

fn search_messages(
    messages: &[Message],
    query: &str,
    use_regex: bool,
    limit: usize,
) -> Result<String> {
    use std::fmt::Write;

    let matcher = Matcher::build(query, use_regex)?;
    let cap = limit.clamp(1, MAX_SEARCH_MATCHES);
    let found = find_in(messages, &matcher, cap);
    let total_messages = found.messages;

    if found.total == 0 {
        return Ok(format!(
            "No matches for {query:?} in {total_messages} message(s)."
        ));
    }

    let mut output = String::new();
    if found.total > found.shown.len() {
        writeln!(
            output,
            "{} matches for {query:?} across {total_messages} message(s) (showing first {}):\n",
            found.total,
            found.shown.len()
        )
        .ok();
    } else {
        writeln!(
            output,
            "{} match(es) for {query:?} across {total_messages} message(s):\n",
            found.shown.len()
        )
        .ok();
    }
    for line in &found.shown {
        writeln!(output, "{line}").ok();
    }
    if let Some(index) = found.first_index {
        writeln!(
            output,
            "\nRead a full turn with `conversation_read` (e.g. {{\"start\": {index}}})."
        )
        .ok();
    }
    Ok(output)
}

/// [`search_messages`] over the histories a call named, one group per session that holds a match,
/// under one shared cap. The hint names the session beside the index, because an index means
/// something only within its history.
fn search_named(
    logs: &[(Uuid, Vec<Message>)],
    query: &str,
    use_regex: bool,
    limit: usize,
) -> Result<String> {
    use std::fmt::Write;

    let matcher = Matcher::build(query, use_regex)?;
    let cap = limit.clamp(1, MAX_SEARCH_MATCHES);
    let mut groups: Vec<(Uuid, Found)> = Vec::new();
    let mut total_found = 0usize;
    let mut shown = 0usize;
    let mut total_messages = 0usize;
    for (session, messages) in logs {
        let found = find_in(messages, &matcher, cap - shown);
        total_messages += found.messages;
        total_found += found.total;
        shown += found.shown.len();
        // A log whose matches all fell outside the shared cap is counted, not listed: an empty
        // group would read as a session with nothing in it.
        if !found.shown.is_empty() {
            groups.push((*session, found));
        }
    }

    if total_found == 0 {
        return Ok(format!(
            "No matches for {query:?} in {} session(s) ({total_messages} message(s)).",
            logs.len()
        ));
    }

    let mut output = String::new();
    if total_found > shown {
        writeln!(
            output,
            "{total_found} matches for {query:?} across {} session(s) (showing first {shown}):",
            logs.len()
        )
        .ok();
    } else {
        writeln!(
            output,
            "{shown} match(es) for {query:?} across {} session(s):",
            logs.len()
        )
        .ok();
    }
    for (session, found) in &groups {
        writeln!(
            output,
            "\nSession {session} ({} message(s)):",
            found.messages
        )
        .ok();
        for line in &found.shown {
            writeln!(output, "{line}").ok();
        }
    }
    if let Some((session, Some(index))) = groups
        .first()
        .map(|(session, found)| (session, found.first_index))
    {
        writeln!(
            output,
            "\nRead a full turn with `conversation_read` (e.g. {{\"session\": \"{session}\", \
             \"start\": {index}}})."
        )
        .ok();
    }
    Ok(output)
}

/// `count` messages from `start`, headed by which session they are from when the call named one,
/// a reply that did not end as an answer or a round of calls followed by how it stopped.
fn read_messages(
    messages: &[crate::store::HistoryReply],
    start: usize,
    count: usize,
    session: Option<Uuid>,
) -> Result<String> {
    use std::fmt::Write;

    let total = messages.len();
    if start == 0 || start > total {
        return Err(MekaError::ToolExecution {
            tool_name: "conversation_read".to_string(),
            message: format!("start {start} is out of range (valid: 1..={total})"),
        });
    }
    let count = count.clamp(1, MAX_CONVERSATION_READ_MESSAGES);
    let end = (start - 1 + count).min(total);

    let mut output = String::new();
    match session {
        Some(session) => writeln!(
            output,
            "Messages #{start}..#{end} of {total} in session {session}:\n"
        )
        .ok(),
        None => writeln!(output, "Messages #{start}..#{end} of {total}:\n").ok(),
    };
    for (position, (message, reply)) in messages
        .iter()
        .enumerate()
        .skip(start - 1)
        .take(end - start + 1)
    {
        let index = position + 1;
        writeln!(output, "#{index} [{}]", message.role.name()).ok();
        output.push_str(&render_message_full(message));
        if let Some(stopped) = reply
            .as_deref()
            .and_then(meka_base::conversation::ReplyRecord::unfinished_label)
        {
            output.push('\n');
            output.push_str(&stopped);
        }
        output.push_str("\n\n");
    }
    Ok(output)
}

/// The session ids a `conversation_search` call named: a list, or one bare string the way
/// `memory_search` takes a bare phrasing. `None` when it named nothing, which means the caller's
/// own session.
fn named_sessions(input: &serde_json::Value) -> Result<Option<Vec<String>>> {
    let Some(ids) = string_or_list(input, "sessions", "conversation_search")? else {
        return Ok(None);
    };
    if ids.len() > MAX_SEARCHED_SESSIONS {
        return Err(MekaError::ToolExecution {
            tool_name: "conversation_search".to_string(),
            message: format!(
                "'sessions' names {} sessions; at most {MAX_SEARCHED_SESSIONS} per call",
                ids.len()
            ),
        });
    }
    Ok((!ids.is_empty()).then_some(ids))
}

pub(super) struct ConversationSearchTool {
    pub(crate) store: Store,
    pub(crate) site: crate::session::ToolSite,
}

#[async_trait]
impl Tool for ConversationSearchTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "conversation_search".to_string(),
            description: format!(
                "Search the full conversation history of this session, or of the sessions \
                 `sessions` names, including earlier turns that compaction summarized away and \
                 removed from your context. Returns matching lines, each tagged with its message \
                 index (#N) and role; follow up with `conversation_read` to read a full turn. Use \
                 this to recover a detail the compaction summary may have omitted, or to read \
                 what a sub-agent found. Substring matching is case-insensitive; set `is_regex: \
                 true` to match `query` as a case-sensitive regular expression. Large tool \
                 outputs appear as <large-output> references here; read their full content with \
                 `scratchpad_read`. Returns at most {MAX_SEARCH_MATCHES} matches."
            ),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Text to search for (a literal substring unless `is_regex` is true)."
                    },
                    "sessions": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": format!("Session ids to search instead of this session. At most {MAX_SEARCHED_SESSIONS}.")
                    },
                    "is_regex": {
                        "type": "boolean",
                        "default": false,
                        "description": "Treat `query` as a case-sensitive regular expression instead of a case-insensitive literal substring. Default: false."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_SEARCH_MATCHES,
                        "default": DEFAULT_CONVERSATION_SEARCH_LIMIT,
                        "description": format!("Maximum matches to return (max {MAX_SEARCH_MATCHES}). Default: {DEFAULT_CONVERSATION_SEARCH_LIMIT}.")
                    }
                },
                "required": ["query"]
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
        let query = require_str(&input, "query", "conversation_search")?;
        let use_regex =
            super::util::optional_bool(&input, "is_regex", "conversation_search")?.unwrap_or(false);
        let limit = super::util::optional_count(&input, "limit", "conversation_search")?
            .unwrap_or(DEFAULT_CONVERSATION_SEARCH_LIMIT);

        let Some(named) = named_sessions(&input)? else {
            let session_id = resolve_session_id(&self.site.session_id, "conversation_search")?;
            let messages = self.store.history_messages(session_id).await?;
            return Ok(ToolOutput::text(
                search_messages(&messages, &query, use_regex, limit)?,
                false,
            ));
        };
        // Every id is resolved before any log is loaded, so one the caller may not read refuses
        // the call with nothing scanned.
        let reach = readable_sessions(&self.site, true, "conversation_search")?;
        let mut sessions: Vec<Uuid> = Vec::new();
        for wanted in &named {
            let id = resolve_readable_session(&self.store, &reach, wanted, "conversation_search")
                .await?;
            if !sessions.contains(&id) {
                sessions.push(id);
            }
        }
        let mut logs: Vec<(Uuid, Vec<Message>)> = Vec::with_capacity(sessions.len());
        for session in sessions {
            logs.push((session, self.store.history_messages(session).await?));
        }
        Ok(ToolOutput::text(
            search_named(&logs, &query, use_regex, limit)?,
            false,
        ))
    }
}

pub(super) struct ConversationReadTool {
    pub(crate) store: Store,
    pub(crate) site: crate::session::ToolSite,
}

#[async_trait]
impl Tool for ConversationReadTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "conversation_read".to_string(),
            description: format!(
                "Read the full content of conversation turns by message index, including turns \
                 compaction removed from your context. Use the #N indices reported by `conversation_search`. \
                 Reads `limit` consecutive messages starting at `start`, at most \
                 {MAX_CONVERSATION_READ_MESSAGES} per call."
            ),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "start": {
                        "type": "integer",
                        "description": "1-based message index to start reading from (the #N from `conversation_search`)."
                    },
                    "session": {
                        "type": "string",
                        "description": "Session id to read instead of this session."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_CONVERSATION_READ_MESSAGES,
                        "default": 1,
                        "description": format!("Number of consecutive messages to read (max {MAX_CONVERSATION_READ_MESSAGES}). Default: 1.")
                    },
                    "scratchpad": {
                        "type": "string",
                        "description": "If provided, save the output to the scratchpad under this name instead of returning it inline."
                    }
                },
                "required": ["start"]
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
        let start = super::util::optional_count(&input, "start", "conversation_read")?.ok_or_else(
            || MekaError::ToolExecution {
                tool_name: "conversation_read".to_string(),
                message: "missing 'start' parameter".to_string(),
            },
        )?;
        let limit = super::util::optional_count(&input, "limit", "conversation_read")?.unwrap_or(1);

        let named = match optional_str(&input, "session", "conversation_read")? {
            Some(wanted) => {
                let reach = readable_sessions(&self.site, true, "conversation_read")?;
                Some(
                    resolve_readable_session(&self.store, &reach, wanted, "conversation_read")
                        .await?,
                )
            }
            None => None,
        };
        let session_id = match named {
            Some(session) => session,
            None => resolve_session_id(&self.site.session_id, "conversation_read")?,
        };
        let messages = self.store.history_replies(session_id).await?;
        Ok(ToolOutput::text(
            read_messages(&messages, start, limit, named)?,
            false,
        ))
    }
}

/// The parent a listing shows for a row: a sub-agent's parent id, or `-` for a root session.
fn parent_cell(session: &crate::store::SessionSummary) -> String {
    session
        .parent_id
        .map(|parent| parent.to_string())
        .unwrap_or_else(|| "-".to_string())
}

pub(super) struct SessionListTool {
    pub(crate) store: Store,
    pub(crate) site: crate::session::ToolSite,
}

#[async_trait]
impl Tool for SessionListTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "session_list".to_string(),
            description: "List sessions, newest first, with each one's id, last update, parent \
                          for a sub-agent, and title. Pass an id to `conversation_search` or \
                          `conversation_read`; `session_search` finds a session by its words."
                .to_string(),
            parameters: serde_json::json!({ "type": "object", "properties": {} }),
            ..Default::default()
        }
    }

    fn required_permission(&self) -> Permission {
        Permission::Read
    }

    async fn execute(
        &self,
        _input: serde_json::Value,
        _context: crate::tools::ToolContext,
    ) -> Result<ToolOutput> {
        let own = resolve_session_id(&self.site.session_id, "session_list")?;
        let (sessions, more) = match readable_sessions(&self.site, false, "session_list")? {
            SessionReach::Tree(root) => {
                // The caller first, then its children in the listing's own order.
                let mut sessions: Vec<crate::store::SessionSummary> =
                    self.store.session_info(root).await?.into_iter().collect();
                let (children, more) = self
                    .store
                    .list_sessions(SESSION_LIST_ROWS, None, &SessionFilter {
                        parent: Some(root),
                        ..SessionFilter::default()
                    })
                    .await?;
                sessions.extend(children);
                (sessions, more)
            }
            SessionReach::Store(_) => {
                self.store
                    .list_sessions(SESSION_LIST_ROWS, None, &SessionFilter::default())
                    .await?
            }
        };
        let rows: Vec<Vec<String>> = sessions
            .iter()
            .map(|session| {
                vec![
                    session.id.to_string(),
                    session.updated_at.clone(),
                    parent_cell(session),
                    truncate_chars(
                        &meka_base::text::prose_cell(&session.title),
                        TITLE_EXCERPT_CHARS,
                    ),
                ]
            })
            .collect();
        let mut rendered = if rows.is_empty() {
            "No sessions.".to_string()
        } else {
            meka_base::text::format_columns(&["ID", "Updated", "Parent", "Title"], &rows)
        };
        if more.is_some() {
            rendered.push_str(&format!(
                "\nOnly the {SESSION_LIST_ROWS} most recent are listed; `session_search` reaches \
                 the rest."
            ));
        }
        // The one place the model learns its own id, which the rows above are read against.
        rendered.push_str(&format!("\nThis session: {own}"));
        Ok(ToolOutput::text(rendered, false))
    }
}

pub(super) struct SessionSearchTool {
    pub(crate) store: Store,
    pub(crate) site: crate::session::ToolSite,
}

#[async_trait]
impl Tool for SessionSearchTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "session_search".to_string(),
            description: "Find sessions by what was said in them. Matches user and assistant \
                          text, not tool calls or results; a session whose title holds every word \
                          is listed first, the rest by their best match. Each row carries the id, \
                          the last update, the title, and the line it was found by. Pass an id to \
                          `conversation_search` for the exact lines."
                .to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Words to find. Every word must appear, as a stem or a prefix."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_SEARCH_MATCHES,
                        "default": DEFAULT_SESSION_SEARCH_LIMIT,
                        "description": format!("Maximum sessions to return (max {MAX_SEARCH_MATCHES}). Default: {DEFAULT_SESSION_SEARCH_LIMIT}.")
                    },
                    "include_children": {
                        "type": "boolean",
                        "default": false,
                        "description": "Search sub-agents' sessions too. Default: false."
                    }
                },
                "required": ["query"]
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
        let query = require_str(&input, "query", "session_search")?;
        let limit = super::util::optional_count(&input, "limit", "session_search")?
            .unwrap_or(DEFAULT_SESSION_SEARCH_LIMIT)
            .clamp(1, MAX_SEARCH_MATCHES);
        let include_children =
            super::util::optional_bool(&input, "include_children", "session_search")?
                .unwrap_or(false);
        let reach = readable_sessions(&self.site, include_children, "session_search")?;
        let found = self.store.search_sessions(&query, limit, reach).await?;
        if found.is_empty() {
            return Ok(ToolOutput::text(
                format!("No sessions match {query:?}."),
                false,
            ));
        }
        let rows: Vec<Vec<String>> = found
            .iter()
            .map(|found| {
                vec![
                    found.session.id.to_string(),
                    found.session.updated_at.clone(),
                    truncate_chars(
                        &meka_base::text::prose_cell(&found.session.title),
                        meka_base::text::NAME_WIDTH,
                    ),
                    found
                        .excerpt
                        .clone()
                        .unwrap_or_else(|| "(title)".to_string()),
                ]
            })
            .collect();
        Ok(ToolOutput::text(
            meka_base::text::format_columns(&["ID", "Updated", "Title", "Match"], &rows),
            false,
        ))
    }
}

#[cfg(test)]
mod tests;
