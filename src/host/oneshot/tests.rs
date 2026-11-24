use super::*;

/// A terminal gets the answer without the escapes a model may have copied from what it read,
/// and a pipe gets it byte for byte.
#[test]
fn a_terminal_gets_the_answer_without_its_escapes_and_a_pipe_gets_the_bytes() {
    let answer = "hello \u{1b}]52;c;aGk=\u{7} \u{1b}[2J world\n\tdone";
    assert_eq!(
        answer_for_stdout(answer, true),
        "hello ]52;c;aGk=  world\n\tdone"
    );
    assert_eq!(answer_for_stdout(answer, false), answer);
}

/// The reply a nudge answered and the reply after it are two paragraphs of the report, as the
/// text on either side of a tool call is; glued, "I have planned it.Done." reads as one
/// sentence the model never wrote.
#[test]
fn a_nudge_starts_a_paragraph_in_the_report() {
    use meka_base::frontend::FrontendEvent;
    let report = assemble_report(
        vec![
            FrontendEvent::AssistantTextDelta("I have planned it.".to_string()),
            FrontendEvent::Nudged {
                kind: meka_base::conversation::NudgeKind::Checklist,
                text: "[Checklist: items are still open, so this turn is not over.]".to_string(),
            },
            FrontendEvent::AssistantTextDelta("Done.".to_string()),
        ],
        Some(crate::agent::TurnOutcome::of(StopReason::EndTurn)),
        None,
        "work".to_string(),
    );
    assert_eq!(report.text, "I have planned it.\n\nDone.");
}

/// The report gathers everything a turn's events say: the text in paragraphs per round, each
/// tool call with the error flag its result set, the usage summed over rounds, the notices in
/// order and the compactions with their facts.
#[test]
fn a_report_gathers_the_turns_calls_usage_and_notices() {
    use meka_base::frontend::FrontendEvent;
    let usage = |input: u64, output: u64| meka_base::stats::TokenUsage {
        input_tokens: input,
        output_tokens: output,
        cache_creation_input_tokens: 1,
        cache_read_input_tokens: 2,
    };
    let report = assemble_report(
        vec![
            FrontendEvent::AssistantTextDelta("Looking.".to_string()),
            FrontendEvent::ToolCallStarted {
                id: "tu_1".to_string(),
                name: "file_read".to_string(),
                input: serde_json::json!({"path": "a.txt"}),
                display_summary: None,
                unparsed: None,
            },
            FrontendEvent::ToolCallCompleted {
                id: "tu_1".to_string(),
                name: "file_read".to_string(),
                is_error: true,
                content: Vec::new(),
                metadata: None,
                display: None,
            },
            FrontendEvent::TokenUsage(usage(10, 3)),
            FrontendEvent::Notice(meka_base::frontend::Notice::warn("a warning")),
            FrontendEvent::Compacted {
                id: "c1".to_string(),
                record: meka_base::conversation::CompactionRecord {
                    trigger: meka_base::conversation::CompactionTrigger::Requested,
                    source: meka_base::conversation::CompactionSource::Checkpoint,
                    memories_written: vec!["notes".to_string()],
                    kept_recent: true,
                    person_keeps_recent: None,
                    written_summary: String::new(),
                    checkpoint: Vec::new(),
                    summarizer: Vec::new(),
                },
                generation: 1,
            },
            FrontendEvent::AssistantTextDelta("Missing.".to_string()),
            FrontendEvent::TokenUsage(usage(5, 4)),
        ],
        Some(crate::agent::TurnOutcome::of(StopReason::EndTurn)),
        None,
        "work".to_string(),
    );
    assert_eq!(report.text, "Looking.\n\nMissing.");
    assert_eq!(report.tool_calls.len(), 1);
    assert_eq!(report.tool_calls[0].name, "file_read");
    assert!(
        report.tool_calls[0].is_error,
        "the result's flag reaches the call"
    );
    assert_eq!(
        (report.usage.input_tokens, report.usage.output_tokens),
        (15, 7)
    );
    assert_eq!(
        (
            report.usage.cache_creation_input_tokens,
            report.usage.cache_read_input_tokens
        ),
        (2, 4)
    );
    assert_eq!(report.notices.len(), 1);
    assert_eq!(report.notices[0].text, "a warning");
    assert_eq!(report.compactions.len(), 1);
    assert_eq!(report.compactions[0].trigger, "requested");
    assert_eq!(report.compactions[0].memories_written, vec!["notes"]);
}

/// A report for a turn that never got a session leaves `session_id` out rather than sending
/// `null`, which is the rule every other wire shape follows and what the docs promise.
#[test]
fn a_report_without_a_session_omits_the_key() {
    let report = assemble_report(Vec::new(), None, None, "work".to_string());
    let value = serde_json::to_value(&report).expect("serializable");
    assert!(
        value.get("session_id").is_none(),
        "a missing session is an absent key, not `null`: {value}"
    );

    let id = uuid::Uuid::nil();
    let report = assemble_report(Vec::new(), None, Some(id), "work".to_string());
    let value = serde_json::to_value(&report).expect("serializable");
    assert_eq!(value["session_id"], id.to_string());
}
