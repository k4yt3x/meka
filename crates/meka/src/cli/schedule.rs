//! `meka schedule`: inspecting and canceling the schedules the agent created for itself.
//!
//! Read-and-cancel only. Creating a schedule needs a session for the resulting turn to run in, and
//! picking one from the command line would mean guessing which conversation the user meant; the
//! agent creates schedules through `schedule_create`, where the session is unambiguous.

use meka_base::{error::Result, schedule::Schedule};
use meka_host::render::schedule::{Resolvable, no_schedules, show_lines, table, withheld_words};
use meka_runtime::{process::Runtime, schedules::ListedSchedule};

use crate::cli::ScheduleAction;

pub(crate) async fn run(runtime: &Runtime, action: &ScheduleAction) -> anyhow::Result<()> {
    match action {
        ScheduleAction::List { session, format } => {
            // Refused over settings that did not resolve, since `withheld` is decided against
            // `[permissions].enabled`, and a table rendered over an unreadable config is a listing
            // of what may already be wrong for a differently-configured host that runs these.
            runtime.installation().require_readable_config()?;
            list(runtime, session.as_deref(), *format).await
        }
        ScheduleAction::Show { id, format } => {
            // Refused as the listing is: answering off defaults would report a schedule as able
            // to fire that the running host declines on every sweep.
            runtime.installation().require_readable_config()?;
            show(runtime, id, *format).await
        }
        ScheduleAction::Cancel { id } => cancel(runtime, id).await,
    }
    .map_err(Into::into)
}

async fn list(
    runtime: &Runtime,
    session: Option<&str>,
    format: crate::cli::OutputFormat,
) -> Result<()> {
    let schedules = runtime.schedules();
    let (listed, resolvable) = match session {
        // A prefix, as `meka -r` accepts and as the `Session` column prints.
        Some(raw) => {
            let id = runtime.resolve(raw).await?;
            let listed = schedules.list(Some(id)).await?;
            // Every schedule and every session, not the rows above. `--session` narrows this
            // listing while `show` and `cancel` still scan the whole store, so an id sized to the
            // filtered rows is one they would refuse. Read only when the listing is filtered,
            // since otherwise it is the rows.
            let resolvable = Resolvable {
                schedules: schedules
                    .list(None)
                    .await?
                    .into_iter()
                    .map(|listed| listed.schedule.id)
                    .collect(),
                sessions: runtime.catalog().ids().await?,
            };
            (listed, resolvable)
        }
        None => {
            let listed = schedules.list(None).await?;
            let resolvable = Resolvable::of(
                &listed
                    .iter()
                    .map(|listed| &listed.schedule)
                    .collect::<Vec<_>>(),
            );
            (listed, resolvable)
        }
    };
    render(&listed, &resolvable, format)
}

fn render(
    listed: &[ListedSchedule],
    resolvable: &Resolvable,
    format: crate::cli::OutputFormat,
) -> Result<()> {
    if format == crate::cli::OutputFormat::Json {
        let views: Vec<meka_runtime::view::ScheduleView> =
            listed.iter().map(schedule_view).collect();
        crate::cli::write_json_listing("schedules", &views)?;
        return Ok(());
    }
    if listed.is_empty() {
        // stderr: an empty list is a status note, not the data a script asked for. A caller piping
        // this still gets a clean empty stdout.
        meka_base::streams::write_stderr_line(no_schedules());
        return Ok(());
    }

    let schedules: Vec<&Schedule> = listed.iter().map(|listed| &listed.schedule).collect();
    meka_host::render::write_stdout(table(&schedules, resolvable, true))?;
    Ok(())
}

/// `meka schedule show <id>`: one schedule, in full.
///
/// The table exists to be scanned, so every cell in it is bounded. This is the surface that answers
/// what a schedule actually does (the whole prompt, the whole command a gate runs, the session it
/// wakes), none of which survives a column. It is also the only place `Held` is explained rather
/// than encoded, which matters because a withheld schedule is one that will never fire.
///
/// The CLI scans every session, because the operator has an id, not a session, and requiring them
/// to find the session first would make the id useless on its own.
async fn show(runtime: &Runtime, id_prefix: &str, format: crate::cli::OutputFormat) -> Result<()> {
    let listed = runtime.schedules().show(id_prefix, None).await?;
    if format == crate::cli::OutputFormat::Json {
        crate::cli::write_json(&schedule_view(&listed))?;
        return Ok(());
    }
    meka_host::render::write_stdout(show_lines(
        &listed.schedule,
        withheld_words(&listed.withheld, listed.level, false),
    ))?;
    Ok(())
}

/// A schedule as `--format json` prints it. The operator at this terminal can read every schedule
/// in the store, so the gate's command is always given. `withheld` is present only with a reason
/// the schedule cannot fire, as on the wire: this process cannot resolve a tool gate, and "cannot
/// tell" is not a reason.
fn schedule_view(listed: &ListedSchedule) -> meka_runtime::view::ScheduleView {
    let withheld = match &listed.withheld {
        meka_base::schedule::Withheld::Yes(reason) => Some(reason.clone()),
        meka_base::schedule::Withheld::No | meka_base::schedule::Withheld::Undetermined => None,
    };
    meka_runtime::view::ScheduleView::new(&listed.schedule, true, withheld)
}

/// `meka schedule cancel <id>`: the schedule an id or a unique prefix of one names, over every
/// session's, resolved over the stored ids so it reaches a row this build cannot decode, which has
/// nothing to show.
///
/// Reported from the delete's own answer, not from the resolution that found the schedule: a
/// scheduler sweep can retire it in between, and `ok: canceled` about a schedule this command did
/// not cancel is indistinguishable from the real thing.
async fn cancel(runtime: &Runtime, id_prefix: &str) -> Result<()> {
    let canceled = runtime.schedules().cancel(id_prefix, None).await?;
    tracing::info!("canceled schedule {id}", id = canceled.id);
    Ok(())
}

#[cfg(test)]
mod tests;
