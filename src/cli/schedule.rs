//! `meka schedule`: inspecting and canceling the schedules the agent created for itself, and how a
//! schedule is shown and its cancel said on the screen's and an editor's `/schedule`.
//!
//! Read-and-cancel only. Creating a schedule needs a session for the resulting turn to run in, and
//! picking one from the command line would mean guessing which conversation the user meant; the
//! agent creates schedules through `schedule_create`, where the session is unambiguous.

use meka_base::{error::Result, schedule::Schedule};

use crate::{
    cli::ScheduleAction,
    runtime::{process::Runtime, schedules::ListedSchedule},
};

/// Ceiling on the timing column: a spec is shown for information, and `show` has the whole one.
const TIMING_TRUNCATE: usize = 24;

/// Where the `Next` column stops counting and starts saying "not soon".
///
/// Chosen so the cell stays eight columns wide. `format_duration_short` renders `{days}d {hours}h`,
/// which is nine columns once the day count reaches four digits and the hour two, so the clamp has
/// to land before four digits, not at them. `999d 23h` is eight and `>999d` is five.
const NEVER_SOON_DAYS: i64 = 999;
const NEVER_SOON: chrono::TimeDelta = chrono::TimeDelta::days(NEVER_SOON_DAYS);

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

/// The table's header, beside the row builder so the two cannot drift apart in width or order.
///
/// `Session` because `meka schedule list` spans every session, so a row without it names no owner.
const COLUMNS: [meka_base::text::Column; 6] = [
    meka_base::text::Column::content("ID"),
    meka_base::text::Column::content("Session"),
    meka_base::text::Column::capped("Timing", TIMING_TRUNCATE),
    meka_base::text::Column::content("Next"),
    meka_base::text::Column::content("Gate"),
    meka_base::text::Column::remainder("Prompt"),
];

/// Where `Session` stands in [`COLUMNS`] and in each of [`rows_for`]'s rows.
const SESSION_COLUMN: usize = 1;

/// What a printed prefix will be resolved against: every schedule, and every session that owns one.
///
/// Not the rows being drawn. `meka schedule list --session <id>` shows one conversation's schedules
/// while `show` and `cancel` scan all of them, so a width sized to the rows printed an id those
/// commands then refused as ambiguous.
pub(crate) struct Resolvable {
    schedules: Vec<String>,
    sessions: Vec<String>,
}

impl Resolvable {
    /// The rows as their own universe: the truth for an unfiltered listing, for one session's
    /// schedules where the id is resolved in that session alone, and what a test about layout
    /// wants.
    pub(crate) fn of(schedules: &[&Schedule]) -> Self {
        Self {
            schedules: schedules
                .iter()
                .map(|schedule| schedule.id.clone())
                .collect(),
            sessions: schedules
                .iter()
                .map(|schedule| schedule.session_id.to_string())
                .collect(),
        }
    }
}

/// One row per schedule, separated from printing so it can be tested.
///
/// The `Prompt` cell carries text Meka did not write, possibly composed from a page the agent
/// fetched, so it goes through [`meka_base::text::sanitize_to_line`]. The separation from `render`
/// matters for exactly that: `render` prints, so sanitizing done there has no way to be asserted.
///
/// `Timing` goes through the same helper without ever having been a way in: everything
/// `Timing::describe` can emit is a formatted timestamp, a `humantime` duration, or a cron
/// pattern, and croner's five-field grammar admits no control characters at either the creation or
/// the rehydration door. It is sanitized so the guarantee this function makes does not quietly
/// depend on a parser two modules away staying that strict. The rest of the row is an id, a
/// duration, and a word from an enum.
fn rows_for(schedules: &[&Schedule], resolvable: &Resolvable) -> Vec<Vec<String>> {
    let now = chrono::Utc::now();
    // Widened only as far as resolving requires, and sized against `resolvable` rather than the
    // rows, because `--session` narrows the listing while `show` and `cancel` still scan every
    // schedule.
    let schedule_width = meka_base::text::unique_prefix_len_within(
        schedules.iter().map(|schedule| schedule.id.as_str()),
        resolvable.schedules.iter().map(String::as_str),
    )
    .max(meka_base::text::ID_PREFIX);
    let sessions: Vec<String> = schedules
        .iter()
        .map(|schedule| schedule.session_id.to_string())
        .collect();
    let session_width = meka_base::text::unique_prefix_len_within(
        sessions.iter().map(String::as_str),
        resolvable.sessions.iter().map(String::as_str),
    )
    .max(meka_base::text::ID_PREFIX);

    schedules
        .iter()
        .zip(sessions.iter())
        .map(|(schedule, session)| {
            let mut row = vec![
                schedule
                    .id
                    .get(..schedule_width)
                    .unwrap_or(&schedule.id)
                    .to_string(),
                session.get(..session_width).unwrap_or(session).to_string(),
            ];
            row.push(schedule.timing.describe());
            // Relative, because the absolute instant cost 23 columns to answer a question a reader
            // asks in the relative form. An occurrence already due reads as `due` rather than as
            // `0s`: a host that was down through it has not missed it, and the two are different
            // states. `show` carries the instant.
            row.push(match schedule.next_fire_at - now {
                remaining if remaining <= chrono::TimeDelta::zero() => "due".to_string(),
                // Bounded, unlike a duration rendered straight. `Timing::parse_at` takes any RFC
                // 3339 instant, so a schedule dated 3121 reads `399999d 23h` and spends 11 of the 8
                // columns this table budgeted for it, pushing the row past 120. Nobody reads a
                // four-digit day count as anything but "not soon", and `show` carries the instant.
                remaining if remaining >= NEVER_SOON => format!(">{NEVER_SOON_DAYS}d"),
                remaining => meka_base::text::format_duration_short(remaining.num_seconds()),
            });
            // The kind alone. What the gate *runs* is model-authored text that no column can hold
            // legibly, and `shell` against `tool` is the distinction worth a column: an unsandboxed
            // `sh -c` against a structured call. A fixed word from an enum, so it needs no
            // sanitizing.
            row.push(match &schedule.gate {
                Some(gate) => gate.probe.kind_str().to_string(),
                None => "-".to_string(),
            });
            row.push(meka_base::text::prose_cell(&schedule.prompt));
            row
        })
        .collect()
}

fn render(
    listed: &[ListedSchedule],
    resolvable: &Resolvable,
    format: crate::cli::OutputFormat,
) -> Result<()> {
    if format == crate::cli::OutputFormat::Json {
        let views: Vec<crate::view::ScheduleView> = listed.iter().map(schedule_view).collect();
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
    crate::render::write_stdout(table(&schedules, resolvable, true))?;
    Ok(())
}

/// The schedule listing as a terminal shows it, the `Session` column among the rest when
/// `with_session`: the shell's, and an editor's of one session's schedules.
pub(crate) fn table(
    schedules: &[&Schedule],
    resolvable: &Resolvable,
    with_session: bool,
) -> String {
    let kept = |place: usize| with_session || place != SESSION_COLUMN;
    let columns: Vec<meka_base::text::Column> = COLUMNS
        .iter()
        .enumerate()
        .filter(|(place, _)| kept(*place))
        .map(|(_, column)| *column)
        .collect();
    let rows: Vec<Vec<String>> = rows_for(schedules, resolvable)
        .into_iter()
        .map(|row| {
            row.into_iter()
                .enumerate()
                .filter(|(place, _)| kept(*place))
                .map(|(_, cell)| cell)
                .collect()
        })
        .collect();
    meka_base::text::format_table(&columns, &rows)
}

/// What a listing of a session's schedules, or every session's, says when there are none.
pub(crate) fn no_schedules() -> &'static str {
    "No schedules."
}

/// What a cancel of the schedule `id` says, naming it by the prefix the screen shows.
pub(crate) fn canceled(id: &str) -> String {
    format!(
        "Canceled schedule {}",
        id.get(..meka_base::text::ID_PREFIX).unwrap_or(id)
    )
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
    crate::render::write_stdout(show_lines(
        &listed.schedule,
        withheld_words(&listed.withheld, listed.level),
    ))?;
    Ok(())
}

/// `schedule show`'s lines for `schedule`, which `withheld` says in words can fire or not: the
/// shell's and the screen's alike.
pub(crate) fn show_lines(schedule: &meka_base::schedule::Schedule, withheld: &str) -> String {
    let mut fields = vec![
        ("id", schedule.id.clone()),
        ("session", schedule.session_id.to_string()),
        ("timing", sanitize_untruncated(&schedule.timing.describe())),
        (
            "next fire",
            meka_base::text::format_timestamp(
                schedule.next_fire_at,
                meka_base::text::Precision::Minutes,
            ),
        ),
        ("last fired", match schedule.last_fired_at {
            Some(at) => meka_base::text::format_timestamp(at, meka_base::text::Precision::Minutes),
            None => "never".to_string(),
        }),
        (
            "created",
            meka_base::text::format_timestamp(
                schedule.created_at,
                meka_base::text::Precision::Minutes,
            ),
        ),
        // Every value below is model-authored or server-chosen, so all of it is sanitized.
        // Untruncated is the point of this command; `sanitize_to_line` still collapses anything
        // that could forge a line, which is the part that was never about width.
        ("withheld", withheld.to_string()),
    ];
    match &schedule.gate {
        Some(gate) => {
            fields.push(("gate when", sanitize_untruncated(&gate.predicate.summary())));
            fields.push((
                "gate check",
                format!(
                    "{} {}",
                    gate.probe.kind_str(),
                    sanitize_untruncated(&gate.probe.summary())
                ),
            ));
        }
        None => fields.push(("gate", "none (fires on schedule)".to_string())),
    }
    // Line structure preserved and indented, as `/task show` does for a task's output: a schedule's
    // prompt is prose the model wrote for its own future self and is routinely multi-line, and the
    // indent is what stops a line in it reading as another field.
    fields.push(("prompt", String::new()));
    let mut out = meka_base::text::format_fields(&fields);
    for line in schedule.prompt.lines() {
        out.push_str("  ");
        out.push_str(&sanitize_untruncated(line));
        out.push('\n');
    }

    out
}

/// A schedule as `--format json` prints it. The operator at this terminal can read every schedule
/// in the store, so the gate's command is always given. `withheld` is present only with a reason
/// the schedule cannot fire, as on the wire: this process cannot resolve a tool gate, and "cannot
/// tell" is not a reason.
fn schedule_view(listed: &ListedSchedule) -> crate::view::ScheduleView {
    let withheld = match &listed.withheld {
        meka_base::schedule::Withheld::Yes(reason) => Some(reason.clone()),
        meka_base::schedule::Withheld::No | meka_base::schedule::Withheld::Undetermined => None,
    };
    crate::view::ScheduleView::new(&listed.schedule, true, withheld)
}

/// Whether a schedule can fire, spelled out, for what a reader answered of it at its session's
/// `level` when that could be read.
///
/// Three answers, because this command has no MCP manager and so cannot resolve a tool gate at all.
/// Encoded as `yes` / `?` / blank, a blank would be a verdict that reads as missing data; with a
/// line to itself each one can say which it is.
pub(crate) fn withheld_words(
    withheld: &meka_base::schedule::Withheld,
    level: Option<meka_base::permission::Permission>,
) -> &'static str {
    match withheld {
        meka_base::schedule::Withheld::Yes(_) => "yes: this schedule cannot fire",
        // `Undetermined` has two causes and they send an operator to different places, so the one
        // this reader is in is named rather than the commoner one guessed at. A missing level is
        // its own answer: the row records no permission, or the one it records is not in
        // `[permissions] enabled` any more, which is the case that makes a schedule stop firing
        // after a config change and has nothing to do with gates.
        meka_base::schedule::Withheld::Undetermined if level.is_none() => {
            "unknown: this session's permission level could not be established"
        }
        meka_base::schedule::Withheld::Undetermined => {
            "unknown: this process cannot resolve a tool gate"
        }
        meka_base::schedule::Withheld::No => "no",
    }
}

/// Sanitize without a ceiling, for [`show`], whose whole job is to not truncate.
fn sanitize_untruncated(text: &str) -> String {
    meka_base::text::sanitize_to_line(text, usize::MAX)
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
