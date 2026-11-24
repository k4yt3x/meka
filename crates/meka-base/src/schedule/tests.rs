use super::{testing::at, *};

#[test]
fn parse_at_accepts_rfc3339() {
    let now = at("2026-08-11T12:00:00Z");
    let timing = Timing::parse_at("2026-08-12T09:30:00Z", now).expect("parses");
    assert!(matches!(timing, Timing::At(instant) if instant == at("2026-08-12T09:30:00Z")));
}

/// A relative `at` must be resolved against `now` at parse time. Storing "20m" verbatim would
/// produce a schedule that re-bases itself on every restart and therefore never fires.
#[test]
fn parse_at_resolves_relative_input_to_an_absolute_instant() {
    let now = at("2026-08-11T12:00:00Z");
    let timing = Timing::parse_at("20m", now).expect("parses");
    assert!(matches!(timing, Timing::At(instant) if instant == at("2026-08-11T12:20:00Z")));
    assert_eq!(timing.spec(), at("2026-08-11T12:20:00Z").to_rfc3339());
}

#[test]
fn parse_at_rejects_nonsense() {
    let now = at("2026-08-11T12:00:00Z");
    assert!(Timing::parse_at("next tuesday", now).is_err());
    assert!(Timing::parse_at("", now).is_err());
    assert!(
        Timing::parse_at("2026-08-12", now).is_err(),
        "a bare date is not RFC 3339 and is not a duration either"
    );
}

/// `m` is minutes and `M` is months, a factor of roughly 43,800 apart. Pinned because a model
/// writing `30M` for "half an hour" would schedule two and a half years out, and nothing else
/// in the system would notice.
#[test]
fn duration_units_distinguish_minutes_from_months() {
    let minutes = Timing::parse_every("30m").expect("parses");
    let months = Timing::parse_every("30M").expect("parses");
    assert!(matches!(minutes, Timing::Every(interval) if interval == Duration::from_secs(1800)));
    assert!(
        matches!(months, Timing::Every(interval) if interval > Duration::from_secs(60 * 60 * 24 * 365))
    );
}

#[test]
fn parse_every_rejects_sub_minimum_intervals() {
    // A zero interval yields a next-fire that is already in the past, so the schedule would
    // fire on every poll tick forever.
    assert!(Timing::parse_every("0s").is_err());
    assert!(Timing::parse_every("1s").is_ok());
}

#[test]
fn parse_every_reads_m_as_minutes() {
    let timing = Timing::parse_every("30m").expect("parses");
    assert!(matches!(timing, Timing::Every(interval) if interval == Duration::from_secs(1800)));
}

#[test]
fn parse_cron_accepts_five_fields() {
    // The reason croner is used over the `cron` crate: `cron` demands a seconds field, so the
    // five-field expressions users and models actually write would fail to parse.
    assert!(Timing::parse_cron("0 9 * * 1-5", None).is_ok());
    assert!(Timing::parse_cron("*/5 * * * *", None).is_ok());
}

/// The five-field rule has to reach the rows already on disk, which is the only population it
/// matters for: with rehydration left on the permissive parser, a six-field row would keep its
/// every-ten-seconds reading forever.
#[test]
fn a_stored_cron_spec_is_read_with_the_same_grammar_it_was_created_under() {
    assert!(
        Timing::parse_cron("*/10 * * * * *", None).is_err(),
        "six fields are refused at creation"
    );
    assert!(
        Timing::from_stored("cron", "*/10 * * * * *", None).is_err(),
        "and refused on the way back out of the database"
    );

    // A legitimate five-field row still round-trips.
    let stored = Timing::from_stored("cron", "0 9 * * 1-5", None).expect("five fields still load");
    assert_eq!(stored.spec(), "0 9 * * 1-5");
}

/// A pattern that names a zone is read there, whatever the machine's zone: 09:00 in Tokyo is
/// midnight UTC.
#[test]
fn a_cron_pattern_is_read_in_the_zone_it_names() {
    let timing = Timing::parse_request(
        None,
        None,
        Some("0 9 * * *"),
        Some("Asia/Tokyo"),
        at("2026-01-01T00:00:00Z"),
    )
    .expect("parses");
    assert_eq!(
        timing.next_after(at("2025-12-31T23:30:00Z")),
        Some(at("2026-01-01T00:00:00Z"))
    );
    assert_eq!(timing.timezone(), Some("Asia/Tokyo"));
    assert_eq!(timing.describe(), "0 9 * * * in Asia/Tokyo");
}

/// The zone's own rules decide the instant, so a schedule at 09:00 in New York fires at 09:00
/// local on both sides of the spring change, which is 14:00 UTC before it and 13:00 after.
#[test]
fn a_named_zone_keeps_its_wall_clock_across_daylight_saving() {
    let timing = Timing::parse_request(
        None,
        None,
        Some("0 9 * * *"),
        Some("America/New_York"),
        at("2026-03-01T00:00:00Z"),
    )
    .expect("parses");
    assert_eq!(
        timing.next_after(at("2026-03-07T12:00:00Z")),
        Some(at("2026-03-07T14:00:00Z"))
    );
    assert_eq!(
        timing.next_after(at("2026-03-07T15:00:00Z")),
        Some(at("2026-03-08T13:00:00Z"))
    );
}

/// `timezone` belongs to a cron pattern alone, an unknown name is refused rather than read as
/// the machine's zone, and a blank one is not given.
#[test]
fn a_zone_is_refused_where_it_would_do_nothing_or_names_nothing() {
    let now = at("2026-01-01T00:00:00Z");
    let refused = Timing::parse_request(Some("20m"), None, None, Some("UTC"), now)
        .expect_err("an `at` reads no zone");
    assert!(
        refused.contains("`timezone`") && refused.contains("`at`"),
        "{refused}"
    );
    assert!(Timing::parse_request(None, Some("1h"), None, Some("UTC"), now).is_err());
    let unknown = Timing::parse_request(None, None, Some("0 9 * * *"), Some("Mars/Olympus"), now)
        .expect_err("not a zone");
    assert!(unknown.contains("'Mars/Olympus'"), "{unknown}");
    let blank = Timing::parse_request(None, None, Some("0 9 * * *"), Some("  "), now)
        .expect("a blank zone is not given");
    assert_eq!(blank.timezone(), None);
}

/// A stored zone reads back as it was written, and a zone stored beside anything but a cron
/// pattern is a damaged row rather than a schedule.
#[test]
fn a_stored_zone_round_trips_and_belongs_to_cron_alone() {
    let stored = Timing::from_stored("cron", "0 9 * * 1-5", Some("Europe/Berlin")).expect("loads");
    assert_eq!(stored.timezone(), Some("Europe/Berlin"));
    assert!(Timing::from_stored("every", "1h", Some("Europe/Berlin")).is_err());
}

/// `5/5` starts at minute 5 and steps from there, where croner's strict default refuses it. A
/// row written under the lenient grammar has to keep loading, and reading the `5` as `*` would
/// move the schedule onto a grid nobody asked for.
#[test]
fn a_step_after_a_bare_number_starts_the_range_there() {
    use chrono::{TimeZone, Timelike};

    let timing = Timing::from_stored("cron", "5/5 * * * *", None).expect("the lenient grammar");
    // Anchored in local time, the clock cron reads, so the host's offset cannot move the
    // minute.
    let anchor = chrono::Local
        .with_ymd_and_hms(2026, 1, 1, 12, 57, 0)
        .single()
        .expect("anchor")
        .with_timezone(&Utc);
    let next = timing
        .next_after(anchor)
        .expect("has a next occurrence")
        .with_timezone(&chrono::Local);
    assert_eq!((next.hour(), next.minute()), (13, 5), "{next}");
}

#[test]
fn parse_cron_rejects_unsatisfiable_pattern() {
    // Well-formed but matches no calendar date; caught at creation rather than leaving a
    // schedule that silently never fires.
    assert!(Timing::parse_cron("0 0 30 2 *", None).is_err());
}

/// A pattern whose next occurrence is years away is satisfiable, and `prepare` retires a
/// schedule whose timing has no next occurrence, so `next_after` must not confuse "far off"
/// with "never". February 29th is the shortest such case at up to four years.
#[test]
fn a_timing_whose_next_occurrence_is_years_away_still_has_one() {
    use chrono::TimeZone;

    let timing = Timing::parse_cron("0 0 29 2 *", None).expect("Feb 29 is a real date");
    let anchor = Utc
        .with_ymd_and_hms(2026, 8, 16, 12, 0, 0)
        .single()
        .expect("anchor");
    let next = timing
        .next_after(anchor)
        .expect("a leap day must not read as an unschedulable pattern");
    assert!(next > anchor + chrono::Duration::days(366), "{next}");
}

#[test]
fn parse_cron_rejects_malformed_pattern() {
    assert!(Timing::parse_cron("not a cron", None).is_err());
    assert!(Timing::parse_cron("99 * * * *", None).is_err());
}

#[test]
fn next_after_at_fires_once_then_never() {
    let instant = at("2026-08-12T09:00:00Z");
    let timing = Timing::At(instant);
    assert_eq!(timing.next_after(at("2026-08-11T12:00:00Z")), Some(instant));
    // Anchored at or past its own instant, a one-shot has no next occurrence.
    assert_eq!(timing.next_after(instant), None);
    assert_eq!(timing.next_after(at("2026-08-13T00:00:00Z")), None);
}

#[test]
fn next_after_every_advances_one_interval_from_the_anchor() {
    let timing = Timing::parse_every("30m").expect("parses");
    assert_eq!(
        timing.next_after(at("2026-08-11T12:00:00Z")),
        Some(at("2026-08-11T12:30:00Z"))
    );
}

/// The anchoring rule, stated as a test: a schedule that last fired ten days ago yields exactly
/// one next fire, not ten. Coalescing missed occurrences is the scheduler's job, but it depends
/// on `next_after` returning a single instant rather than a backlog.
#[test]
fn next_after_every_yields_one_occurrence_from_a_stale_anchor() {
    let timing = Timing::parse_every("1h").expect("parses");
    let stale = at("2026-08-01T12:00:00Z");
    assert_eq!(timing.next_after(stale), Some(at("2026-08-01T13:00:00Z")));
}

#[test]
fn timing_round_trips_through_stored_columns() {
    for original in [
        Timing::parse_at("2026-08-12T09:30:00Z", at("2026-08-11T12:00:00Z")).expect("parses"),
        Timing::parse_every("45m").expect("parses"),
        Timing::parse_cron("0 9 * * 1-5", None).expect("parses"),
    ] {
        let restored =
            Timing::from_stored(original.kind_str(), &original.spec(), original.timezone())
                .expect("stored form parses back");
        assert_eq!(restored.kind_str(), original.kind_str());
        assert_eq!(restored.spec(), original.spec());
    }
}

#[test]
fn from_stored_rejects_unknown_kind() {
    assert!(Timing::from_stored("on-exit", "make build", None).is_err());
}

// --- scheduler ---

/// The `Every` and `Cron` arms must agree on what they count, or the same outage reports a
/// different backlog depending on how the timing happened to be written.
#[test]
fn occurrence_counting_agrees_between_interval_and_cron() {
    let from = at("2026-08-11T12:00:00Z");
    let to = at("2026-08-11T12:05:00Z");
    let every = occurrences_between(&Timing::parse_every("1m").expect("parses"), from, to);
    let cron = occurrences_between(
        &Timing::parse_cron("* * * * *", None).expect("parses"),
        from,
        to,
    );
    assert_eq!(every, 5);
    assert_eq!(every, cron);
}

/// A recurring schedule stays on the grid it was created on, however late a pickup is.
///
/// Passing `now` to `next_after` would add each sweep's pickup latency to the interval and keep
/// it: at `poll_interval = 1s` an `every = "1s"` schedule would run at 2.0s, half the requested
/// rate, because the tick one interval later lands microseconds early and the schedule waits a
/// whole extra poll. This asserts the property directly rather than by timing a live scheduler,
/// which would be flaky.
#[test]
fn a_recurring_timing_advances_from_the_occurrence_it_delivered_not_from_now() {
    let every = Timing::parse_every("5s").expect("parses");
    let delivered = chrono::Utc::now() - chrono::Duration::seconds(12);
    // Pickup is late, and not on a multiple of the interval.
    let now = delivered + chrono::Duration::milliseconds(12_345);

    let next = every
        .next_after_delivering(delivered, now)
        .expect("a recurring timing always has a next occurrence");
    assert!(next > now, "the next occurrence must be in the future");
    let offset = (next - delivered).num_milliseconds();
    assert_eq!(
        offset % 5_000,
        0,
        "the next fire must sit on a whole multiple of the interval from the delivered \
             occurrence, got {offset}ms"
    );
    assert_eq!(
        offset, 15_000,
        "and it must be the *first* such multiple after now"
    );

    // The drifted shape, kept here so the difference is legible: anchoring on `now` yields a
    // time that is not on the grid at all.
    let drifted = every.next_after(now).expect("every always has a next");
    assert_ne!(
        (drifted - delivered).num_milliseconds() % 5_000,
        0,
        "anchoring on `now` should drift off the grid, or this test proves nothing"
    );

    // A long outage skips whole intervals rather than replaying them, and still lands on the
    // grid.
    let after_outage = delivered + chrono::Duration::seconds(3_601);
    let resumed = every
        .next_after_delivering(delivered, after_outage)
        .expect("still recurring");
    assert!(resumed > after_outage);
    assert_eq!((resumed - delivered).num_milliseconds() % 5_000, 0);

    // Cron is absolute wall-clock and must be untouched by any of this.
    let cron = Timing::parse_cron("*/5 * * * *", None).expect("parses");
    assert_eq!(
        cron.next_after_delivering(delivered, now),
        cron.next_after(now),
        "a cron pattern's next occurrence does not depend on which one was just delivered"
    );
}

#[test]
fn is_recurring_separates_one_shots() {
    assert!(!Timing::At(at("2026-08-12T09:00:00Z")).is_recurring());
    assert!(Timing::parse_every("1h").expect("parses").is_recurring());
    assert!(
        Timing::parse_cron("0 9 * * *", None)
            .expect("parses")
            .is_recurring()
    );
}
