//! The cards an editor draws: a tool call's, from its start to its completion, with its live
//! output and its result's content, and the cards of a compaction, of its checkpoint's calls and
//! of a background task's report.

use agent_client_protocol::v1::schema::{
    CompactionStatus, CompactionUpdate, ContentBlock, Diff, ImageContent, SessionUpdate, ToolCall,
    ToolCallContent, ToolCallLocation, ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields,
    ToolKind,
};
use meka_base::{
    conversation::{ContentBlock as MekaContentBlock, Role, ToolResultContent},
    ports::ToolOutputMetadata,
    workspace::{SharedCwd, resolve_against_cwd},
};

use super::{client::SharedClientState, updates::LiveOutputMode};

/// `_meta` key naming an agent-owned terminal so the client registers it. Without this the client
/// has nothing to attach output to and buffers it against an id it was never told about (Zed parks
/// it in `pending_terminal_output`, drained only on a matching create), leaving an empty terminal.
///
/// Must ride on the `tool_call` that opens the call, not a later `tool_call_update`: the client
/// reads it only off the former.
pub(super) const META_TERMINAL_INFO: &str = "terminal_info";
/// `_meta` key carrying a chunk of output to append to an agent-owned terminal.
pub(super) const META_TERMINAL_OUTPUT: &str = "terminal_output";
/// `_meta` key marking an agent-owned terminal as finished, with its exit status.
pub(super) const META_TERMINAL_EXIT: &str = "terminal_exit";
/// The `_meta` key under which a `compaction_update` carries Meka's facts about the compaction:
/// what set it going, and once it lands, the fields of the `context.compacted` event.
pub(super) const META_COMPACTION: &str = "compaction";
/// The title of the card a running compaction is for a client without the protocol's compaction
/// entry: the screen's words for the same moment.
const COMPACTION_CARD_TITLE: &str = "Compacting the conversation";
/// The `_meta` key under which the card for a reported background task carries the task, as the
/// HTTP API's task object.
pub(super) const META_BACKGROUND: &str = "background";
/// Build the `_meta` map for one agent-owned-terminal frame.
///
/// This is an extension, not ACP proper: it originates in codex-acp, claude-agent-acp emits the
/// same shape, and Zed consumes it. ACP v2 standardizes the idea as `terminal_update` /
/// `terminal_output_chunk`, which is what this should become once a client speaks v2. `_meta` is
/// specified as ignorable (every `_meta` field deserializes with `DefaultOnError`), so a client
/// that doesn't know these keys drops them rather than failing.
pub(super) fn terminal_meta(
    key: &str,
    payload: serde_json::Value,
) -> agent_client_protocol::v1::schema::Meta {
    let mut meta = agent_client_protocol::v1::schema::Meta::new();
    meta.insert(key.to_string(), payload);
    meta
}

/// What the client already shows of a session when its translator is built.
pub(super) enum EditorThread {
    /// Nothing: a new session, or one `session/load` is about to replay.
    Empty,
    /// A thread no translator of this process sent: a resumed, forked or reopened session's, whose
    /// cards may carry any id the provider gave.
    Inherited,
}

/// The ids the client knows this session's tool calls by. The protocol wants a call's id unique
/// within the session, and a provider may give one id to every call, or reuse its ids from round
/// to round, while a client fills in the newest card it holds under an id. So a call whose id the
/// client may already hold is sent under one minted here, and every later report of the call goes
/// under what it was sent as.
pub(super) struct CallIds {
    /// Unique to this translator, so an id minted here is one no earlier translator sent.
    token: String,
    /// Whether the client may hold cards under ids this translator never saw.
    inherited: bool,
    minted: usize,
    /// Each provider id's calls still running, by what they were sent as, oldest first.
    running: std::collections::HashMap<String, std::collections::VecDeque<String>>,
    /// Each provider id's newest call, by what it was sent as: every id this translator has sent a
    /// call under.
    newest: std::collections::HashMap<String, String>,
}

impl CallIds {
    pub(super) fn new(thread: EditorThread) -> Self {
        Self {
            token: uuid::Uuid::new_v4().simple().to_string()[..8].to_string(),
            inherited: matches!(thread, EditorThread::Inherited),
            minted: 0,
            running: std::collections::HashMap::new(),
            newest: std::collections::HashMap::new(),
        }
    }

    /// The id a call starting under the provider's `id` is sent as.
    pub(super) fn open(&mut self, id: &str) -> String {
        let sent = if !self.inherited && !self.newest.contains_key(id) {
            id.to_string()
        } else {
            self.minted += 1;
            format!("{id}#{}-{}", self.token, self.minted)
        };
        self.running
            .entry(id.to_string())
            .or_default()
            .push_back(sent.clone());
        self.newest.insert(id.to_string(), sent.clone());
        sent
    }

    /// What the oldest call still running under the provider's `id` was sent as.
    pub(super) fn running(&self, id: &str) -> Option<String> {
        self.running
            .get(id)
            .and_then(|calls| calls.front())
            .cloned()
    }

    /// What the call a report under the provider's `id` is about was sent as: the oldest still
    /// running, else the newest, as a sub-agent left running after its call returned reports.
    pub(super) fn current(&self, id: &str) -> Option<String> {
        self.running(id).or_else(|| self.newest.get(id).cloned())
    }

    /// End the oldest call running under the provider's `id`, and say what it was sent as. A
    /// completion for a call that never started is sent under the id it names.
    pub(super) fn close(&mut self, id: &str) -> String {
        self.close_running(id)
            .or_else(|| self.newest.get(id).cloned())
            .unwrap_or_else(|| id.to_string())
    }

    /// End the oldest call running under the provider's `id`, if one is, and say what it was sent
    /// as.
    pub(super) fn close_running(&mut self, id: &str) -> Option<String> {
        let card = self.running(id)?;
        self.close_card(id, &card);
        Some(card)
    }

    /// End the call running under the provider's `id` that was sent as `card`.
    pub(super) fn close_card(&mut self, id: &str, card: &str) {
        let Some(calls) = self.running.get_mut(id) else {
            return;
        };
        calls.retain(|sent| sent != card);
        if calls.is_empty() {
            self.running.remove(id);
        }
    }

    /// End every call still running, and say what each was sent as.
    pub(super) fn abandon_running(&mut self) -> Vec<String> {
        self.running.drain().flat_map(|(_, calls)| calls).collect()
    }
}

/// One reported background task as a finished tool call: the screen's stage direction as its
/// title, what was started and then what it returned as its content, and the task itself under
/// `_meta.background`. A card rather than a `notice`, which the protocol keeps for what is neither
/// a task's completion nor session history: a report is both, and the replay sends the same card.
/// A card has no canceled status, so a task that did not complete closes as failed and its title
/// says how it ended. The report the model read stays out of the transcript.
///
/// What was started is said in the words its own call was titled with, cut to the task's label. A
/// command and its output are console blocks, since an editor renders a text block as markdown,
/// which a command line is not.
pub(super) fn background_report_call(task: &meka_base::task::BackgroundTask) -> ToolCall {
    let is_command = tool_kind_for(&task.tool) == ToolKind::Execute;
    let label = meka_runtime::tree::shown_label(task);
    let mut content = vec![if is_command {
        console_content_block(&label)
    } else {
        text_content_block(tool_call_title(&task.tool, Some(&label)))
    }];
    let outcome = task
        .outcome
        .as_deref()
        .map(meka_base::text::sanitize_text)
        .filter(|outcome| !outcome.trim().is_empty());
    if let Some(outcome) = outcome {
        content.push(if is_command {
            console_content_block(&outcome)
        } else {
            text_content_block(outcome)
        });
    }
    let status = if task.status == meka_base::task::TaskStatus::Completed {
        ToolCallStatus::Completed
    } else {
        ToolCallStatus::Failed
    };
    ToolCall::new(
        format!("background/{}", task.id),
        meka_runtime::tree::report_direction(std::slice::from_ref(task)),
    )
    .kind(ToolKind::Other)
    .status(status)
    .content(content)
    .meta(terminal_meta(
        META_BACKGROUND,
        serde_json::json!({ "task": meka_runtime::view::BackgroundTaskView::from(task.clone()) }),
    ))
}

/// The cards a report block is: one for each task `task_ids` names among `known`, or a bare one
/// when the store holds none of them, which is all that is left to say of a report whose rows are
/// gone.
pub(super) fn background_report_calls(
    known: &[meka_base::task::BackgroundTask],
    task_ids: &[String],
) -> Vec<ToolCall> {
    let tasks = meka_runtime::tree::reported_tasks(known, task_ids);
    if tasks.is_empty() {
        return vec![
            ToolCall::new(
                format!("background/{}", task_ids.join("+")),
                meka_runtime::tree::replayed_report_direction(known, task_ids),
            )
            .kind(ToolKind::Other)
            .status(ToolCallStatus::Completed),
        ];
    }
    tasks.iter().map(background_report_call).collect()
}

/// Map Meka's tool name to ACP's [`ToolKind`] so clients can pick the right icon and grouping.
/// MCP-loaded tools (named `mcp__server__tool`) and anything unknown fall through to `Other`.
pub(super) fn tool_kind_for(name: &str) -> ToolKind {
    match name {
        "file_read" | "checklist_read" => ToolKind::Read,
        // A skill is a file in Meka's store, so its change opens the editor's diff view on it.
        "file_edit" | "file_write" | "skill_write" | "skill_edit" => ToolKind::Edit,
        "skill_delete" => ToolKind::Delete,
        "file_find" | "file_search" => ToolKind::Search,
        "shell_execute" => ToolKind::Execute,
        "web_fetch" => ToolKind::Fetch,
        // The list tools plan rather than touch anything, so a client never opens its diff view
        // for them.
        "agent_spawn" | "checklist_add" | "checklist_edit" => ToolKind::Think,
        // skill_read, memory_* (no file for a diff view to open), scratchpad_*, image_render,
        // tool_load, mcp__*, and any future built-ins.
        _ => ToolKind::Other,
    }
}
/// Build the human-readable `title` for a tool call: the tool's name, then the resolved primary
/// argument (`display_summary`: the path for `file_read`, the URL for `web_fetch`, ...), so editors
/// show what's running and not only which tool. The name is the one the screen's indicator and
/// approval prompt show, so the surfaces share one vocabulary. `raw_input` still carries the full
/// argument object for clients that want it.
///
/// A call of kind `execute` is the exception: its title is the command itself, whole, which is what
/// claude-agent-acp sends. A client treats an execute call's title as the command rather than as a
/// label: Zed shows it in the terminal card, its copy button copies it, and it shows no `raw_input`
/// for the kind, so a name in front corrupts the command and a collapsed or cut title is the only
/// copy of it the user ever sees.
///
/// Either way the argument is the model's text and the title is what an approval prompt is asked
/// under, so it reaches the editor without a control character but a newline and a tab, and
/// without a bidi override, as an elicitation's message does: what the person approves reads as
/// what runs.
pub(super) fn tool_call_title(name: &str, display_summary: Option<&str>) -> String {
    let argument = display_summary.map(meka_base::text::sanitize_stream_text);
    let argument = argument.as_deref().map(str::trim).filter(|s| !s.is_empty());
    if tool_kind_for(name) == ToolKind::Execute
        && let Some(command) = argument
    {
        return command.to_string();
    }
    let raw = match argument {
        Some(argument) => format!("{name} {argument}"),
        None => name.to_string(),
    };
    sanitize_title(&raw)
}
/// Collapse internal whitespace and cap the length, so an editor never gets an unwieldy label.
///
/// The cap is the one claude-agent-acp puts on a session title; it puts none on a tool call's, but
/// its tool titles are a verb and a path, where Meka's primary argument can be a sub-agent's whole
/// prompt.
pub(super) fn sanitize_title(text: &str) -> String {
    const MAX_TITLE_CHARS: usize = 256;
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= MAX_TITLE_CHARS {
        collapsed
    } else {
        let truncated: String = collapsed.chars().take(MAX_TITLE_CHARS - 1).collect();
        format!("{truncated}…")
    }
}

/// Compute the `locations` entries for a tool call. For tools whose primary argument is a path,
/// resolve it against the agent's per-session cwd (ACP requires absolute paths). Anything else
/// returns an empty list; clients fall back to the `raw_input` field.
pub(super) fn tool_locations(
    name: &str,
    input: &serde_json::Value,
    cwd: &SharedCwd,
) -> Vec<ToolCallLocation> {
    let raw = match name {
        "file_read" | "file_edit" | "file_write" | "file_find" | "file_search" => {
            input.get("path").and_then(|v| v.as_str())
        }
        _ => None,
    };
    raw.map(|path| {
        let mut location = ToolCallLocation::new(resolve_against_cwd(cwd, path));
        // For `file_read`, point the client at the first line being read; `start` counts from 1,
        // as ACP's `line` does.
        if name == "file_read"
            && let Some(start) = input.get("start").and_then(|value| value.as_u64())
        {
            location = location.line(u32::try_from(start).unwrap_or(u32::MAX));
        }
        vec![location]
    })
    .unwrap_or_default()
}
/// A recorded change as a unified diff in a `diff` code block. The record holds the change's
/// hunks, not the texts the protocol's `diff` needs, and each line numbered on one side only, so
/// the other side's numbers come from how far the hunks before have moved them: the record keeps
/// the hunks in order and a prefix of them, so those hold every change ahead of this one.
pub(super) fn recorded_change_block(change: &meka_base::conversation::Change) -> ToolCallContent {
    use meka_base::conversation::ChangeKind;
    let mut unified = String::new();
    let mut drift: isize = 0;
    for hunk in &change.hunks {
        let Some(first) = hunk.first() else {
            continue;
        };
        let old_lines = hunk
            .iter()
            .filter(|line| line.kind != ChangeKind::Added)
            .count();
        let new_lines = hunk
            .iter()
            .filter(|line| line.kind != ChangeKind::Removed)
            .count();
        let number = isize::try_from(first.number).unwrap_or(isize::MAX);
        let (old_start, new_start) = match first.kind {
            ChangeKind::Added => (number.saturating_sub(drift), number),
            ChangeKind::Kept | ChangeKind::Removed => (number, number.saturating_add(drift)),
        };
        // A side with no lines is numbered by the line before it, as a unified diff numbers it.
        let start = |start: isize, lines: usize| if lines == 0 { start - 1 } else { start };
        unified.push_str(&format!(
            "@@ -{},{old_lines} +{},{new_lines} @@\n",
            start(old_start, old_lines),
            start(new_start, new_lines)
        ));
        for line in hunk {
            unified.push(match line.kind {
                ChangeKind::Kept => ' ',
                ChangeKind::Removed => '-',
                ChangeKind::Added => '+',
            });
            unified.push_str(&line.text);
            unified.push('\n');
        }
        drift += isize::try_from(new_lines).unwrap_or(0) - isize::try_from(old_lines).unwrap_or(0);
    }
    let fence = fence_for(&unified);
    // The screen's words for the lines the record's budget left out.
    let left_out = match change.lines_left_out() {
        0 => String::new(),
        1 => "\n… +1 line".to_string(),
        lines => format!("\n… +{lines} lines"),
    };
    text_content_block(format!("{fence}diff\n{unified}{fence}{left_out}"))
}
/// A code fence no line of `text` can close: one backtick longer than the longest run opening a
/// line, and never shorter than the three a plain block uses. A memory or a skill holds fenced
/// code of its own, and an unchanged line of it sits behind the one space a diff gives context,
/// which is indentation a fence may carry, so a three-backtick block would end there; a command
/// prints a Markdown file as it is.
fn fence_for(text: &str) -> String {
    let longest = text
        .lines()
        .map(|line| line.trim_start().chars().take_while(|c| *c == '`').count())
        .max()
        .unwrap_or(0);
    "`".repeat(longest.max(2) + 1)
}
/// Wrap a string as a plain-text [`ToolCallContent`] block.
pub(super) fn text_content_block(text: impl Into<String>) -> ToolCallContent {
    ToolCallContent::from(ContentBlock::Text(
        agent_client_protocol::v1::schema::TextContent::new(text.into()),
    ))
}
/// Build the `tool_call_update` that carries a running command's output, in whichever shape the
/// client understands. Terminal mode appends `text` to the client's scrollback and repeats the
/// content block so the terminal stays attached; text mode replaces the content with the window
/// Meka is holding.
pub(super) fn live_output_update(id: &str, mode: LiveOutputMode, text: &str) -> ToolCallUpdate {
    match mode {
        LiveOutputMode::Terminal => {
            let fields = ToolCallUpdateFields::new().content(vec![ToolCallContent::Terminal(
                agent_client_protocol::v1::schema::Terminal::new(id.to_string()),
            )]);
            ToolCallUpdate::new(id.to_string(), fields).meta(terminal_meta(
                META_TERMINAL_OUTPUT,
                serde_json::json!({ "terminal_id": id, "data": text }),
            ))
        }
        LiveOutputMode::Text => {
            let fields = ToolCallUpdateFields::new().content(vec![console_content_block(text)]);
            ToolCallUpdate::new(id.to_string(), fields)
        }
    }
}
/// Exit code for a finished command's terminal frame. Falls back to the coarse "did it fail" bit
/// when the tool didn't report a code (a signal kill, or a tool error raised before the spawn).
pub(super) fn command_exit_code(
    metadata: &Option<ToolOutputMetadata>,
    is_error: bool,
) -> Option<i32> {
    match metadata {
        Some(ToolOutputMetadata::CommandExit { exit_code, .. }) => *exit_code,
        _ => Some(i32::from(is_error)),
    }
}
/// Signal name for a finished command's terminal frame, when it was killed rather than exiting.
pub(super) fn command_signal(metadata: &Option<ToolOutputMetadata>) -> Option<String> {
    match metadata {
        Some(ToolOutputMetadata::CommandExit { signal, .. }) => signal.clone(),
        _ => None,
    }
}
/// Wrap shell output in a `console` code block so editors render it monospaced (mirrors
/// claude-agent-acp's no-terminal fallback). Shared by the live view a command streams while it
/// runs and the final one emitted when it exits, so output doesn't reflow when the call completes.
pub(super) fn console_content_block(output: &str) -> ToolCallContent {
    let output = output.trim_end();
    let fence = fence_for(output);
    text_content_block(format!("{fence}console\n{output}\n{fence}"))
}
/// Build the `content` array of a `tool_call_update` from Meka's tool output. A change the tool
/// reported wins: the words the tool wrote about it are the model's, and the change is what the
/// human reads. `shell_execute` output is wrapped in a `console` code block so editors render it
/// monospaced (mirrors claude-agent-acp's no-terminal fallback). Other tools pass their text and
/// image blocks through unchanged, so a tool that looked at an image (`file_read` on a PNG,
/// `image_render`, `web_fetch`) shows the human the same picture the model saw.
pub(super) fn build_completion_content(
    tool_name: &str,
    content: &[ToolResultContent],
    metadata: Option<ToolOutputMetadata>,
    display: Option<&meka_base::conversation::ResultDisplay>,
) -> Vec<ToolCallContent> {
    // A file the call left text in: the protocol's `diff`, which names the file and its text after
    // the call, so an editor opens its diff view on it. Only the live run has the texts.
    if let Some(ToolOutputMetadata::Diff {
        path: Some(path),
        old_text,
        new_text: Some(new_text),
    }) = metadata
    {
        let mut diff = Diff::new(path, new_text);
        if let Some(old) = old_text {
            diff = diff.old_text(old);
        }
        return vec![ToolCallContent::Diff(diff)];
    }
    // Any other change, a memory's, which has no file, or a delete's, which leaves no text, as its
    // result records it, so a replay shows it as the live run did.
    if let Some(change) = display
        .and_then(|display| display.change.as_ref())
        .filter(|change| !change.hunks.is_empty())
    {
        return vec![recorded_change_block(change)];
    }

    if tool_name == "shell_execute" {
        // The command's output as the console shows it: its text, a large output's opening as
        // the screen shows it, and no note Meka wrote to the model.
        let combined: String = content
            .iter()
            .filter_map(|block| match block {
                ToolResultContent::Text { text } => Some(text.as_str()),
                ToolResultContent::LargeOutput { preview, .. } => Some(preview.as_str()),
                ToolResultContent::Image { .. }
                | ToolResultContent::ToolReference { .. }
                | ToolResultContent::ImageCaption { .. }
                | ToolResultContent::HarnessNote { .. } => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        if combined.trim_end().is_empty() {
            return Vec::new();
        }
        return vec![console_content_block(&combined)];
    }

    content
        .iter()
        .filter_map(|block| match block {
            ToolResultContent::Text { text } => Some(text_content_block(text.clone())),
            // The payload is already provider-normalized (size-capped, converted to a native
            // format) by the time it reaches here, so it can go out as-is. A reference has no
            // payload to show and is named instead.
            ToolResultContent::Image { source } => Some(match source.base64_data() {
                Some(data) => ToolCallContent::from(ContentBlock::Image(ImageContent::new(
                    data.to_string(),
                    source.media_type().to_string(),
                ))),
                None => {
                    text_content_block(meka_base::image::UNRESOLVED_IMAGE_PLACEHOLDER.to_string())
                }
            }),
            ToolResultContent::ToolReference { tool_name } => {
                Some(text_content_block(tool_name.clone()))
            }
            // The caption names the file in the transcript, as the model reads it; a large
            // output shows its opening, as the screen does.
            ToolResultContent::ImageCaption { .. } => match block.wire_part() {
                meka_base::conversation::ResultPart::Text(caption) => {
                    Some(text_content_block(caption.into_owned()))
                }
                _ => None,
            },
            ToolResultContent::LargeOutput { preview, .. } => {
                Some(text_content_block(preview.clone()))
            }
            // Meka's note to the model is the model's, not the tool's output.
            ToolResultContent::HarnessNote { .. } => None,
        })
        .collect()
}
/// [`build_completion_content`] for a call whose live view drew `shown` as text, the window of a
/// running command's output a client without terminal rendering replaces its block with. A
/// result that keeps only the opening of an output too large to keep inline closes on that window
/// instead, which is how the output ends and what the client was showing; a replay, which has no
/// window, shows the opening. The window holds only what the command printed, so what the result
/// says of how the command ended goes around it as it goes around the output in the result's
/// text: why Meka ended it ahead, and after it the words the text ends on.
pub(super) fn completion_content_after_live_text(
    shown: Option<&str>,
    tool_name: &str,
    content: &[ToolResultContent],
    metadata: Option<ToolOutputMetadata>,
    display: Option<&meka_base::conversation::ResultDisplay>,
) -> Vec<ToolCallContent> {
    if let Some(shown) = shown.filter(|shown| !shown.trim_end().is_empty())
        && content
            .iter()
            .any(|part| matches!(part, ToolResultContent::LargeOutput { .. }))
    {
        let (reason, closing) = match &metadata {
            Some(ToolOutputMetadata::CommandExit {
                reason, closing, ..
            }) => (reason.as_deref(), closing.as_deref()),
            _ => (None, None),
        };
        let mut closed = String::new();
        if let Some(reason) = reason {
            closed.push_str(reason);
            closed.push('\n');
        }
        closed.push_str(shown);
        closed.push_str(closing.unwrap_or_default());
        return vec![console_content_block(&closed)];
    }
    build_completion_content(tool_name, content, metadata, display)
}

/// The update a compaction's start is. A client that advertised `session.compaction` renders a
/// compaction entry of its own, opened here and closed by the update that next names the id; the
/// protocol lets an agent send the entry to no other client, so any other gets a card under the
/// same id instead.
pub(super) fn compaction_started_update(
    client_state: &SharedClientState,
    id: String,
    trigger: meka_base::conversation::CompactionTrigger,
) -> SessionUpdate {
    if client_state.renders_compactions() {
        SessionUpdate::CompactionUpdate(
            CompactionUpdate::new(id, CompactionStatus::InProgress).meta(terminal_meta(
                META_COMPACTION,
                serde_json::json!({ "trigger": trigger.name() }),
            )),
        )
    } else {
        SessionUpdate::ToolCall(
            ToolCall::new(id, COMPACTION_CARD_TITLE)
                .kind(ToolKind::Think)
                .status(ToolCallStatus::InProgress),
        )
    }
}

/// The update a compaction that ended without replacing the window is. A cancel is the user's own
/// act, so the entry says it by its status alone; a card has no canceled status, so it closes as
/// failed and says so.
pub(super) fn compaction_failed_update(
    client_state: &SharedClientState,
    id: String,
    trigger: meka_base::conversation::CompactionTrigger,
    error: String,
    interrupted: bool,
) -> SessionUpdate {
    if client_state.renders_compactions() {
        let status = if interrupted {
            CompactionStatus::Cancelled
        } else {
            CompactionStatus::Failed
        };
        let mut update = CompactionUpdate::new(id, status).meta(terminal_meta(
            META_COMPACTION,
            serde_json::json!({ "trigger": trigger.name(), "interrupted": interrupted }),
        ));
        if !interrupted {
            update = update.error(error);
        }
        return SessionUpdate::CompactionUpdate(update);
    }
    let said = if interrupted {
        "Interrupted".to_string()
    } else {
        format!("Compaction failed: {error}")
    };
    SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
        id,
        ToolCallUpdateFields::new()
            .status(ToolCallStatus::Failed)
            .content(vec![text_content_block(said)]),
    ))
}

/// The update a finished compaction is, live and on a replay alike: the protocol's compaction
/// entry for a client that advertised `session.compaction`, else the card claude-agent-acp shows
/// such a client, titled by the record's headline. `announced` when the compaction's start opened
/// the card, which a replay has no record of, so its report is the card's first.
pub(super) fn compacted_update(
    client_state: &SharedClientState,
    id: String,
    record: &meka_base::conversation::CompactionRecord,
    generation: u64,
    announced: bool,
) -> SessionUpdate {
    let facts = serde_json::json!(meka_runtime::view::CompactionView::new(record, generation));
    // An empty summary would leave an entry that opens onto nothing.
    let summary = (!meka_base::text::is_blank(&record.written_summary))
        .then(|| record.written_summary.clone());
    if client_state.renders_compactions() {
        let mut update = CompactionUpdate::new(id, CompactionStatus::Completed)
            .meta(terminal_meta(META_COMPACTION, facts));
        if let Some(summary) = summary {
            update = update.summary(vec![ContentBlock::Text(
                agent_client_protocol::v1::schema::TextContent::new(summary),
            )]);
        }
        return SessionUpdate::CompactionUpdate(update);
    }
    let particulars = record.particulars();
    let mut content = Vec::new();
    if !particulars.is_empty() {
        content.push(text_content_block(particulars.join(" ")));
    }
    if let Some(summary) = summary {
        content.push(text_content_block(summary));
    }
    if announced {
        let mut fields = ToolCallUpdateFields::new()
            .status(ToolCallStatus::Completed)
            .title(record.headline())
            .raw_output(facts);
        if !content.is_empty() {
            fields = fields.content(content);
        }
        SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(id, fields))
    } else {
        SessionUpdate::ToolCall(
            ToolCall::new(id, record.headline())
                .kind(ToolKind::Think)
                .status(ToolCallStatus::Completed)
                .content(content)
                .raw_output(facts),
        )
    }
}

/// The calls a compaction's checkpoint made, from its record, as the tool calls a replay shows
/// after the compaction, in the order the live run told them, each under the id
/// [`meka_base::ports::checkpoint_call_id`] gives it. What the checkpoint thought is left out: a
/// thought after the compaction reads as the reply's.
///
/// A round's results are matched to its calls by place, as the record keeps them, since a
/// provider may give one id to every call.
pub(super) fn checkpoint_calls(
    compaction_id: &str,
    rounds: &[meka_base::conversation::RecordedMessage],
    cwd: &SharedCwd,
) -> Vec<ToolCall> {
    let mut calls = Vec::new();
    for (index, round) in rounds.iter().enumerate() {
        let round = &round.message;
        if round.role != Role::Assistant {
            continue;
        }
        // Paired by place, as the round sent them, so calls a provider numbered alike keep their
        // own results.
        let mut results = rounds
            .get(index + 1)
            .map(|next| &next.message)
            .filter(|next| next.role == Role::User)
            .into_iter()
            .flat_map(|next| &next.content)
            .filter_map(|block| match block {
                MekaContentBlock::ToolResult {
                    content,
                    is_error,
                    display,
                    ..
                } => Some((content.as_slice(), *is_error, display.as_ref())),
                _ => None,
            });
        for block in &round.content {
            let MekaContentBlock::ToolUse { name, input, .. } = block else {
                continue;
            };
            let result = results.next();
            // The call that handed the summary in is the compaction's own, as the live run said.
            if name == "context_replace" {
                continue;
            }
            calls.push(checkpoint_call(
                meka_base::ports::checkpoint_call_id(compaction_id, calls.len() + 1),
                name,
                input,
                result,
                cwd,
            ));
        }
    }
    calls
}

/// One call of a compaction's checkpoint as a finished tool call; `result` is `None` for one the
/// checkpoint never finished.
pub(super) fn checkpoint_call(
    id: String,
    name: &str,
    input: &serde_json::Value,
    result: Option<(
        &[ToolResultContent],
        bool,
        Option<&meka_base::conversation::ResultDisplay>,
    )>,
    cwd: &SharedCwd,
) -> ToolCall {
    let display_summary = meka_runtime::event::resolve_primary_param(name, input);
    let call = ToolCall::new(id, tool_call_title(name, display_summary.as_deref()))
        .kind(tool_kind_for(name))
        .locations(tool_locations(name, input, cwd))
        .raw_input(input.clone());
    let Some((content, is_error, display)) = result else {
        return call.status(ToolCallStatus::Failed);
    };
    let mut call = call
        .status(if is_error {
            ToolCallStatus::Failed
        } else {
            ToolCallStatus::Completed
        })
        .content(build_completion_content(name, content, None, display));
    if let Ok(raw) = serde_json::to_value(content) {
        call = call.raw_output(raw);
    }
    call
}

#[cfg(test)]
mod tests;
