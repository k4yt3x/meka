use tokio_util::sync::CancellationToken;

use super::*;

fn gauge(used: u64, overhead: u64, window: u64, auto_compact: bool) -> ContextGauge {
    ContextGauge {
        used: Arc::new(AtomicU64::new(used)),
        overhead: Arc::new(AtomicU64::new(overhead)),
        window: Arc::new(AtomicU64::new(window)),
        reserved: Arc::new(AtomicU64::new(0)),
        ceiling_percent: 80,
        auto_compact,
    }
}

async fn check(gauge: ContextGauge) -> String {
    let tool = ContextCheckTool {
        gauge,
        store: Store::for_test().await,
        site: crate::session::ToolSite::for_test()
            .with_session_id(crate::session::SharedSessionId::default()),
    };
    let output = tool
        .execute(
            serde_json::json!({}),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("context_check");
    output.text_content()
}

#[tokio::test]
async fn reports_headroom_to_the_ceiling() {
    let report = check(gauge(40_000, 5_000, 200_000, true)).await;
    assert!(report.contains("40000 of 200000 tokens (20%)"), "{report}");
    // 80% of 200k is 160k, so 120k of headroom is left.
    assert!(report.contains("Headroom: 120000 tokens"), "{report}");
    assert!(report.contains("Auto-compaction fires there"), "{report}");
    assert!(
        report.contains("about 5000 tokens of system prompt"),
        "{report}"
    );
    assert!(
        report.contains("Conversation: about 35000 tokens"),
        "{report}"
    );
}

/// The switch changes what happens past the line, not where the line is: a read is still cut
/// there, so the headroom reported is the same.
#[tokio::test]
async fn reports_headroom_to_the_ceiling_when_auto_compaction_is_off() {
    let report = check(gauge(40_000, 0, 200_000, false)).await;
    assert!(report.contains("Headroom: 120000 tokens"), "{report}");
    assert!(report.contains("Auto-compaction is off"), "{report}");
}

/// An unknown window must not divide by zero, and must not invent a percentage either.
#[tokio::test]
async fn suppresses_occupancy_when_the_window_is_unknown() {
    let report = check(gauge(40_000, 0, 0, true)).await;
    assert!(report.contains("unknown for this model"), "{report}");
    assert!(!report.contains('%'), "{report}");
}

/// The room a read may take is what is left under the ceiling after what this round has
/// already reserved, and the grant is charged before it is returned, so two reads issued
/// together split the headroom instead of each taking all of it.
#[test]
fn a_reservation_takes_from_the_headroom_and_never_less_than_the_inline_bound() {
    let gauge = gauge(100_000, 0, 200_000, true);
    assert_eq!(gauge.headroom(), Some(60_000));

    // Digits bound at one token each, so the grant reads in bytes: 60k of a 250k ask.
    let digits = "7".repeat(250_000);
    assert_eq!(gauge.reserve(&digits), Some(60_000));
    assert_eq!(gauge.headroom(), Some(0));
    // Spent, so the floor is all that is left, and it is still charged.
    assert_eq!(
        gauge.reserve(&digits),
        Some(meka_base::conversation::MAX_INLINE_RESULT_BYTES)
    );
    assert_eq!(gauge.reserved.load(Ordering::Relaxed), 90_000);

    // A small ask is granted whole and charged for what it took: four letters, one token.
    let gauge = self::gauge(0, 0, 200_000, true);
    assert_eq!(gauge.reserve("abcd"), Some(4));
    assert_eq!(gauge.headroom(), Some(159_999));

    // Letters merge, so the same headroom holds five times the bytes of prose than of digits.
    let gauge = self::gauge(100_000, 0, 200_000, true);
    assert_eq!(gauge.reserve(&"x".repeat(400_000)), Some(300_000));
}

/// The switch decides what reclaims the space past the ceiling, not how far a read may go:
/// with it off the read stops at the same line rather than running to the window's edge,
/// where nothing would be left for the reply.
#[test]
fn a_read_stops_at_the_ceiling_whether_or_not_compaction_is_on() {
    let digits = "7".repeat(100_000);
    let on = gauge(100_000, 0, 200_000, true);
    let off = gauge(100_000, 0, 200_000, false);
    assert_eq!(on.headroom(), Some(60_000));
    assert_eq!(off.headroom(), Some(60_000));
    assert_eq!(on.reserve(&digits), Some(60_000));
    assert_eq!(off.reserve(&digits), Some(60_000));
}

/// No window is no bound: nothing is sized and nothing is charged, since a percentage of an
/// unknown total is not a small number but no number, and the caller is told so rather than
/// handed the whole text as if it had been sized.
#[test]
fn an_unknown_window_sizes_no_read() {
    let gauge = gauge(100_000, 0, 0, true);
    assert_eq!(gauge.headroom(), None);
    assert_eq!(gauge.reserve(&"7".repeat(500_000)), None);
    assert_eq!(gauge.reserved.load(Ordering::Relaxed), 0);
}

/// What `context_check` calls headroom is the same figure a read is sized against, so a
/// model that checks and then reads sees the reservation its earlier read made.
#[tokio::test]
async fn reports_headroom_net_of_this_rounds_reads() {
    let gauge = gauge(40_000, 0, 200_000, true);
    gauge.reserve(&"7".repeat(40_000));
    let report = check(gauge).await;
    assert!(report.contains("Headroom: 80000 tokens"), "{report}");
    assert!(
        report.contains("plus 40000 reserved by this round's reads"),
        "{report}"
    );
}

#[tokio::test]
async fn compact_requests_carry_instructions_and_the_tail_decision() {
    let pending: PendingCompaction = Arc::new(std::sync::Mutex::new(None));
    let tool = ContextCompactTool {
        pending: Arc::clone(&pending),
        checkpoint_enabled: true,
    };
    tool.execute(
        serde_json::json!({"instructions": "keep the decisions", "keep_recent": false}),
        crate::tools::ToolContext::for_test(CancellationToken::new()),
    )
    .await
    .expect("context_compact");

    let request = pending.lock().expect("lock").take().expect("recorded");
    assert_eq!(
        request.trigger,
        meka_base::conversation::CompactionTrigger::Requested
    );
    assert_eq!(request.instructions.as_deref(), Some("keep the decisions"));
    assert_eq!(request.keep_recent, Some(false));
}

/// An empty summary would erase the conversation outright, so it has to be refused in a way the
/// model can recover from rather than accepted.
#[tokio::test]
async fn replace_refuses_an_empty_summary() {
    let slot = CheckpointSlot::default();
    let armed = slot.arm();
    let tool = ContextReplaceTool { slot: slot.clone() };
    let output = tool
        .execute(
            serde_json::json!({"summary": "   "}),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("context_replace");
    assert!(
        output.is_error,
        "an empty summary must be refused as an error the model can act on"
    );
    assert!(armed.finish().is_none());
}

#[tokio::test]
async fn replace_records_the_summary_and_tail_decision() {
    let slot = CheckpointSlot::default();
    let armed = slot.arm();
    let tool = ContextReplaceTool { slot: slot.clone() };
    tool.execute(
        serde_json::json!({"summary": "what happened", "keep_recent": false}),
        crate::tools::ToolContext::for_test(CancellationToken::new()),
    )
    .await
    .expect("context_replace");

    let submission = armed.finish().expect("recorded");
    assert_eq!(submission.summary, "what happened");
    assert_eq!(submission.keep_recent, Some(false));
}

/// Outside a checkpoint the call is refused whatever it carries: the tool sits in every catalog
/// so the checkpoint's request can share the turn's cached prefix, and does nothing until a
/// checkpoint arms it.
#[tokio::test]
async fn replace_is_refused_outside_a_checkpoint() {
    let slot = CheckpointSlot::default();
    let tool = ContextReplaceTool { slot: slot.clone() };
    let output = tool
        .execute(
            serde_json::json!({"summary": "what happened"}),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("context_replace");
    assert!(output.is_error);
    assert!(
        output.text_content().contains("`context_compact`"),
        "{}",
        output.text_content()
    );
    assert!(
        slot.arm().finish().is_none(),
        "the refused call recorded nothing"
    );
}

/// The guard disarms when it goes out of scope, so a checkpoint that returns early leaves no
/// armed slot behind for a later call to land in.
#[tokio::test]
async fn an_armed_checkpoint_disarms_when_dropped() {
    let slot = CheckpointSlot::default();
    drop(slot.arm());
    let tool = ContextReplaceTool { slot: slot.clone() };
    let output = tool
        .execute(
            serde_json::json!({"summary": "what happened"}),
            crate::tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("context_replace");
    assert!(output.is_error, "{}", output.text_content());
}
