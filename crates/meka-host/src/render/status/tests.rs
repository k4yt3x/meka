use super::*;

/// The window is reported from turn zero, before there is any occupancy to divide into it.
///
/// It is not inferred from the model name, so `/status` is the only place a user can check
/// the number their session budgets against, and a wrong one is invisible until compaction
/// misbehaves several turns later. Waiting for the first turn to show it means the setting can
/// only be verified by spending a turn, which is the wrong way round.
#[test]
fn the_context_window_is_reported_before_the_first_turn() {
    use meka_base::config::ThinkingMode;

    let snap = meka_base::stats::SessionStats::default().snapshot();
    let model = ModelStatus {
        session: None,
        model: Some("some-local-model"),
        profile: Some("local"),
        project: None,
        account: Some("acme"),
        backend: Some(meka_base::config::Backend::AnthropicMessages),
        effort: None,
        thinking: ThinkingMode::Adaptive,
    };

    // Nothing sent yet: the window still has to appear, at zero occupancy.
    let fresh = format_session_status(&snap, &model, 0, 0, 262_144, 0);
    assert!(fresh.contains("Context:"), "{fresh}");
    assert!(
        fresh.contains("0 / 262.1k"),
        "the configured window: {fresh}"
    );

    // Once a turn has run, the same line carries the occupancy.
    let used = format_session_status(&snap, &model, 2, 65_536, 262_144, 0);
    assert!(used.contains("25% used"), "{used}");

    // An unknown window (sub-agents, tests) still has nothing to report.
    let unknown = format_session_status(&snap, &model, 0, 0, 0, 0);
    assert!(!unknown.contains("Context:"), "{unknown}");
}

/// The resolved-profile lines come in the order `[profiles.<name>]` declares the same fields,
/// so the block and the config it was resolved from can be read side by side, under the id of
/// the session they are about.
#[test]
fn the_status_block_follows_the_profile_field_order() {
    use meka_base::config::ThinkingMode;

    let snap = meka_base::stats::SessionStats::default().snapshot();
    let session = uuid::Uuid::from_u128(7);
    let body = format_session_status(
        &snap,
        &ModelStatus {
            session: Some(session),
            model: Some("some-model"),
            profile: Some("p"),
            project: None,
            account: Some("a"),
            backend: Some(meka_base::config::Backend::AnthropicMessages),
            effort: Some("high"),
            thinking: ThinkingMode::Adaptive,
        },
        7,
        1_024,
        262_144,
        3,
    );

    let labels: Vec<&str> = body
        .lines()
        .filter_map(|line| line.trim_start().split(':').next())
        .collect();
    assert_eq!(
        labels,
        vec![
            "Session",
            // `account`, `model`, `context_window`, `effort`, `thinking`: the profile's own
            // order, for the fields that come from it.
            "Profile",
            "Account",
            "Model",
            "Context",
            "Effort",
            "Thinking",
            // Then what the session has spent, which no profile field describes.
            "Turns",
            "Compactions",
            "Input tokens",
            "Output tokens",
            "Redactions",
            "Messages",
        ],
        "{body}"
    );
    let value_of = |label: &str| {
        body.lines()
            .find_map(|line| line.trim_start().strip_prefix(label))
            .map(|rest| rest.trim_start_matches(':').trim().to_string())
    };
    assert_eq!(
        value_of("Session"),
        Some(session.to_string()),
        "the id a session is resumed by: {body}"
    );
    assert_eq!(value_of("Profile").as_deref(), Some("p"), "{body}");
    assert_eq!(
        value_of("Account").as_deref(),
        Some("a (anthropic-messages)"),
        "the backend is the account's fact and sits beside it: {body}"
    );
    assert_eq!(
        value_of("Compactions").as_deref(),
        Some("3"),
        "the count is a counter of the session, beside its turns: {body}"
    );
}

/// `/status` reports what the request actually carries, not what Meka happens to hold.
///
/// Both of these lines are conditional for the same reason: `effort` is omitted when the
/// profile sets none, because the provider then picks its own, and `thinking` is omitted on a
/// backend whose requests have no such field. Printing either unconditionally states a setting
/// that is not in force - which is exactly what the status block exists to rule out.
#[test]
fn the_status_block_omits_settings_the_request_does_not_carry() {
    use meka_base::config::ThinkingMode;

    let snap = meka_base::stats::SessionStats::default().snapshot();
    let body = |backend: meka_base::config::Backend, effort: Option<&'static str>| {
        format_session_status(
            &snap,
            &ModelStatus {
                session: None,
                model: Some("some-model"),
                profile: Some("p"),
                project: None,
                account: None,
                backend: Some(backend),
                effort,
                thinking: ThinkingMode::Adaptive,
            },
            0,
            0,
            0,
            0,
        )
    };

    let claude = body(meka_base::config::Backend::AnthropicMessages, Some("xhigh"));
    assert!(claude.contains("Thinking:"), "{claude}");
    assert!(claude.contains("Effort:"), "{claude}");

    // An OpenAI request has no `thinking` field, whatever mode the struct carries.
    let openai = body(
        meka_base::config::Backend::OpenAiChatCompletions,
        Some("high"),
    );
    assert!(!openai.contains("Thinking:"), "{openai}");

    // Unset effort means the provider's own default, so there is no tier to report.
    let unset = body(meka_base::config::Backend::AnthropicMessages, None);
    assert!(!unset.contains("Effort:"), "{unset}");
}

#[test]
fn format_account_usage_is_ansi_free() {
    let usage = meka_provider::AccountUsage {
        windows: vec![meka_provider::UsageWindow {
            id: "session".into(),
            label: "5-hour (session)".into(),
            used_percent: 23.0,
            resets_at: None,
        }],
        extra_usage: None,
        note: None,
        provider_response: serde_json::Value::Null,
    };
    let out = format_account_usage(&usage);
    assert!(
        !out.contains('\u{1b}'),
        "must be ANSI-free for piping: {out:?}"
    );
    // Disabled/empty extra usage adds no line.
    assert!(!out.contains("Extra usage"), "got: {out:?}");
}

#[test]
fn format_account_usage_shows_enabled_extra_usage() {
    let usage = meka_provider::AccountUsage {
        windows: vec![],
        extra_usage: Some(meka_provider::ExtraUsage {
            enabled: true,
            utilization: Some(70.0),
            used: Some(3.5),
            balance: Some(5.0),
            currency: None,
        }),
        note: None,
        provider_response: serde_json::Value::Null,
    };
    let out = format_account_usage(&usage);
    assert!(
        out.contains("Extra usage: enabled · 70% used · $3.50 spent · $5.00 balance"),
        "got: {out:?}"
    );
}

/// A label is an upstream's own words on some backends, and reaches the terminal as one line of
/// what it can show: an escape sequence and a line break in a quota group's name draw nothing and
/// break no row, and the bars stay in their column.
#[test]
fn a_usage_label_is_one_line_of_printable_text() {
    let window = |label: &str| meka_provider::UsageWindow {
        id: label.into(),
        label: label.into(),
        used_percent: 40.0,
        resets_at: None,
    };
    let usage = meka_provider::AccountUsage {
        windows: vec![
            window("Gemini\x1b[2J Models\nweekly\r: 5h"),
            window("Claude and GPT models: weekly"),
        ],
        extra_usage: None,
        note: None,
        provider_response: serde_json::Value::Null,
    };
    let out = format_account_usage(&usage);
    assert!(
        !out.chars().any(|c| c == '\x1b' || c == '\r'),
        "got: {out:?}"
    );
    let rows: Vec<&str> = out.lines().collect();
    assert_eq!(rows.len(), 3, "got: {out:?}");
    assert!(
        rows[1].starts_with("  Gemini Models weekly : 5h"),
        "got: {out:?}"
    );
    let bar_columns: Vec<usize> = rows[1..]
        .iter()
        .filter_map(|line| line.split_once('['))
        .map(|(before, _)| meka_base::text::display_width(before))
        .collect();
    assert_eq!(bar_columns.len(), 2, "got: {out:?}");
    assert_eq!(bar_columns[0], bar_columns[1], "got: {out:?}");
}

/// A listing's bars start in one column however long its labels run, the widest being one of
/// two-column characters, which takes more columns than it has characters.
#[test]
fn usage_bars_stay_in_one_column_when_a_label_runs_long() {
    let window = |label: &str| meka_provider::UsageWindow {
        id: label.into(),
        label: label.into(),
        used_percent: 40.0,
        resets_at: None,
    };
    let usage = meka_provider::AccountUsage {
        windows: vec![
            window("Gemini Models: 5h"),
            window("Claude and GPT models: weekly"),
            window("双子座和其他所有的模型: 每周的用量上限"),
        ],
        extra_usage: None,
        note: None,
        provider_response: serde_json::Value::Null,
    };
    let out = format_account_usage(&usage);
    let bar_columns: Vec<usize> = out
        .lines()
        .filter_map(|line| line.split_once('['))
        .map(|(before, _)| meka_base::text::display_width(before))
        .collect();
    assert_eq!(bar_columns.len(), 3, "got: {out:?}");
    assert!(
        bar_columns.iter().all(|column| *column == bar_columns[0]),
        "got: {out:?}"
    );
}

/// A turn whose last reply was cut, declined or stopped for a reason Meka has no class for says
/// so where the row would otherwise call it finished, since its last answer reads as complete.
#[test]
fn a_turn_cut_at_the_output_limit_says_so() {
    let usage = meka_base::turn::TurnUsage::default();
    let now = chrono::Utc::now();
    let row = |stop_reason| {
        turn_end_summary(
            &meka_base::config::TurnEndFact::DEFAULT_SUMMARY,
            meka_base::turn::TurnStatus::Succeeded,
            stop_reason,
            now,
            None,
            &usage,
            now,
        )
        .expect("a row")
    };
    use meka_base::conversation::StopReason;
    assert!(row(Some(StopReason::MaxTokens)).starts_with("Hit the output limit"));
    assert!(row(Some(StopReason::ContextWindow)).starts_with("Hit the context window"));
    assert!(row(Some(StopReason::Refusal)).starts_with("Declined by the model"));
    assert!(row(Some(StopReason::ContentFilter)).starts_with("Stopped by a content filter"));
    assert!(row(Some(StopReason::Unknown)).starts_with("Stopped for an unrecognized reason"));
    assert!(row(Some(StopReason::EndTurn)).starts_with("Finished"));
}

/// The row that closes a turn reads as one sentence: how it ended, then the facts listed in
/// their order, each left out when it has nothing to say.
#[test]
fn the_turn_end_summary_is_one_sentence_in_the_listed_order() {
    use chrono::TimeZone;
    use meka_base::{config::TurnEndFact, turn::TurnStatus};
    let ended = chrono::Local
        .with_ymd_and_hms(2026, 10, 12, 19, 28, 5)
        .single()
        .expect("a local time")
        .with_timezone(&chrono::Utc);
    let same_day = ended + chrono::Duration::hours(2);
    let elapsed = Some(std::time::Duration::from_secs(19 * 60 + 19));
    let usage = meka_base::turn::TurnUsage {
        input_tokens: 1000,
        output_tokens: 1200,
        cache_creation_input_tokens: 0,
        cache_read_input_tokens: 11_300,
    };
    let summary = |facts: &[TurnEndFact], status, elapsed, usage, now| {
        turn_end_summary(facts, status, None, ended, elapsed, usage, now)
    };
    assert_eq!(
        summary(
            &TurnEndFact::DEFAULT_SUMMARY,
            TurnStatus::Succeeded,
            elapsed,
            &usage,
            same_day
        )
        .as_deref(),
        Some("Finished at 19:28 after 19m 19s")
    );
    assert_eq!(
        summary(
            &TurnEndFact::ALL,
            TurnStatus::Canceled,
            elapsed,
            &usage,
            same_day
        )
        .as_deref(),
        Some("Interrupted at 19:28 after 19m 19s with 12.3k tokens in, 1.2k out, 92% cached")
    );
    assert_eq!(
        summary(
            &[TurnEndFact::Duration, TurnEndFact::Time],
            TurnStatus::Failed,
            elapsed,
            &usage,
            same_day
        )
        .as_deref(),
        Some("Failed after 19m 19s at 19:28"),
        "the facts come in the order listed"
    );
    assert_eq!(
        summary(
            &TurnEndFact::DEFAULT_SUMMARY,
            TurnStatus::Succeeded,
            elapsed,
            &usage,
            ended + chrono::Duration::days(3)
        )
        .as_deref(),
        Some("Finished on 2026-10-12 at 19:28 after 19m 19s"),
        "a turn from another day says which"
    );
    let nothing = meka_base::turn::TurnUsage::default();
    assert_eq!(
        summary(
            &TurnEndFact::ALL,
            TurnStatus::Succeeded,
            None,
            &nothing,
            same_day
        )
        .as_deref(),
        Some("Finished at 19:28"),
        "a duration with no start and a usage of nothing are left out"
    );
    assert_eq!(
        summary(&[], TurnStatus::Succeeded, elapsed, &usage, same_day),
        None,
        "nothing listed is no row"
    );
}

/// The notices name a fire as its schedule's, never as a message, and count each kind when a
/// turn opened on several.
#[test]
fn a_notice_names_a_fire_by_its_schedule_and_counts_each_kind() {
    let item = |origin| meka_base::inbox::InboxItem {
        id: uuid::Uuid::new_v4(),
        session_id: uuid::Uuid::nil(),
        class: meka_base::conversation::InboxClass::Steer,
        origin,
        body: "check the deploy".to_string(),
        created_at: chrono::Utc::now(),
        attempts: 0,
        not_before: None,
        last_error: None,
        appended_at: None,
        delivered_at: None,
        withdrawn_at: None,
        failure: None,
    };
    let message = || item(meka_base::inbox::InboxOrigin::Sent { source: None });
    let fire = || {
        item(meka_base::inbox::InboxOrigin::Fire(
            meka_base::inbox::Fire {
                schedule_id: "1a2b3c4d-0000-4000-8000-000000000000".to_string(),
                gate_output: None,
                occurrences: 1,
                due_at: chrono::Utc::now(),
                fired_at: chrono::Utc::now(),
            },
        ))
    };
    let at = chrono::Utc::now();
    let when = meka_base::text::format_timestamp(at, meka_base::text::Precision::Seconds);
    assert_eq!(
        deferral_notice(&[message()], at),
        format!("Trying the message again at {when}")
    );
    assert_eq!(
        deferral_notice(&[fire()], at),
        format!("Trying schedule 1a2b3c4d's fire again at {when}")
    );
    assert_eq!(
        deferral_notice(&[message(), message(), fire()], at),
        format!("Trying the 2 messages and 1 fire again at {when}")
    );
    assert_eq!(
        deferral_notice(&[fire(), fire()], at),
        format!("Trying the 2 fires again at {when}")
    );
    assert_eq!(
        give_up_notice(&message(), "down"),
        "Gave up on a message: down"
    );
    assert_eq!(
        give_up_notice(&fire(), "down"),
        "Gave up on schedule 1a2b3c4d's fire: down"
    );
}
