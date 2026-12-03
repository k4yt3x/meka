//! `meka inbox`: a session's inbox read and written from the shell, through the catalog's doors
//! `GET`, `POST` and `DELETE /v1/sessions/{id}/inbox` call. No session opens in this process, so
//! no turn does: an item left here waits for the session's next opening, or for a `meka serve`
//! whose watcher finds it.

use meka_base::{
    conversation::InboxClass,
    error::Result,
    inbox::{InboxItem, InboxOrigin},
    text::Column,
};
use meka_runtime::{
    handle::{NewInboxItem, retry_deadline},
    process::Runtime,
};
use uuid::Uuid;

use crate::cli::{InboxAction, OutputFormat};

/// `meka inbox`, on a process that opens no session: a session another process holds is read and
/// has an item withdrawn as any other, and is refused an item left.
pub(crate) async fn run(runtime: &Runtime, action: &InboxAction) -> anyhow::Result<()> {
    match action {
        InboxAction::List { session, format } => {
            // Refused over settings that did not resolve, in both formats, since `retry_until` is
            // read out of `[serve]`: a deadline over a file that did not load is one no
            // `meka serve` on the installation keeps.
            runtime.installation().require_readable_config()?;
            list(runtime, session, *format).await
        }
        InboxAction::Add {
            session,
            message,
            source,
        } => add(runtime, session, message, source.as_deref()).await,
        InboxAction::Withdraw { session, item_id } => withdraw(runtime, session, *item_id).await,
    }
    .map_err(Into::into)
}

/// `meka inbox list`: the items open in a session's inbox, oldest first.
async fn list(runtime: &Runtime, session: &str, format: OutputFormat) -> Result<()> {
    let id = runtime.resolve(session).await?;
    let items = runtime.catalog().inbox(id).await?;
    if format == OutputFormat::Json {
        let ceiling = runtime.installation().inbox_retry_ceiling();
        let items = items
            .into_iter()
            .map(|item| {
                let until = retry_deadline(&item, ceiling);
                meka_runtime::view::InboxItemView::until(item, until)
            })
            .collect();
        crate::cli::write_json(&meka_runtime::view::InboxListResponse {
            session_id: id,
            items,
        })?;
        return Ok(());
    }
    if items.is_empty() {
        // stderr: an empty list is a status note, not the data a script asked for.
        meka_base::streams::write_stderr_line("No inbox items.");
        return Ok(());
    }
    // Every schedule, since a fire's id is retyped into `meka schedule show` and `cancel`, which
    // scan them all; read only when a fire is listed.
    let schedules = match items
        .iter()
        .any(|item| matches!(item.origin, InboxOrigin::Fire(_)))
    {
        true => runtime
            .schedules()
            .list(None)
            .await?
            .into_iter()
            .map(|listed| listed.schedule.id)
            .collect(),
        false => Vec::new(),
    };
    meka_host::render::write_stdout(table(&items, &schedules))?;
    Ok(())
}

/// The inbox listing's columns: the id `withdraw` takes, in full; the class and the state; who
/// sent it, for information; and the message spending the rest. When an item was left is no
/// column: beside a whole id it leaves a message less than the table's floor, so a row with a
/// sender named would pass the table's width. The rows are oldest first, and `--format json`
/// carries the instant.
const COLUMNS: [Column; 5] = [
    Column::content("ID"),
    Column::content("Class"),
    Column::content("State"),
    Column::capped("From", meka_base::text::NAME_WIDTH),
    Column::remainder("Message"),
];

/// The inbox listing as a terminal shows it. A fire's schedule is cut to the shortest prefix that
/// names it among `schedules`, and never below the usual eight.
fn table(items: &[InboxItem], schedules: &[String]) -> String {
    meka_base::text::format_table(&COLUMNS, &rows_for(items, schedules))
}

/// One row per item, separated from printing so it can be asserted. `From` and `Message` are a
/// client's or a model's words, so they reach [`meka_base::text::format_table`] raw, which
/// sanitizes and cuts them.
fn rows_for(items: &[InboxItem], schedules: &[String]) -> Vec<Vec<String>> {
    let fires: Vec<&str> = items
        .iter()
        .filter_map(|item| match &item.origin {
            InboxOrigin::Fire(fire) => Some(fire.schedule_id.as_str()),
            InboxOrigin::Sent { .. } => None,
        })
        .collect();
    // A fire outlives a canceled schedule, so its own id is among those it is told apart from.
    let schedule_width = meka_base::text::unique_prefix_len_within(
        fires.iter().copied(),
        schedules
            .iter()
            .map(String::as_str)
            .chain(fires.iter().copied()),
    )
    .max(meka_base::text::ID_PREFIX);
    items
        .iter()
        .map(|item| {
            let from = match &item.origin {
                InboxOrigin::Sent { source } => source.clone().unwrap_or_default(),
                InboxOrigin::Fire(fire) => format!(
                    "schedule {}",
                    fire.schedule_id
                        .get(..schedule_width)
                        .unwrap_or(&fire.schedule_id)
                ),
            };
            vec![
                item.id.to_string(),
                item.class.name().to_string(),
                item.state().name().to_string(),
                from,
                meka_base::text::prose_cell(&item.body),
            ]
        })
        .collect()
}

/// `meka inbox add`: leave `message` for a session as a followup, which a dormant session reads as
/// it reads the other classes, and print the item's id. Who it is from is `source`, nobody when it
/// is left out or blank.
async fn add(runtime: &Runtime, session: &str, message: &str, source: Option<&str>) -> Result<()> {
    let id = runtime.resolve(session).await?;
    let enqueued = runtime
        .catalog()
        .enqueue(id, NewInboxItem {
            class: InboxClass::Followup,
            source: source
                .filter(|source| !meka_base::text::is_blank(source))
                .map(str::to_string),
            body: message.to_string(),
            key: None,
        })
        .await?;
    meka_host::render::write_stdout_line(enqueued.item.id)?;
    Ok(())
}

/// `meka inbox withdraw`: take back the item `item` of a session, by its whole id.
async fn withdraw(runtime: &Runtime, session: &str, item: Uuid) -> Result<()> {
    let id = runtime.resolve(session).await?;
    let withdrawn = runtime.catalog().withdraw(id, item).await?;
    tracing::info!(
        "withdrew inbox item {item} of session {id}",
        item = withdrawn.id
    );
    Ok(())
}

#[cfg(test)]
mod tests;
