//! The `checklist_*` family: `checklist_add` appends items, `checklist_edit` changes one by id,
//! `checklist_read` returns the list. Every call echoes the live list back, so the model always
//! holds the ids its next edit needs. The list's recovery from the conversation lives here too,
//! beside the tools that write it, the way the loaded tool set is recovered beside `tool_load`.

use std::collections::HashMap;

use async_trait::async_trait;
use meka_base::{
    checklist::{
        ADD_TOOL_NAME, ChecklistState, EDIT_TOOL_NAME, EditOutcome, ItemEdit, NewItem,
        READ_TOOL_NAME, ReportedTask, SharedChecklist, format_checklist, parse_add, parse_edit,
    },
    conversation::{ContentBlock, Conversation},
    error::Result,
    permission::Permission,
};
use meka_provider::ToolDefinition;
use meka_store::Store;
use uuid::Uuid;

use super::{Tool, ToolOutput, util::resolve_session_id};
use crate::session::ToolSite;

/// Whether a call of `name` can change the list: what the dispatcher watches to announce a change
/// to the display. `checklist_read` cannot, so it is not here.
pub fn changes_the_list(name: &str) -> bool {
    name == ADD_TOOL_NAME || name == EDIT_TOOL_NAME
}

/// The `scratchpad` property every tool advertises, so a call carrying it is not refused for an
/// unknown key; the list is state rather than output, so there is nothing to redirect.
fn scratchpad_property() -> serde_json::Value {
    serde_json::json!({
        "type": "string",
        "description": "Accepted for uniformity with every other tool; the list is kept as state, \
                        so nothing is redirected."
    })
}

const STATUS_WORDS: [&str; 5] = [
    "pending",
    "in_progress",
    "deferred",
    "completed",
    "canceled",
];

/// The rule, in the words every tool description repeats: what binds a turn and the ways out.
const RULE: &str = "A turn cannot end while an item is pending or in progress: finish it, or set \
                    it completed, canceled (with a reason) or deferred (with a reason, and the \
                    `task` it waits on when that is a background task; the item reopens when the \
                    task's result is reported). Defer only what cannot proceed now because it \
                    waits on a person, an event or an explicit later, never because it is hard or \
                    tedious. Reasons are recorded. Completed and canceled items leave the list.";

/// The session's background tasks whose outcome the model has been given, for the checklist's
/// rule on items deferred on one: what the turn's end holds the model to, and what every list it
/// reads shows. Delivery is the fact, not exit: a task that has ended but not reported has told
/// the model nothing, and reopening the item then would have the model close it on the nudge's
/// word rather than on the result. A report is stamped delivered when it is claimed for the
/// conversation, at a round boundary of a running turn or ahead of a turn of its own. Read only
/// when an item names a task, so a session that never defers on one never pays the query; a
/// failed read leaves such items deferred, which is the safe side.
pub async fn reported_tasks(
    store: &Store,
    session_id: Uuid,
    state: &ChecklistState,
) -> Vec<ReportedTask> {
    if !state.items.iter().any(|item| item.task.is_some()) {
        return Vec::new();
    }
    match store
        .background_store()
        .list_background_tasks(session_id)
        .await
    {
        Ok(tasks) => tasks
            .into_iter()
            .filter(|task| task.status.is_terminal() && task.delivered_at.is_some())
            .map(|task| ReportedTask {
                id: task.id,
                ended: task.status.headline(),
            })
            .collect(),
        Err(error) => {
            tracing::warn!("failed to read the background tasks for the checklist: {error}");
            Vec::new()
        }
    }
}

/// The list as every member returns it, each item shown as the turn's end holds it.
async fn listing(store: &Store, site: &ToolSite, state: &ChecklistState) -> String {
    let reported = match site.session_id.get() {
        Some(session_id) => reported_tasks(store, session_id, state).await,
        // A task is recorded for a session, so outside one none has reported.
        None => Vec::new(),
    };
    format_checklist(state, &reported)
}

/// The result an add or an edit returns, with what the call did ahead of the list.
async fn echo(did: &str, store: &Store, site: &ToolSite, state: &ChecklistState) -> ToolOutput {
    ToolOutput::text(
        format!("{did}\n\n{}", listing(store, site, state).await),
        false,
    )
}

/// The three `checklist_*` tools over `checklist`, each recording through `store` for `site`'s
/// session, as a session's registry holds them, for a test above.
#[cfg(any(test, feature = "testing"))]
pub fn tools_for_test(
    checklist: SharedChecklist,
    store: Store,
    site: ToolSite,
) -> Vec<std::sync::Arc<dyn Tool>> {
    vec![
        std::sync::Arc::new(ChecklistAddTool {
            checklist: checklist.clone(),
            store: store.clone(),
            site: site.clone(),
        }),
        std::sync::Arc::new(ChecklistEditTool {
            checklist: checklist.clone(),
            store: store.clone(),
            site: site.clone(),
        }),
        std::sync::Arc::new(ChecklistReadTool {
            checklist,
            store,
            site,
        }),
    ]
}

pub(crate) struct ChecklistAddTool {
    pub(crate) checklist: SharedChecklist,
    pub(crate) store: Store,
    pub(crate) site: ToolSite,
}

#[async_trait]
impl Tool for ChecklistAddTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: ADD_TOOL_NAME.to_string(),
            description: format!(
                "Add items to your checklist, the things you have committed to do before this turn \
                 ends, as you commit to them. Each entry is a text or an object {{\"text\":..., \
                 \"status\":...}} with `in_progress` for the one you are starting on. Returns the \
                 ids assigned and the whole list. {RULE}"
            ),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "scratchpad": scratchpad_property(),
                    "items": {
                        "type": "array",
                        "description": "The items to add, in order. Each is a text (added \
                                        pending) or an object {text, status} with status \
                                        pending or in_progress.",
                        "items": {
                            "anyOf": [
                                { "type": "string" },
                                {
                                    "type": "object",
                                    "properties": {
                                        "text": {
                                            "type": "string",
                                            "description": "What needs to be done."
                                        },
                                        "status": {
                                            "type": "string",
                                            "enum": ["pending", "in_progress"]
                                        }
                                    },
                                    "required": ["text"]
                                }
                            ]
                        }
                    }
                },
                "required": ["items"]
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
        let _in_order = self.checklist.in_turn_order().await;
        let items = match parse_add(&input) {
            Ok(items) => items,
            Err(error) => {
                return Ok(ToolOutput::text(
                    format!("invalid {ADD_TOOL_NAME} input: {error}"),
                    true,
                ));
            }
        };
        let (ids, state) = self
            .checklist
            .update(|state| (state.add(items), state.clone()));
        let ids = ids
            .iter()
            .map(u64::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        Ok(echo(
            &format!("Added with ids {ids}."),
            &self.store,
            &self.site,
            &state,
        )
        .await)
    }
}

pub(crate) struct ChecklistEditTool {
    pub(crate) checklist: SharedChecklist,
    pub(crate) store: Store,
    pub(crate) site: ToolSite,
}

#[async_trait]
impl Tool for ChecklistEditTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: EDIT_TOOL_NAME.to_string(),
            description: format!(
                "Change one checklist item by `id`: its `status`, its `reason` (required for \
                 deferred and canceled), the background `task` a deferred item waits on, or its \
                 `text`. The whole call is refused if any part of it is wrong, and the list is \
                 returned. {RULE}"
            ),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "scratchpad": scratchpad_property(),
                    "id": {
                        "type": "integer",
                        "description": "The item's id, as the list shows it."
                    },
                    "status": {
                        "type": "string",
                        "enum": STATUS_WORDS,
                        "description": "The state to move the item to. `completed` and \
                                        `canceled` take it off the list."
                    },
                    "reason": {
                        "type": "string",
                        "description": "Why the item is deferred or canceled. Required with \
                                        either; refused with anything else."
                    },
                    "task": {
                        "type": "string",
                        "description": "With `deferred` only: the background task the item \
                                        waits on, by the id `task_list` shows. The item reopens \
                                        when the task's result is reported; a task that has \
                                        reported is refused. A new `reason` states the deferral \
                                        afresh, so name the task again to keep waiting on it."
                    },
                    "text": {
                        "type": "string",
                        "description": "New wording for the item."
                    }
                },
                "required": ["id"]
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
        let _in_order = self.checklist.in_turn_order().await;
        let edit = match parse_edit(&input) {
            Ok(edit) => edit,
            Err(error) => {
                return Ok(ToolOutput::text(
                    format!("invalid {EDIT_TOOL_NAME} input: {error}"),
                    true,
                ));
            }
        };
        let id = edit.id;
        // Planned against a copy, so the task the item would wait on, named or kept from an
        // earlier deferral, can be checked against the store before anything is written. It is
        // checked here and never on replay: the list is recovered from the calls as the model made
        // them, and the result's error flag is what tells the replay whether this one counted.
        let planned = match self.checklist.get().plan(edit.clone()) {
            Ok(planned) => planned,
            Err(error) => {
                return Ok(ToolOutput::text(format!("{EDIT_TOOL_NAME}: {error}"), true));
            }
        };
        if let Some(task) = planned.task() {
            let session_id = resolve_session_id(&self.site.session_id, EDIT_TOOL_NAME)?;
            let known = self
                .store
                .background_store()
                .resolve_background_task(task, Some(session_id))
                .await?;
            match known {
                None => {
                    return Ok(ToolOutput::text(
                        format!(
                            "{EDIT_TOOL_NAME}: no background task in this session matches \
                             '{task}'. Call `task_list` for the current ids."
                        ),
                        true,
                    ));
                }
                // An item deferred on a task that has reported would be open the moment it was
                // deferred: the report is what reopens it, and it has already arrived.
                Some(known) if known.delivered_at.is_some() => {
                    return Ok(ToolOutput::text(
                        format!(
                            "{EDIT_TOOL_NAME}: task '{task}' {} and has reported, so nothing is \
                             left to wait for; finish item {id}, cancel it, or defer it with a \
                             new reason and, if it now waits on another task, that task.",
                            known.status.headline()
                        ),
                        true,
                    ));
                }
                Some(_) => {}
            }
        }
        let edited = self
            .checklist
            .update(|state| state.edit(edit).map(|outcome| (outcome, state.clone())));
        let (outcome, state) = match edited {
            Ok(edited) => edited,
            Err(error) => {
                return Ok(ToolOutput::text(format!("{EDIT_TOOL_NAME}: {error}"), true));
            }
        };
        let did = match outcome {
            EditOutcome::Kept(status) => format!("Item {id} is {}.", status.name()),
            EditOutcome::Removed(word) => format!("Item {id} {}.", word.name()),
        };
        Ok(echo(&did, &self.store, &self.site, &state).await)
    }
}

pub(crate) struct ChecklistReadTool {
    pub(crate) checklist: SharedChecklist,
    pub(crate) store: Store,
    pub(crate) site: ToolSite,
}

#[async_trait]
impl Tool for ChecklistReadTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: READ_TOOL_NAME.to_string(),
            description: "Return your checklist: one line per open item with its id, its state, \
                          what a deferred one waits on, and its text. Each add or edit already \
                          returns it, so this is for a look between them."
                .to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "scratchpad": scratchpad_property()
                }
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
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct ReadInput {
            #[serde(default, rename = "scratchpad")]
            _scratchpad: Option<String>,
        }
        let _in_order = self.checklist.in_turn_order().await;
        if let Err(error) = serde_json::from_value::<ReadInput>(input) {
            return Ok(ToolOutput::text(
                format!("invalid {READ_TOOL_NAME} input: {error}"),
                true,
            ));
        }
        Ok(ToolOutput::text(
            listing(&self.store, &self.site, &self.checklist.get()).await,
            false,
        ))
    }
}

/// A call waiting for its result during a replay.
enum Pending {
    Add(Vec<NewItem>),
    Edit(ItemEdit),
}

/// The list as the conversation records it: the snapshot the last compaction boundary carries,
/// then every `checklist_add` and `checklist_edit` call after it whose result was not an error,
/// in order. The one door for recovering the list, so resume, rewind, fork and import all read
/// the same answer from the same rows.
///
/// Read from the view rather than the raw events, so a repair that dropped a turn drops the
/// items that turn added; the boundary's snapshot stands in for the rows the view no longer
/// holds. A recorded call is read as the tool read it, with the `background` flag the dispatcher
/// strips gone. A call whose input then does not parse under the current schema is skipped: this
/// build could not have applied it, so a list that counted it would be one this build never
/// showed.
pub fn replay_checklist(conversation: &Conversation) -> ChecklistState {
    let (state, messages) = conversation.checklist_baseline();
    replay_checklist_over(state, messages)
}

/// [`replay_checklist`] from `state` over `messages` alone: what a compaction records on its
/// boundary, replayed over the rows it summarizes, so the rows it keeps are applied once, by the
/// replay that starts from the boundary, rather than twice.
pub fn replay_checklist_over(
    mut state: ChecklistState,
    messages: &[meka_base::conversation::Message],
) -> ChecklistState {
    let mut pending: HashMap<&str, Pending> = HashMap::new();
    for message in messages {
        for block in &message.content {
            match block {
                ContentBlock::ToolUse {
                    id, name, input, ..
                } if name == ADD_TOOL_NAME => {
                    if let Ok(items) = parse_add(&crate::without_background_flag(input)) {
                        pending.insert(id, Pending::Add(items));
                    }
                }
                ContentBlock::ToolUse {
                    id, name, input, ..
                } if name == EDIT_TOOL_NAME => {
                    if let Ok(edit) = parse_edit(&crate::without_background_flag(input)) {
                        pending.insert(id, Pending::Edit(edit));
                    }
                }
                ContentBlock::ToolResult {
                    tool_use_id,
                    is_error,
                    ..
                } => {
                    let Some(call) = pending.remove(tool_use_id.as_str()) else {
                        continue;
                    };
                    if *is_error {
                        continue;
                    }
                    match call {
                        Pending::Add(items) => {
                            state.add(items);
                        }
                        // The tool refused what the state refuses, so an error here is a call
                        // whose result lied; the list is what the tool's own rules allow.
                        Pending::Edit(edit) => {
                            if let Err(error) = state.edit(edit) {
                                tracing::warn!(
                                    "a recorded checklist_edit does not apply on replay: {error}"
                                );
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
    state
}

#[cfg(test)]
mod tests;
