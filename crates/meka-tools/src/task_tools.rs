//! The `task_*` tools: the agent watching and stopping its own background work
//! ([`crate::background`]).
//!
//! Both gate at [`Permission::Read`]. Neither runs anything: listing reads Meka's own store, and
//! canceling only signals a token belonging to work whose permission was already checked when it
//! was dispatched. Requiring `unrestricted` to stop something the agent itself started would leave
//! it unable to clean up after a call it had every right to make.
//!
//! Sub-agents deliberately get neither, for the same reason they get no `schedule_*`: a sub-agent's
//! session ends with the single turn that spawned it, so it can neither start a task that outlives
//! that turn nor be around to hear about one.

use std::sync::Arc;

use async_trait::async_trait;
use meka_base::{error::Result, permission::Permission, task::TaskStatus};
use meka_provider::ToolDefinition;
use meka_store::Store;

use super::{
    Tool, ToolOutput,
    util::{require_str, resolve_session_id},
};
use crate::background::{BackgroundTasks, TASK_INDEX_TOOL};

/// How much of a finished task's output `task_list` shows. Enough to recognize what happened, not
/// enough to make listing tasks a way to re-read every result.
const OUTCOME_EXCERPT_CHARS: usize = 200;

/// Ceiling on the rendered label. `format_columns` widens a column to its longest cell, so an
/// unbounded command line would push everything after it far off to the right.
const LABEL_EXCERPT_CHARS: usize = 48;

struct TaskContext {
    store: Store,
    site: crate::session::ToolSite,
    tasks: BackgroundTasks,
}

pub(super) struct TaskListTool {
    context: TaskContext,
}

#[async_trait]
impl Tool for TaskListTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: TASK_INDEX_TOOL.to_string(),
            description: "List this session's background tasks: what is still running, and what \
                has already reported. Your per-turn context carries a short index of the running \
                ones, so reach for this when you want the full picture including finished tasks."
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

    async fn execute(
        &self,
        _input: serde_json::Value,
        _context: crate::ToolContext,
    ) -> Result<ToolOutput> {
        let session_id = resolve_session_id(&self.context.site.session_id, TASK_INDEX_TOOL)?;
        let tasks = self
            .context
            .store
            .background_store()
            .list_background_tasks(session_id)
            .await?;
        if tasks.is_empty() {
            return Ok(ToolOutput::text(
                "No background tasks in this session.".to_string(),
                false,
            ));
        }

        let now = self.context.store.clock().now();
        // The same column layout every other listing in Meka uses (`scratchpad_list`, `meka session
        // list`, `meka mcp list`), so a reader who has seen one has seen them all.
        let rows: Vec<Vec<String>> = tasks
            .iter()
            .map(|task| {
                vec![
                    task.short_id().to_string(),
                    task.status.name().to_string(),
                    task.tool.clone(),
                    // The sub-agent a task drives, by the prefix `agent_steer` takes.
                    task.subagent_id.map_or_else(
                        || "-".to_string(),
                        |subagent| {
                            subagent
                                .to_string()
                                .get(..meka_base::text::ID_PREFIX)
                                .unwrap_or_default()
                                .to_string()
                        },
                    ),
                    crate::background::excerpt(&task.label, LABEL_EXCERPT_CHARS),
                    humantime_serde::re::humantime::format_duration(
                        std::time::Duration::from_secs(
                            task.elapsed(now).num_seconds().max(0) as u64
                        ),
                    )
                    .to_string(),
                    // An excerpt for anything already finished. Outcomes are delivered as their
                    // own turn, but that delivery is stamped before the turn runs, so a turn that
                    // fails (a provider error, an interrupt) consumes the report. Without this the
                    // result would be reachable only by reading the database by hand, which for
                    // the agent means not at all.
                    match (&task.outcome, &task.scratchpad_entry) {
                        (_, Some(name)) => format!("in scratchpad entry '{name}'"),
                        (Some(outcome), None) if task.status.is_terminal() => {
                            crate::background::excerpt(outcome, OUTCOME_EXCERPT_CHARS)
                        }
                        _ => "-".to_string(),
                    },
                ]
            })
            .collect();

        let mut rendered = meka_base::text::format_columns(
            &[
                "ID",
                "Status",
                "Tool",
                "Sub-agent",
                "What",
                "Elapsed",
                "Result",
            ],
            &rows,
        );
        rendered.push_str(
            "\nA finished task's full result is delivered to you on its own; this listing is for \
             checking what is still running.",
        );
        Ok(ToolOutput::text(rendered, false))
    }
}

pub(super) struct TaskCancelTool {
    context: TaskContext,
}

#[async_trait]
impl Tool for TaskCancelTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "task_cancel".to_string(),
            description:
                "Stop a running background task by id (the short form from `task_list` is \
                enough), or every one of them with all=true. A canceled task still reports back, \
                so you will be told when it has actually stopped."
                    .to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "id": {
                        "type": "string",
                        "description": "Task id, in full or the short prefix `task_list` shows.",
                    },
                    "all": {
                        "type": "boolean",
                        "default": false,
                        "description": "Cancel every running task in this session instead of one by id. Default: false.",
                    }
                }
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
        _context: crate::ToolContext,
    ) -> Result<ToolOutput> {
        let session_id = resolve_session_id(&self.context.site.session_id, "task_cancel")?;

        if super::util::optional_bool(&input, "all", "task_cancel")?.unwrap_or(false) {
            // Recorded before signaling, exactly as the single-id path below does and for the same
            // reason: the work reacting to its token reports an interruption, which would otherwise
            // land as `failed` and tell the agent its build broke rather than that it was stopped.
            // Read from the store, so a row whose process is gone is retired as the single-id path
            // retires it, and only what was recorded is signaled.
            let store = self.context.store.background_store();
            let running = store
                .list_running_background_tasks(session_id)
                .await?
                .into_iter()
                .map(|task| task.id)
                .collect();
            let canceled = store
                .stop_background_tasks(running, TaskStatus::Canceled)
                .await?;
            // A session of the runtime holds its runs itself, so nothing is registered here to
            // signal: step 3.10 sends this through the runtime's `Tasks` door.
            for id in &canceled {
                self.context.tasks.cancel(id).await;
            }
            let signaled = canceled.len();
            return Ok(ToolOutput::text(
                if signaled == 0 {
                    "No running background tasks to cancel.".to_string()
                } else {
                    format!(
                        "Asked {signaled} background task(s) to stop. Each will report back once it has."
                    )
                },
                false,
            ));
        }

        let id_prefix = require_str(&input, "id", "task_cancel")?;
        let Some(task) = self
            .context
            .store
            .background_store()
            .resolve_background_task(session_id, &id_prefix)
            .await?
        else {
            return Ok(ToolOutput::text(
                format!(
                    "Error: no background task in this session matches '{id_prefix}'. Call `task_list` for \
                     the current ids."
                ),
                true,
            ));
        };

        if task.status.is_terminal() {
            return Ok(ToolOutput::text(
                format!(
                    "Task {} already {} and is not running.",
                    task.short_id(),
                    task.status.name()
                ),
                false,
            ));
        }

        // Record the cancellation before signaling: the record writes only over a `running` row, so
        // a task that finishes in the same instant keeps its outcome and is not signaled, and one
        // stopped is never told it succeeded.
        let stopped = self
            .context
            .store
            .background_store()
            .stop_background_tasks(vec![task.id.clone()], TaskStatus::Canceled)
            .await?;
        if stopped.is_empty() {
            return Ok(ToolOutput::text(
                format!(
                    "Task {} already finished and is not running.",
                    task.short_id()
                ),
                false,
            ));
        }
        // Nothing is registered here for a session of the runtime, which holds its runs itself:
        // step 3.10 sends this through the runtime's `Tasks` door.
        let signaled = self.context.tasks.cancel(&task.id).await;
        if !signaled {
            // The row was ours to retire but the handle was not: the task belonged to a process
            // that is gone. Recording it is still the right move, and is what stops the agent
            // waiting forever.
            let short_id = task.short_id();
            tracing::debug!(
                "task {short_id} had no live handle in this process; recorded as canceled"
            );
        }
        Ok(ToolOutput::text(
            format!(
                "Asked task {} ({}) to stop. It will report back once it has.",
                task.short_id(),
                task.label
            ),
            false,
        ))
    }
}

pub(crate) fn build(
    store: Store,
    site: crate::session::ToolSite,
    tasks: BackgroundTasks,
) -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(TaskListTool {
            context: TaskContext {
                store: store.clone(),
                tasks: tasks.clone(),
                site: site.clone(),
            },
        }),
        Arc::new(TaskCancelTool {
            context: TaskContext { store, tasks, site },
        }),
    ]
}

#[cfg(test)]
mod tests;
