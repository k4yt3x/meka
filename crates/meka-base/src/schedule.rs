//! Schedules: the agent arranging to be prompted again later.
//!
//! Every other turn Meka runs originates outside the agent: a human typing, an editor sending
//! `session/prompt`, a client calling `POST /v1/sessions/{id}/turns`. This module supplies the one
//! trigger nothing else can, a timer: the agent's ability to say "wake me at 09:00" and have that
//! survive the process it was said in.
//!
//! A schedule pairs a [`Timing`] with the prompt to deliver, and optionally a *gate*: a cheap shell
//! command run first, whose result decides whether the expensive model turn happens at all. Without
//! one, "watch X every 30s" costs a model turn every 30 seconds; with one it costs a process spawn,
//! and a turn only when something actually changed.
//!
//! Schedules live in the session database rather than `config.toml` because they are runtime data
//! the agent creates, not settings a human writes, and they are keyed to a session so a schedule
//! dies with the conversation that asked for it.

use std::time::Duration;

use chrono::{DateTime, Utc};
use croner::Cron;
// Reached through `humantime_serde`'s re-export rather than a direct dependency, which is also
// how `crate::config` gets at it. One duration syntax, one copy of the parser.
use humantime_serde::re::humantime;

mod gate;
mod memory;

pub use self::{gate::*, memory::*};

/// Smallest interval a recurring schedule may use. Not a policy limit: a zero or sub-second
/// interval makes `next_after` return an instant that is already in the past by the time it is
/// stored, so the schedule fires every poll tick forever.
const MIN_EVERY: Duration = Duration::from_secs(1);

/// Upper bound on the missed-occurrence count reported to the model. Counting is a courtesy ("you
/// missed 12 checks"), and walking a per-minute cron across a month-long outage to get an exact
/// figure is not worth the tick it would spend.
pub(crate) const MAX_COALESCED_REPORTED: u32 = 1000;

/// How many unclosed claims a schedule may accumulate before it stops being retried.
///
/// A lease is taken again on expiry, so an occurrence that reliably takes its host down before its
/// fire is written is otherwise claimed again forever. Counting the claims that were never closed
/// identifies exactly that schedule, and this is where it is parked: still listed, still
/// cancelable, reported as held on every surface, and unable to take the daemon down with it.
/// Three, because two is within the range of ordinary bad luck (a deploy during a gate, then a
/// machine restart) and a fourth attempt on something that has failed three times is not going to
/// be the one that works.
///
/// It also bounds the one shape the "advance on a failed probe" rule cannot reach: a schedule with
/// no next occurrence, which in practice means a one-shot. There the lease is held rather than
/// released, so the retry waits out `claim_lease` instead of coming round on the next tick, and
/// this is what stops that from going on until the grace period closes. Three attempts an hour
/// apart is a budget a transient outage survives and a broken gate does not; three ten-second ones,
/// which is what releasing the lease would have given, is neither.
pub const MAX_CLAIM_ATTEMPTS: u32 = 3;

/// When a schedule fires.
///
/// `Cron` is boxed because [`croner::Cron`] carries a parsed component table an order of magnitude
/// larger than the other two variants, and a `Timing` is cloned per poll tick.
#[derive(Debug, Clone)]
pub enum Timing {
    /// Fire once at an instant, then delete. Always absolute: see [`Timing::parse_at`] for why a
    /// relative input is resolved at creation rather than stored as written.
    At(DateTime<Utc>),
    /// Fire repeatedly, this far apart.
    Every(Duration),
    /// Fire on a 5-field cron pattern, read in the zone the schedule names, else the machine's.
    Cron(Box<Cron>, Option<CronZone>),
}

/// A named IANA zone a cron pattern's fields are read in.
#[derive(Debug, Clone)]
pub struct CronZone {
    name: String,
    zone: jiff::tz::TimeZone,
}

impl CronZone {
    /// The zone `name` names, from the system's zone database where it has one. A machine with
    /// no database is said to have none, rather than every name being called wrong.
    pub(crate) fn resolve(name: &str) -> Result<Self, String> {
        let name = name.trim();
        jiff::tz::TimeZone::get(name)
            .map(|zone| Self {
                name: name.to_string(),
                zone,
            })
            .map_err(|_| {
                if jiff::tz::db().is_definitively_empty() {
                    format!("'{name}' cannot be looked up: this machine has no time zone database")
                } else {
                    format!("'{name}' is not an IANA time zone name")
                }
            })
    }
}

/// The machine's zone by its IANA name, for a surface that tells the model or a person what a
/// cron schedule without a zone is read in; `None` where the system does not name it.
pub fn machine_zone_name() -> Option<String> {
    jiff::tz::TimeZone::system().iana_name().map(str::to_string)
}

impl Timing {
    /// Parse a one-shot time: either an RFC 3339 timestamp or a humantime duration relative to
    /// `now` (`"20m"`, `"2h"`, `"1h 30m"`).
    ///
    /// A relative input is resolved to an absolute instant here and stored that way. Keeping it
    /// relative would be a schedule that never fires: every process restart would re-parse `"20m"`
    /// and push the target twenty minutes further into the future.
    pub(crate) fn parse_at(input: &str, now: DateTime<Utc>) -> Result<Self, String> {
        let input = input.trim();
        if let Ok(absolute) = DateTime::parse_from_rfc3339(input) {
            return Ok(Self::At(absolute.with_timezone(&Utc)));
        }
        let offset = parse_duration(input).map_err(|error| {
            format!("'{input}' is neither an RFC 3339 timestamp nor a duration: {error}")
        })?;
        let offset = chrono::Duration::from_std(offset)
            .map_err(|_| format!("'{input}' is too far in the future to schedule"))?;
        now.checked_add_signed(offset)
            .map(Self::At)
            .ok_or_else(|| format!("'{input}' is too far in the future to schedule"))
    }

    /// Parse a recurring interval (`"30m"`, `"1h"`).
    ///
    /// Note that an interval shorter than the scheduler's poll tick fires once per tick, not once
    /// per interval; the tick is the real resolution floor.
    pub fn parse_every(input: &str) -> Result<Self, String> {
        let input = input.trim();
        let interval = parse_duration(input)
            .map_err(|error| format!("'{input}' is not a valid duration: {error}"))?;
        if interval < MIN_EVERY {
            return Err(format!(
                "interval '{}' is below the {}s minimum",
                input,
                MIN_EVERY.as_secs()
            ));
        }
        Ok(Self::Every(interval))
    }

    /// Parse a 5-field cron pattern, read in `zone`, else the machine's zone.
    ///
    /// Rejects a well-formed but unsatisfiable pattern like `0 0 30 2 *` (February 30th) at
    /// creation, which is the only way to catch it instead of leaving a schedule that silently
    /// never fires. croner reports its own search-limit error for those, so this only has to ask it
    /// for one occurrence.
    pub(crate) fn parse_cron(input: &str, zone: Option<CronZone>) -> Result<Self, String> {
        let input = input.trim();
        // Five fields, explicitly. `Cron::from_str` defaults to `Seconds::Optional`, so a six-field
        // pattern would parse with the first field as seconds, and `*/10 * * * * *`, written by a
        // model meaning "every 10 minutes" in the Quartz shape, would become every 10 seconds. The
        // `MIN_EVERY` floor that stops `every` firing on each poll tick does not apply to `cron`,
        // and the confirmation echoes the pattern back verbatim.
        // A step after a bare number, `5/5` for `5-59/5`, stays accepted against croner's strict
        // default: a stored spec must read back under the grammar that accepted it, and a
        // migration could not rewrite one without parsing cron, which is code it may not call.
        let cron = croner::parser::CronParser::builder()
            .seconds(croner::parser::Seconds::Disallowed)
            .sloppy_ranges(true)
            .build()
            .parse(input)
            .map_err(|error| format!("'{input}' is not a valid cron expression: {error}"))?;
        let timing = Self::Cron(Box::new(cron), zone);
        if timing.next_after(Utc::now()).is_none() {
            return Err(format!(
                "cron expression '{input}' matches no calendar date"
            ));
        }
        Ok(timing)
    }

    /// The timing a request names: exactly one of `at`, `every` and `cron`, with `timezone`
    /// beside a cron pattern alone, since nothing else reads it. The one reading for every door
    /// that creates a schedule. Ambiguity is refused rather than resolved by precedence: honoring
    /// one and dropping the other would make a schedule fire on a timing nobody asked for.
    pub fn parse_request(
        at: Option<&str>,
        every: Option<&str>,
        cron: Option<&str>,
        timezone: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<Self, String> {
        let given: Vec<(&str, &str)> = [("at", at), ("every", every), ("cron", cron)]
            .into_iter()
            .filter_map(|(key, value)| {
                value
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(|value| (key, value))
            })
            .collect();
        let timezone = timezone.map(str::trim).filter(|zone| !zone.is_empty());
        match (given.as_slice(), timezone) {
            ([("cron", value)], zone) => {
                Self::parse_cron(value, zone.map(CronZone::resolve).transpose()?)
            }
            ([(key, _)], Some(_)) => Err(format!(
                "`timezone` applies to a `cron` pattern alone; `{key}` does not read one"
            )),
            ([("at", value)], None) => Self::parse_at(value, now),
            ([(_, value)], None) => Self::parse_every(value),
            ([], _) => {
                Err("give one of `at` (once), `every` (interval), or `cron` (expression)".into())
            }
            (several, _) => Err(format!(
                "give exactly one of `at`, `every` and `cron`, got {}",
                several
                    .iter()
                    .map(|(key, _)| format!("`{key}`"))
                    .collect::<Vec<_>>()
                    .join(" and ")
            )),
        }
    }

    /// Rebuild a timing from its persisted columns. The inverse of [`Timing::kind_str`],
    /// [`Timing::spec`] and [`Timing::timezone`].
    pub fn from_stored(kind: &str, spec: &str, timezone: Option<&str>) -> Result<Self, String> {
        if timezone.is_some() && kind != "cron" {
            return Err(format!("a stored '{kind}' timing names a zone"));
        }
        match kind {
            "at" => DateTime::parse_from_rfc3339(spec)
                .map(|absolute| Self::At(absolute.with_timezone(&Utc)))
                .map_err(|error| format!("stored 'at' spec '{spec}' is not RFC 3339: {error}")),
            "every" => Self::parse_every(spec),
            // Rehydrates through `parse_cron`, not `Cron::from_str`, so a stored spec is read back
            // under the same five-field grammar that accepted it. The permissive parser would read
            // a six-field pattern's first field as seconds, giving a stored schedule a different
            // meaning on reload than it had at creation. A spec that does not parse under those
            // rules is surfaced as an error rather than silently reinterpreted.
            "cron" => timezone
                .map(CronZone::resolve)
                .transpose()
                .and_then(|zone| Self::parse_cron(spec, zone))
                .map_err(|error| format!("stored cron spec '{spec}' is invalid: {error}")),
            other => Err(crate::text::unknown_name("timing kind", other, [
                "at", "every", "cron",
            ])),
        }
    }

    /// Discriminant as persisted in `schedules.kind`.
    pub fn kind_str(&self) -> &'static str {
        match self {
            Self::At(_) => "at",
            Self::Every(_) => "every",
            Self::Cron(..) => "cron",
        }
    }

    /// The zone a cron timing names, as persisted in `schedules.timezone`; `None` for one
    /// read in the machine's zone and for every other kind.
    pub fn timezone(&self) -> Option<&str> {
        match self {
            Self::Cron(_, Some(zone)) => Some(&zone.name),
            _ => None,
        }
    }

    /// Round-trippable form as persisted in `schedules.spec`.
    pub fn spec(&self) -> String {
        match self {
            Self::At(instant) => instant.to_rfc3339(),
            Self::Every(interval) => humantime::format_duration(*interval).to_string(),
            Self::Cron(cron, _) => cron.pattern.to_string(),
        }
    }

    /// Whether firing on this timing leaves a schedule to reschedule. One-shots are deleted on
    /// fire.
    pub fn is_recurring(&self) -> bool {
        !matches!(self, Self::At(_))
    }

    /// The occurrence to schedule after delivering the one at `delivered`, given the clock is now
    /// `now`.
    ///
    /// This is what a firing schedule needs, and it is **not** `next_after(now)`. For `Every`,
    /// anchoring on the current time adds the pickup latency to every interval, permanently: the
    /// scheduler polls, notices a schedule is due some milliseconds late, and schedules the next
    /// one a full interval from that moment rather than from the occurrence it just spent. At
    /// `poll_interval = 1s` an `every = "1s"` schedule would run at 2.0s, half the requested rate,
    /// because the tick one interval later lands microseconds early and the schedule loses a whole
    /// poll.
    ///
    /// Advancing by whole intervals from `delivered` preserves the phase, so a schedule fires on
    /// the grid it was created on however late any single pickup is. A backlog is skipped in one
    /// multiplication rather than a loop, which matters after an outage: `occurrences_between`
    /// separately reports how many were coalesced.
    ///
    /// `Cron` is unaffected: its occurrences are absolute wall-clock instants, so the next one
    /// after `now` is the next one, and `At` has no successor at all.
    pub fn next_after_delivering(
        &self,
        delivered: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Option<DateTime<Utc>> {
        match self {
            Self::At(_) => None,
            Self::Every(interval) => {
                let step = chrono::Duration::from_std(*interval).ok()?;
                // Milliseconds, not seconds. `num_seconds` truncates, and `parse_every` accepts
                // anything from 1s up while humantime parses `"1500ms"` and `"1s 500ms"`, which
                // round-trip through `spec()`. With the interval truncated to 1s, a `1500ms`
                // schedule would advance by whole seconds and walk off its own grid a little
                // further on every fire, which is exactly the property this function exists to
                // hold.
                let step_millis = step.num_milliseconds();
                // A zero or negative interval has no grid to stay on; fall back rather than divide
                // by zero.
                if step_millis <= 0 {
                    return self.next_after(now);
                }
                let mut next = delivered.checked_add_signed(step)?;
                if next <= now {
                    let behind = (now - next).num_milliseconds();
                    let skips = behind / step_millis + 1;
                    next = next.checked_add_signed(chrono::Duration::milliseconds(
                        skips.checked_mul(step_millis)?,
                    ))?;
                }
                Some(next)
            }
            Self::Cron(..) => self.next_after(now),
        }
    }

    /// The first occurrence strictly after `anchor`, or `None` when there is no next occurrence
    /// (a one-shot whose instant has passed, or a cron pattern matching no upcoming date).
    ///
    /// Callers must pass the schedule's own anchor (`last_fired_at` if it has ever fired, otherwise
    /// `created_at`) and never `Utc::now()`. Anchoring on the current time makes a pinned pattern
    /// such as `30 14 27 2 *` skip to next year whenever the process happens to restart after its
    /// window; anchoring permanently on `created_at` makes a long-lived schedule replay every
    /// occurrence since it was created.
    pub fn next_after(&self, anchor: DateTime<Utc>) -> Option<DateTime<Utc>> {
        match self {
            Self::At(instant) => (*instant > anchor).then_some(*instant),
            Self::Every(interval) => {
                let interval = chrono::Duration::from_std(*interval).ok()?;
                anchor.checked_add_signed(interval)
            }
            Self::Cron(cron, zone) => {
                // Cron patterns are wall-clock expressions: "0 9 * * *" means 09:00 in the
                // schedule's zone, so the search runs there and the result converts back to the UTC
                // Meka stores. A schedule naming no zone is read in the machine's, looked up now,
                // so a machine that changes zone takes its schedules with it.
                let zone = zone
                    .as_ref()
                    .map_or_else(jiff::tz::TimeZone::system, |zone| zone.zone.clone());
                let anchor = jiff::Timestamp::new(
                    anchor.timestamp(),
                    i32::try_from(anchor.timestamp_subsec_nanos()).ok()?,
                )
                .ok()?
                .to_zoned(zone);
                // croner bounds its own forward search and reports a search-limit error for a
                // pattern that matches no calendar date, so its verdict is the whole answer. An
                // extra horizon here would be indistinguishable from that verdict at the call site,
                // and `prepare` retires a schedule whose timing has no next occurrence: a 366-day
                // one would delete `0 0 29 2 *` the first time it fired, because the next February
                // 29th is up to four years out.
                let next = cron.find_next_occurrence(&anchor, false).ok()?;
                let next = next.timestamp();
                DateTime::from_timestamp(
                    next.as_second(),
                    u32::try_from(next.subsec_nanosecond()).ok()?,
                )
            }
        }
    }

    /// One-line human description, for the confirmation a tool hands back and for `schedule list`.
    /// A scheduling mistake is otherwise invisible until it fires, which may be days later.
    pub fn describe(&self) -> String {
        match self {
            Self::At(instant) => format!(
                "once at {}",
                crate::text::format_timestamp(*instant, crate::text::Precision::Minutes)
            ),
            Self::Every(interval) => {
                format!("every {}", humantime::format_duration(*interval))
            }
            Self::Cron(cron, None) => cron.pattern.to_string(),
            Self::Cron(cron, Some(zone)) => format!("{} in {}", cron.pattern, zone.name),
        }
    }
}

/// A persisted schedule.
#[derive(Debug, Clone)]
pub struct Schedule {
    pub id: String,
    pub session_id: uuid::Uuid,
    pub timing: Timing,
    pub prompt: String,
    pub gate: Option<Gate>,
    pub created_at: DateTime<Utc>,
    pub last_fired_at: Option<DateTime<Utc>>,
    pub next_fire_at: DateTime<Utc>,
    /// Claims that were never closed.
    ///
    /// A claim raises it, and closing one clears it: the fire queued, or the occurrence spent
    /// without one. Two endings close nothing: a host that stops, or a store that refuses the
    /// write, between the claim and the fire's write, and a schedule with no next occurrence whose
    /// gate probe could not be evaluated, which keeps its lease so the retry waits out
    /// `claim_lease` rather than coming round on the next tick. Both leave an occurrence that
    /// nothing has spent, so something has to bound how often it is retried;
    /// [`MAX_CLAIM_ATTEMPTS`] is where a schedule that keeps doing it stops being retried.
    pub attempts: u32,
}

impl Schedule {
    /// The instant [`Timing::next_after`] must be measured from for this schedule.
    ///
    /// Exists so no call site has to remember the rule, because both ways of getting it wrong are
    /// silent: anchoring on `now` skips a pinned pattern to next year after an ill-timed restart,
    /// and anchoring permanently on `created_at` replays every occurrence since creation.
    #[cfg(any(test, feature = "testing"))]
    pub fn anchor(&self) -> DateTime<Utc> {
        self.last_fired_at.unwrap_or(self.created_at)
    }

    /// Short id for display, matching the width `schedule_cancel` accepts.
    pub fn short_id(&self) -> &str {
        self.id.get(..crate::text::ID_PREFIX).unwrap_or(&self.id)
    }
}

/// How many occurrences of `timing` fall between `from` and `to`, capped at
/// [`MAX_COALESCED_REPORTED`].
pub fn occurrences_between(timing: &Timing, from: DateTime<Utc>, to: DateTime<Utc>) -> u32 {
    match timing {
        // A one-shot has exactly the one occurrence, which is the fire being delivered.
        Timing::At(_) => 0,
        Timing::Every(interval) => {
            // Milliseconds, matching `next_after_delivering`: `as_secs` would truncate, so a
            // `1500ms` schedule would count its coalesced occurrences against a 1s grid it does not
            // run on.
            let interval = interval.as_millis();
            if interval == 0 {
                return 0;
            }
            let elapsed = (to - from).num_milliseconds().max(0) as u128;
            u32::try_from(elapsed / interval)
                .unwrap_or(MAX_COALESCED_REPORTED)
                .min(MAX_COALESCED_REPORTED)
        }
        Timing::Cron(..) => {
            // Counts occurrences in `(from, to]`, i.e. everything after the one being delivered,
            // matching the `Every` arm above, which divides the same open interval.
            let mut cursor = from;
            let mut count = 0;
            while count < MAX_COALESCED_REPORTED {
                match timing.next_after(cursor) {
                    Some(next) if next <= to => {
                        cursor = next;
                        count += 1;
                    }
                    _ => break,
                }
            }
            count
        }
    }
}

/// Human-readable lateness, for a fire's header and its stage direction.
pub fn format_late(late_by: chrono::Duration) -> String {
    late_by
        .to_std()
        .map(|std| humantime::format_duration(Duration::from_secs(std.as_secs())).to_string())
        .unwrap_or_else(|_| "an unknown interval".to_string())
}

/// Parse a humantime duration, via the same re-export `crate::config` uses so `every = "30m"` in a
/// tool call and `idle_timeout = "30m"` in `config.toml` mean the same thing.
///
/// Worth spelling out in any tool description built on this: humantime reads `m` as minutes and
/// `M` as months, so `1m` and `1M` differ by a factor of 43,800. Decimals and compound forms both
/// work (`1.5h` and `1h 30m` are the same duration).
fn parse_duration(input: &str) -> Result<Duration, humantime::DurationError> {
    humantime::parse_duration(input)
}

/// Helpers the schedule's tests share with the scheduler's.
#[cfg(any(test, feature = "testing"))]
pub mod testing {
    use super::*;

    #[allow(
        clippy::expect_used,
        reason = "a test fixture panics on failure by design"
    )]
    pub fn at(text: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(text)
            .expect("test timestamp parses")
            .with_timezone(&Utc)
    }

    pub fn gate(command: &str, predicate: GatePredicate, last_output: Option<&str>) -> Gate {
        Gate {
            probe: GateProbe::Shell {
                command: command.to_string(),
            },
            predicate,
            last_output: last_output.map(str::to_string),
            // The level every gate is created at. Tests that exercise a gate *running* need it; the
            // one that exercises a withdrawn authority overrides it explicitly.
            permission: crate::permission::Permission::Unrestricted,
        }
    }

    pub fn probed(
        text: &str,
        structured: Option<serde_json::Value>,
        succeeded: bool,
    ) -> ProbeOutcome {
        ProbeOutcome {
            text: text.to_string(),
            structured,
            succeeded,
        }
    }

    /// A dispatcher that knows nothing yet because its server is mid-handshake.
    #[derive(Debug)]
    pub struct StillConnecting;

    #[async_trait::async_trait]
    impl GateTools for StillConnecting {
        fn resolve(&self, _name: &str) -> Option<crate::permission::Permission> {
            None
        }

        fn is_still_connecting(&self, _name: &str) -> bool {
            true
        }

        async fn call(
            &self,
            _name: &str,
            _arguments: &serde_json::Value,
            _timeout: Duration,
            _cwd: Option<&std::path::Path>,
            _session_id: Option<uuid::Uuid>,
        ) -> std::result::Result<ProbeOutcome, String> {
            Err("not connected".to_string())
        }
    }

    /// A dispatcher whose answers are fixed by the test, so the authority rule can be exercised
    /// without an MCP server.
    #[derive(Debug)]
    pub struct FixedTools(pub Option<crate::permission::Permission>);

    #[async_trait::async_trait]
    impl GateTools for FixedTools {
        fn resolve(&self, _name: &str) -> Option<crate::permission::Permission> {
            self.0
        }

        async fn call(
            &self,
            _name: &str,
            _arguments: &serde_json::Value,
            _timeout: Duration,
            _cwd: Option<&std::path::Path>,
            _session_id: Option<uuid::Uuid>,
        ) -> std::result::Result<ProbeOutcome, String> {
            Ok(probed("{}", None, true))
        }
    }

    pub fn tool_probe() -> GateProbe {
        GateProbe::Tool {
            name: "mcp__bridge__unseen".to_string(),
            arguments: serde_json::json!({}),
        }
    }
}

#[cfg(test)]
mod tests;
