//! `meka schedule`: inspecting and canceling the schedules the agent created for itself.
//!
//! Read-and-cancel only. Creating a schedule needs a session for the resulting turn to run in, and
//! picking one from the command line would mean guessing which conversation the user meant; the
//! agent creates schedules through `schedule_create`, where the session is unambiguous.

use meka_base::error::{MekaError, Result};
use meka_store::Store;

use crate::cli::ScheduleAction;

/// Ceiling on the timing column: a spec is shown for information, and `show` has the whole one.
const TIMING_TRUNCATE: usize = 24;

/// Where the `Next` column stops counting and starts saying "not soon".
///
/// Chosen so the cell stays eight columns wide. `format_duration_short` renders `{days}d {hours}h`,
/// which is nine columns once the day count reaches four digits and the hour two, so the clamp has
/// to land before four digits, not at them. `999d 23h` is eight and `>999d` is five.
const NEVER_SOON_DAYS: i64 = 999;
const NEVER_SOON: chrono::TimeDelta = chrono::TimeDelta::days(NEVER_SOON_DAYS);

pub(crate) async fn run(
    store: &Store,
    action: &ScheduleAction,
    cli_args: &crate::cli::Cli,
    environment: &meka_base::config::Environment,
    directories: &meka_base::paths::Directories,
) -> anyhow::Result<()> {
    match action {
        ScheduleAction::List { session, format } => {
            // Read for its refusal, not its contents: this listing answers about schedules that a
            // differently-configured host will run, and a table rendered over an unreadable config
            // is a listing of what may already be wrong.
            meka_base::config::ResolvedConfig::resolve(
                cli_args.overrides(),
                environment,
                directories,
            )
            .require_readable_config()?;
            list(store, session.as_deref(), *format).await
        }
        ScheduleAction::Show { id, format } => {
            // Contents as well as refusal here, since `withheld` is decided against
            // `[permissions].enabled` and answering off defaults would report a schedule as able to
            // fire that the running host declines on every sweep.
            let config = meka_base::config::ResolvedConfig::resolve(
                cli_args.overrides(),
                environment,
                directories,
            );
            config.require_readable_config()?;
            show_schedule(
                store,
                id,
                &config.schedule,
                None,
                *format,
                crate::render::Stream::Stdout,
            )
            .await
        }
        ScheduleAction::Cancel { id } => cancel(store, id).await,
    }
    .map_err(Into::into)
}

/// Pair each schedule with the level its session holds now, which is what decides whether it can
/// fire.
///
/// One row read per schedule, and only for a command the user typed.
///
/// The fire door's own answer, [`crate::scheduler::live_permission`], so the two cannot drift. A
/// row records what a session was *set* to, not what this installation still permits, and the two
/// diverge the moment an operator narrows `[permissions].enabled`: the fire door reads the clamped
/// level and refuses, and a listing that read the unclamped row would render the schedule as
/// healthy. A row that records no level, or one this installation does not enable, is `none` here
/// as it is there: nothing fires on a level nobody set.
///
/// A row that could not be read at all leaves this `None`, which [`withheld_summary`] reports as
/// unknown. The host level is deliberately *not* used as a fallback: the host that eventually runs
/// this schedule is some other process, and its `--permission` is not something this command can
/// see. "I cannot tell" is the honest answer.
pub(crate) async fn with_levels(
    store: &Store,
    config: &meka_base::config::ResolvedScheduleConfig,
    schedules: Vec<meka_base::schedule::Schedule>,
) -> Vec<(
    meka_base::schedule::Schedule,
    Option<meka_base::permission::Permission>,
)> {
    let mut out = Vec::with_capacity(schedules.len());
    for schedule in schedules {
        let level = match store.session_info(schedule.session_id).await {
            Ok(info) => Some(crate::scheduler::live_permission(
                crate::scheduler::SessionLookup::Read(info.as_ref()),
                config,
                schedule.session_id,
            )),
            Err(error) => {
                tracing::debug!(
                    "failed to read session {session_id}: {error}",
                    session_id = schedule.session_id
                );
                None
            }
        };
        out.push((schedule, level));
    }
    out
}

async fn list(
    store: &Store,
    session: Option<&str>,
    format: crate::cli::OutputFormat,
) -> Result<()> {
    let schedules = match session {
        // A prefix, as `meka -r` accepts and as the `Session` column prints.
        Some(raw) => {
            let id = store.resolve_session_id(raw).await?;
            store.schedule_store().list_schedules(id).await?
        }
        None => store.schedule_store().list_all_schedules().await?,
    };

    // No levels read: the unscoped table has no `Held` column to spend them on, and reading one
    // session row per schedule across every session is not free.
    let schedules: Vec<_> = schedules
        .into_iter()
        .map(|schedule| (schedule, None))
        .collect();
    // Every schedule and every session, not the rows above. `--session` narrows this listing while
    // `show` and `cancel` still scan the whole store, so an id sized to the filtered rows is one
    // they would refuse. Read only when the listing is filtered, since otherwise it is the rows.
    let resolvable = match session {
        Some(_) => Resolvable {
            schedules: store
                .schedule_store()
                .list_all_schedules()
                .await?
                .into_iter()
                .map(|schedule| schedule.id)
                .collect(),
            sessions: store.all_session_ids().await?,
        },
        None => Resolvable::of(&schedules),
    };
    render(
        store.scheduler_memory(),
        &schedules,
        Layout::Unscoped,
        None,
        crate::render::Stream::Stdout,
        &resolvable,
        format,
    )
}

/// The table's header, beside the row builder so the two cannot drift apart in width or order.
///
/// `Session` only where it can differ. `meka schedule list` spans every session, so a row without
/// it names no owner; `/schedule` on the screen is already scoped to one conversation, where the
/// column would repeat the same id on every line.
const COLUMNS: [meka_base::text::Column; 6] = [
    meka_base::text::Column::content("ID"),
    meka_base::text::Column::content("Session"),
    meka_base::text::Column::capped("Timing", TIMING_TRUNCATE),
    meka_base::text::Column::content("Next"),
    meka_base::text::Column::content("Gate"),
    meka_base::text::Column::remainder("Prompt"),
];

/// [`COLUMNS`] with `Held` in place of `Session`: one is unanswerable on the surface that has room
/// for the other. It sits last-but-one rather than second, because dropping a column shifts the row
/// rather than blanking a cell, and `Held` reads beside the gate it is a verdict about.
const SESSION_SCOPED_COLUMNS: [meka_base::text::Column; 6] = [
    meka_base::text::Column::content("ID"),
    meka_base::text::Column::capped("Timing", TIMING_TRUNCATE),
    meka_base::text::Column::content("Next"),
    meka_base::text::Column::content("Gate"),
    meka_base::text::Column::content("Held"),
    meka_base::text::Column::remainder("Prompt"),
];

/// Which of the two tables is being built.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Layout {
    /// `meka schedule list`: every session, so each row must name its own.
    Unscoped,
    /// `/schedule`: one session, and a host that can resolve a gate.
    SessionScoped,
}

/// What a printed prefix will be resolved against: every schedule, and every session that owns one.
///
/// Not the rows being drawn. `meka schedule list --session <id>` shows one conversation's schedules
/// while `show` and `cancel` scan all of them, so a width sized to the rows printed an id those
/// commands then refused as ambiguous.
struct Resolvable {
    schedules: Vec<String>,
    sessions: Vec<String>,
}

impl Resolvable {
    /// The rows as their own universe, which is the truth for an unfiltered listing and what a
    /// test about layout wants.
    fn of(
        schedules: &[(
            meka_base::schedule::Schedule,
            Option<meka_base::permission::Permission>,
        )],
    ) -> Self {
        Self {
            schedules: schedules
                .iter()
                .map(|(schedule, _)| schedule.id.clone())
                .collect(),
            sessions: schedules
                .iter()
                .map(|(schedule, _)| schedule.session_id.to_string())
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
fn rows_for(
    memory: &meka_base::schedule::SchedulerMemory,
    schedules: &[(
        meka_base::schedule::Schedule,
        Option<meka_base::permission::Permission>,
    )],
    layout: Layout,
    tools: Option<&dyn meka_base::schedule::GateTools>,
    resolvable: &Resolvable,
) -> Vec<Vec<String>> {
    let now = chrono::Utc::now();
    // Widened only as far as resolving requires, and sized against `resolvable` rather than the
    // rows, because `--session` narrows the listing while `show` and `cancel` still scan every
    // schedule.
    let schedule_width = meka_base::text::unique_prefix_len_within(
        schedules.iter().map(|(schedule, _)| schedule.id.as_str()),
        resolvable.schedules.iter().map(String::as_str),
    )
    .max(meka_base::text::ID_PREFIX);
    let sessions: Vec<String> = schedules
        .iter()
        .map(|(schedule, _)| schedule.session_id.to_string())
        .collect();
    let session_width = meka_base::text::unique_prefix_len_within(
        sessions.iter().map(String::as_str),
        resolvable.sessions.iter().map(String::as_str),
    )
    .max(meka_base::text::ID_PREFIX);

    schedules
        .iter()
        .zip(sessions.iter())
        .map(|((schedule, level), session)| {
            let mut row = vec![
                schedule
                    .id
                    .get(..schedule_width)
                    .unwrap_or(&schedule.id)
                    .to_string(),
            ];
            if layout == Layout::Unscoped {
                row.push(session.get(..session_width).unwrap_or(session).to_string());
            }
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
            // Three answers, all spelled: a blank cell reads as a missing field to anything that
            // splits the row on whitespace.
            if layout == Layout::SessionScoped {
                row.push(
                    match meka_base::schedule::schedule_withheld(memory, schedule, *level, tools) {
                        meka_base::schedule::Withheld::Yes(_) => "yes".to_string(),
                        meka_base::schedule::Withheld::Undetermined => "unknown".to_string(),
                        meka_base::schedule::Withheld::No => "no".to_string(),
                    },
                );
            }
            row.push(meka_base::text::prose_cell(&schedule.prompt));
            row
        })
        .collect()
}

fn render(
    memory: &meka_base::schedule::SchedulerMemory,
    schedules: &[(
        meka_base::schedule::Schedule,
        Option<meka_base::permission::Permission>,
    )],
    layout: Layout,
    tools: Option<&dyn meka_base::schedule::GateTools>,
    stream: crate::render::Stream,
    resolvable: &Resolvable,
    format: crate::cli::OutputFormat,
) -> Result<()> {
    if format == crate::cli::OutputFormat::Json {
        let views: Vec<crate::view::ScheduleView> = schedules
            .iter()
            .map(|(schedule, level)| schedule_view(memory, schedule, *level, tools))
            .collect();
        crate::cli::write_json_listing("schedules", &views)?;
        return Ok(());
    }
    if schedules.is_empty() {
        // stderr: an empty list is a status note, not the data a script asked for. A caller piping
        // this still gets a clean empty stdout.
        meka_base::streams::write_stderr_line("No schedules.");
        return Ok(());
    }

    let columns: &[meka_base::text::Column] = match layout {
        Layout::Unscoped => &COLUMNS,
        Layout::SessionScoped => &SESSION_SCOPED_COLUMNS,
    };
    stream.write(meka_base::text::format_table(
        columns,
        &rows_for(memory, schedules, layout, tools, resolvable),
    ))?;
    Ok(())
}

/// `meka schedule show <id>`: one schedule, in full.
///
/// The table exists to be scanned, so every cell in it is bounded. This is the surface that answers
/// what a schedule actually does (the whole prompt, the whole command a gate runs, the session it
/// wakes), none of which survives a column. It is also the only place `Held` is explained rather
/// than encoded, which matters because a withheld schedule is one that will never fire.
#[allow(
    dead_code,
    reason = "no surface calls it: \
              the screen shows a schedule through the runtime's schedules door; step 4.9 removes it"
)]
pub(crate) async fn show(
    store: &Store,
    id_prefix: &str,
    config: &meka_base::config::ResolvedScheduleConfig,
    scope: Option<uuid::Uuid>,
) -> Result<()> {
    show_schedule(
        store,
        id_prefix,
        config,
        scope,
        crate::cli::OutputFormat::Plain,
        crate::render::Stream::Stderr,
    )
    .await
}

/// [`show`] under a chosen format; the screen's `/schedule show` has no format flag and takes the
/// door above.
async fn show_schedule(
    store: &Store,
    id_prefix: &str,
    config: &meka_base::config::ResolvedScheduleConfig,
    scope: Option<uuid::Uuid>,
    format: crate::cli::OutputFormat,
    stream: crate::render::Stream,
) -> Result<()> {
    let schedule = resolve_schedule(store, id_prefix, scope).await?;
    let level = with_levels(store, config, vec![schedule]).await;
    let Some((schedule, level)) = level.into_iter().next() else {
        return Err(MekaError::Usage(format!(
            "schedule '{id_prefix}' was already gone"
        )));
    };
    if format == crate::cli::OutputFormat::Json {
        crate::cli::write_json(&schedule_view(
            store.scheduler_memory(),
            &schedule,
            level,
            None,
        ))?;
        return Ok(());
    }

    let withheld = withheld_summary(store.scheduler_memory(), &schedule, level, None);
    stream.write(show_lines(&schedule, withheld))?;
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
fn schedule_view(
    memory: &meka_base::schedule::SchedulerMemory,
    schedule: &meka_base::schedule::Schedule,
    level: Option<meka_base::permission::Permission>,
    tools: Option<&dyn meka_base::schedule::GateTools>,
) -> crate::view::ScheduleView {
    let withheld = match meka_base::schedule::schedule_withheld(memory, schedule, level, tools) {
        meka_base::schedule::Withheld::Yes(reason) => Some(reason),
        meka_base::schedule::Withheld::No | meka_base::schedule::Withheld::Undetermined => None,
    };
    crate::view::ScheduleView::new(schedule, true, withheld)
}

/// Whether a schedule can fire, spelled out.
///
/// Three answers, because this command has no MCP manager and so cannot resolve a tool gate at all.
/// Encoded as `yes` / `?` / blank, a blank would be a verdict that reads as missing data; with a
/// line to itself each one can say which it is.
fn withheld_summary(
    memory: &meka_base::schedule::SchedulerMemory,
    schedule: &meka_base::schedule::Schedule,
    level: Option<meka_base::permission::Permission>,
    tools: Option<&dyn meka_base::schedule::GateTools>,
) -> &'static str {
    withheld_words(
        &meka_base::schedule::schedule_withheld(memory, schedule, level, tools),
        level,
    )
}

/// [`withheld_summary`] for what a reader answered of whether the schedule can fire, at its
/// session's `level` when that could be read.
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

/// Find the one schedule whose id starts with `id_prefix`, for `show`, or say why not.
///
/// `scope` is `None` for the CLI, which scans every session because the operator has an id, not a
/// session, and requiring them to find the session first would make the id useless on its own. It
/// is `Some` for `/schedule show`, which answers inside one conversation like everything else on
/// that surface. [`cancel`] resolves over the stored ids instead, through the store's resolver,
/// so it reaches a row this build cannot decode, which has nothing to show.
async fn resolve_schedule(
    store: &Store,
    id_prefix: &str,
    scope: Option<uuid::Uuid>,
) -> Result<meka_base::schedule::Schedule> {
    if !meka_base::text::is_usable_id_prefix(id_prefix) {
        return Err(no_schedule_matching(id_prefix));
    }
    let schedules = match scope {
        // `/schedule` on the screen is one conversation's view, and its `cancel` resolves against
        // that session alone. A `show` that reached outside it would answer about a schedule the
        // listing above it never mentioned and the `cancel` beside it would refuse.
        Some(session) => store.schedule_store().list_schedules(session).await?,
        None => store.schedule_store().list_all_schedules().await?,
    };
    let wanted = meka_base::text::id_prefix_for_matching(id_prefix);
    let mut matches = schedules
        .into_iter()
        .filter(|schedule| schedule.id.starts_with(&wanted));
    match (matches.next(), matches.next()) {
        (None, _) => Err(no_schedule_matching(id_prefix)),
        (Some(schedule), None) => Ok(schedule),
        (Some(first), Some(second)) => Err(ambiguous_schedule_id(id_prefix, &first.id, &second.id)),
    }
}

fn no_schedule_matching(id_prefix: &str) -> MekaError {
    MekaError::Usage(format!("no schedule matching '{id_prefix}'"))
}

/// Full ids, as `resolve_session_id` reports: every match shares the prefix, so echoing it back
/// twice names nothing the caller could retype.
fn ambiguous_schedule_id(id_prefix: &str, first: &str, second: &str) -> MekaError {
    MekaError::Usage(format!(
        "ambiguous schedule id '{id_prefix}' matches at least: {first}, {second}"
    ))
}

async fn cancel(store: &Store, id_prefix: &str) -> Result<()> {
    let id = match store
        .schedule_store()
        .schedule_ids_matching(id_prefix, None)
        .await?
        .as_slice()
    {
        [] => return Err(no_schedule_matching(id_prefix)),
        [id] => id.clone(),
        [first, second, ..] => return Err(ambiguous_schedule_id(id_prefix, first, second)),
    };
    // Reported from the delete's own row count, not from the resolution that found the schedule: a
    // scheduler sweep can retire it in between, and `ok: canceled` about a schedule this command
    // did not cancel is indistinguishable from the real thing.
    match store.schedule_store().delete_schedule(&id).await? {
        Some(_) => {
            tracing::info!("canceled schedule {id}");
            Ok(())
        }
        None => Err(MekaError::Usage(format!(
            "schedule '{}' was already gone",
            id.get(..meka_base::text::ID_PREFIX).unwrap_or(&id)
        ))),
    }
}

#[cfg(test)]
mod tests;
