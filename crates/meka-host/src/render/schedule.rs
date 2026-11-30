//! How a schedule is shown outside the agent: the listing and the lines `meka schedule` prints,
//! and what the screen's and an editor's `/schedule` print and say of a cancel.

use meka_base::schedule::Schedule;

/// Ceiling on the timing column: a spec is shown for information, and `show` has the whole one.
const TIMING_TRUNCATE: usize = 24;

/// Where the `Next` column stops counting and starts saying "not soon".
///
/// Chosen so the cell stays eight columns wide. `format_duration_short` renders `{days}d {hours}h`,
/// which is nine columns once the day count reaches four digits and the hour two, so the clamp has
/// to land before four digits, not at them. `999d 23h` is eight and `>999d` is five.
const NEVER_SOON_DAYS: i64 = 999;
const NEVER_SOON: chrono::TimeDelta = chrono::TimeDelta::days(NEVER_SOON_DAYS);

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
pub struct Resolvable {
    pub schedules: Vec<String>,
    pub sessions: Vec<String>,
}

impl Resolvable {
    /// The rows as their own universe: the truth for an unfiltered listing, for one session's
    /// schedules where the id is resolved in that session alone, and what a test about layout
    /// wants.
    pub fn of(schedules: &[&Schedule]) -> Self {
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

/// The schedule listing as a terminal shows it, the `Session` column among the rest when
/// `with_session`: the shell's, and an editor's of one session's schedules.
pub fn table(schedules: &[&Schedule], resolvable: &Resolvable, with_session: bool) -> String {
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
pub fn no_schedules() -> &'static str {
    "No schedules."
}

/// What a cancel of the schedule `id` says, naming it by the prefix the screen shows.
pub fn canceled(id: &str) -> String {
    format!(
        "Canceled schedule {}",
        id.get(..meka_base::text::ID_PREFIX).unwrap_or(id)
    )
}

/// `schedule show`'s lines for `schedule`, which `withheld` says in words can fire or not: the
/// shell's and the screen's alike.
pub fn show_lines(schedule: &meka_base::schedule::Schedule, withheld: &str) -> String {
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

/// Whether a schedule can fire, spelled out, for what a reader answered of it at its session's
/// `level` when that could be read. `resolves_tool_gates` says whether the reader's process holds
/// a dispatcher for a tool gate, as a host's does and a CLI command's does not.
///
/// Three answers, because a reader cannot always tell: a command with no dispatcher cannot resolve
/// a tool gate at all, and a host cannot while the gate's MCP server is still connecting. Encoded
/// as `yes` / `?` / blank, a blank would be a verdict that reads as missing data; with a line to
/// itself each one can say which it is.
pub fn withheld_words(
    withheld: &meka_base::schedule::Withheld,
    level: Option<meka_base::permission::Permission>,
    resolves_tool_gates: bool,
) -> &'static str {
    match withheld {
        meka_base::schedule::Withheld::Yes(_) => "yes: this schedule cannot fire",
        // `Undetermined` has three causes and they send an operator to different places, so the
        // one this reader is in is named rather than the commoner one guessed at. A missing level
        // is its own answer: the row records no permission, or the one it records is not in
        // `[permissions] enabled` any more, which is the case that makes a schedule stop firing
        // after a config change and has nothing to do with gates.
        meka_base::schedule::Withheld::Undetermined if level.is_none() => {
            "unknown: this session's permission level could not be established"
        }
        meka_base::schedule::Withheld::Undetermined if resolves_tool_gates => {
            "unknown: its gate's MCP server has not finished connecting"
        }
        meka_base::schedule::Withheld::Undetermined => {
            "unknown: this process cannot resolve a tool gate"
        }
        meka_base::schedule::Withheld::No => "no",
    }
}

/// Sanitize without a ceiling, for [`show_lines`], whose whole job is to not truncate.
fn sanitize_untruncated(text: &str) -> String {
    meka_base::text::sanitize_to_line(text, usize::MAX)
}

#[cfg(test)]
mod tests;
