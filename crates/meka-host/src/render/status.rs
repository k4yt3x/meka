//! Session and account status as every host shows them, the hint printed when a session has no
//! usable provider, and what a person watching is told of inbox items put off or given up on.

use meka_base::streams::write_stderr_line;

use super::*;

pub fn render_session_id(label: &str, id: &str) {
    write_stderr_line(super::output::colored_for_stderr(
        format!("{label}: {id}"),
        Color::DarkGrey,
    ));
}
/// What heads the `/status` report: the session's id, then the model parameters it resolved to,
/// borrowed from the active config plus the provider's settled effort. All optional so a
/// mis-selected profile still renders.
pub struct ModelStatus<'a> {
    /// The session's id, once it is stored.
    pub session: Option<uuid::Uuid>,
    pub model: Option<&'a str>,
    /// Active profile name (e.g. `claude-max`).
    pub profile: Option<&'a str>,
    /// The project the session is on, when it is on one.
    pub project: Option<&'a str>,
    /// The account the profile bills.
    pub account: Option<&'a str>,
    /// The backend the profile's account names.
    pub backend: Option<meka_base::config::Backend>,
    /// The reasoning effort sent on the wire, or `None` when the request sends none.
    pub effort: Option<&'a str>,
    pub thinking: meka_base::config::ThinkingMode,
}
/// The body of the session-status block, without ANSI and without the header line.
///
/// Split out because the screen and ACP each need the same numbers in an envelope of their own;
/// with no shared body each re-implements the formatting and they drift. Pairs with the hosts'
/// `/status`, which print this under a colored header. The same shape as [`format_account_usage`],
/// for the same reason.
pub fn format_session_status(
    snap: &meka_base::stats::SessionStatsSnapshot,
    model: &ModelStatus,
    message_count: usize,
    context_tokens: u64,
    context_window: u64,
    compactions: u64,
) -> String {
    let total_in = snap.total_input_tokens();
    let mut fields: Vec<(&str, String)> = Vec::new();
    // Ordered like the profile these lines are resolved from: the account and its backend first,
    // then the model, then the model-tied knobs in the order `[profiles.<name>]` declares them
    // (`context_window`, `effort`, `thinking`), so the block reads beside the config it came from.
    // The cumulative counters follow, and answer a different question. The session's id leads,
    // as what the rest is about.
    if let Some(session) = model.session {
        fields.push(("Session", session.to_string()));
    }
    if let Some(profile) = model.profile {
        fields.push(("Profile", profile.to_string()));
    }
    if let Some(project) = model.project {
        fields.push(("Project", project.to_string()));
    }
    // The backend rides with the account rather than the profile because it is the account's
    // fact: two profiles on one account state it the same.
    // Both come off one settings lookup, so they are present together or absent together.
    if let (Some(account), Some(backend)) = (model.account, model.backend) {
        fields.push(("Account", format!("{account} ({backend})")));
    }
    if let Some(name) = model.model {
        fields.push(("Model", name.to_string()));
    }
    // Live context occupancy: how full the window was on the last request. Distinct from the
    // cumulative "Input tokens" total below, which sums every turn's usage for the whole session.
    //
    // Shown from turn zero, at `0 / <window>`, rather than waiting for occupancy to be non-zero.
    // The window is the profile's `context_window` or a documented default, and Meka neither probes
    // for it nor checks it against the model, which makes this the only place a user can confirm
    // the number their session budgets against. Getting it wrong is otherwise invisible until
    // compaction misbehaves several turns in.
    if context_window > 0 {
        let pct = ((context_tokens as f64 / context_window as f64) * 100.0).round() as u64;
        let remaining = context_window.saturating_sub(context_tokens);
        fields.push((
            "Context",
            format!(
                "{} / {} ({}% used, {} left)",
                format_token_count(context_tokens),
                format_token_count(context_window),
                pct,
                format_token_count(remaining)
            ),
        ));
    }
    if let Some(effort) = model.effort {
        fields.push(("Effort", effort.to_string()));
    }
    // Anthropic-only, and omitted elsewhere for the same reason `Effort` is omitted when unset: a
    // status block should report what the request carries, and `thinking` is not a field an OpenAI
    // request has. Naming an encoding there would read as a setting that is in force.
    if model
        .backend
        .is_some_and(meka_base::config::Backend::takes_thinking)
    {
        fields.push(("Thinking", model.thinking.name().to_string()));
    }
    fields.push(("Turns", snap.turns.to_string()));
    fields.push(("Compactions", compactions.to_string()));
    fields.push((
        "Input tokens",
        format!(
            "{} (cache hit: {}%)",
            format_token_count(total_in),
            snap.cache_hit_pct()
        ),
    ));
    fields.push(("Output tokens", format_token_count(snap.output_tokens)));
    fields.push((
        "Redactions",
        if snap.redactions > 0 {
            format!(
                "{} ({} image{}, ~{} freed)",
                snap.redactions,
                snap.redacted_images,
                if snap.redacted_images == 1 { "" } else { "s" },
                meka_base::text::format_size(
                    usize::try_from(snap.redacted_bytes).unwrap_or(usize::MAX)
                )
            )
        } else {
            "0".to_string()
        },
    ));
    fields.push(("Messages", message_count.to_string()));
    // Indented under the heading the caller prints, and aligned by the one field formatter.
    meka_base::text::format_fields(&fields)
        .lines()
        .map(|line| format!("  {line}\n"))
        .collect()
}
/// The columns a usage window's label takes at least, in [`format_account_usage`].
const USAGE_LABEL_WIDTH: usize = 18;
/// Plain-text (no ANSI) rendering of account rate-limit usage, shared by the screen/ACP `/usage`
/// command and the `meka account usage` CLI. Kept ANSI-free so the CLI can pipe it into scripts
/// unchanged; the trailing newline lets callers `print!`/`eprint!` it directly.
pub fn format_account_usage(usage: &meka_runtime::doors::AccountUsage) -> String {
    let mut out = String::from("Account usage\n");
    if usage.windows.is_empty() {
        out.push_str("  (no usage windows reported)\n");
    }
    // A label may be an upstream's own words, a quota group's name, so each is made one line of
    // what a terminal can show, as a listing's cells are.
    let labels: Vec<String> = usage
        .windows
        .iter()
        .map(|window| meka_base::text::sanitize_to_line(&window.label, usize::MAX))
        .collect();
    // Every label is padded to the widest of the listing, so a backend whose labels run long still
    // has its bars in one column.
    let label_width = labels
        .iter()
        .map(|label| meka_base::text::display_width(label))
        .fold(USAGE_LABEL_WIDTH, usize::max);
    for (window, label) in usage.windows.iter().zip(&labels) {
        let percent = window.used_percent.clamp(0.0, 100.0);
        let reset = window
            .resets_at
            .map(format_reset_time)
            .map(|when| format!("  (resets {when})"))
            .unwrap_or_default();
        // Padded by display width, not char count, so a wide label does not push its bar over.
        let label = format!(
            "{}{}",
            label,
            " ".repeat(label_width.saturating_sub(meka_base::text::display_width(label)))
        );
        out.push_str(&format!(
            "  {} {} {:>3}% used{}\n",
            label,
            usage_bar(percent),
            percent.round() as u64,
            reset
        ));
    }
    if let Some(extra) = &usage.extra_usage
        && let Some(line) = format_extra_usage(extra)
    {
        out.push_str(&format!("  Extra usage: {line}\n"));
    }
    if let Some(note) = &usage.note {
        out.push_str(&format!("  {note}\n"));
    }
    out
}
/// One-line summary of extra-usage / credits state, or `None` when there's nothing worth showing
/// (disabled with no balance and nothing spent).
pub(super) fn format_extra_usage(extra: &meka_runtime::doors::ExtraUsage) -> Option<String> {
    let has_data =
        extra.enabled || extra.used.is_some_and(|used| used > 0.0) || extra.balance.is_some();
    if !has_data {
        return None;
    }
    let mut parts = vec![if extra.enabled { "enabled" } else { "disabled" }.to_string()];
    if let Some(utilization) = extra.utilization {
        parts.push(format!("{}% used", utilization.round() as i64));
    }
    if let Some(used) = extra.used {
        parts.push(format!(
            "{} spent",
            format_money(used, extra.currency.as_deref())
        ));
    }
    if let Some(balance) = extra.balance {
        parts.push(format!(
            "{} balance",
            format_money(balance, extra.currency.as_deref())
        ));
    }
    Some(parts.join(" · "))
}
/// Format a monetary amount: `$3.00` for USD/unknown, `3.00 EUR` otherwise.
pub(super) fn format_money(amount: f64, currency: Option<&str>) -> String {
    match currency {
        Some("USD") | None => format!("${amount:.2}"),
        Some(other) => format!("{amount:.2} {other}"),
    }
}
/// A fixed-width `[####------]` gauge for a 0-100 percentage.
pub(super) fn usage_bar(percent: f64) -> String {
    const CELLS: usize = 10;
    let filled = ((percent / 100.0) * CELLS as f64).round() as usize;
    let filled = filled.min(CELLS);
    let mut bar = String::with_capacity(CELLS + 2);
    bar.push('[');
    for cell in 0..CELLS {
        bar.push(if cell < filled { '#' } else { '-' });
    }
    bar.push(']');
    bar
}
/// Format a reset instant (Unix seconds) as "relative, local clock", e.g. "in 4h 12m, 2026-07-02
/// 02:10 +02:00". Falls back to a plain clock when the timestamp is in the past or unparseable.
/// Shared with the ACP `/usage` text builder.
pub(crate) fn format_reset_time(epoch_seconds: i64) -> String {
    let Some(when) = chrono::DateTime::from_timestamp(epoch_seconds, 0) else {
        return "unknown".to_string();
    };
    let clock = meka_base::text::format_timestamp(when, meka_base::text::Precision::Minutes);
    let minutes = when.signed_duration_since(chrono::Utc::now()).num_minutes();
    if minutes <= 0 {
        return format!("now, {clock}");
    }
    let relative = if minutes >= 24 * 60 {
        format!(
            "in {}d {}h",
            minutes / (24 * 60),
            (minutes % (24 * 60)) / 60
        )
    } else if minutes >= 60 {
        format!("in {}h {}m", minutes / 60, minutes % 60)
    } else {
        format!("in {minutes}m")
    };
    format!("{relative}, {clock}")
}
/// A session whose recorded profile is not one the config has, and a profile it could be
/// moved to, for [`render_profile_setup_hint`].
///
/// The caller establishes both facts before building this. The hint is only right when the row's
/// own profile is what could not be resolved: it would otherwise send a user whose profile is
/// merely missing its credential to repin a session that is bound exactly where it belongs. And
/// there has to be somewhere to move it, so a config with no profiles at all gets the generic
/// example instead of a command with nothing to put in it.
pub struct MissingSessionProfile<'a> {
    /// The session `--profile` would repin, which is the only thing that can rewrite the binding.
    pub session_id: uuid::Uuid,
    /// The configured profile to suggest moving to.
    pub move_to: &'a str,
}
/// The one-line hint under the error printed when the agent fails to build.
///
/// One line, because the error above it has already said everything else. When the session's own
/// profile is what could not be resolved, the session id is the single fact that error cannot
/// reach, and `-r <id> --profile <name>` is the only command that rewrites a row's binding, so
/// that is what this adds. No line suggests recreating the missing profile: Meka never saw it, so
/// any account or model it named would be invented.
///
/// Nothing in any other case: the error above names its own remedy, whether a credential to log in
/// or the profiles that are configured, and a second one beside it would be an alternative.
pub fn render_profile_setup_hint(missing: MissingSessionProfile<'_>) {
    write_stderr_line(format!(
        "Move this session onto a configured profile: `meka -r {} --profile {}`",
        missing.session_id, missing.move_to
    ));
}

/// How a reply that did not end as an answer or ask for its calls stopped, in the words the row
/// that closes a turn and the row of a reply inside it both say; `None` for any other.
fn stop_words(stop_reason: meka_base::conversation::StopReason) -> Option<&'static str> {
    use meka_base::conversation::StopReason;
    match stop_reason {
        StopReason::MaxTokens => Some("hit the output limit"),
        StopReason::ContextWindow => Some("hit the context window"),
        StopReason::Refusal => Some("declined by the model"),
        StopReason::ContentFilter => Some("stopped by a content filter"),
        StopReason::Unknown => Some("stopped for an unrecognized reason"),
        StopReason::EndTurn | StopReason::ToolUse => None,
    }
}

/// `words` led by a capital.
fn capitalized(words: &str) -> String {
    let mut characters = words.chars();
    characters
        .next()
        .map(|first| first.to_uppercase().chain(characters).collect())
        .unwrap_or_default()
}

/// The row a reply that made calls says when it stopped for a reason that is not a round's: its
/// calls run, and the turn goes on, so the row that closes the turn does not say it. `None` for a
/// round that stopped to have its calls run, or ended as an answer.
pub fn reply_stop_direction(stop_reason: meka_base::conversation::StopReason) -> Option<String> {
    stop_words(stop_reason).map(|words| format!("Reply {words}"))
}

/// The row that closes a turn: how it ended, then the facts `facts` lists, in their order. `None`
/// when nothing is listed. A fact with nothing to say, a duration with no start or a usage of
/// nothing, is left out rather than stated as zero. A turn whose last reply was cut, refused or
/// stopped for a reason Meka has no class for says so, since its last answer would otherwise read
/// as complete.
pub fn turn_end_summary(
    facts: &[meka_base::config::TurnEndFact],
    status: meka_base::turn::TurnStatus,
    stop_reason: Option<meka_base::conversation::StopReason>,
    ended_at: chrono::DateTime<chrono::Utc>,
    elapsed: Option<std::time::Duration>,
    usage: &meka_base::turn::TurnUsage,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<String> {
    use meka_base::{config::TurnEndFact, turn::TurnStatus};
    if facts.is_empty() {
        return None;
    }
    let mut sentence = match status {
        TurnStatus::Succeeded => match stop_reason.and_then(stop_words) {
            Some(words) => capitalized(words),
            None => "Finished".to_string(),
        },
        TurnStatus::Failed => "Failed".to_string(),
        TurnStatus::Canceled => "Interrupted".to_string(),
    };
    for fact in facts {
        let segment = match fact {
            TurnEndFact::Time => {
                let local = ended_at.with_timezone(&chrono::Local);
                let today = local.date_naive() == now.with_timezone(&chrono::Local).date_naive();
                Some(if today {
                    format!("at {}", local.format("%H:%M"))
                } else {
                    format!(
                        "on {} at {}",
                        local.format("%Y-%m-%d"),
                        local.format("%H:%M")
                    )
                })
            }
            TurnEndFact::Duration => {
                elapsed.map(|elapsed| format!("after {}", meka_base::text::format_elapsed(elapsed)))
            }
            TurnEndFact::Usage => {
                let total_in = usage
                    .input_tokens
                    .saturating_add(usage.cache_creation_input_tokens)
                    .saturating_add(usage.cache_read_input_tokens);
                if total_in == 0 && usage.output_tokens == 0 {
                    None
                } else {
                    let cached = if total_in == 0 {
                        0
                    } else {
                        ((usage.cache_read_input_tokens as f64) / (total_in as f64) * 100.0).round()
                            as u64
                    };
                    Some(format!(
                        "with {} tokens in, {} out, {cached}% cached",
                        format_token_count(total_in),
                        format_token_count(usage.output_tokens)
                    ))
                }
            }
        };
        if let Some(segment) = segment {
            sentence.push(' ');
            sentence.push_str(&segment);
        }
    }
    Some(sentence)
}

/// What the screen and an editor tell the person watching when the items a failed turn opened on
/// wait for their next attempt at `not_before`. The failure itself was shown as the turn ended.
pub fn deferral_notice(
    items: &[meka_base::inbox::InboxItem],
    not_before: chrono::DateTime<chrono::Utc>,
) -> String {
    let at = meka_base::text::format_timestamp(not_before, meka_base::text::Precision::Seconds);
    if let [item] = items {
        return format!("Trying {} again at {at}", one_item(item));
    }
    let fires = items
        .iter()
        .filter(|item| matches!(item.origin, meka_base::inbox::InboxOrigin::Fire(_)))
        .count();
    let counted: Vec<String> = [
        (items.len() - fires, "message", "messages"),
        (fires, "fire", "fires"),
    ]
    .into_iter()
    .filter(|(count, ..)| *count > 0)
    .map(|(count, one, many)| format!("{count} {}", if count == 1 { one } else { many }))
    .collect();
    format!("Trying the {} again at {at}", counted.join(" and "))
}

/// What the screen and an editor tell the person watching when `item` is given up on for
/// `reason`.
pub fn give_up_notice(item: &meka_base::inbox::InboxItem, reason: &str) -> String {
    let given_up = match &item.origin {
        meka_base::inbox::InboxOrigin::Sent { .. } => "a message".to_string(),
        meka_base::inbox::InboxOrigin::Fire(_) => one_item(item),
    };
    format!("Gave up on {given_up}: {reason}")
}

/// One item as a notice names it: the message, or the fire of the schedule it is.
fn one_item(item: &meka_base::inbox::InboxItem) -> String {
    match &item.origin {
        meka_base::inbox::InboxOrigin::Sent { .. } => "the message".to_string(),
        meka_base::inbox::InboxOrigin::Fire(fire) => format!(
            "schedule {}'s fire",
            fire.schedule_id
                .get(..meka_base::text::ID_PREFIX)
                .unwrap_or(&fire.schedule_id)
        ),
    }
}

#[cfg(test)]
mod tests;
